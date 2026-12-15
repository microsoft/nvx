//! Pure decoders, parsers, and arithmetic of the guest time ABI.

use std::fmt::{self, Display};
use std::net::IpAddr;
use std::ops::RangeInclusive;

use super::api::RestoreNetwork;
use super::cpu_mask::CpuMask;
use super::events::ViolationCode;
use super::state::HostClockStatus;
use super::{MAX_CPUS, NSEC_PER_SEC, NSEC_PER_USEC};
use crate::guest::kernel_text::{
    self, ClockEventState, SyslogLine, TickDevice, TickMode, TimerList,
};
use crate::guest::parse::parse_decimal;
use crate::guest::reseed::Seed;
use crate::guest::sys::reference::REFERENCE_CLOCKSOURCE;
use crate::guest::sys::x86::{CpuidResult, cpuid};
use crate::guest::sys::{ClockAdjustment, FrequencyHold};
use crate::protocol::cmdline::{self, Parameter};

/// Fixed restore-packet header length.
pub(crate) const PACKET_HEADER_SIZE: usize = 24;
/// Encoded length of one memory range.
pub(crate) const PACKET_RANGE_SIZE: usize = 16;
/// Entropy payload length appended to every restore packet: a restore's [`Seed`].
pub(crate) const PACKET_ENTROPY_SIZE: usize = 64;
// The packet's entropy is decoded straight into a seed.
const _: () = assert!(PACKET_ENTROPY_SIZE == Seed::LENGTH);
/// Fixed host time-sample record length.
pub(crate) const SAMPLE_SIZE: usize = 48;
/// VM generation identifier length.
pub(crate) const GENERATION_ID_SIZE: usize = 16;

/// The magic number that starts every restore packet.
const PACKET_MAGIC: [u8; 3] = *b"OVR";
/// The version of the restore packet that OpenVMM gives a restored guest, and that the guest
/// decodes, which refuses a packet of any other. It must match `RESTORE_PACKET_VERSION` in
/// OpenVMM's `vm/devices/chipset_resources/src/microvm_time.rs`, which the ignored test
/// `tests/openvmm_vectors.rs` checks.
///
/// Version 1 carries no host UTC: the guest takes a time sample to set its clock. A restore that
/// replaces the network policy of a snapshot without a tier flags the packet's network: the new
/// policy's DNS server, and whether the guest announces its listeners under it. A platform
/// restore may flag a guest-restore record, which then ends the packet: the settings of the clone's
/// own launch, which its launcher supplied. The flag was a reserved bit, which a guest that
/// predates it refuses, so a packet that sets it fails on such a guest, and a packet that does not
/// keeps the version's layout and meaning.
const PACKET_VERSION: u8 = 1;
/// The bits of the network byte that give the DNS server's address family.
const PACKET_DNS_MASK: u8 = 0x03;
/// The network byte's DNS server family of an IPv4 server.
const PACKET_DNS_IPV4: u8 = 0x01;
/// The network byte's DNS server family of an IPv6 server.
const PACKET_DNS_IPV6: u8 = 0x02;
/// The network byte's bit that asks the guest to announce its listeners.
const PACKET_ANNOUNCE_LISTENERS: u8 = 0x04;
/// Mask of the network byte's bits that the packet defines.
const PACKET_NETWORK_KNOWN: u8 = PACKET_DNS_MASK | PACKET_ANNOUNCE_LISTENERS;
/// Encoded length of the DNS server, which follows the entropy: an IPv6 address, an IPv4 address
/// and twelve zero bytes, or zeros without a DNS server.
pub(crate) const PACKET_DNS_SIZE: usize = 16;
/// Restore flag indicating that the downtime came from the host's UTC clock.
const PACKET_DOWNTIME_UTC: u8 = 0x01;
/// Restore flag indicating that memory ranges follow.
pub(crate) const PACKET_MEMORY_TARGET: u8 = 0x02;
/// Restore flag requiring a snapshot acknowledgement.
pub(crate) const PACKET_ACK_REQUIRED: u8 = 0x04;
/// Restore flag indicating that the network byte and the DNS server carry network settings, as
/// at a restore that replaces the network policy of a snapshot without a tier. Without it, both
/// are zero.
pub(crate) const PACKET_NETWORK: u8 = 0x10;
/// Restore flag indicating that the packet ends with a platform clone's activation record: its
/// length, then its bytes.
pub(crate) const PACKET_ACTIVATION: u8 = 0x20;
/// Mask of restore flags defined by the ABI.
const PACKET_KNOWN_FLAGS: u8 = 0x3f;
/// Encoded length of the activation record's length, a little-endian `u32`, which follows the DNS
/// server in a packet with an [activation record](PACKET_ACTIVATION), and keeps the record's bytes
/// aligned to the guest's four-byte reads.
pub(crate) const PACKET_ACTIVATION_LENGTH_SIZE: usize = 4;
/// The most bytes of a packet's activation record: as many as a record's encoding holds,
/// [`MAX_RECORD_BYTES`](crate::guest_restore::MAX_RECORD_BYTES).
pub(crate) const PACKET_ACTIVATION_MAX: usize = crate::guest_restore::MAX_RECORD_BYTES;
/// The online VP counts that a restore packet may give.
const PACKET_ONLINE_VP_COUNTS: [u8; 5] = [0, 1, 2, 4, 8];
/// The time-sample version.
const SAMPLE_VERSION: u8 = 1;
/// Time-sample flag reserved for host test hooks.
const SAMPLE_TEST_HOOKS: u8 = 0x08;
/// The encoding of an unknown bound in a time sample.
const SAMPLE_UNKNOWN: u32 = u32::MAX;
/// One part per million in Linux's frequency correction, which `adjtimex` scales by 2^16.
const SCALED_PPM: i64 = 1 << 16;
/// One, in Linux's frequency unit: a million parts per million, scaled by 2^16.
const SCALED_ONE: i128 = SCALED_PPM as i128 * 1_000_000;
/// Parts per billion in a part per million.
const PPB_PER_PPM: i64 = 1000;
/// Linux's limit of the frequency correction, 500 ppm.
const FREQUENCY_LIMIT: i64 = 500 * SCALED_PPM;
/// Nanoseconds in one tick of reference time, which counts in 100 ns units, as the Hyper-V
/// reference TSC page gives it, and to which the kernel's clocksource counts it exactly.
pub(crate) const NSEC_PER_REFERENCE_TICK: i64 = 100;
/// The time ABI's bound on the skew between any two processors' clocks, in nanoseconds, by which
/// a sample's reference time, which the host pairs with the first processor's, may lie outside
/// the reading processor's reads.
const SKEW_BOUND_NS: u64 = 1000;
/// The most, in parts per million, by which the realtime clock's rate may differ from its
/// frequency correction's while the kernel slews an offset below the step threshold at the fast
/// time constant: 128 ms per 2^6 seconds.
const SLEW_RATE_PPM: i128 = 2000;
/// kHz in a MHz, which scale the whole MHz of `/proc/cpuinfo`.
const KHZ_PER_MHZ: u64 = 1000;
/// Offset magnitude at or above which correction steps the clock.
const STEP_THRESHOLD_NS: u64 = 128_000_000;
/// Time constant of the phase-locked loop while the discipline converges.
const FAST_TIME_CONSTANT: i64 = 4;
/// Time constant of the phase-locked loop once the discipline has converged.
const SLOW_TIME_CONSTANT: i64 = 6;
/// Bytes of a kernel message that a boot-log diagnostic quotes.
const QUOTED_MESSAGE_MAX: usize = 300;
/// Bytes of a kernel command-line token that a diagnostic quotes.
const QUOTED_TOKEN_MAX: usize = 120;
/// The prefix of the time tools' own kernel-log records, which the watcher ignores.
const OWN_RECORD_PREFIX: &[u8] = b"NVX-TIME-";

