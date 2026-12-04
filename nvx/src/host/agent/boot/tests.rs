use super::*;
use crate::ErrorKind;
#[cfg(feature = "cli")]
use crate::protocol::workload::WORKLOAD_IDS;

#[test]
fn a_managed_boot_names_its_mode_and_its_workload_identity() {
    assert_eq!(
        boot_command_line(1000, 1001, false).unwrap(),
        "nvx_sandbox=1 nvx_mode=managed nvx_identity=1000:1001"
    );
}

#[test]
fn an_account_request_follows_the_identity() {
    assert_eq!(
        boot_command_line(65534, 65534, true).unwrap(),
        "nvx_sandbox=1 nvx_mode=managed nvx_identity=65534:65534 nvx_workload_account=create"
    );
}

#[test]
fn the_ids_that_nvx_init_refuses_fail_at_the_call() {
    let range = "must be between 1 and 4294967294";
    for (uid, gid, name) in [
        (0, 1000, "UID"),
        (u32::MAX, 1000, "UID"),
        (1000, 0, "GID"),
        (1000, u32::MAX, "GID"),
    ] {
        let error = boot_command_line(uid, gid, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{uid}:{gid}");
        assert_eq!(
            error.message(),
            format!("nvx_identity {name} {range}"),
            "{uid}:{gid}"
        );
    }
    // The IDs that nvx-init's workloads may run as, at their bounds.
    let (least, greatest) = (1, u32::MAX - 1);
    assert_eq!(
        boot_command_line(least, greatest, false).unwrap(),
        format!("nvx_sandbox=1 nvx_mode=managed nvx_identity={least}:{greatest}")
    );
}

// `protocol::workload` is built for the cli feature, not for the agent feature alone.
#[cfg(feature = "cli")]
#[test]
fn the_ids_that_nvx_init_accepts_are_the_workload_ids() {
    assert_eq!(
        (*WORKLOAD_IDS.start(), *WORKLOAD_IDS.end()),
        (1, u32::MAX - 1)
    );
}
