use super::*;
use crate::host::config::snapshot::{RestorePolicy, ScratchRestoreMode, SnapshotTier};
use crate::host::config::workload::WorkloadUpper;
use crate::host::snapshot::StoredSnapshot;
use crate::host::vm;

impl SnapshotFixture {
    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn capture_manifest(&self, context: &CaptureContext) -> Vec<u8> {
        let mut spec = self.spec.clone();
        let DiskCapture::Live {
            image,
            scratch,
            generation_id,
            ..
        } = context.capture.disks
        else {
            unreachable!()
        };
        for block in &mut spec.contract().blocks {
            block.identity = generation_id.as_bytes().to_vec();
        }
        spec.contract().blocks[0].physical_block_size = image.physical_block_size;
        if let Some(scratch) = scratch {
            spec.contract().blocks[1].physical_block_size = scratch.physical_block_size;
        }
        spec.encode()
    }

    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn preflight_state(
        &mut self,
        context: &CaptureContext,
        now: crate::host::snapshot::HostTime,
    ) {
        let time = self.spec.time();
        time.capture_utc_ns = now.utc_ns;
        time.capture_monotonic_ns = now.monotonic_ns;
        time.host_clock = now.clock.as_str().to_owned();
        time.host_id = now.host_id.to_vec();
        time.boot_id = now.boot_id.as_bytes().to_vec();
        time.cut_to_anchor_ns = Some(0);
        time.apic_hz = 1_000_000_000;
        self.spec.cpu().effective_cpuid = vec![0; 44];
        self.spec.cpu().effective_cpuid[0] = 1;
        self.spec.contract().state_units = vec!["clock".into(), "cpu0".into()];
        let bytes = Proto::default().text(2, "clock").text(2, "cpu0").finish();
        self.spec.state_size = bytes.len() as u64;
        crate::host::platform::write_private(&self.dir.join(OPENVMM_DIR).join("state.bin"), &bytes)
            .unwrap();
        crate::host::platform::write_private(
            &self.dir.join(OPENVMM_DIR).join(MANIFEST_NAME),
            &self.spec.encode(),
        )
        .unwrap();
        self.instance_metadata(context);
    }

    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn instance_metadata(&mut self, context: &CaptureContext) -> SnapshotKey {
        let manifest = SnapshotManifest::parse(&self.spec.encode()).unwrap();
        self.key = SnapshotKey::from_capture(context, &manifest).unwrap();
        crate::host::platform::write_private(&self.dir.join(KEY_FILE), &self.key.to_bytes())
            .unwrap();
        self.key.clone()
    }

    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn edit_instance_manifest(
        &mut self,
        context: &CaptureContext,
        edit: impl FnOnce(&mut ManifestSpec),
    ) {
        edit(&mut self.spec);
        crate::host::platform::write_private(
            &self.dir.join(OPENVMM_DIR).join(MANIFEST_NAME),
            &self.spec.encode(),
        )
        .unwrap();
        self.instance_metadata(context);
    }

    pub(in crate::host) fn instance(ram: bool) -> (Self, CaptureContext) {
        let (mut fixture, mut context) = Self::workload(ram);
        fixture.spec.tier = "instance-checkpoint".into();
        fixture.spec.restore_policy = "resume".into();
        let contract = fixture.spec.contract();
        contract.command_line = contract.command_line.replace(
            "nvx_snapshot_tier=workload-start",
            "nvx_snapshot_tier=instance-checkpoint",
        );
        let DiskCapture::Live { tier, workload, .. } = &mut context.capture.disks else {
            unreachable!()
        };
        *tier = SnapshotTier::InstanceCheckpoint;
        if let WorkloadUpper::Scratch { restore_mode, .. } = &mut workload.root.upper {
            *restore_mode = ScratchRestoreMode::DirectClaimed;
            contract.blocks[1].restore_mode = "direct-claimed".into();
        }
        let manifest = SnapshotManifest::parse(&fixture.spec.encode()).unwrap();
        fixture.key = SnapshotKey::from_capture(&context, &manifest).unwrap();
        crate::host::platform::write_private(&fixture.dir.join(KEY_FILE), &fixture.key.to_bytes())
            .unwrap();
        crate::host::platform::write_private(
            &fixture.dir.join(OPENVMM_DIR).join(MANIFEST_NAME),
            &fixture.spec.encode(),
        )
        .unwrap();
        (fixture, context)
    }
}