/// Reads the little-endian fields of a binary record in order, and fails with `incomplete` when
/// the record ends before a field.
struct Fields<'a, E> {
    /// The bytes after the fields read so far.
    rest: &'a [u8],
    /// The error of a record that ends early.
    incomplete: E,
}

impl<'a, E: Copy> Fields<'a, E> {
    /// Starts reading `record`.
    const fn new(record: &'a [u8], incomplete: E) -> Self {
        Self {
            rest: record,
            incomplete,
        }
    }

    /// Reads the next `N` bytes.
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], E> {
        self.chunk().copied()
    }

    /// Reads the next `N` bytes, which it borrows from the record rather than copies.
    fn chunk<const N: usize>(&mut self) -> Result<&'a [u8; N], E> {
        let (field, rest) = self.rest.split_first_chunk().ok_or(self.incomplete)?;
        self.rest = rest;
        Ok(field)
    }

    /// Reads the next 32-bit field.
    fn u32(&mut self) -> Result<u32, E> {
        self.bytes().map(u32::from_le_bytes)
    }

    /// Reads the next signed 32-bit field.
    fn i32(&mut self) -> Result<i32, E> {
        self.bytes().map(i32::from_le_bytes)
    }

    /// Reads the next 64-bit field.
    fn u64(&mut self) -> Result<u64, E> {
        self.bytes().map(u64::from_le_bytes)
    }

    /// Reads the next signed 64-bit field.
    fn i64(&mut self) -> Result<i64, E> {
        self.bytes().map(i64::from_le_bytes)
    }
}

/// Why a restore packet is invalid. Its `Display` is the diagnostic that repair reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PacketError {
    /// The packet ends within its header.
    IncompleteHeader,
    /// The magic number is not `OVR`.
    Magic([u8; 3]),
    /// The version is not [`PACKET_VERSION`].
    Version(u8),
    /// The flags set reserved bits.
    ReservedFlags(u8),
    /// The online VP count is not 0, 1, 2, 4, or 8.
    OnlineVpCount(u8),
    /// Memory ranges follow, but the flags select no memory target.
    RangesWithoutTarget(u8),
    /// The network byte of a packet without network settings is not zero.
    ReservedByte(u8),
    /// The network byte sets reserved bits, or names no DNS server family that the packet
    /// defines.
    NetworkByte(u8),
    /// The generation is zero.
    ZeroGeneration,
    /// The reserved field, which held a rate deviation before the time ABI's reference-time
    /// mode, is not zero.
    Reserved(i32),
    /// The packet ends before the memory ranges, the entropy, and the DNS server that its header
    /// gives.
    IncompleteBody,
    /// The memory range at this index is empty, or ends past the address space.
    Range(usize),
    /// The DNS server is unspecified, pads an IPv4 address with a byte that is not zero, or is
    /// not zero when the network byte names no DNS server or the packet carries no network
    /// settings.
    DnsServer,
    /// The length of the packet's activation record is 0, or more than
    /// [`PACKET_ACTIVATION_MAX`].
    ActivationLength(u32),
}

impl Display for PacketError {
    /// Writes the diagnostic, such as `restore packet version is 3`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::IncompleteHeader => formatter.write_str("restore packet header is incomplete"),
            Self::Magic([first, second, third]) => write!(
                formatter,
                "restore packet magic is {first:02x}{second:02x}{third:02x}"
            ),
            Self::Version(version) => write!(formatter, "restore packet version is {version}"),
            Self::ReservedFlags(flags) => write!(
                formatter,
                "restore packet flags 0x{flags:02x} set reserved bits"
            ),
            Self::OnlineVpCount(count) => {
                write!(formatter, "restore packet online VP count is {count}")
            }
            Self::RangesWithoutTarget(count) => write!(
                formatter,
                "restore packet has {count} memory ranges without a memory target"
            ),
            Self::ReservedByte(byte) => write!(
                formatter,
                "restore packet network byte is {byte} without network settings"
            ),
            Self::NetworkByte(byte) => write!(
                formatter,
                "restore packet network byte 0x{byte:02x} is invalid"
            ),
            Self::ZeroGeneration => formatter.write_str("restore packet generation is 0"),
            Self::Reserved(value) => {
                write!(formatter, "restore packet reserved field is {value}")
            }
            Self::IncompleteBody => formatter.write_str("restore packet body is incomplete"),
            Self::Range(index) => write!(formatter, "restore memory range {index} is invalid"),
            Self::DnsServer => formatter.write_str("restore packet DNS server is invalid"),
            Self::ActivationLength(length) => write!(
                formatter,
                "restore packet activation record length {length} is not 1 to \
                 {PACKET_ACTIVATION_MAX}"
            ),
        }
    }
}

impl std::error::Error for PacketError {}

/// The validated header of a restore packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PacketHeader {
    /// Packet behavior flags.
    pub(crate) flags: u8,
    /// Number of online virtual processors reported by the VMM.
    pub(crate) online_vp_count: u8,
    /// Number of following memory ranges.
    pub(crate) range_count: u8,
    /// The network byte of a packet that [carries network settings](PACKET_NETWORK), or `None`
    /// for one that carries none.
    pub(crate) network: Option<u8>,
    /// New VM generation.
    pub(crate) generation: u32,
    /// Restore downtime in nanoseconds: the host's downtime, or zero for a negative one, which
    /// repair adds to boot time and the wall clock.
    pub(crate) downtime_ns: u64,
}

