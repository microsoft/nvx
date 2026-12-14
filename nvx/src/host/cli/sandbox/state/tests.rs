use serde_json::json;

use super::*;

#[test]
fn stale_workload_binding_refuses_a_lower_that_reverification_would_accept() {
    use crate::host::snapshot::tests::RestoreFixture;
    let fixture = RestoreFixture::workload(true, false);
    let mut binding = fixture
        .opened()
        .key()
        .workload()
        .unwrap()
        .projection
        .lower
        .clone();
    binding.manifest = None;
    let manifest = PathBuf::from(format!("{}.manifest.json", binding.path.display()));
    let _ = std::fs::remove_file(manifest);
    let imported = RecordedDistro::from_snapshot(&binding).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&binding.path)
        .unwrap()
        .set_len(binding.image.length - 512)
        .unwrap();
    assert!(DistroBinding::verify(&imported.image.layer()).is_ok());
    assert!(RecordedDistro::from_snapshot(&binding).is_err());
}

#[test]
fn restored_distro_import_checks_metadata_without_reading_or_reverifying_the_manifest() {
    use crate::host::seal::FileSeal;
    use crate::host::snapshot::tests::RestoreFixture;
    let fixture = RestoreFixture::workload(true, false);
    let mut binding = fixture
        .opened()
        .key()
        .workload()
        .unwrap()
        .projection
        .lower
        .clone();
    let manifest = PathBuf::from(format!("{}.manifest.json", binding.path.display()));
    std::fs::write(&manifest, b"not JSON; verification must not run").unwrap();
    binding.manifest = Some(FileSeal::of(&std::fs::File::open(&manifest).unwrap()).unwrap());
    let distro = RecordedDistro::from_snapshot(&binding).unwrap();
    assert_eq!(
        distro
            .binding
            .snapshot_record(&distro.image.layer())
            .unwrap(),
        binding
    );
    assert!(DistroBinding::verify(&distro.image.layer()).is_err());
    std::fs::write(&manifest, b"stale").unwrap();
    assert!(RecordedDistro::from_snapshot(&binding).is_err());
}
use crate::host::sandbox::layer::LayerRole;
use crate::host::sandbox::mount::{MountKind, MountOwner, MountPolicy, SandboxMount, plan_mounts};
use crate::host::sandbox::{DEFAULT_HOSTNAME, DEFAULT_WORKLOAD_IDENTITY};

#[test]
fn workload_config_round_trips_generation_hook_binding_and_allowed_egress() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, vec![0; 512]).unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let mut network = NetworkOptions::default();
    for (name, value) in [
        ("--net", "10.0.0.2/24"),
        ("--network-profile", "portable"),
        ("--network-egress", "allow"),
    ] {
        network.take(name, value).unwrap();
    }
    let rules = network.egress_rules().unwrap();
    let network = NetworkRecord::new(&network, &rules);
    for hook in [None, Some(""), Some("echo 'repair λ'")] {
        let options = ProvisionConfig {
            hypervisor: "kvm",
            cpu_profile: None,
            processors: None,
            memory_mib: 256,
            cmdline: "",
            ram_upper_percent: None,
            hostname: DEFAULT_HOSTNAME,
            workload_identity: DEFAULT_WORKLOAD_IDENTITY,
            workload_snapshot_hook: hook,
            workload_tier: SnapshotTier::WorkloadStart,
            export: None,
            network: network.as_ref(),
        };
        let text = serialize_launch(&distro, None, &options, None).unwrap();
        let object: Object = serde_json::from_str(&text).unwrap();
        assert_eq!(object["format"], 10);
        assert_eq!(object.contains_key("workload"), hook.is_some());
        let config = Config::new(object.clone()).unwrap();
        config.check().unwrap();
        let line = config.vm_config().unwrap().kernel_command_line().unwrap();
        let parsed = WorkloadSnapshotConfig::parse(line.as_bytes()).unwrap();
        assert_eq!(parsed.enabled, hook.is_some());
        assert_eq!(parsed.hook.as_deref(), hook);
        if let Some(record) = config.workload() {
            assert_ne!(record.generation_id.as_bytes(), &[0; 16]);
            assert_eq!(record.tier, SnapshotTier::WorkloadStart);
            assert!(record.projection.network.as_ref().unwrap().allow_egress);
            assert_eq!(
                record.projection.network.as_ref().unwrap().host_loopback,
                crate::host::snapshot::CapturedHostLoopback::Outbound,
            );
            assert_eq!(
                record.projection.lower.path,
                paths::resolve(&image).unwrap()
            );
            for field in ["tier", "generation_id", "projection"] {
                let mut damaged = object.clone();
                damaged["workload"].as_object_mut().unwrap().remove(field);
                assert!(Config::new(damaged).is_err(), "{field}");
            }
            for path in [
                &["projection", "network"][..],
                &["projection", "lower", "manifest"][..],
                &["projection", "root", "gpt_first_partition_bound"][..],
            ] {
                let mut damaged = object.clone();
                let mut value = &mut damaged["workload"];
                for component in &path[..path.len() - 1] {
                    value = &mut value[*component];
                }
                value.as_object_mut().unwrap().remove(path[path.len() - 1]);
                assert!(Config::new(damaged).is_err(), "{path:?}");
            }
        }
    }
}

