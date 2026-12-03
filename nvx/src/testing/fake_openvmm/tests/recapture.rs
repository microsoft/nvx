use super::*;

const SOURCE_GENERATION: &str = "11111111111111111111111111111111";
const NEXT_GENERATION: &str = "22222222222222222222222222222222";

fn field(number: u64, value: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for mut value in [number << 3 | 2, value.len() as u64] {
        while value >= 128 {
            bytes.push(value as u8 | 128);
            value >>= 7;
        }
        bytes.push(value as u8);
    }
    bytes.extend(value);
    bytes
}

fn source_manifest(ram: bool, shares: bool) -> Vec<u8> {
    let mut contract = field(4, if ram { b"nvx_overlay_upper=ramfs" } else { b"" });
    for role in if ram {
        &["distro"][..]
    } else {
        &["distro", "scratch"][..]
    } {
        let mut block = field(1, role.as_bytes());
        block.extend(field(5, &[0x11; 16]));
        contract.extend(field(16, &block));
    }
    if shares {
        contract.extend(field(15, b""));
    }
    let mut manifest = field(9, &contract);
    manifest.extend(field(13, b"workload-start"));
    manifest
}

fn scalar(number: u64, value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    for mut value in [number << 3, value] {
        while value >= 128 {
            bytes.push(value as u8 | 128);
            value >>= 7;
        }
        bytes.push(value as u8);
    }
    bytes
}

fn network_manifest(ram: bool, mode: &str, policy: &[u8], ipv6: bool) -> Vec<u8> {
    use sha2::{Digest, Sha256};

    let mut network = scalar(1, u32::from_be_bytes([10, 0, 0, 2]).into());
    network.extend(scalar(2, 24));
    network.extend(scalar(3, u32::from_be_bytes([10, 0, 0, 1]).into()));
    network.extend(field(4, &[2, 0, 0, 0, 0, 2]));
    network.extend(field(6, mode.as_bytes()));
    network.extend(field(7, &Sha256::digest(policy)));
    network.extend(scalar(8, u64::from(mode != "allow-all")));
    network.extend(field(9, b"portable"));
    network.extend(scalar(10, 1));
    if ipv6 {
        network.extend(field(
            11,
            &"fd00::2".parse::<std::net::Ipv6Addr>().unwrap().octets(),
        ));
        network.extend(scalar(12, 120));
        network.extend(field(
            13,
            &"fd00::1".parse::<std::net::Ipv6Addr>().unwrap().octets(),
        ));
    }
    let original = source_manifest(ram, false);
    let mut contract = length_delimited(&original, 9).unwrap()[0].to_vec();
    contract.extend(field(14, &network));
    let mut manifest = field(9, &contract);
    manifest.extend(field(13, b"workload-start"));
    manifest
}

fn policy_identity() -> Vec<u8> {
    vec![1, 10, 0, 0, 2, 24, 2, 0, 0, 0, 0, 2, 10, 0, 0, 1]
}

fn fixed_policy(mode: u8, loopback: u8) -> Vec<u8> {
    let mut policy = policy_identity();
    policy.extend([mode, 0xff]);
    policy.extend(0_u64.to_be_bytes());
    policy.extend([loopback, 0, 0, 1]);
    policy
}

fn arguments(ram: bool) -> Vec<&'static str> {
    let mut arguments = vec![
        "--machine",
        "microvm",
        "--processors",
        "2",
        "--single-process",
        "--hypervisor",
        "kvm",
        "--microvm-sandbox-block",
        "distro:file:{dir}/placeholder,ro",
        "--restore-snapshot",
        "{dir}/transaction/openvmm",
        "--restore-generation-id",
        SOURCE_GENERATION,
        "--snapshot-destination",
        "{dir}/transaction/openvmm-capture",
        "--virtio-console",
        "none",
        "--microvm-control-console",
        "listen={dir}/transaction/control.sock",
        "--microvm-control-auth-stdin",
        "--microvm-report",
        "{dir}/transaction/outcome.json",
    ];
    if !ram {
        arguments.extend(["--snapshot-generation-id", NEXT_GENERATION]);
    }
    arguments
}

fn fixture(
    ram: bool,
    arguments: &[&str],
    prepare: impl FnOnce(&Path),
) -> (tempfile::TempDir, Result<Options, String>) {
    parse_capture_in(arguments, |root| {
        let source = root.join("transaction/openvmm");
        fs::create_dir(&source).unwrap();
        fs::write(source.join(SNAPSHOT_MANIFEST), source_manifest(ram, false)).unwrap();
        fs::File::create(source.join(SNAPSHOT_MEMORY))
            .unwrap()
            .set_len(128 * MIB)
            .unwrap();
        prepare(root);
    })
}