impl PacketHeader {
    /// Decodes and validates the header at the start of `bytes`.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, PacketError> {
        let mut fields = Fields::new(bytes, PacketError::IncompleteHeader);
        let magic: [u8; 3] = fields.bytes()?;
        let [version, flags, online_vp_count, range_count, network] = fields.bytes()?;
        let generation = fields.u32()?;
        let reserved = fields.i32()?;
        let header = Self {
            flags,
            online_vp_count,
            range_count,
            network: (flags & PACKET_NETWORK != 0).then_some(network),
            generation,
            downtime_ns: fields.u64()?,
        };
        if magic != PACKET_MAGIC {
            return Err(PacketError::Magic(magic));
        }
        if version != PACKET_VERSION {
            return Err(PacketError::Version(version));
        }
        if flags & !PACKET_KNOWN_FLAGS != 0 {
            return Err(PacketError::ReservedFlags(flags));
        }
        if !PACKET_ONLINE_VP_COUNTS.contains(&online_vp_count) {
            return Err(PacketError::OnlineVpCount(online_vp_count));
        }
        if !header.memory_target() && range_count != 0 {
            return Err(PacketError::RangesWithoutTarget(range_count));
        }
        match header.network {
            None if network != 0 => return Err(PacketError::ReservedByte(network)),
            Some(network)
                if network & !PACKET_NETWORK_KNOWN != 0
                    || network & PACKET_DNS_MASK == PACKET_DNS_MASK =>
            {
                return Err(PacketError::NetworkByte(network));
            }
            _ => {}
        }
        if header.generation == 0 {
            return Err(PacketError::ZeroGeneration);
        }
        if reserved != 0 {
            return Err(PacketError::Reserved(reserved));
        }
        Ok(header)
    }

    /// Returns the length of the body that follows the header: the memory ranges, the entropy,
    /// the DNS server, and the length of the packet's activation record, if it has one, whose
    /// bytes follow the body.
    pub(crate) fn body_size(&self) -> usize {
        let activation = if self.activation() {
            PACKET_ACTIVATION_LENGTH_SIZE
        } else {
            0
        };
        usize::from(self.range_count) * PACKET_RANGE_SIZE
            + PACKET_ENTROPY_SIZE
            + PACKET_DNS_SIZE
            + activation
    }

    /// Returns whether the packet ends with a platform clone's activation record.
    pub(crate) const fn activation(&self) -> bool {
        self.flags & PACKET_ACTIVATION != 0
    }

    /// Returns whether the packet asks the guest to apply network settings: a DNS server, or the
    /// announcement of its listeners.
    pub(crate) const fn network_repair(&self) -> bool {
        matches!(self.network, Some(network) if network != 0)
    }

    /// Returns whether the host measured the downtime with its UTC clock, rather than with its
    /// monotonic clock.
    pub(crate) const fn downtime_from_utc(&self) -> bool {
        self.flags & PACKET_DOWNTIME_UTC != 0
    }

    /// Returns whether the packet selects a memory target, whose memory ranges follow.
    pub(crate) const fn memory_target(&self) -> bool {
        self.flags & PACKET_MEMORY_TARGET != 0
    }

    /// Returns whether the host waits for the guest to acknowledge the restore.
    pub(crate) const fn acknowledgement_required(&self) -> bool {
        self.flags & PACKET_ACK_REQUIRED != 0
    }
}

/// A validated restore packet.
///
/// It is neither `Clone` nor comparable, since its entropy is a [`Seed`], which has one owner.
#[derive(Debug)]
pub(crate) struct RestorePacket {
    /// The packet's header.
    pub(crate) header: PacketHeader,
    /// Memory ranges as `(start, length)` pairs.
    pub(crate) ranges: Vec<(u64, u64)>,
    /// Fresh entropy, which starts with the new VM generation ID, decoded straight into the
    /// seed's allocation.
    pub(crate) entropy: Seed,
    /// The network settings of a packet that carries them.
    pub(crate) network: Option<RestoreNetwork>,
    /// The activation record that the packet ends with, if any: its bytes, undecoded.
    pub(crate) activation: Option<Vec<u8>>,
}

impl RestorePacket {
    /// Decodes and validates the memory ranges, the entropy, and the DNS server that follow
    /// `header` in `body`, and, for a packet with an activation record, the record's length,
    /// with which `read_record` reads the record's bytes, which follow the body.
    pub(crate) fn parse(
        header: PacketHeader,
        body: &[u8],
        read_record: impl FnOnce(usize) -> Vec<u8>,
    ) -> Result<Self, PacketError> {
        let mut fields = Fields::new(body, PacketError::IncompleteBody);
        let ranges = (0..usize::from(header.range_count))
            .map(|index| {
                let (start, length) = (fields.u64()?, fields.u64()?);
                if length == 0 || start.checked_add(length).is_none() {
                    return Err(PacketError::Range(index));
                }
                Ok((start, length))
            })
            .collect::<Result<_, _>>()?;
        let entropy = fields.chunk()?;
        let dns_server: [u8; PACKET_DNS_SIZE] = fields.bytes()?;
        let network = match header.network {
            Some(network) => Some(RestoreNetwork::new(
                parse_dns_server(network, dns_server)?,
                network & PACKET_ANNOUNCE_LISTENERS != 0,
            )),
            None if dns_server == [0; PACKET_DNS_SIZE] => None,
            None => return Err(PacketError::DnsServer),
        };
        let activation = if header.activation() {
            let length = fields.u32()?;
            let size = usize::try_from(length)
                .ok()
                .filter(|size| (1..=PACKET_ACTIVATION_MAX).contains(size))
                .ok_or(PacketError::ActivationLength(length))?;
            Some(read_record(size))
        } else {
            None
        };
        Ok(Self {
            header,
            ranges,
            entropy: Seed::copy_from(entropy),
            network,
            activation,
        })
    }

    /// Returns the new VM generation ID, which leads the entropy.
    pub(crate) fn generation_id(&self) -> &[u8] {
        &self.entropy.bytes()[..GENERATION_ID_SIZE]
    }
}

/// Decodes the DNS server whose family the `network` byte of a restore packet names, from its
/// encoded `address`: none, which must be zero, an IPv4 address and twelve zero bytes, or an IPv6
/// address, neither unspecified.
fn parse_dns_server(
    network: u8,
    address: [u8; PACKET_DNS_SIZE],
) -> Result<Option<IpAddr>, PacketError> {
    let server = match network & PACKET_DNS_MASK {
        PACKET_DNS_IPV4 => match address.split_first_chunk::<4>() {
            Some((ipv4, padding)) if padding.iter().all(|&byte| byte == 0) => {
                Some(IpAddr::from(*ipv4))
            }
            _ => return Err(PacketError::DnsServer),
        },
        PACKET_DNS_IPV6 => Some(IpAddr::from(address)),
        _ if address == [0; PACKET_DNS_SIZE] => None,
        _ => return Err(PacketError::DnsServer),
    };
    if server.is_some_and(|server| server.is_unspecified()) {
        return Err(PacketError::DnsServer);
    }
    Ok(server)
}