#[test]
fn fixed_instance_configuration_keeps_direct_scratch_and_fences_future_consuming_sources() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, vec![0; 512]).unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let scratch_path = directory.path().join("scratch.ext4");
    std::fs::write(&scratch_path, vec![0; 512]).unwrap();
    let scratch = RecordedScratch::new(Some(&scratch_path)).unwrap();
    let options = ProvisionConfig {
        hypervisor: "kvm",
        cpu_profile: None,
        processors: None,
        memory_mib: 256,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: Some(""),
        workload_tier: SnapshotTier::InstanceCheckpoint,
        export: None,
        network: None,
    };
    let text = serialize_launch(&distro, scratch.as_ref(), &options, None).unwrap();
    let object: Object = serde_json::from_str(&text).unwrap();
    let config = Config::new(object.clone()).unwrap();
    config.check().unwrap();
    assert_eq!(
        config.workload().unwrap().tier,
        SnapshotTier::InstanceCheckpoint
    );
    assert!(matches!(
        config.workload().unwrap().projection.root.upper,
        WorkloadUpper::Scratch {
            restore_mode: ScratchRestoreMode::DirectClaimed,
            ..
        }
    ));
    let vm = config.vm_config().unwrap();
    let DiskCapture::Live { tier, .. } = vm.boot.unwrap().capture.unwrap().disks else {
        unreachable!()
    };
    assert_eq!(tier, SnapshotTier::InstanceCheckpoint);
    for mode in ["PrivateCopy", "CopyOnWrite"] {
        let mut bad = object.clone();
        bad["workload"]["projection"]["root"]["upper"]["Scratch"]["restore_mode"] = json!(mode);
        assert!(Config::new(bad).unwrap().check().is_err());
    }
    let mode = SourceMode::Instance {
        artifact_id: WorkloadArtifactId::from_bytes([7; 16]).unwrap(),
        transfer_id: StorageGenerationId::from_bytes([8; 16]).unwrap(),
    };
    assert_eq!(
        serde_json::from_value::<SourceMode>(serde_json::to_value(&mode).unwrap()).unwrap(),
        mode
    );
    let mut restored = object;
    restored.insert("source_snapshot".into(), json!("A"));
    restored.insert("source_store".into(), json!(directory.path()));
    restored.insert("source_mode".into(), serde_json::to_value(&mode).unwrap());
    restored["upper"] = json!({"kind":"pairedsnapshot","journal":true});
    restored["scratch_binding"] = Value::Null;
    let config = Config::new(restored).unwrap();
    config.check().unwrap();
    assert!(
        config
            .vm_config()
            .err()
            .unwrap()
            .message()
            .unwrap()
            .contains("instance-checkpoint")
    );
}