#[test]
fn recaptures_accept_both_uppers_without_boot_inputs_and_report_capture() {
    for ram in [true, false] {
        let (root, options) = fixture(ram, &arguments(ram), |_| {});
        let options = options.unwrap();
        let capture = options.capture.as_ref().unwrap();
        assert_eq!(options.lifecycle, Lifecycle::Capture);
        assert_eq!(options.managed_operation(), "capture");
        assert_eq!(
            options.restore,
            Some(root.path().join("transaction/openvmm"))
        );
        assert_eq!(
            capture.destination,
            root.path().join("transaction/openvmm-capture")
        );
        assert_eq!(capture.memory, 128 * MIB);
        assert!(!capture.destination.exists());
        assert!(
            fs::read_dir(root.path().join("transaction"))
                .unwrap()
                .all(|entry| {
                    !entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".openvmm")
                })
        );
        let mut explicit = arguments(ram);
        explicit.extend(["--snapshot-tier", "workload-start"]);
        if ram {
            explicit.extend(["--snapshot-generation-id", SOURCE_GENERATION]);
        }
        assert!(fixture(ram, &explicit, |_| {}).1.is_ok());
    }
}

#[test]
fn untiered_recapture_accepts_a_per_launch_shutdown_action_without_cold_boot() {
    let mut arguments = arguments(true);
    for option in ["--microvm-sandbox-block", "--restore-generation-id"] {
        let at = arguments
            .iter()
            .position(|argument| *argument == option)
            .unwrap();
        arguments.drain(at..at + 2);
    }
    arguments.extend(["--guest-shutdown-action", "exit"]);
    let (_root, options) = fixture(true, &arguments, |root| {
        fs::write(root.join("transaction/openvmm/manifest.bin"), field(9, b"")).unwrap();
    });
    let options = options.unwrap();
    assert_eq!(options.managed_operation(), "capture");
    assert!(options.restore.is_some());
    assert!(options.capture.is_some());
}

#[test]
fn recaptures_refuse_targets_and_every_host_share_option() {
    for ram in [true, false] {
        for (option, value, share) in [
            ("--restore-memory", Some("128M"), false),
            ("--restore-processors", Some("1"), false),
            ("--memory-capacity", Some("128M"), false),
            ("--restore-activation-record", Some("record"), false),
            ("--restore-network-policy", None, false),
            ("--restore-absent-scratch", None, false),
            ("--mount", Some("unused"), true),
            ("--mount-aggregate", Some("unused"), true),
            ("--mount-child", Some("unused"), true),
            ("--mount-owner", Some("vmm"), true),
            ("--mount-deny", Some("unused"), true),
            ("--mount-allow", Some("unused"), true),
            ("--mount-write", Some("unused"), true),
        ] {
            let mut arguments = arguments(ram);
            arguments.push(option);
            arguments.extend(value);
            let error = fixture(ram, &arguments, |_| {}).1.err().unwrap();
            assert!(
                error.contains(if share { "host shares" } else { option }),
                "{error}"
            );
        }
        let error = fixture(ram, &arguments(ram), |root| {
            fs::write(
                root.join("transaction/openvmm/manifest.bin"),
                source_manifest(ram, true),
            )
            .unwrap();
        })
        .1
        .err()
        .unwrap();
        assert!(error.contains("host shares"), "{error}");
    }
}

#[test]
fn recapture_tiers_generations_and_scratch_modes_are_checked() {
    for ram in [true, false] {
        let mut wrong_tier = arguments(ram);
        wrong_tier.extend(["--snapshot-tier", "platform"]);
        assert!(
            fixture(ram, &wrong_tier, |_| {})
                .1
                .err()
                .unwrap()
                .contains("keep the snapshot tier")
        );
        let mut wrong_generation = arguments(ram);
        let expected = if ram {
            wrong_generation.extend(["--snapshot-generation-id", NEXT_GENERATION]);
            "RAM-upper"
        } else {
            let at = wrong_generation
                .iter()
                .position(|arg| *arg == "--snapshot-generation-id")
                .unwrap();
            wrong_generation[at + 1] = SOURCE_GENERATION;
            "new nonzero"
        };
        assert!(
            fixture(ram, &wrong_generation, |_| {})
                .1
                .err()
                .unwrap()
                .contains(expected)
        );
        let mut mode = arguments(ram);
        mode.extend(["--snapshot-scratch-restore-mode", "private-copy"]);
        assert_eq!(fixture(ram, &mode, |_| {}).1.is_ok(), !ram);
    }
    let mut missing = arguments(false);
    missing.truncate(missing.len() - 2);
    assert!(
        fixture(false, &missing, |_| {})
            .1
            .err()
            .unwrap()
            .contains("new nonzero")
    );
    let mut zero = arguments(false);
    *zero.last_mut().unwrap() = "00000000000000000000000000000000";
    assert!(
        fixture(false, &zero, |_| {})
            .1
            .err()
            .unwrap()
            .contains("nonzero")
    );
}