/// Why a host time sample is invalid. Its `Display` is the sample's diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimeSampleError {
    /// The sample is shorter than its record.
    Incomplete,
    /// The version is not [`SAMPLE_VERSION`].
    Version(u8),
    /// The flags set bits other than the test-hook flag, or the reserved byte is not zero.
    Flags {
        /// The sample's flags.
        flags: u8,
        /// The sample's reserved byte.
        reserved: u8,
    },
    /// The host clock status is not one that the sample defines.
    Status(u8),
    /// The UTC time is zero or does not fit the clocks' signed nanoseconds.
    Utc(u64),
    /// The sample's reference time lies outside the guest's reads of reference time around the
    /// sample's latch, by more than the sample's pairing uncertainty and the skew bound allow.
    Reference {
        /// The sample's reference time, in 100 ns units.
        reference_time: u64,
        /// The guest's reference time before the latch.
        before: u64,
        /// The guest's reference time after the latch.
        after: u64,
    },
}

impl Display for TimeSampleError {
    /// Writes the diagnostic, such as `time sample version is 2`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Incomplete => formatter.write_str("time sample is incomplete"),
            Self::Version(version) => write!(formatter, "time sample version is {version}"),
            Self::Flags { flags, reserved } => write!(
                formatter,
                "time sample flags 0x{flags:02x} or reserved 0x{reserved:02x}"
            ),
            Self::Status(status) => write!(formatter, "time sample host status is {status}"),
            Self::Utc(utc) => write!(formatter, "time sample UTC {utc} is invalid"),
            Self::Reference {
                reference_time,
                before,
                after,
            } => write!(
                formatter,
                "time sample reference time {reference_time} is outside the guest's reads \
                 {before} to {after}"
            ),
        }
    }
}

impl std::error::Error for TimeSampleError {}

/// The discipline of host UTC that a time sample publishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostClock {
    /// The status of host UTC.
    pub(crate) status: HostClockStatus,
    /// A counter that changes when host UTC steps, the host resumes from a suspension, or a
    /// capture rolls back.
    pub(crate) disruption: u32,
    /// How fast host UTC runs against reference time, minus one, in parts per million scaled by
    /// 2^16.
    pub(crate) correction: i64,
    /// A bound on the error of `correction`, in parts per million scaled by 2^16, if the host
    /// knows one.
    pub(crate) correction_bound: Option<u32>,
    /// The host time service's bound on the error of host UTC, in microseconds, if it reports
    /// one.
    pub(crate) max_error_us: Option<u32>,
}

