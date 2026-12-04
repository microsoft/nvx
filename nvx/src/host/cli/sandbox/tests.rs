//! Tests of the options of `nvx sandbox`.

use proptest::prelude::*;

pub(in crate::host::cli) use super::options::{SYNTAX, parser_options};
use super::*;
use crate::host::sandbox::mount::PolicyKind;
use crate::host::sandbox::options::PolicyPathOption;

#[test]
fn workload_snapshot_options_are_provision_only_and_require_an_explicit_hook() {
    let default = parse(&[]).unwrap().0;
    assert!(!default.workload_snapshots);
    assert_eq!(default.workload_snapshot_hook, None);
    for operation in ["run", "start", "exec", "checkpoint", "stop", "deprovision"] {
        for flags in [
            vec!["--workload-snapshots"],
            vec!["--workload-snapshot-hook="],
        ] {
            let arguments: Vec<_> = std::iter::once(operation)
                .chain(flags)
                .chain((operation == "checkpoint").then_some("B"))
                .chain((operation == "checkpoint").then_some("--store-dir=store"))
                .chain((operation == "checkpoint").then_some("--state-dir=state"))
                .map(str::to_owned)
                .collect();
            let options = parse(&arguments).unwrap().0;
            let error = run(None, options).unwrap_err();
            assert!(
                error
                    .message()
                    .unwrap()
                    .contains("only valid for sandbox provision")
            );
        }
    }
    for (flags, problem) in [
        (
            vec!["--workload-snapshots"],
            "requires --workload-snapshot-hook",
        ),
        (
            vec!["--workload-snapshot-hook="],
            "requires --workload-snapshots",
        ),
    ] {
        let arguments: Vec<_> = std::iter::once("provision")
            .chain(flags)
            .map(str::to_owned)
            .collect();
        let error = run(None, parse(&arguments).unwrap().0).unwrap_err();
        assert!(error.message().unwrap().contains(problem));
    }
    for hook in ["", "printf 'repair a runtime'; echo λ"] {
        let options = parse(&[
            "provision".to_owned(),
            "--workload-snapshots".to_owned(),
            format!("--workload-snapshot-hook={hook}"),
        ])
        .unwrap()
        .0;
        check_workload_snapshot_options(&options).unwrap();
        assert_eq!(options.workload_snapshot_hook.as_deref(), Some(hook));
    }
}

#[test]
fn explicit_tier_requires_opt_in_provision_or_checkpoint_and_never_reaches_restore() {
    use crate::host::snapshot::SnapshotTier;
    for (name, tier) in [
        ("workload-start", SnapshotTier::WorkloadStart),
        ("instance-checkpoint", SnapshotTier::InstanceCheckpoint),
    ] {
        let flags = [
            "provision",
            "--workload-snapshots",
            "--workload-snapshot-hook=",
            "--tier",
            name,
        ]
        .map(str::to_owned);
        let options = parse(&flags).unwrap().0;
        assert_eq!(options.tier, Some(tier));
        check_workload_snapshot_options(&options).unwrap();
        let options = parse(&["provision", "--tier", name].map(str::to_owned))
            .unwrap()
            .0;
        assert!(
            run(None, options)
                .unwrap_err()
                .message()
                .unwrap()
                .contains("--workload-snapshots")
        );
        let options = parse(
            &[
                "checkpoint",
                "--state-dir=s",
                "--store-dir=t",
                "B",
                "--tier",
                name,
            ]
            .map(str::to_owned),
        )
        .unwrap()
        .0;
        check_workload_snapshot_options(&options).unwrap();
        for operation in ["run", "start", "exec", "stop", "deprovision"] {
            let options = parse(&[operation, "--tier", name].map(str::to_owned))
                .unwrap()
                .0;
            assert!(check_workload_snapshot_options(&options).is_err());
        }
    }
    assert!(parse(&["provision", "--tier", "platform"].map(str::to_owned)).is_err());
    assert!(
        !super::super::snapshots::restore_options()
            .iter()
            .any(|spec| spec.name == "--tier")
    );
}