#[test]
fn recapture_refuses_command_line_overrides_even_when_empty() {
    for command_line in ["", "quiet", "nvx_mode=managed"] {
        let mut args = arguments(true);
        args.extend(["--cmdline", command_line]);
        let error = fixture(true, &args, |_| {}).1.err().unwrap();
        assert!(error.contains("command-line overrides"), "{error}");
    }
}

#[test]
fn absent_scratch_requires_a_restore_even_on_a_valid_cold_capture() {
    let mut args = CAPTURE.to_vec();
    args.push("--restore-absent-scratch");
    let error = parse_capture(&args).1.err().unwrap();
    assert!(
        error.contains("--restore-absent-scratch requires --restore-snapshot"),
        "{error}"
    );
}

#[test]
fn instance_recapture_refuses_copy_on_write_but_accepts_resume_modes() {
    for (mode, accepted) in [
        ("copy-on-write", false),
        ("private-copy", true),
        ("direct-claimed", true),
    ] {
        let mut args = arguments(false);
        args.extend(["--snapshot-scratch-restore-mode", mode]);
        let options = fixture(false, &args, |root| {
            let mut manifest = source_manifest(false, false);
            manifest.extend(field(13, b"instance-checkpoint"));
            fs::write(root.join("transaction/openvmm/manifest.bin"), manifest).unwrap();
        })
        .1;
        assert_eq!(
            options.is_ok(),
            accepted,
            "{mode}: {:?}",
            options.as_ref().err()
        );
    }
}

#[test]
fn recapture_network_policy_checks_defaults_loopback_and_nic_presence() {
    let mut args = arguments(true);
    args.extend([
        "--network-profile",
        "portable",
        "--network-egress",
        "deny",
        "--host-loopback",
        "deny",
    ]);
    assert!(
        fixture(true, &args, |_| {})
            .1
            .err()
            .unwrap()
            .contains("without a NIC")
    );
    for (option, replacement) in [
        ("--network-egress", "deny"),
        ("--network-egress", "allow"),
        ("--host-loopback", "allow"),
    ] {
        let mut changed = args.clone();
        let at = changed
            .iter()
            .position(|argument| *argument == option)
            .unwrap();
        changed[at + 1] = replacement;
        let result = fixture(true, &changed, |root| {
            fs::write(
                root.join("transaction/openvmm/manifest.bin"),
                network_manifest(true, "deny-all", &fixed_policy(4, 1), false),
            )
            .unwrap();
        })
        .1;
        assert_eq!(
            result.is_ok(),
            option == "--network-egress" && replacement == "deny"
        );
    }
    let mut outbound = arguments(true);
    outbound.extend(["--network-profile", "portable", "--network-egress", "allow"]);
    assert!(
        fixture(true, &outbound, |root| {
            fs::write(
                root.join("transaction/openvmm/manifest.bin"),
                network_manifest(true, "allow-all", &fixed_policy(0, 0), false),
            )
            .unwrap();
        })
        .1
        .is_ok()
    );
}

#[test]
fn recapture_policy_checks_rule_contents_not_only_counts_and_canonicalizes_order() {
    let mut policy = policy_identity();
    policy.extend([5, 0]);
    policy.extend(0_u64.to_be_bytes());
    policy.extend(2_u64.to_be_bytes());
    for octet in [18, 20] {
        policy.extend([4, 198, octet, 0, 0, 15, 1, 0, 0]);
    }
    policy.push(0xff);
    policy.extend(1_u64.to_be_bytes());
    policy.extend([10, 0, 0, 1, 1, 0, 0, 1]);
    for destination in ["198.18.0.0/15:tcp", "198.22.0.0/15:tcp"] {
        let mut args = arguments(true);
        args.extend([
            "--network-profile",
            "portable",
            "--network-egress",
            "allow",
            "--host-loopback",
            "deny",
            "--network-egress-deny",
            "198.20.0.0/15:tcp",
            "--network-egress-deny",
            destination,
            "--network-egress-deny",
            destination,
        ]);
        let result = fixture(true, &args, |root| {
            fs::write(
                root.join("transaction/openvmm/manifest.bin"),
                network_manifest(true, "rules", &policy, false),
            )
            .unwrap();
        })
        .1;
        assert_eq!(
            result.is_ok(),
            destination == "198.18.0.0/15:tcp",
            "{:?}",
            result.as_ref().err()
        );
    }
}

