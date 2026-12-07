use super::*;
use crate::host::cli::store::{CapturePlan, RetiringProducer, capture_monotonic_ns};
use crate::host::process::{BootId, Opened, Process, ProcessRef};
use crate::host::snapshot::tests::SnapshotFixture;
use crate::host::snapshot::{StoredSnapshot, WORKLOAD_CAPTURE_DIR};
use crate::host::vm::{SavedVm, VmDir};
use serde_json::{Value, json};
use std::fs::File;
use std::process::{Child, Command, Stdio};

pub(in crate::host::cli) struct Fixture {
    pub(in crate::host::cli) root: tempfile::TempDir,
    pub(in crate::host::cli) state: StateDir,
    pub(in crate::host::cli) saved: SavedVm,
    pub(in crate::host::cli) snapshot: SnapshotFixture,
    child: Child,
    log_hold: Option<File>,
}

impl Fixture {
    pub(in crate::host::cli) fn new(hold_log: bool) -> Self {
        Self::new_with_upper(true, hold_log)
    }

    pub(in crate::host::cli) fn new_with_upper(ram: bool, hold_log: bool) -> Self {
        let mut command = Command::new("sleep");
        command.arg("60");
        Self::with_command(ram, hold_log, command)
    }

    pub(in crate::host::cli) fn uninspectable() -> Self {
        Self::altered_stdout("os.close(1)", None)
    }

