//! Workload authority is resolved once and never reconstructed from mutable policy files.

use super::*;
use crate::host::network::Protocol;

#[test]
fn resolved_egress_policy_round_trips_and_refuses_noncanonical_rules_or_ingress() {
    let policy = NetworkPolicy::new(Access::Allow)
        .with_allow(EgressRule::to("198.51.100.0/24").on_port(Protocol::Tcp, 443))
        .with_deny(EgressRule::to("192.0.2.0/24"));
    let record = CapturedNetworkPolicy::from_policy(&policy).unwrap();
    assert!(record.allow_egress);
    assert_eq!(record.host_loopback, CapturedHostLoopback::Deny);
    assert_eq!(record.allow, ["198.51.100.0/24:tcp:443"]);
    assert_eq!(record.deny, ["192.0.2.0/24"]);
    assert_eq!(
        record.policy().unwrap().native_egress_rules().unwrap(),
        policy.native_egress_rules().unwrap()
    );
    let mut noncanonical = record;
    noncanonical.allow[0] = "198.51.100.1/24:tcp:443".to_owned();
    assert!(noncanonical.policy().is_err());
    let mut inbound = policy;
    inbound.ingress = Access::Allow;
    assert!(CapturedNetworkPolicy::from_policy(&inbound).is_err());
    inbound.ingress = Access::Deny;
    inbound.host_loopback = HostLoopback::Allow;
    assert!(CapturedNetworkPolicy::from_policy(&inbound).is_err());

    let proxy = NetworkPolicy::proxy_only(NetworkProxy::new(3128).with_scheme(ProxyScheme::Https));
    let record = CapturedNetworkPolicy::from_policy(&proxy).unwrap();
    assert_eq!(record.policy().unwrap().proxy, proxy.proxy);
}

#[test]
fn outbound_loopback_is_preserved_without_enabling_ingress() {
    let mut policy = NetworkPolicy::new(Access::Allow);
    policy.host_loopback = HostLoopback::Outbound;
    let record = CapturedNetworkPolicy::from_policy(&policy).unwrap();
    assert_eq!(record.host_loopback, CapturedHostLoopback::Outbound);
    assert_eq!(record.policy().unwrap(), policy);
}

#[test]
fn oversized_workload_hooks_name_the_effective_encoding_limit() {
    let (context, _) = crate::host::snapshot::tests::workload_context(true);
    let crate::host::config::DiskCapture::Live { mut workload, .. } = context.capture.disks else {
        unreachable!()
    };
    workload.hook = "x".repeat(MAX_WORKLOAD_HOOK_LEN + 1);
    let error = workload.check().unwrap_err();
    assert!(error.message().contains("workload snapshot hook"));
    assert!(error.message().contains("before hex encoding"));
}

#[test]
fn live_capture_with_platform_tier_names_the_missing_workload_family() {
    for ram in [true, false] {
        let (mut context, _) = crate::host::snapshot::tests::workload_context(ram);
        context.capture.check().unwrap();
        let crate::host::config::DiskCapture::Live { tier, .. } = &mut context.capture.disks else {
            unreachable!()
        };
        *tier = SnapshotTier::Platform;
        let error = context.capture.check().unwrap_err();
        assert_eq!(error.code(), crate::ErrorCode::Unsupported);
        assert_eq!(error.message(), "a live capture requires a workload family");
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn lower_record_checks_metadata_without_replacing_its_authority() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("distro.erofs");
    let file = crate::host::platform::create_new(&path).unwrap();
    file.set_len(512).unwrap();
    drop(file);
    let (context, _) = crate::host::snapshot::tests::workload_context(true);
    let crate::host::config::DiskCapture::Live { workload, .. } = context.capture.disks else {
        unreachable!()
    };
    let mut record = workload.lower;
    record.path = path;
    record.image = FileSeal::of(&File::open(&record.path).unwrap()).unwrap();
    drop(record.check().unwrap());
    let mut manifest = record.path.as_os_str().to_os_string();
    manifest.push(DISTRO_MANIFEST_SUFFIX);
    std::fs::write(&manifest, b"unexpected manifest").unwrap();
    assert!(record.check().is_err());
    std::fs::remove_file(manifest).unwrap();
    let authority = record.clone();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&record.path)
        .unwrap()
        .set_len(1024)
        .unwrap();
    assert!(record.check().is_err());
    assert_eq!(record, authority);
}