/// A configuration records the export's description, its paths alone, under `export`, and its
/// pins beside it under `export_pins`, and reads both back. Each start's check, which comes before
/// the VM's configuration takes the description, refuses a pin that names another object now, as
/// when a workload moved the denied object and put a decoy at its path, or one that the host can
/// no longer inspect.
#[test]
fn records_keep_the_export_with_its_pins_and_starts_refuse_changed_pins() {
    let directory = tempfile::tempdir().unwrap();
    let root = paths::resolve(directory.path()).unwrap();
    let image = root.join("distro.erofs");
    std::fs::write(&image, b"distro layer\n").unwrap();
    // The guest may write all of the share, so a workload could move the denied `secret`.
    let work = root.join("work");
    std::fs::create_dir_all(work.join("secret")).unwrap();
    let share = SandboxMount::parse(
        &format!("/workspace,{},rw", work.display()),
        MountPolicy {
            denied: vec!["secret".to_owned()],
            ..MountPolicy::default()
        },
        MountOwner::Vmm,
        MountKind::Directory,
    )
    .unwrap();
    let export = plan_mounts(&[share]).unwrap().unwrap();
    assert!(export.pins.denied[0][0].is_some());
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let options = ProvisionConfig {
        hypervisor: "whp",
        cpu_profile: None,
        processors: None,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: Some(&export),
        network: None,
    };
    let text = serialize_launch(&distro, None, &options, None).unwrap();
    let object: Object = serde_json::from_str(&text).unwrap();
    assert_eq!(
        object["export"],
        serde_json::to_value(&export.description).unwrap()
    );
    assert_eq!(
        object["export_pins"],
        serde_json::to_value(&export.pins).unwrap()
    );
    let config = Config::new(object.clone()).unwrap();
    assert_eq!(config.planned_export().as_ref(), Some(&export));
    config.check().unwrap();
    assert_eq!(
        config
            .vm_config()
            .unwrap()
            .filesystem
            .as_ref()
            .and_then(crate::host::filesystem::FilesystemConfig::as_aggregate),
        Some(&export.description)
    );

    let refused = |config: &Config, code: ErrorCode, message: &str| {
        let error = config.check().unwrap_err();
        assert_eq!(error.code(), Some(code), "{error:?}");
        assert!(
            error.message().unwrap_or_default().contains(message),
            "{error:?}"
        );
    };
    let changed = "no longer names the host object it named at provision";
    std::fs::rename(work.join("secret"), work.join("moved")).unwrap();
    std::fs::create_dir(work.join("secret")).unwrap();
    refused(&config, ErrorCode::Other, changed);
    std::fs::remove_dir(work.join("secret")).unwrap();
    refused(&config, ErrorCode::Other, changed);
    std::fs::rename(work.join("moved"), work.join("secret")).unwrap();
    config.check().unwrap();
    // A record whose pinned path the host cannot look up, here by a name too long for its file
    // system, shows nothing of the object, and fails as the host's own failure.
    let mut unnamed = object;
    let long = work.join("n".repeat(300));
    unnamed["export"]["children"][0]["denied"] = json!([long]);
    let unnamed = Config::new(unnamed).unwrap();
    refused(
        &unnamed,
        ErrorCode::Io,
        &format!("cannot inspect {}", long.display()),
    );
}

