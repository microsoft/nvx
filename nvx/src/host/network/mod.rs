//! Translation of a network posture into OpenVMM options.
//!
//! OpenVMM's portable profile enforces an egress default plus IPv4 and IPv6 allow and deny rules
//! that match a network of one family and, optionally, one protocol (TCP, UDP, or ICMP) and, for
//! TCP or UDP, one port or an inclusive range of ports; deny rules take precedence.
//! [`EgressRule`]s are lowered into that form exactly: exceptions are subtracted from their
//! networks, a rule without destinations matches `0.0.0.0/0` and `::/0`, `any` protocol with a
//! port or a port range becomes a TCP and a UDP rule, destinations merge into the fewest networks
//! that cover them, rules for every port of a protocol subsume narrower rules, and overlapping
//! and adjacent port ranges merge. Each action emits at most [`MAX_RULES`] OpenVMM rules, sorted
//! by family, address, prefix length, protocol, and ports, which
//! [`NetworkPolicy::native_egress_rules`] returns.
//!
//! Host-loopback access is bidirectional: with it allowed, the guest reaches host loopback
//! services through its gateway, and OpenVMM publishes the guest's listeners on host loopback.
//! [`LoopbackForward`]s publish further host loopback ports at guest ports of their choice.
//! [`HostLoopback::Outbound`] keeps OpenVMM's own default instead: the guest reaches host loopback
//! services, and the host none of the guest's listeners.
//!
//! A proxy-only network has one way out: a [`NetworkProxy`], an HTTP or HTTPS proxy that listens
//! on a port of host IPv4 loopback, which the guest reaches at the same port of its gateway.
//! OpenVMM relays the guest's TCP connections to that port, and refuses all other traffic, since
//! a policy with a proxy denies egress without rules, ingress, and host-loopback access, and has
//! no forwards. [`NetworkProxy::url`] gives the proxy's URL as the guest sees it; how workloads
//! learn it is the caller's choice.
//!
//! A template's capture attaches its NIC under the complete deny-all policy instead, whatever the
//! network's own: egress denied without rules, ingress and host-loopback access denied, without a
//! proxy or forwards. It is the one policy of a snapshot that OpenVMM lets a restore replace, so
//! each restore of the template installs its clone's own policy, and the clone's guest restore
//! record gives the guest what OpenVMM gives a VM that boots with the policy on its kernel command
//! line: its DNS server, and whether its listeners are published.

mod address;
mod arguments;
mod loopback;
mod lowering;
#[cfg(feature = "cli")]
pub(crate) mod policy;
mod proxy;
mod rule;

use std::net::{IpAddr, Ipv4Addr};

use crate::guest_restore::{Network, Publication};

pub use self::arguments::openvmm_arguments;
#[cfg(target_os = "linux")]
pub(in crate::host) use self::arguments::tap_arguments;
pub(crate) use self::arguments::{dns_server, template_arguments};
pub use self::loopback::{ForwardProtocol, HostLoopback, LoopbackForward};
pub use self::proxy::{NetworkProxy, ProxyScheme};
pub use self::rule::{Access, Destination, EgressRule, EgressRules, PortSelector, Protocol};

use crate::error::Result;

/// The guest identity of an already configured, caller-owned TAP.
///
/// The creator supplies a single-queue TAP with the vnet header and verifies IFF_NO_PI before
/// transfer. NO_PI remains creator-attested, not independently guaranteed by NVX or OpenVMM.
/// The descriptor is a runtime resource, not part of a cloneable VM configuration.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapConfig {
    /// The guest interface's nonzero unicast MAC address.
    pub mac: crate::net::MacAddress,
}

/// Largest number of allow rules, and of deny rules, that OpenVMM accepts.
pub const MAX_RULES: usize = 256;

/// Largest number of [`LoopbackForward`]s that OpenVMM accepts.
pub const MAX_LOOPBACK_FORWARDS: usize = 64;