#[test]
fn checkpoint_parses_its_name_and_store_without_inheriting_store_into_restore() {
    let (options, unknown) = parse(
        &[
            "checkpoint",
            "--state-dir",
            "state",
            "--store-dir",
            "store",
            "B",
        ]
        .map(str::to_owned),
    )
    .unwrap();
    assert!(unknown.is_empty());
    assert_eq!(options.operation, SandboxOperation::Checkpoint);
    assert_eq!(options.snapshot_name.unwrap().to_string(), "B");
    assert_eq!(options.store_dir.as_deref(), Some("store"));
    assert_eq!(
        super::super::snapshots::restore_options()
            .iter()
            .filter(|spec| spec.name == "--store-dir")
            .count(),
        1
    );
    for arguments in [
        vec!["checkpoint", "--state-dir", "state", "B"],
        vec!["checkpoint", "--store-dir", "store", "B"],
        vec!["checkpoint", "--state-dir", "state", "--store-dir", "store"],
    ] {
        assert!(parse(&arguments.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
    }
    let options = parse(&["run", "--store-dir", "store"].map(str::to_owned))
        .unwrap()
        .0;
    assert!(
        run(None, options)
            .unwrap_err()
            .message()
            .unwrap()
            .contains("only valid for sandbox checkpoint")
    );
}

#[test]
fn workload_provision_refuses_live_attachments_before_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("state");
    for (flags, problem) in [
        (
            vec!["--network-ingress", "allow"],
            "--network-ingress allow",
        ),
        (vec!["--host-loopback", "allow"], "--host-loopback allow"),
        (
            vec!["--host-loopback-forward", "tcp:8080:80"],
            "--host-loopback-forward",
        ),
        (
            vec!["--mount", "/work,missing"],
            "do not support host shares",
        ),
    ] {
        let mut arguments = vec![
            "provision".to_owned(),
            "--workload-snapshots".to_owned(),
            "--workload-snapshot-hook=".to_owned(),
            "--state-dir".to_owned(),
            state.to_str().unwrap().to_owned(),
        ];
        arguments.extend(flags.into_iter().map(str::to_owned));
        let error = run(None, parse(&arguments).unwrap().0).unwrap_err();
        assert!(error.message().unwrap().contains(problem), "{error}");
        assert!(!state.exists());
    }
}

#[test]
fn workload_provision_checks_the_hex_hook_in_the_full_command_line_before_state() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, vec![0; 512]).unwrap();
    let state = directory.path().join("state");
    let arguments = |hook: &str| {
        vec![
            "provision".to_owned(),
            "--state-dir".to_owned(),
            state.to_str().unwrap().to_owned(),
            "--layer".to_owned(),
            format!(
                "distro,{},11111111-1111-1111-1111-111111111111",
                image.display()
            ),
            "--upper".to_owned(),
            "ram".to_owned(),
            "--workload-snapshots".to_owned(),
            format!("--workload-snapshot-hook={hook}"),
        ]
    };
    let error = run(None, parse(&arguments(&"x".repeat(512))).unwrap().0).unwrap_err();
    assert!(
        error
            .message()
            .unwrap()
            .contains("--workload-snapshot-hook")
    );
    assert!(error.message().unwrap().contains("1024"));
    assert!(!state.exists());
    for (line, problem) in [
        ("console=hvc0", "machine profile"),
        ("tsc_early_khz=1000", "clock parameter"),
        ("lapic_timer_hz=1000", "clock parameter"),
    ] {
        let mut invalid = arguments("");
        invalid.extend(["--cmdline".to_owned(), line.to_owned()]);
        let error = run(None, parse(&invalid).unwrap().0).unwrap_err();
        assert!(error.message().unwrap().contains(problem), "{error}");
        assert!(!state.exists());
    }
    // The image's machine ID cannot be injected into the generated, clone-safe view.
    let mut invalid_view = arguments("");
    invalid_view.extend(["--cmdline".to_owned(), "nvx_machine_id=image".to_owned()]);
    assert!(run(None, parse(&invalid_view).unwrap().0).is_err());
    assert!(!state.exists());
}