#[test]
fn restored_sandbox_records_round_trip_only_their_own_source() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let binding = DistroBinding::verify(&layer).unwrap();
    let distro = RecordedDistro::new(&layer, binding).unwrap();
    let options = ProvisionConfig {
        hypervisor: "whp",
        cpu_profile: None,
        processors: None,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    for name in [None, Some("My.snapshot-1"), Some("other")] {
        let source = name.map(|name| Source {
            snapshot: SnapshotName::try_from(name.to_owned()).unwrap(),
            store: directory.path().join("store"),
            mode: SourceMode::Platform {
                workload: vec!["/bin/echo".to_owned(), name.to_owned()],
            },
        });
        let text = serialize_launch(&distro, None, &options, source.as_ref()).unwrap();
        let object: Object = serde_json::from_str(&text).unwrap();
        for key in ["source_snapshot", "source_store", "source_mode"] {
            assert_eq!(object.contains_key(key), name.is_some(), "{key}");
        }
        assert_eq!(
            Config::new(object.clone()).unwrap().source().unwrap(),
            source
        );
        if source.is_none() {
            continue;
        }
        // A name that escapes its store, a part of a source, a relative store, and an empty
        // workload are refused.
        for (key, value) in [
            ("source_snapshot", Some(json!("../other"))),
            ("source_snapshot", None),
            ("source_store", None),
            ("source_store", Some(json!("relative"))),
            ("source_mode", None),
            ("source_mode", Some(json!({"Platform": {"workload": []}}))),
        ] {
            let mut malformed = object.clone();
            match value {
                Some(value) => malformed.insert(key.to_owned(), value),
                None => malformed.remove(key),
            };
            assert!(
                Config::new(malformed)
                    .and_then(|config| config.source())
                    .is_err(),
                "{key}"
            );
        }
    }
}

/// A configuration records the CPU profile of `--cpu-profile` under `cpu_profile`, which each
/// start requests of OpenVMM, and none without it, so that a start then takes OpenVMM's default,
/// `auto`. Each start refuses a recorded profile that `--cpu-profile` refuses as malformed.
#[test]
fn records_keep_the_cpu_profile_that_their_starts_request() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let options = |cpu_profile| ProvisionConfig {
        hypervisor: "whp",
        cpu_profile,
        processors: None,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    for profile in [None, Some("auto"), Some("host"), Some("intel.alderlake.v1")] {
        let text = serialize_launch(&distro, None, &options(profile), None).unwrap();
        let object: Object = serde_json::from_str(&text).unwrap();
        assert_eq!(
            object.get("cpu_profile").and_then(Value::as_str),
            profile,
            "{text}"
        );
        assert_eq!(object.contains_key("cpu_profile"), profile.is_some());
        let config = Config::new(object).unwrap();
        config.check().unwrap();
        assert_eq!(config.cpu_profile(), profile);
    }
    let text = serialize_launch(&distro, None, &options(Some("host")), None).unwrap();
    let object: Object = serde_json::from_str(&text).unwrap();
    for value in [json!(""), json!("Host"), json!("intel.alderlake")] {
        let mut recorded = object.clone();
        recorded.insert("cpu_profile".to_owned(), value.clone());
        let error = Config::new(recorded).unwrap().check().unwrap_err();
        assert_eq!(
            error.message(),
            Some("sandbox configuration is malformed"),
            "{value}"
        );
    }
    let mut recorded = object;
    recorded.insert("cpu_profile".to_owned(), json!(1));
    assert_eq!(
        Config::new(recorded)
            .err()
            .and_then(|error| error.message().map(str::to_owned)),
        Some("sandbox configuration is malformed".to_owned())
    );
}