/// Longest guest network prefix that [`HostLoopback::Allow`] accepts. OpenVMM presents a host peer
/// to the guest at an address of the guest network, and a /30 network holds only the gateway and
/// the guest.
pub const MAX_HOST_LOOPBACK_PREFIX: u8 = 29;

/// The port at which OpenVMM answers the guest's DNS queries at its gateway, over TCP as well as
/// UDP, which no [`NetworkProxy`] may take.
const DNS_PORT: u16 = 53;

/// The network posture of a VM.
///
/// A connection matching a `deny` rule is blocked. Otherwise a connection matching an `allow`
/// rule is permitted, and any other connection follows the `egress` default. Access between the
/// guest and host loopback follows `host_loopback`. A policy with a `proxy` is proxy-only: the
/// proxy is the guest's one way out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPolicy {
    /// Default policy for guest-initiated connections.
    pub egress: Access,
    /// Destinations permitted despite a `deny` default.
    pub allow: EgressRules,
    /// Destinations blocked despite an `allow` default or an `allow` rule.
    pub deny: EgressRules,
    /// Default policy for connections that clients initiate to the guest. With [`Access::Allow`],
    /// OpenVMM listens on every host address, of each address family on which the guest listens,
    /// at the TCP and UDP ports where the guest listens, and admits clients on the host's private
    /// networks, whose addresses are not globally reachable, but not clients inside the guest
    /// network, IPv6 link-local clients, or the host itself unless `host_loopback` allows it;
    /// replies to their connections pass whatever the egress policy. The host accepts a TCP
    /// connection before OpenVMM can refuse it, so OpenVMM resets the connection of a client that
    /// it does not admit at once, after its handshake, and drops the datagrams of a UDP client;
    /// neither reaches the guest. Allowing `ingress` without allowing `host_loopback` is valid: it
    /// admits the host's networks but not the host itself.
    pub ingress: Access,
    /// Access between the guest and host loopback. With [`HostLoopback::Allow`], the guest
    /// reaches host loopback services through its gateway, subject to the egress policy, and the
    /// host reaches the guest's TCP and UDP listeners on non-loopback guest addresses at the same
    /// ports of host loopback, `127.0.0.1` for a listener that accepts IPv4 and `::1` for one that
    /// accepts IPv6, where OpenVMM listens without displacing a host listener and admits only the
    /// host; replies to the host pass whatever the egress policy.
    /// With `ingress` allowed too, the listeners on every host address admit the host instead.
    /// [`HostLoopback::Outbound`] opens only the guest's direction, and [`HostLoopback::Deny`]
    /// neither. [`HostLoopback::Allow`] needs a guest network prefix of at most
    /// [`MAX_HOST_LOOPBACK_PREFIX`].
    pub host_loopback: HostLoopback,
    /// Ports on host IPv4 loopback forwarded to guest ports, at most [`MAX_LOOPBACK_FORWARDS`],
    /// each protocol and host port at most once, and each protocol and guest port at most once.
    /// Forwards need `host_loopback` [`HostLoopback::Allow`]. OpenVMM lets the guest's replies on
    /// a forwarded TCP connection through whatever the egress policy, but filters its UDP
    /// replies, which go to addresses that OpenVMM assigns inside the guest network, so UDP
    /// forwards also need an `egress` default of [`Access::Allow`] and no `deny` rule that
    /// covers the guest network.
    pub host_loopback_forwards: Vec<LoopbackForward>,
    /// The proxy that is the guest's one way out, if any. A policy with a proxy denies egress by
    /// default without `allow` or `deny` rules, denies ingress and host-loopback access, and has
    /// no host-loopback forwards: direct egress and a proxy are separate connectivity models.
    pub proxy: Option<NetworkProxy>,
}