#[test]
fn exec_wait_defaults_to_sixty_seconds_and_uses_timeout_number_rules() {
    assert_eq!(parse(&["exec".to_owned()]).unwrap().0.wait, 60.0);
    let (options, unknown) =
        parse(&["exec", "--wait", "0.05", "--timeout", "2"].map(str::to_owned)).unwrap();
    assert!(unknown.is_empty());
    assert_eq!((options.wait, options.timeout), (0.05, 2.0));
    for value in ["0", "-1", "nan", "inf", "1e400", "invalid"] {
        let error = parse(&["exec".to_owned(), "--wait".to_owned(), value.to_owned()]).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::ArgumentInvalid));
        assert!(error.message().unwrap().contains("--wait"));
    }
}

/// `--mount-owner` takes exactly the name of each owner, and refuses any other value with the
/// owners as choices.
#[test]
fn the_mount_owner_is_exactly_the_name_of_an_owner() {
    use crate::host::sandbox::mount::MountOwner;

    assert_eq!(mount_owner("vmm"), Ok(MountOwner::Vmm));
    assert_eq!(mount_owner("caller"), Ok(MountOwner::Caller));
    for value in ["", "VMM", "Caller", "root", "vmm ", "caller,vmm"] {
        assert_eq!(
            mount_owner(value),
            Err(format!(
                "invalid choice: {value:?} (choose from \"vmm\", \"caller\")"
            )),
        );
    }
}

#[test]
fn the_upper_is_scratch_or_ram() {
    let upper = |value: &str| {
        parse(&["--upper".to_owned(), value.to_owned()]).map(|(options, _)| options.upper)
    };
    assert_eq!(parse(&[]).unwrap().0.upper, None);
    assert_eq!(upper("scratch").unwrap(), Some(RootUpper::Scratch));
    assert_eq!(upper("ram").unwrap(), Some(RootUpper::Ram));
    // The option names the RAM upper `ram`, whatever its token or the guest's mount call it.
    for value in ["ramfs", "tmpfs", "RAM", "", "scratch,ram"] {
        assert!(upper(value).is_err(), "{value:?}");
    }
    for cap in [1, 50, 90] {
        let (options, _) = parse(&[
            "--upper".to_owned(),
            "ram".to_owned(),
            "--ram-upper-percent".to_owned(),
            cap.to_string(),
        ])
        .unwrap();
        assert_eq!(options.ram_upper_percent, Some(cap));
    }
    for value in ["0", "91", "-1", "+50", "1.5", "x", "\u{ff15}\u{ff10}", ""] {
        assert!(
            parse(&["--ram-upper-percent".to_owned(), value.to_owned()]).is_err(),
            "{value:?}"
        );
    }
}

#[test]
fn image_options_are_only_valid_for_run_and_provision() {
    for operation in ["start", "exec", "stop", "deprovision"] {
        for flag in ["--layer-format", "--ram-upper-percent"] {
            let value = if flag == "--layer-format" {
                "erofs"
            } else {
                "50"
            };
            let (options, _) =
                parse(&[operation.to_owned(), flag.to_owned(), value.to_owned()]).unwrap();
            let error = run(None, options).unwrap_err();
            assert!(
                error
                    .message()
                    .unwrap()
                    .contains("only valid for sandbox run or provision")
            );
        }
    }
    for operation in ["run", "provision"] {
        let (options, _) = parse(&[
            operation.to_owned(),
            "--ram-upper-percent".to_owned(),
            "50".to_owned(),
        ])
        .unwrap();
        assert!(
            run(None, options)
                .unwrap_err()
                .message()
                .unwrap()
                .contains("requires --upper ram")
        );
    }
    for (name, format) in [("erofs", DistroFormat::Erofs), ("gpt", DistroFormat::Gpt)] {
        let (options, _) = parse(&["--layer-format".to_owned(), name.to_owned()]).unwrap();
        assert_eq!(options.layer_format, Some(format));
    }
    assert!(parse(&["--layer-format".to_owned(), "ext4".to_owned()]).is_err());
}