impl HostClock {
    /// Returns the host's bound on the error of host UTC that the guest adds to its own maximum
    /// error, in microseconds: the time service's while it synchronizes host UTC, and otherwise
    /// none.
    pub(crate) fn error_us(&self) -> i64 {
        match (self.status, self.max_error_us) {
            (HostClockStatus::Synchronized, Some(error)) => i64::from(error),
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// One host time sample: host UTC paired with reference time, and the discipline of host UTC.
pub(crate) struct TimeSample {
    /// Sample feature/test flags.
    pub(crate) flags: u8,
    /// VM generation associated with the sample.
    pub(crate) generation: u32,
    /// Host UTC at the latch, in nanoseconds since the Unix epoch.
    pub(crate) utc_ns: u64,
    /// The partition's reference time, in 100 ns units, at the instant of `utc_ns`.
    pub(crate) reference_time: u64,
    /// The most the instants of `reference_time` and `utc_ns` can differ, in nanoseconds.
    pub(crate) pairing_ns: u32,
    /// The discipline of host UTC.
    pub(crate) host: HostClock,
}

impl TimeSample {
    /// Decodes and validates the sample record at the start of `bytes`.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, TimeSampleError> {
        let mut fields = Fields::new(bytes, TimeSampleError::Incomplete);
        let [version, flags, status, reserved] = fields.bytes()?;
        let generation = fields.u32()?;
        let utc_ns = fields.u64()?;
        let reference_time = fields.u64()?;
        let pairing_ns = fields.u32()?;
        let disruption = fields.u32()?;
        let correction = fields.i64()?;
        let bound = |value: u32| (value != SAMPLE_UNKNOWN).then_some(value);
        let correction_bound = bound(fields.u32()?);
        let max_error_us = bound(fields.u32()?);
        if version != SAMPLE_VERSION {
            return Err(TimeSampleError::Version(version));
        }
        if flags & !SAMPLE_TEST_HOOKS != 0 || reserved != 0 {
            return Err(TimeSampleError::Flags { flags, reserved });
        }
        let status = HostClockStatus::from_byte(status).ok_or(TimeSampleError::Status(status))?;
        if utc_ns == 0 || i64::try_from(utc_ns).is_err() {
            return Err(TimeSampleError::Utc(utc_ns));
        }
        Ok(Self {
            flags,
            generation,
            utc_ns,
            reference_time,
            pairing_ns,
            host: HostClock {
                status,
                disruption,
                correction,
                correction_bound,
                max_error_us,
            },
        })
    }

    /// Returns whether the sample carries the test-hook flag, which mirrors the restore packet's:
    /// host overrides, which only tests make, of the time that it publishes are active.
    pub(crate) const fn test_hooks(&self) -> bool {
        self.flags & SAMPLE_TEST_HOOKS != 0
    }
}

/// The guest's reads around the latch of one time sample, with which it pairs the sample's
/// reference time with its realtime clock. Reference time counts in 100 ns units, to which each
/// read rounds down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GuestReads {
    /// Reference time right before the selector write that latched the sample.
    pub(crate) before: u64,
    /// Reference time right after the selector write.
    pub(crate) after: u64,
    /// The realtime clock, in nanoseconds, read right after the selector write.
    pub(crate) realtime_ns: i64,
    /// Reference time at the realtime read: the midpoint of the reads of reference time around
    /// it.
    pub(crate) realtime_reference: u64,
    /// Half the ticks of reference time between the reads around the realtime read.
    pub(crate) realtime_half_ticks: u64,
}

/// Divides `numerator` by the positive `denominator`, rounding to the nearest, half away from
/// zero.
fn divide_rounded(numerator: i128, denominator: i128) -> i128 {
    let half = denominator / 2;
    if numerator >= 0 {
        (numerator + half) / denominator
    } else {
        (numerator - half) / denominator
    }
}

/// Divides the nonnegative `numerator` by the positive `denominator`, rounding up.
fn divide_up(numerator: i128, denominator: i128) -> i128 {
    (numerator + denominator - 1) / denominator
}

/// Saturates `value` to an `i64`.
fn saturate(value: i128) -> i64 {
    value.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

/// Pairs `sample` with the guest's realtime clock through `reads`, which the kernel counts with
/// the frequency correction `frequency`, and returns the offset of host UTC from the guest's
/// realtime clock at the sample's reference time, `theta`, and its uncertainty, `epsilon`, both
/// in nanoseconds.
///
/// The sample's reference time must lie between the reads around the latch, give or take the
/// sample's pairing uncertainty and the skew bound, since the host reads its UTC while it handles
/// the selector write. The guest's realtime clock at that reference time extrapolates its read
/// after the latch, which the kernel counts from reference time, exactly 100 ns a tick, with its
/// frequency correction. `epsilon` adds to the host's pairing uncertainty the cross-CPU skew
/// bound, half the ticks between the reads around the realtime read and the tick to which each
/// read of reference time rounds down, and what a slew can change the rate by over the
/// extrapolation.
pub(crate) fn pair_sample(
    sample: &TimeSample,
    reads: &GuestReads,
    frequency: i64,
) -> Result<(i64, i64), TimeSampleError> {
    const TICK_NS: i128 = NSEC_PER_REFERENCE_TICK as i128;
    let pairing = i128::from(sample.pairing_ns);
    let tolerance = divide_up(pairing + i128::from(SKEW_BOUND_NS), TICK_NS);
    let reference = i128::from(sample.reference_time);
    if reference < i128::from(reads.before) - tolerance
        || reference > i128::from(reads.after) + tolerance
    {
        return Err(TimeSampleError::Reference {
            reference_time: sample.reference_time,
            before: reads.before,
            after: reads.after,
        });
    }
    // The kernel's correction never exceeds its limit, which bounds the arithmetic.
    let frequency = i128::from(frequency.clamp(-FREQUENCY_LIMIT, FREQUENCY_LIMIT));
    let elapsed = (i128::from(reads.realtime_reference) - reference) * TICK_NS;
    let extrapolated = elapsed + divide_rounded(elapsed * frequency, SCALED_ONE);
    let realtime = i128::from(reads.realtime_ns) - extrapolated;
    let theta = i128::from(sample.utc_ns) - realtime;
    let local = (i128::from(reads.realtime_half_ticks) + 1) * TICK_NS;
    let slew = divide_up(extrapolated.abs() * SLEW_RATE_PPM, 1_000_000);
    Ok((
        saturate(theta),
        saturate(pairing + i128::from(SKEW_BOUND_NS) + local + slew),
    ))
}

/// Returns the frequency correction, in parts per million scaled by 2^16, that runs the wall
/// clock at host UTC's rate when host UTC runs `correction` faster than reference time, and
/// whether Linux's ±500 ppm limit clamped it.
///
/// The kernel counts reference time exactly, 100 ns a tick, so the correction is the host's
/// own, held at the limit.
pub(crate) fn guest_frequency(correction: i64) -> (i64, bool) {
    let held = correction.clamp(-FREQUENCY_LIMIT, FREQUENCY_LIMIT);
    (held, held != correction)
}

/// Converts Linux scaled-ppm frequency into rounded parts per billion.
pub(crate) fn frequency_to_ppb(frequency: i64) -> i64 {
    saturate(divide_rounded(
        i128::from(frequency) * i128::from(PPB_PER_PPM),
        i128::from(SCALED_PPM),
    ))
}

/// Converts a bound in Linux's scaled-ppm unit into parts per billion, rounded up.
pub(crate) fn bound_to_ppb(bound: u32) -> u64 {
    (u64::from(bound) * PPB_PER_PPM as u64).div_ceil(SCALED_PPM as u64)
}

/// Splits a signed nanosecond offset into whole seconds, rounded toward negative infinity, and
/// the nonnegative nanoseconds that complete it, as a step of the wall clock takes it.
pub(crate) fn split_offset(offset_ns: i64) -> (i64, i64) {
    (
        offset_ns.div_euclid(NSEC_PER_SEC),
        offset_ns.rem_euclid(NSEC_PER_SEC),
    )
}

/// Rounds nonnegative nanoseconds up to microseconds, saturating.
fn ceil_us(nanoseconds: i64) -> i64 {
    nanoseconds.saturating_add(NSEC_PER_USEC - 1) / NSEC_PER_USEC
}

/// Returns the frequency hold of a wall clock that is `offset` nanoseconds off host UTC, give or
/// take the uncertainty `epsilon`, with the frequency correction `frequency`, in scaled ppm, and
/// a host whose UTC is within `host_error_us` microseconds of the reference: the maximum error
/// adds the host's to the offset and its uncertainty, and the estimated error is the uncertainty.
pub(crate) fn frequency_hold(
    offset: u64,
    epsilon: i64,
    frequency: i64,
    host_error_us: i64,
) -> FrequencyHold {
    let offset = i64::try_from(offset).unwrap_or(i64::MAX);
    FrequencyHold {
        scaled_ppm: frequency,
        maximum_error_us: ceil_us(offset.saturating_add(epsilon)).saturating_add(host_error_us),
        estimated_error_us: ceil_us(epsilon),
    }
}

/// Selects and parameterizes a step or slew of the wall clock for the offset `theta` and the
/// uncertainty `epsilon`, both in nanoseconds: a step at or above the step threshold, and
/// otherwise a slew with the fast or slow time constant, which also holds the frequency
/// correction `frequency` with error estimates that add `host_error_us`, as [`frequency_hold`]
/// derives them. A step leaves its caller to hold the frequency after it.
pub(crate) fn plan_correction(
    theta: i64,
    epsilon: i64,
    fast: bool,
    frequency: i64,
    host_error_us: i64,
) -> ClockAdjustment {
    let magnitude = theta.unsigned_abs();
    if magnitude >= STEP_THRESHOLD_NS {
        let (seconds, nanoseconds) = split_offset(theta);
        return ClockAdjustment::Step {
            seconds,
            nanoseconds,
        };
    }
    ClockAdjustment::Slew {
        offset_ns: theta,
        time_constant: if fast {
            FAST_TIME_CONSTANT
        } else {
            SLOW_TIME_CONSTANT
        },
        hold: frequency_hold(magnitude, epsilon, frequency, host_error_us),
    }
}

/// Kernel-message signature associated with one violation code.
struct WatchRule {
    /// Stable ABI violation code.
    code: ViolationCode,
    /// Substrings that must all occur.
    all: &'static [&'static str],
    /// Alternative substrings of which at least one must occur.
    any: &'static [&'static str],
    /// Substrings of which none may occur.
    none: &'static [&'static str],
}