impl NetworkPolicy {
    /// Applies `egress` as the default egress policy, with no rules, and denies ingress and
    /// host-loopback access, without a proxy. Messages call the rules `egress.allow` and
    /// `egress.deny`.
    pub fn new(egress: Access) -> Self {
        Self {
            egress,
            allow: EgressRules::new("egress.allow"),
            deny: EgressRules::new("egress.deny"),
            ingress: Access::Deny,
            host_loopback: HostLoopback::Deny,
            host_loopback_forwards: Vec::new(),
            proxy: None,
        }
    }

    /// Combines this launch's policy with the fixed NIC gateway and its resolved DNS service.
    pub(crate) fn activation_network(&self, gateway: Ipv4Addr, dns: Option<IpAddr>) -> Network {
        Network {
            dns,
            publication: if self.publishes_listeners() {
                Publication::Published
            } else {
                Publication::Unpublished
            },
            proxy: self.proxy.map(|proxy| proxy.url(gateway)),
        }
    }

    /// Returns the proxy-only policy whose one way out is `proxy`: egress denied without rules,
    /// ingress and host-loopback access denied, and no forwards. Messages call the rules
    /// `egress.allow` and `egress.deny`.
    pub fn proxy_only(proxy: NetworkProxy) -> Self {
        Self {
            proxy: Some(proxy),
            ..Self::new(Access::Deny)
        }
    }

    /// Adds a rule that permits matching destinations.
    #[must_use]
    pub fn with_allow(mut self, rule: EgressRule) -> Self {
        self.allow.rules.push(rule);
        self
    }

    /// Adds a rule that blocks matching destinations.
    #[must_use]
    pub fn with_deny(mut self, rule: EgressRule) -> Self {
        self.deny.rules.push(rule);
        self
    }

    /// Returns whether OpenVMM publishes the guest's listeners under the policy: to the host's
    /// private networks with ingress allowed, or on host loopback with host-loopback access
    /// allowed both ways. While it does, the guest announces its listeners to the gateway, and
    /// refuses its workloads `CAP_NET_BIND_SERVICE` and `CAP_NET_RAW`, with which they could forge
    /// an announcement.
    pub fn publishes_listeners(&self) -> bool {
        self.ingress == Access::Allow || self.host_loopback == HostLoopback::Allow
    }

    /// Returns the native rules that the `allow` and `deny` rules lower to, as
    /// [`openvmm_arguments`] lowers them: destinations merged, exceptions subtracted, port ranges
    /// merged, and each action's rules sorted, at most [`MAX_RULES`] of them. It reads nothing on
    /// the host, and lowers the rules whatever the rest of the policy.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) when a rule is
    /// malformed, such as a destination that is not a CIDR, an exception outside its network, or
    /// a port range that ends below its start, or when an action needs more than [`MAX_RULES`]
    /// native rules. The allow rules are checked first, and messages name the rules as
    /// [`openvmm_arguments`] names them.
    pub fn native_egress_rules(&self) -> Result<NativeEgressRules> {
        Ok(NativeEgressRules {
            allow: native_rules(&self.allow)?,
            deny: native_rules(&self.deny)?,
        })
    }
}

/// The native rules that the `allow` and `deny` rules of a [`NetworkPolicy`] lower to, which
/// [`NetworkPolicy::native_egress_rules`] returns.
///
/// Each rule is the value of an `--network-egress-allow` or `--network-egress-deny` option of
/// OpenVMM: `CIDR`, `CIDR:PROTOCOL`, `CIDR:PROTOCOL:PORT`, or `CIDR:PROTOCOL:FIRST-LAST`. Each
/// list holds at most [`MAX_RULES`] rules, sorted by family, address, prefix length, protocol,
/// and ports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeEgressRules {
    /// Rules of traffic to permit.
    pub allow: Vec<String>,
    /// Rules of traffic to block, which OpenVMM applies first.
    pub deny: Vec<String>,
}

/// Lowers the rules of one action as [`NetworkPolicy::native_egress_rules`] does.
fn native_rules(rules: &EgressRules) -> Result<Vec<String>> {
    lowering::lower(&rule::parse_rules(rules)?.concat(), &rules.name)
}

#[cfg(test)]
mod tests;