#[test]
fn instance_key_v1_requires_exact_family_policy_token_and_scratch_ownership() {
    for ram in [true, false] {
        let (fixture, context) = SnapshotFixture::instance(ram);
        let stored = StoredSnapshot::open(&fixture.dir).unwrap();
        let key = stored.key();
        assert_eq!(key.tier(), SnapshotTier::InstanceCheckpoint);
        assert_eq!(
            key.workload().unwrap().restore_policy,
            RestorePolicy::Resume
        );
        assert_eq!(&key.to_bytes()[..2], &1_u16.to_le_bytes());
        assert_eq!(SnapshotKey::from_bytes(&key.to_bytes()).unwrap(), *key);

        let mut bad = key.clone();
        bad.set_workload_family(SnapshotTier::InstanceCheckpoint, RestorePolicy::Clone);
        assert!(SnapshotKey::from_bytes(&bad.to_bytes()).is_err());
        let mut bad = key.clone();
        bad.set_workload_family(SnapshotTier::WorkloadStart, RestorePolicy::Clone);
        assert!(SnapshotKey::from_bytes(&bad.to_bytes()).is_err());

        let mut bad = fixture.spec.clone();
        bad.contract().command_line = bad.contract().command_line.replace(
            "nvx_snapshot_tier=instance-checkpoint",
            "nvx_snapshot_tier=workload-start",
        );
        assert!(SnapshotManifest::parse(&bad.encode()).is_err());
        let mut bad_context = context.clone();
        let DiskCapture::Live { tier, .. } = &mut bad_context.capture.disks else {
            unreachable!()
        };
        *tier = SnapshotTier::WorkloadStart;
        assert!(SnapshotKey::from_capture(&bad_context, stored.manifest()).is_err());
        if !ram {
            for mode in [
                ScratchRestoreMode::PrivateCopy,
                ScratchRestoreMode::CopyOnWrite,
            ] {
                let mut bad = key.clone();
                bad.set_scratch_restore_mode(mode);
                assert!(SnapshotKey::from_bytes(&bad.to_bytes()).is_err());
            }
        }
    }
}

#[test]
fn instance_inspection_and_successor_planning_never_enable_clone_preparation() {
    for ram in [true, false] {
        let (fixture, _) = SnapshotFixture::instance(ram);
        let stored = StoredSnapshot::open(&fixture.dir).unwrap();
        assert!(
            Snapshot::open(&fixture.dir)
                .unwrap_err()
                .message()
                .contains("instance-checkpoint")
        );
        let clone = Snapshot {
            dir: stored.dir.clone(),
            key: stored.key.clone(),
            manifest: stored.manifest.clone(),
            nic: stored.nic,
        };
        let destination = fixture.root.path().join("view");
        vm::create_private_dir(&destination).unwrap();
        let mut created = Vec::new();
        assert!(clone.link_restore_view(&destination, &mut created).is_err());
        assert!(created.is_empty());
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
        let other = RestoreFixture::workload(ram, false);
        let vm_path = fixture.root.path().join("vm");
        vm::create_private_dir(&vm_path).unwrap();
        let dir = vm::VmDir::open(&vm_path).unwrap();
        let mut config = other.config.clone();
        config.boot = Some(crate::host::config::Boot {
            command_line: String::new(),
            memory_capacity_mib: None,
            capture: None,
        });
        let error = vm::create(&other.runtime, &config, Some(&clone), &dir).unwrap_err();
        assert!(error.message().contains("instance-checkpoint"), "{error}");
        assert_eq!(fs::read_dir(&vm_path).unwrap().count(), 0);
        assert!(vm::CapturePlan::workload_restore(&clone).is_err());
    }
}