/// The message with which Linux marks the TSC unstable on Hyper-V without the invariant-TSC
/// control, which the time ABI withholds: the expected record of a guest whose clock is the
/// reference TSC page, and the only TSC instability that the ABI admits.
const HYPERV_TSC_UNSTABLE: &str = "Marking TSC unstable due to running on Hyper-V";

/// Ordered kernel-message rules used by the runtime watcher.
const WATCH_RULES: &[WatchRule] = &[
    WatchRule {
        code: ViolationCode::TscUnstable,
        all: &["Marking TSC unstable due to "],
        any: &[],
        none: &[HYPERV_TSC_UNSTABLE],
    },
    WatchRule {
        code: ViolationCode::ClocksourceUnstable,
        all: &[
            "clocksource: Marking clocksource ",
            " unstable due to frequency skew",
        ],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::ClocksourceSwitch,
        all: &["clocksource: Switched to clocksource "],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::ClocksourceSkew,
        all: &[
            "clocksource: Marking clocksource ",
            " unstable due to inter CPU skew",
        ],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::TscWarp,
        all: &[],
        any: &[
            "TSC synchronization [CPU#",
            "cycles TSC warp between CPUs",
            "TSC warped randomly between CPUs",
        ],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::TscAdjust,
        all: &["TSC ADJUST"],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::RcuStall,
        all: &["rcu: INFO: "],
        any: &[
            " detected stalls on CPUs/tasks",
            " self-detected stall on CPU",
            " detected expedited stalls",
        ],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::RcuStarved,
        all: &["rcu: "],
        any: &[
            " kthread starved for ",
            " kthread timer wakeup didn't happen for ",
        ],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::SoftLockup,
        all: &["watchdog: BUG: soft lockup - CPU#"],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::HardLockup,
        all: &["Watchdog detected hard LOCKUP"],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::HungTask,
        all: &["INFO: task "],
        any: &[
            " blocked for more than ",
            " blocked in I/O wait for more than ",
        ],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::UncheckedMsr,
        all: &["unchecked MSR access error"],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::ApicIdMismatch,
        all: &["APIC ID mismatch"],
        any: &[],
        none: &[],
    },
    WatchRule {
        code: ViolationCode::ReferencePageInvalid,
        all: &["Hyper-V: the reference TSC page is invalid"],
        any: &[],
        none: &[],
    },
];

/// Returns the first violation code matched by a kernel message.
pub(crate) fn match_watch_rule(message: &[u8]) -> Option<ViolationCode> {
    if message.starts_with(OWN_RECORD_PREFIX) {
        return None;
    }
    let contains = |part: &&str| kernel_text::contains(message, part.as_bytes());
    WATCH_RULES
        .iter()
        .find(|rule| {
            rule.all.iter().all(contains)
                && (rule.any.is_empty() || rule.any.iter().any(contains))
                && !rule.none.iter().any(contains)
        })
        .map(|rule| rule.code)
}

/// Accumulated boot-log evidence for check C4, and the boot log's first W+X record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BootLog {
    /// Whether the Microsoft Hyper-V hypervisor line was observed.
    hypervisor: bool,
    /// Whether the required Hyper-V privilege flags were observed.
    privileges: bool,
    /// Whether the kernel marked the TSC unstable for running on Hyper-V.
    tsc_unstable: bool,
    /// Whether the expected LAPIC frequency line was observed.
    lapic: bool,
    /// The clocksource that the last clocksource switch selected.
    last_switch: Option<Vec<u8>>,
    /// The diagnostic of the first forbidden or violation-bearing message.
    problem: Option<Vec<u8>>,
    /// The first message that reports an insecure writable and executable mapping.
    pub(crate) wx: Option<Vec<u8>>,
}

impl BootLog {
    /// Incorporates one kernel message into the accumulated verdict.
    pub(crate) fn add(&mut self, message: &[u8]) {
        const FORBIDDEN: [&[u8]; 5] = [
            b"Fast TSC calibration",
            b"Refined TSC clocksource calibration",
            b"kvm-clock",
            b"APIC timer: using supplied frequency",
            b"stimer setup failed",
        ];
        const LAPIC_RATES: [&[u8]; 2] = [
            b"Hyper-V: LAPIC Timer Frequency: 0x989680",
            b"Hyper-V: LAPIC Timer Frequency: 0x1e8480",
        ];
        const SWITCHED: &[u8] = b"clocksource: Switched to clocksource ";
        let own = message.starts_with(OWN_RECORD_PREFIX);
        let quoted = &message[..message.len().min(QUOTED_MESSAGE_MAX)];
        if self.wx.is_none()
            && !own
            && kernel_text::contains(message, b"Found insecure W+X mapping")
        {
            self.wx = Some(quoted.to_vec());
        }
        self.hypervisor |=
            kernel_text::contains(message, b"Hypervisor detected: Microsoft Hyper-V");
        self.privileges |= kernel_text::contains(message, b"Hyper-V: privilege flags low 0xa60,");
        self.tsc_unstable |= !own && message.ends_with(HYPERV_TSC_UNSTABLE.as_bytes());
        self.lapic |= LAPIC_RATES.iter().any(|record| message.ends_with(record));
        if let Some(start) = kernel_text::find(message, SWITCHED) {
            let name = &message[start + SWITCHED.len()..];
            let name = name.split(|&byte| matches!(byte, b' ' | b'\n')).next();
            self.last_switch = name.map(<[u8]>::to_vec);
        }
        if self.problem.is_some() {
            return;
        }
        if let Some(code) = match_watch_rule(message)
            && code != ViolationCode::ClocksourceSwitch
        {
            self.problem = Some([format!("{code}: ").as_bytes(), quoted].concat());
        } else if !own
            && FORBIDDEN
                .iter()
                .any(|record| kernel_text::contains(message, record))
        {
            self.problem = Some([b"forbidden record: ".as_slice(), quoted].concat());
        }
    }

