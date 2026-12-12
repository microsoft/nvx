//! Tests of the options of `nvx sandbox`.

use proptest::prelude::*;

pub(in crate::host::cli) use super::options::{OPTIONS, SYNTAX};
use super::*;
use crate::host::sandbox::mount::PolicyKind;
use crate::host::sandbox::options::PolicyPathOption;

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
            "intel.alderlake.v3",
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

/// The image, workload, memory, hypervisor, and kernel command line options configure only a
/// launch, `run` or `provision`: a provisioned sandbox starts as its provision recorded, so the
/// other operations refuse each of them, given with any value, rather than ignore it.
#[test]
fn launch_options_are_only_valid_for_run_and_provision() {
    for operation in ["start", "exec", "stop", "deprovision"] {
        for (flag, value) in [
            (
                "--layer",
                "distro,distro.erofs,11111111-1111-1111-1111-111111111111",
            ),
            ("--scratch", "scratch.ext4"),
            ("--hostname", "worker"),
            ("--workload-user", "1000:1000"),
            ("--memory-mib", "512"),
            ("--hypervisor", "auto"),
            ("--cmdline", "quiet"),
        ] {
            let (options, _) = parse(&[operation, flag, value].map(str::to_owned)).unwrap();
            let error = run(None, options).unwrap_err();
            assert_eq!(
                error.code(),
                Some(ErrorCode::Unsupported),
                "{operation} {flag}"
            );
            assert_eq!(
                error.message(),
                Some(format!("{flag} is only valid for sandbox run or provision").as_str()),
                "{operation} {flag}"
            );
        }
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

/// The OpenVMM command of a launch in the foreground refuses text that is not Unicode with
/// `unsupported`: the binary's path first, then the first argument that is not.
#[cfg(any(unix, windows))]
#[test]
fn the_openvmm_command_refuses_its_binary_then_an_argument_that_is_not_unicode() {
    #[cfg(unix)]
    let invalid = {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![b'e', 0xff])
    };
    #[cfg(windows)]
    let invalid = {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[101, 0xd800])
    };
    let arguments = [OsString::from("--hypervisor"), invalid.clone()];
    let error = print_openvmm_command(Path::new(&invalid), &arguments).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported));
    let message = error.message().unwrap();
    assert!(
        message.starts_with("path is not valid Unicode: "),
        "{message}"
    );
    let error = print_openvmm_command(Path::new("openvmm"), &arguments).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported));
    assert_eq!(error.message(), Some("an OpenVMM argument is not Unicode"));
}