    pub(in crate::host::cli) fn non_dumpable() -> Self {
        assert!(!nix::unistd::Uid::effective().is_root());
        let mut command = Command::new("python3");
        command.args([
            "-c",
            "import ctypes,time\nassert ctypes.CDLL(None).prctl(4,0,0,0,0)==0\ntime.sleep(60)",
        ]);
        let fixture = Self::with_command(true, false, command);
        let identity = platform::file_identity(&fixture.state.path(StateFile::Log)).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            match platform::inspect_launch_log(
                fixture.saved.process.pid,
                fixture.saved.process.start_time,
                identity,
            ) {
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return fixture;
                }
                Err(error) => panic!("cannot prepare non-dumpable producer: {error}"),
                Ok(_) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(_) => panic!("the non-dumpable producer's stdout remained inspectable"),
            }
        }
    }

    pub(in crate::host::cli) fn wrong_stdout() -> Self {
        Self::altered_stdout("os.dup2(os.open(os.devnull,os.O_WRONLY),1)", Some(false))
    }

    fn altered_stdout(change: &str, expected: Option<bool>) -> Self {
        let mut command = Command::new("python3");
        command.args([
            "-c",
            &format!("import os,time\nheld=os.dup(1)\n{change}\ntime.sleep(60)"),
        ]);
        let fixture = Self::with_command(true, false, command);
        let identity = platform::file_identity(&fixture.state.path(StateFile::Log)).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            match platform::inspect_launch_log(
                fixture.saved.process.pid,
                fixture.saved.process.start_time,
                identity,
            ) {
                Ok(found) if found == expected => return fixture,
                Err(error) => panic!("cannot prepare uninspectable producer: {error}"),
                Ok(_) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(_) => panic!("the fixture producer's stdout did not change"),
            }
        }
    }

    fn with_command(ram: bool, hold_log: bool, mut command: Command) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = StateDir::create(&root.path().join("state")).unwrap();
        platform::write_private(&state.path(StateFile::Config), b"{}").unwrap();
        let (snapshot, context) = SnapshotFixture::workload(ram);
        fs::rename(
            snapshot.dir.join(crate::host::snapshot::OPENVMM_DIR),
            state.dir().join(WORKLOAD_CAPTURE_DIR),
        )
        .unwrap();
        let log = platform::create_new(&state.path(StateFile::Log)).unwrap();
        platform::claim_log(&log).unwrap();
        let child = command
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let process = ProcessRef {
            pid: child.id(),
            start_time: platform::process_start_time(child.id()).unwrap().unwrap(),
            boot: BootId::current().unwrap(),
        };
        let saved = SavedVm {
            vm_dir: VmDir::open(state.dir()).unwrap(),
            endpoint: state.path(StateFile::Socket).to_str().unwrap().to_owned(),
            capability: [0; crate::protocol::CAPABILITY_LEN],
            process,
            runtime: context.runtime.clone(),
        };
        let locked = state.inspect_lock().unwrap();
        locked.commit_runtime(&saved, None).unwrap();
        let mut plan = CapturePlan::new(
            &locked,
            context,
            platform::opened_file_identity(&log).unwrap(),
            None,
        )
        .unwrap();
        plan.process = Some(saved.process.clone());
        locked.write_capture_plan(&plan).unwrap();
        drop(locked);
        Self {
            root,
            state,
            saved,
            snapshot,
            child,
            log_hold: hold_log.then_some(log),
        }
    }

    pub(in crate::host::cli) fn process(&self) -> Process {
        let Opened::Running(process) = Process::open(&self.saved.process).unwrap() else {
            panic!("the fixture producer exited");
        };
        process
    }

    pub(in crate::host::cli) fn report(&self) -> Value {
        let directory = self.state.dir().join(WORKLOAD_CAPTURE_DIR);
        let (device, inode) = platform::file_identity(&directory).unwrap();
        let path = directory.join("memory.bin");
        let (memory_device, memory_inode) = platform::file_identity(&path).unwrap();
        let mut report = json!({
            "schema_version": 1,
            "instance_id": "ac".repeat(16),
            "backend": "kvm",
            "outcome": {"operation": "capture", "category": "success", "status_code": 0},
            "network_policy": {
                "status": "not-requested", "status_code": 0, "mode": "none",
                "allow_rule_count": 0, "deny_rule_count": 0, "host_loopback": "none"
            },
            "teardown": {
                "guest_workload_stopped": null, "vm_stopped": null,
                "openvmm_process_terminated": null, "virtiofs_released": null,
                "network_released": null, "temporary_storage_removed": null,
                "control_channels_closed": null
            },
            "retirement": "pending",
            "producer": self.saved.process,
            "a_raw_mono_ns": capture_monotonic_ns().unwrap(),
            "raw_directory": {"device": device, "inode": inode},
            "uppers": {
                "memory.bin": {
                    "device": memory_device, "inode": memory_inode,
                    "length": fs::metadata(path).unwrap().len()
                }
            }
        });
        let scratch = directory.join("scratch.img");
        if scratch.exists() {
            let (device, inode) = platform::file_identity(&scratch).unwrap();
            report["uppers"]["scratch.img"] = json!({
                "device": device, "inode": inode, "length": fs::metadata(scratch).unwrap().len()
            });
        }
        report
    }

    pub(in crate::host::cli) fn write_report(&self, report: &Value) {
        platform::write_private(
            &self.state.path(StateFile::Outcome),
            &serde_json::to_vec(report).unwrap(),
        )
        .unwrap();
    }

    pub(in crate::host::cli) fn pending(&self, age: Duration) {
        let mut report = self.report();
        report["a_raw_mono_ns"] = json!(
            capture_monotonic_ns()
                .unwrap()
                .saturating_sub(age.as_nanos() as u64)
        );
        self.write_report(&report);
    }

    pub(in crate::host::cli) fn retiring(&self, age: Duration) {
        let locked = self.state.inspect_lock().unwrap();
        let mut plan = locked.capture_plan().unwrap().unwrap();
        let crate::host::config::DiskCapture::Live { artifact_id, .. } = plan.context.capture.disks
        else {
            unreachable!();
        };
        plan.retiring = Some(RetiringProducer {
            process: self.saved.process.clone(),
            artifact_id,
            a_raw_mono_ns: capture_monotonic_ns()
                .unwrap()
                .saturating_sub(age.as_nanos() as u64),
        });
        locked.write_capture_plan(&plan).unwrap();
    }

    pub(in crate::host::cli) fn published(&self) -> StoredSnapshot {
        fs::rename(
            self.state.dir().join(WORKLOAD_CAPTURE_DIR),
            self.snapshot.dir.join(crate::host::snapshot::OPENVMM_DIR),
        )
        .unwrap();
        let hint = json!({
            "retiring_producer": {
                "state_dir": self.state.dir(),
                "process": self.saved.process
            }
        });
        platform::write_private(
            &self
                .snapshot
                .dir
                .join(crate::host::snapshot::DESCRIPTION_FILE),
            &serde_json::to_vec(&hint).unwrap(),
        )
        .unwrap();
        StoredSnapshot::open(&self.snapshot.dir).unwrap()
    }

    pub(in crate::host::cli) fn exit(&mut self) {
        self.process().kill().unwrap();
        self.child.wait().unwrap();
    }

    pub(in crate::host::cli) fn release_log(&mut self) {
        self.log_hold.take();
    }

    pub(in crate::host::cli) fn change_runtime(&self, saved: &SavedVm) {
        self.state
            .inspect_lock()
            .unwrap()
            .commit_runtime(saved, None)
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.release_log();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn pending_report_recognizes_a_launch_before_any_retiring_plan_write() {
    let fixture = Fixture::new(false);
    fixture.pending(Duration::ZERO);
    let before = fs::read(fixture.state.path(StateFile::Outcome)).unwrap();
    let locked = fixture.state.inspect_lock().unwrap();
    assert!(locked.capture_plan().unwrap().unwrap().retiring.is_none());
    let producer = locked.retiring_producer().unwrap().unwrap();
    assert_eq!(producer.process, fixture.saved.process);
    assert!(fixture.process().has_exited().is_ok_and(|exited| !exited));
    assert_eq!(
        fs::read(fixture.state.path(StateFile::Outcome)).unwrap(),
        before
    );
}

#[test]
fn pending_report_uses_one_backend_validator_and_the_resolved_launch_binding() {
    let fixture = Fixture::new(false);
    for backend in ["kvm", "auto"] {
        let mut report = fixture.report();
        report["backend"] = json!(backend);
        fixture.write_report(&report);
        let locked = fixture.state.inspect_lock().unwrap();
        assert!(locked.retiring_producer().unwrap().is_some(), "{backend}");
    }
    let locked = fixture.state.inspect_lock().unwrap();
    let mut plan = locked.capture_plan().unwrap().unwrap();
    plan.context.hypervisor = crate::host::runtime::Hypervisor::Mshv;
    locked.write_capture_plan(&plan).unwrap();
    assert!(locked.retiring_producer().is_err());
    assert!(!fixture.process().has_exited().unwrap());
}

#[test]
fn ordinary_final_reports_do_not_classify_a_running_vm_as_retiring() {
    let fixture = Fixture::new(false);
    let mut report = fixture.report();
    report.as_object_mut().unwrap().remove("retirement");
    fixture.write_report(&report);
    let locked = fixture.state.inspect_lock().unwrap();
    assert!(locked.retiring_producer().unwrap().is_none());
    assert!(!fixture.process().has_exited().unwrap());
}

#[test]
fn pending_report_rejects_another_process_boot_and_incomplete_teardown() {
    let fixture = Fixture::new(false);
    for changed in ["process", "boot", "teardown", "upper"] {
        let mut report = fixture.report();
        match changed {
            "process" => report["producer"]["startTime"] = json!(u64::MAX),
            "boot" => report["producer"]["boot"] = json!(BootId::from_bytes([0xaa; 16])),
            "teardown" => report["teardown"]["openvmm_process_terminated"] = json!(true),
            "upper" => {
                report["uppers"]
                    .as_object_mut()
                    .unwrap()
                    .remove("memory.bin");
            }
            _ => unreachable!(),
        }
        fixture.write_report(&report);
        let locked = fixture.state.inspect_lock().unwrap();
        assert!(locked.retiring_producer().is_err(), "{changed}");
        assert!(!fixture.process().has_exited().unwrap(), "{changed}");
    }
}

#[test]
fn pending_report_validates_both_upper_identities_without_touching_their_contents() {
    for ram in [true, false] {
        let fixture = Fixture::new_with_upper(ram, false);
        let report = fixture.report();
        fixture.write_report(&report);
        let locked = fixture.state.inspect_lock().unwrap();
        assert!(locked.retiring_producer().unwrap().is_some());
        for name in ["memory.bin", "scratch.img"]
            .into_iter()
            .filter(|name| !ram || *name == "memory.bin")
        {
            let mut changed = report.clone();
            changed["uppers"][name]["inode"] = json!(u64::MAX);
            fixture.write_report(&changed);
            assert!(locked.retiring_producer().is_err(), "{name}");
            assert!(!fixture.process().has_exited().unwrap(), "{name}");
        }
    }
}

#[test]
fn retiring_plan_rejects_capture_admission_and_cross_process_or_artifact_binding() {
    let fixture = Fixture::new(false);
    fixture.retiring(Duration::ZERO);
    let locked = fixture.state.inspect_lock().unwrap();
    let plan = locked.capture_plan().unwrap().unwrap();
    assert!(plan.check_live(&fixture.saved).is_err());
    for change_artifact in [false, true] {
        let mut changed = plan.clone();
        let retiring = changed.retiring.as_mut().unwrap();
        if change_artifact {
            retiring.artifact_id =
                crate::host::snapshot::WorkloadArtifactId::from_bytes([0x33; 16]).unwrap();
        } else {
            retiring.process.start_time = u64::MAX;
        }
        assert!(locked.write_capture_plan(&changed).is_err());
    }
}

#[test]
fn request_freshness_compares_absolute_clock_monotonic_in_both_directions() {
    let fixture = Fixture::new(false);
    fixture.pending(Duration::ZERO);
    let locked = fixture.state.inspect_lock().unwrap();
    let producer = locked.retiring_producer().unwrap().unwrap();
    assert!(producer.follows_request(producer.a_raw_mono_ns));
    assert!(producer.follows_request(producer.a_raw_mono_ns - 1));
    assert!(!producer.follows_request(producer.a_raw_mono_ns + 1));
    let actual = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).unwrap();
    let actual = actual.tv_sec() as u64 * 1_000_000_000 + actual.tv_nsec() as u64;
    let observed = capture_monotonic_ns().unwrap();
    assert!(observed >= actual && observed - actual < 1_000_000_000);
}