    /// Validates all accumulated boot-log requirements.
    pub(crate) fn verdict(&self) -> Result<(), Vec<u8>> {
        if let Some(problem) = &self.problem {
            Err(problem.clone())
        } else if !self.hypervisor {
            Err(b"no 'Hypervisor detected: Microsoft Hyper-V'".to_vec())
        } else if !self.privileges {
            Err(b"no 'Hyper-V: privilege flags low 0xa60,'".to_vec())
        } else if !self.tsc_unstable {
            Err([b"no '".as_slice(), HYPERV_TSC_UNSTABLE.as_bytes(), b"'"].concat())
        } else if !self.lapic {
            Err(b"no 'Hyper-V: LAPIC Timer Frequency' of 1 GHz or 200 MHz".to_vec())
        } else if self.last_switch.as_deref() != Some(REFERENCE_CLOCKSOURCE) {
            Err([
                b"last clocksource switch is to '".as_slice(),
                self.last_switch.as_deref().unwrap_or_default(),
                b"', not ",
                REFERENCE_CLOCKSOURCE,
            ]
            .concat())
        } else {
            Ok(())
        }
    }
}

/// Scans every line of a boot log into one accumulated verdict. A `syslog(2)` log's lines start
/// with their priorities and timestamps.
pub(crate) fn scan_boot_log(text: &[u8], syslog: bool) -> BootLog {
    let mut log = BootLog::default();
    for line in text
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        log.add(if syslog {
            SyslogLine::parse(line).message
        } else {
            line
        });
    }
    log
}

/// Hyper-V CPUID leaves that the time ABI requires to read as zero: the leaves that follow the
/// identity leaves, through 0x4000000F, and the nested-virtualization leaves.
pub(crate) const ZERO_HYPERV_LEAVES: [RangeInclusive<u32>; 2] =
    [0x4000_0006..=0x4000_000f, 0x4000_0080..=0x4000_0082];

/// Returns whether the ABI explicitly requires `leaf` to read as zero.
pub(crate) fn explicit_zero_leaf(leaf: u32) -> bool {
    ZERO_HYPERV_LEAVES
        .iter()
        .any(|leaves| leaves.contains(&leaf))
}

/// Validates one CPUID leaf in an exhaustive sparse-range scan.
pub(crate) fn exhaustive_leaf_ok(
    leaf: u32,
    value: CpuidResult,
    out_of_range: CpuidResult,
) -> Result<(), String> {
    let explicit = explicit_zero_leaf(leaf);
    if value == cpuid::ZERO || (!explicit && value == out_of_range) {
        return Ok(());
    }
    Err(format!(
        "leaf 0x{leaf:08x} is {} (signature \"{}\"), expected zero{}",
        cpuid::hex_registers(value, " "),
        cpuid::signature(value),
        if explicit {
            ""
        } else {
            " or the highest basic leaf"
        }
    ))
}

/// Validates the broadcast device and the selected CPUs' tick devices of `/proc/timer_list`:
/// the broadcast device, if any, has no clock-event device, and each selected CPU ticks with a
/// one-shot LAPIC timer through the high-resolution timers.
pub(crate) fn timer_list_verdict(text: &[u8], selected: CpuMask) -> Result<(), String> {
    let list = TimerList::parse(text);
    if let Some(broadcast) = &list.broadcast
        && broadcast.device.as_deref() != Some("<NULL>")
    {
        return Err(format!(
            "broadcast clock event device is {}",
            broadcast.device.as_deref().unwrap_or_default()
        ));
    }
    for cpu in selected.iter() {
        let tick = list.tick_devices.get(&cpu);
        if tick.is_some_and(one_shot_lapic) {
            continue;
        }
        let missing = TickDevice::default();
        let details = tick.unwrap_or(&missing);
        return Err(format!(
            "cpu {cpu} tick device {} handler {} tick mode {} state {}",
            match tick {
                Some(tick) => tick.device.as_deref().unwrap_or_default(),
                None => "missing",
            },
            details.handler.as_deref().unwrap_or("none"),
            details.mode.unwrap_or(-1),
            details.state.unwrap_or(-1),
        ));
    }
    Ok(())
}

/// Returns whether a tick device is the LAPIC timer, in one-shot mode, with the
/// high-resolution timers' event handler.
fn one_shot_lapic(tick: &TickDevice) -> bool {
    tick.device.as_deref() == Some("lapic")
        && tick.handler.as_deref() == Some("hrtimer_interrupt")
        && tick.tick_mode() == Some(TickMode::Oneshot)
        && matches!(
            tick.clock_event_state(),
            Some(ClockEventState::Oneshot | ClockEventState::OneshotStopped)
        )
}

/// The CPU rates of `/proc/cpuinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CpuInfo {
    /// Each CPU's `cpu MHz`, in kHz rounded down, when the file gives it.
    pub(crate) khz: [Option<u64>; MAX_CPUS],
}

impl Default for CpuInfo {
    fn default() -> Self {
        Self {
            khz: [None; MAX_CPUS],
        }
    }
}

/// Parses a `cpu MHz` value, such as `2194.843`, into kHz, rounded down.
fn parse_khz(value: &str) -> Option<u64> {
    /// The decimals of a MHz value that make whole kHz.
    const DECIMALS: usize = 3;
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let fraction = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(DECIMALS)
        .fold(0, |khz, digit| khz * 10 + u64::from(digit - b'0'));
    parse_decimal(whole.as_bytes())?
        .checked_mul(KHZ_PER_MHZ)?
        .checked_add(fraction)
}

/// Records every CPU's rate from `/proc/cpuinfo`, and, with `flags`, validates the selected
/// CPUs' feature flags and their presence. The first failure ends the scan.
///
/// The kernel never trusts the TSC as a clock without the invariant-TSC control, which the time
/// ABI withholds, so a CPU must lack `tsc_reliable`, while the invariant TSC of the CPU time bits
/// still gives it `constant_tsc` and `nonstop_tsc`, and the frequency MSRs `tsc_known_freq`.
pub(crate) fn check_cpuinfo(
    text: &[u8],
    selected: CpuMask,
    flags: bool,
) -> (CpuInfo, Result<(), String>) {
    const REQUIRED: [&str; 7] = [
        "tsc",
        "constant_tsc",
        "nonstop_tsc",
        "tsc_known_freq",
        "rdtscp",
        "hypervisor",
        "arat",
    ];
    const FORBIDDEN: [&str; 3] = ["tsc_deadline_timer", "tsc_adjust", "tsc_reliable"];
    let text = String::from_utf8_lossy(text);
    let mut info = CpuInfo::default();
    let mut seen = CpuMask::EMPTY;
    let mut cpu = None;
    for (key, value) in text.lines().filter_map(|line| line.split_once(':')) {
        match key.trim_end() {
            "processor" => {
                cpu = value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|&cpu: &usize| cpu < MAX_CPUS);
                seen = cpu.map_or(seen, |cpu| seen.with(cpu));
            }
            "cpu MHz" => {
                if let Some(cpu) = cpu {
                    info.khz[cpu] = parse_khz(value.trim());
                }
            }
            "flags" if flags => {
                let Some(cpu) = cpu.filter(|&cpu| selected.contains(cpu)) else {
                    continue;
                };
                let has = |flag: &str| value.split_ascii_whitespace().any(|word| word == flag);
                if let Some(flag) = REQUIRED.into_iter().find(|&flag| !has(flag)) {
                    return (info, Err(format!("cpu {cpu} lacks the {flag} flag")));
                }
                if let Some(flag) = FORBIDDEN.into_iter().find(|&flag| has(flag)) {
                    return (info, Err(format!("cpu {cpu} has the {flag} flag")));
                }
            }
            _ => {}
        }
    }
    let missing = selected.iter().find(|&cpu| !seen.contains(cpu));
    match missing.filter(|_| flags) {
        Some(cpu) => (info, Err(format!("cpu {cpu} is not in /proc/cpuinfo"))),
        None => (info, Ok(())),
    }
}

