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
fn untiered_recapture_accepts_the_inherited_shutdown_action_without_cold_boot() {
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