/// A configuration records the processors of `--processors` under `processors`, with which each
/// cold start boots, and none without it, as earlier releases wrote every configuration, so that a
/// cold start then boots 1 processor. Each start refuses as malformed a recorded count other than
/// 1, 2, 4, or 8, which `--processors` refuses, and a count that is not an integer.
#[test]
fn records_keep_the_processors_with_which_their_cold_starts_boot() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let options = |processors| ProvisionConfig {
        hypervisor: "kvm",
        cpu_profile: None,
        processors,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    for (processors, booted) in [
        (None, 1),
        (Some(1), 1),
        (Some(2), 2),
        (Some(4), 4),
        (Some(8), 8),
    ] {
        let text = serialize_launch(&distro, None, &options(processors), None).unwrap();
        let object: Object = serde_json::from_str(&text).unwrap();
        assert_eq!(
            object.get("processors").and_then(Value::as_u64),
            processors.map(u64::from),
            "{text}"
        );
        assert_eq!(object.contains_key("processors"), processors.is_some());
        let config = Config::new(object).unwrap();
        config.check().unwrap();
        assert_eq!(config.vm_config().unwrap().processors, booted, "{text}");
    }
    let text = serialize_launch(&distro, None, &options(Some(4)), None).unwrap();
    let object: Object = serde_json::from_str(&text).unwrap();
    for value in [json!(0), json!(3), json!(16)] {
        let mut recorded = object.clone();
        recorded.insert("processors".to_owned(), value.clone());
        let error = Config::new(recorded).unwrap().check().unwrap_err();
        assert_eq!(
            error.message(),
            Some("sandbox configuration is malformed"),
            "{value}"
        );
    }
    for value in [json!("4"), json!(-1), json!(4.5)] {
        let mut recorded = object.clone();
        recorded.insert("processors".to_owned(), value.clone());
        assert_eq!(
            Config::new(recorded)
                .err()
                .and_then(|error| error.message().map(str::to_owned)),
            Some("sandbox configuration is malformed".to_owned()),
            "{value}"
        );
    }
}

/// Each start refuses as malformed a recorded CPU profile of a profile ID's form that no built-in
/// profile has, as `--cpu-profile` refuses it, before it launches OpenVMM, whose every cold boot
/// would refuse it with `E_PROFILE_UNKNOWN`, while the same record with `host` passes.
#[test]
fn starts_refuse_a_recorded_cpu_profile_that_no_built_in_profile_has() {
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let options = ProvisionConfig {
        hypervisor: "whp",
        cpu_profile: Some("host"),
        processors: None,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    let text = serialize_launch(&distro, None, &options, None).unwrap();
    let object: Object = serde_json::from_str(&text).unwrap();
    Config::new(object.clone()).unwrap().check().unwrap();
    for value in ["intel.bogus.v1", "amd.milan.v9", "intel.host.v1"] {
        let mut recorded = object.clone();
        recorded.insert("cpu_profile".to_owned(), json!(value));
        let error = Config::new(recorded).unwrap().check().unwrap_err();
        assert_eq!(
            error.message(),
            Some("sandbox configuration is malformed"),
            "{value}"
        );
    }
}

/// A sandbox's scratch image is a file of its own: the check of the images, which `run` and
/// `provision` make of their options and each start of its record, refuses a scratch image that
/// is the distro layer, by its path or through a hard or symbolic link, which OpenVMM would attach
/// as both the read-only layer and the writable scratch, and accepts a copy of the layer.
#[test]
fn images_refuse_a_scratch_image_that_is_the_distro_layer() {
    let directory = tempfile::tempdir().unwrap();
    let root = paths::resolve(directory.path()).unwrap();
    let image = root.join("distro.erofs");
    std::fs::write(&image, b"distro layer\n").unwrap();
    let copy = root.join("copy.ext4");
    std::fs::copy(&image, &copy).unwrap();
    let hard = root.join("hard.ext4");
    std::fs::hard_link(&image, &hard).unwrap();
    let mut scratches = vec![image.clone(), hard];
    let symbolic = root.join("symbolic.ext4");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&image, &symbolic);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&image, &symbolic);
    match linked {
        Ok(()) => scratches.push(symbolic),
        // Windows lets only Developer Mode or a privilege create a symbolic link.
        Err(error) => eprintln!("skipped the symbolic link: {error}"),
    }
    let refusal = |scratch: &Path, description: &str| {
        format!(
            "ext4 scratch image {} is the same file as the {description} {}; a sandbox needs a \
             scratch image of its own",
            scratch.display(),
            image.display()
        )
    };
    let path = image.to_str().unwrap();
    let uuid = "11111111-1111-1111-1111-111111111111";
    let erofs = SandboxLayer::new(LayerRole::Distro, path, uuid);
    let gpt = SandboxLayer::gpt(LayerRole::Distro, path, uuid);
    for (layer, description) in [(&erofs, "distro EROFS layer"), (&gpt, "distro GPT image")] {
        check_images(layer, Some(copy.as_path()), None).unwrap();
        for scratch in scratches.iter().map(PathBuf::as_path) {
            let error = check_images(layer, Some(scratch), None).unwrap_err();
            assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
            assert_eq!(
                error.message(),
                Some(refusal(scratch, description).as_str())
            );
        }
    }
    // A provision before the check recorded such a sandbox, with the layer's binding as its scratch
    // image's, which each start now refuses before it claims or launches anything.
    let distro = RecordedDistro::new(&erofs, DistroBinding::verify(&erofs).unwrap()).unwrap();
    let scratch = RecordedScratch::new(Some(copy.as_path())).unwrap();
    let options = ProvisionConfig {
        hypervisor: "whp",
        cpu_profile: None,
        processors: None,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    let text = serialize_launch(&distro, scratch.as_ref(), &options, None).unwrap();
    let mut object: Object = serde_json::from_str(&text).unwrap();
    Config::new(object.clone()).unwrap().check().unwrap();
    object["upper"]["path"] = json!(path);
    object["scratch_binding"] =
        serde_json::to_value(ScratchBinding::bind(&image).unwrap()).unwrap();
    let config = Config::new(object).unwrap();
    assert_eq!(config.scratch().as_deref(), Some(image.as_path()));
    let error = config.check().unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert_eq!(
        error.message(),
        Some(refusal(image.as_path(), "distro EROFS layer").as_str())
    );
}