/// Validates the kernel command line required by the time ABI: the kernel must apply none
/// of the clock parameters that the ABI forbids among the parameters that it reads from the
/// command line, as [`cmdline::parameters`] reads them, in quotes, after any of its whitespace,
/// and up to a `--`.
///
/// The ABI forbids `tsc_early_khz`, `nolapic`, `nolapic_timer`, and `noapictimer`, whose
/// `early_param` handlers the kernel matches by their names, and of which the last two disable the
/// LAPIC timer alike, and `lapic_timer_hz`, the clock token that OpenVMM refuses with
/// `tsc_early_khz`, by its name too; `notsc` and `apicpmtimer`, whose `__setup` handlers
/// mark the TSC unstable, the second by calling the first, and which the kernel matches with
/// every parameter that starts with either; and `tsc=unstable`, an `hpet=` list with an option that
/// starts with `force`, as `hpet_setup` reads it, and a clocksource override other than the
/// reference TSC page, `hyperv_clocksource_tsc_page`, the time ABI's only clocksource, by
/// `clocksource=` or by its deprecated alias `clock=`, which `boot_override_clock` hands to the
/// same override, as `acpi_pm` for `pmtmr`, whose `__setup` handlers take the values. Names match
/// whether they spell a dash or an underscore. The diagnostic quotes the parameter as the kernel
/// reads it, `NAME=VALUE` without its quotes.
///
/// `text` is what `/proc/cmdline` holds: the command line that the kernel read, and the newline
/// that procfs writes after it, which the check drops, so that a quote that the command line
/// leaves open holds the value that the kernel read.
pub(crate) fn check_cmdline(text: &[u8]) -> Result<(), Vec<u8>> {
    /// The forbidden parameters that the kernel, or OpenVMM for `lapic_timer_hz`, matches by name.
    const NAMES: [&str; 5] = [
        "tsc_early_khz",
        "lapic_timer_hz",
        "nolapic",
        "nolapic_timer",
        "noapictimer",
    ];
    /// The parameters whose `__setup` handlers set the clocksource override.
    const CLOCKSOURCE_OVERRIDES: [&str; 2] = ["clocksource", "clock"];
    /// The `__setup` strings whose handlers mark the TSC unstable: `notsc`, and `apicpmtimer`,
    /// whose handler calls that of `notsc`.
    const TSC_UNSTABLE_SETUPS: [&str; 2] = ["notsc", "apicpmtimer"];
    let forbidden = |parameter: &Parameter<'_>| {
        let value = |name: &str| parameter.value.filter(|_| parameter.is_named(name));
        NAMES.iter().any(|name| parameter.is_named(name))
            // Neither string holds an `=`, a dash, or an underscore, so the kernel's `parameqn`
            // matches one with a parameter's text exactly when the parameter's name starts with it.
            || TSC_UNSTABLE_SETUPS
                .iter()
                .any(|setup| parameter.name.starts_with(setup.as_bytes()))
            || value("tsc") == Some(b"unstable".as_slice())
            || value("hpet").is_some_and(|options| {
                options
                    .split(|&byte| byte == b',')
                    .any(|option| option.starts_with(b"force"))
            })
            || CLOCKSOURCE_OVERRIDES
                .iter()
                .any(|name| value(name).is_some_and(|source| source != REFERENCE_CLOCKSOURCE))
    };
    let command_line = text.strip_suffix(b"\n").unwrap_or(text);
    match cmdline::parameters(command_line).find(forbidden) {
        Some(parameter) => {
            let mut quoted = parameter.name.to_vec();
            if let Some(value) = parameter.value {
                quoted.push(b'=');
                quoted.extend_from_slice(value);
            }
            quoted.truncate(QUOTED_TOKEN_MAX);
            Err([b"command line contains ".as_slice(), &quoted].concat())
        }
        None => Ok(()),
    }
}

/// Validates the current clocksource, the first line of `current`, and the available ones: the
/// reference TSC page must be the current clocksource and the only available one, but for the
/// jiffies, which the kernel never selects while another clocksource exists.
pub(crate) fn check_clocksource(current: &[u8], available: &[u8]) -> Result<(), Vec<u8>> {
    let current = current
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    if current != REFERENCE_CLOCKSOURCE {
        return Err([b"current clocksource is ".as_slice(), current].concat());
    }
    let mut page = false;
    for name in available
        .split(|&byte| matches!(byte, b' ' | b'\n'))
        .filter(|name| !name.is_empty())
    {
        match name {
            REFERENCE_CLOCKSOURCE => page = true,
            b"refined-jiffies" | b"jiffies" => {}
            _ => return Err([b"clocksource ".as_slice(), name, b" is available"].concat()),
        }
    }
    if page {
        Ok(())
    } else {
        Err([REFERENCE_CLOCKSOURCE, b" is not an available clocksource"].concat())
    }
}

/// Parses the private restore record that `restore-finish` writes: a `generation=N` line, and
/// optionally a `new_cpus=` line with the CPUs that the restore brought online, as
/// `--new-cpus` gives them.
pub(crate) fn parse_restore_record(text: &[u8]) -> Option<(u64, CpuMask)> {
    let mut lines = std::str::from_utf8(text).ok()?.lines();
    let generation = parse_decimal(lines.next()?.strip_prefix("generation=")?.as_bytes())?;
    let new_cpus = match lines.next() {
        Some(line) => CpuMask::parse_new(line.strip_prefix("new_cpus=")?.as_bytes())?,
        None => CpuMask::EMPTY,
    };
    lines.next().is_none().then_some((generation, new_cpus))
}

#[cfg(test)]
mod tests;