/// `--cpu-profile` takes what OpenVMM's `--cpu-profile` takes, `auto`, `host`, or a profile ID,
/// and only for a run or a provision: a provisioned sandbox starts on the profile that its
/// provision recorded.
#[test]
fn the_cpu_profile_is_a_request_of_openvmm_for_run_and_provision() {
    let profile = |value: &str| {
        parse(&["--cpu-profile".to_owned(), value.to_owned()])
            .map(|(options, _)| options.cpu_profile)
    };
    assert_eq!(parse(&[]).unwrap().0.cpu_profile, None);
    for value in [
        "auto",
        "host",
        "intel.alderlake.v1",
        "intel.skylake-sp.v1",
        "amd.genoa.v2",
    ] {
        assert_eq!(profile(value).unwrap().as_deref(), Some(value));
    }
    for value in [
        "",
        "Host",
        "AUTO",
        "alderlake",
        "intel.alderlake",
        "intel.alderlake.v0",
        "intel.alderlake.v01",
        "intel.alderlake.1",
        "intel..v1",
        "intel.alderlake.v1.x",
        "intel.alder lake.v1",
    ] {
        let error = profile(value).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::ArgumentInvalid), "{value:?}");
        let message = error.message().unwrap();
        assert!(
            message.contains("--cpu-profile") && message.contains(&format!("{value:?}")),
            "{message}"
        );
    }
    for operation in ["start", "exec", "stop", "deprovision"] {
        let (options, _) = parse(&[
            operation.to_owned(),
            "--cpu-profile".to_owned(),
            "host".to_owned(),
        ])
        .unwrap();
        let error = run(None, options).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{operation}");
        assert_eq!(
            error.message(),
            Some("--cpu-profile is only valid for sandbox run or provision"),
            "{operation}"
        );
    }
}

/// `--cpu-profile` refuses an ID of a profile ID's form that no built-in profile has, such as
/// another revision of a built-in profile or a host profile's, as `doc/usage.md` specifies: every
/// cold boot of the CLI's OpenVMM refuses one with `E_PROFILE_UNKNOWN`, so a provision that
/// recorded it would make a sandbox that never starts. The refusal lists the built-in IDs.
#[test]
fn the_cpu_profile_is_one_that_every_cold_boot_takes() {
    for operation in ["run", "provision"] {
        for value in [
            "intel.bogus.v1",
            "amd.milan.v9",
            "intel.alderlake.v2",
            "intel.host.v1",
        ] {
            let error = parse(&[
                operation.to_owned(),
                "--cpu-profile".to_owned(),
                value.to_owned(),
            ])
            .unwrap_err();
            assert_eq!(error.code(), Some(ErrorCode::ArgumentInvalid), "{value:?}");
            let message = error.message().unwrap();
            assert!(
                message.contains("--cpu-profile")
                    && message.contains(&format!("{value:?}"))
                    && message.contains("intel.alderlake.v1"),
                "{message}"
            );
        }
    }
}