#[test]
fn format_ten_reader_refuses_passthrough_export_owners() {
    use crate::host::filesystem::{Bind, ExportChild, Owner, Pins, PlannedExport};
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("distro.erofs");
    std::fs::write(&image, vec![0; 512]).unwrap();
    let shared = directory.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
    let export = PlannedExport {
        description: ExportPlan {
            children: vec![ExportChild {
                root: crate::host::filesystem::canonicalize(&shared).unwrap(),
                file: false,
                writable: true,
                denied: vec![],
                allowed: vec![],
                write: vec![],
            }],
            binds: vec![Bind {
                child: 0,
                source: String::new(),
                target: "/workspace".to_owned(),
                read_only: false,
            }],
            owner: Owner::Vmm,
        },
        pins: Pins {
            denied: vec![vec![]],
            binds: vec![None],
        },
    };
    let options = ProvisionConfig {
        hypervisor: "kvm",
        cpu_profile: None,
        processors: None,
        memory_mib: 128,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: SnapshotTier::WorkloadStart,
        export: Some(&export),
        network: None,
    };
    let text = serialize_launch(&distro, None, &options, None).unwrap();
    let base: Object = serde_json::from_str(&text).unwrap();
    assert_eq!(base["format"], 10);
    for owner in ["vmm", "caller", "passthrough"]
        .into_iter()
        .filter(|owner| !cfg!(windows) || *owner != "caller")
    {
        let mut object = base.clone();
        object["export"]["owner"] = json!(owner);
        let path = directory.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&object).unwrap()).unwrap();
        let config = Config::new(read_config(&path).unwrap()).unwrap();
        if owner == "passthrough" {
            let error = config.check().unwrap_err();
            assert_eq!(error.code(), Some(ErrorCode::Unsupported));
            assert!(
                error.message().unwrap().contains("passthrough"),
                "{error:?}"
            );
        } else {
            config.check().unwrap();
        }
    }
}