#[test]
fn recapture_policy_checks_proxy_endpoints_and_ipv6_port_ranges() {
    let mut proxy_policy = policy_identity();
    proxy_policy.extend([4, 0xff]);
    proxy_policy.extend(1_u64.to_be_bytes());
    proxy_policy.extend([10, 0, 0, 1, 1, 1, 10, 0, 0, 1]);
    proxy_policy.extend(3128_u16.to_be_bytes());
    proxy_policy.extend([0, 1]);
    for endpoint in ["10.0.0.1:3128", "10.0.0.1:3129"] {
        let mut args = arguments(true);
        args.extend([
            "--network-profile",
            "portable",
            "--network-egress",
            "deny",
            "--host-loopback",
            "deny",
            "--network-proxy",
            endpoint,
        ]);
        let result = fixture(true, &args, |root| {
            fs::write(
                root.join("transaction/openvmm/manifest.bin"),
                network_manifest(true, "deny-all", &proxy_policy, false),
            )
            .unwrap();
        })
        .1;
        assert_eq!(
            result.is_ok(),
            endpoint.ends_with(":3128"),
            "{:?}",
            result.as_ref().err()
        );
    }
    let mut policy = policy_identity();
    policy.extend([5, 1]);
    policy.extend(1_u64.to_be_bytes());
    policy.push(6);
    policy.extend("fd00::".parse::<std::net::Ipv6Addr>().unwrap().octets());
    policy.extend([120, 4, 0, 10, 0, 20]);
    policy.extend(0_u64.to_be_bytes());
    policy.push(0xff);
    policy.extend(0_u64.to_be_bytes());
    policy.extend([1, 0, 1]);
    policy.extend("fd00::2".parse::<std::net::Ipv6Addr>().unwrap().octets());
    policy.push(120);
    policy.extend("fd00::1".parse::<std::net::Ipv6Addr>().unwrap().octets());
    policy.push(1);
    for rule in ["fd00::/120:tcp:10-20", "fd00::/120:tcp:10-21"] {
        let mut args = arguments(true);
        args.extend([
            "--network-profile",
            "portable",
            "--network-egress",
            "deny",
            "--host-loopback",
            "deny",
            "--network-egress-allow",
            rule,
        ]);
        let result = fixture(true, &args, |root| {
            fs::write(
                root.join("transaction/openvmm/manifest.bin"),
                network_manifest(true, "rules", &policy, true),
            )
            .unwrap();
        })
        .1;
        assert_eq!(
            result.is_ok(),
            rule.ends_with("10-20"),
            "{:?}",
            result.as_ref().err()
        );
    }
}

#[cfg(unix)]
#[test]
fn recapture_checks_both_parents_for_control_and_boot_listeners() {
    let mut different_destination = arguments(true);
    let at = different_destination
        .iter()
        .position(|arg| *arg == "--snapshot-destination")
        .unwrap();
    different_destination[at + 1] = "{dir}/successor";
    let error = fixture(true, &different_destination, |_| {})
        .1
        .err()
        .unwrap();
    assert!(error.contains("snapshot parent namespace"), "{error}");

    let mut different_source = arguments(true);
    let at = different_source
        .iter()
        .position(|arg| *arg == "--restore-snapshot")
        .unwrap();
    different_source[at + 1] = "{dir}/other/openvmm";
    let error = fixture(true, &different_source, |root| {
        fs::create_dir(root.join("other")).unwrap();
        fs::rename(root.join("transaction/openvmm"), root.join("other/openvmm")).unwrap();
    })
    .1
    .err()
    .unwrap();
    assert!(error.contains("snapshot parent namespace"), "{error}");

    for good in [true, false] {
        let mut boot = arguments(true);
        let at = boot
            .iter()
            .position(|arg| *arg == "--virtio-console")
            .unwrap();
        boot[at + 1] = if good {
            "listen={dir}/transaction/console.sock"
        } else {
            "listen={dir}/console.sock"
        };
        assert_eq!(fixture(true, &boot, |_| {}).1.is_ok(), good);
    }
}