/// `--processors` takes the microVM processor counts that `nvx run --processors` takes, 1, 2, 4, or
/// 8, as written, and only for a run or a provision: a provisioned sandbox starts with the
/// processors that its provision recorded, and one provisioned without it with 1.
#[test]
fn the_processors_are_a_microvm_count_for_run_and_provision() {
    let processors = |value: &str| {
        parse(&["--processors".to_owned(), value.to_owned()]).map(|(options, _)| options.processors)
    };
    assert_eq!(parse(&[]).unwrap().0.processors, None);
    for (value, count) in [("1", 1), ("2", 2), ("4", 4), ("8", 8)] {
        assert_eq!(processors(value).unwrap(), Some(count), "{value:?}");
    }
    for value in ["0", "3", "16", "04", "+4", "4.0", "four", "", "\u{664}"] {
        let error = processors(value).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::ArgumentInvalid), "{value:?}");
        let message = error.message().unwrap();
        assert!(
            message.contains("--processors") && message.contains(&format!("{value:?}")),
            "{message}"
        );
    }
    for operation in ["start", "exec", "stop", "deprovision"] {
        let (options, _) = parse(&[
            operation.to_owned(),
            "--processors".to_owned(),
            "4".to_owned(),
        ])
        .unwrap();
        let error = run(None, options).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{operation}");
        assert_eq!(
            error.message(),
            Some("--processors is only valid for sandbox run or provision"),
            "{operation}"
        );
    }
}

/// Provision records the bindings that explicit verification of the distro layer and the binding
/// of the scratch image make, which each start checks, and records no binding of a scratch image
/// for an upper in RAM.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn provision_records_the_bindings_that_verification_and_the_scratch_binding_make() {
    use crate::host::sandbox::layer::LayerRole;
    use crate::host::sandbox::scratch::ScratchBinding;

    const UUID: &str = "11111111-1111-1111-1111-111111111111";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    let image = root.join("distro.erofs");
    std::fs::write(&image, b"distro\n").unwrap();
    let scratch = root.join("scratch.ext4");
    std::fs::write(&scratch, b"scratch\n").unwrap();
    let layer = SandboxLayer::new(LayerRole::Distro, &text(&image), UUID);
    for (name, upper) in [
        ("scratch", ["--scratch".to_owned(), text(&scratch)]),
        ("ram", ["--upper".to_owned(), "ram".to_owned()]),
    ] {
        let state = root.join(name);
        let mut arguments = vec![
            "provision".to_owned(),
            "--state-dir".to_owned(),
            text(&state),
            "--layer".to_owned(),
            format!("distro,{},{UUID}", text(&image)),
        ];
        arguments.extend(upper);
        let (options, unknown) = parse(&arguments).unwrap();
        assert!(unknown.is_empty(), "{unknown:?}");
        run(Some(&text(root)), options).unwrap();
        let config: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(state.join(lifecycle::CONFIG_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            config["distro_binding"],
            serde_json::to_value(DistroBinding::verify(&layer).unwrap()).unwrap(),
            "{name}"
        );
        let scratch_binding = match name {
            "scratch" => serde_json::to_value(ScratchBinding::bind(&scratch).unwrap()).unwrap(),
            _ => serde_json::Value::Null,
        };
        assert_eq!(config["scratch_binding"], scratch_binding, "{name}");
    }
}

proptest! {
    #[test]
    fn policy_option_sequences_record_the_preceding_mount(
        events in prop::collection::vec((any::<bool>(), 0_u8..3), 0..60),
    ) {
        let mut arguments = Vec::new();
        let mut expected = Vec::new();
        let mut mounts = 0_usize;
        for (index, (new_mount, kind)) in events.into_iter().enumerate() {
            if new_mount {
                arguments.extend(["--mount".to_owned(), format!("/share-{mounts},host-{mounts},rw")]);
                mounts += 1;
            }
            let (kind, option) = match kind {
                0 => (PolicyKind::Denied, "--mount-deny"),
                1 => (PolicyKind::Allowed, "--mount-allow"),
                _ => (PolicyKind::Writable, "--mount-write"),
            };
            let path = format!("path-{index}");
            arguments.extend([option.to_owned(), path.clone()]);
            expected.push(PolicyPathOption {
                kind,
                preceding_mount: mounts.checked_sub(1),
                path,
            });
        }
        let (options, unrecognized) = parse(&arguments).unwrap();
        prop_assert!(unrecognized.is_empty());
        prop_assert_eq!(options.mounts.len(), mounts);
        prop_assert_eq!(options.policy_paths, expected);
    }
}
