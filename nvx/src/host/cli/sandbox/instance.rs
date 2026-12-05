//! Typed preparation and irreversible launch of a public consuming instance restore.

pub(super) mod checkpoint;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Instant;

use super::lock::LifecycleLock;
use super::state::Config;
use crate::ErrorCode;
use crate::host::cli::cpu_profile;
use crate::host::cli::deadline::{Deadline, RETRY_INTERVAL};
use crate::host::cli::snapshots::transfer::fs::{HeldDir, OwnedFile};
use crate::host::cli::snapshots::transfer::{self, OwnedInstance, SOURCE};
use crate::host::cli::store::{LockedState, StateFile};
use crate::host::cli::{Exit, Result};
use crate::host::platform;
use crate::host::restore_driver::{self, Cancel};
use crate::host::runtime::{Hypervisor, Runtime};
use crate::host::snapshot::{HostTime, OPENVMM_DIR, StoredSnapshot, saved_state};
use crate::host::vm::{self, Launched, Prepared, SavedVm, VmDir};

/// A pre-arm environmental probe is injectable without creating a validation VM.
trait HostChecks {
    fn check(&self, snapshot: &StoredSnapshot, runtime: &Runtime) -> Result;
    fn memory(&self, memory: &File) -> Result;
    fn publication(&self, raw: &HeldDir, state: &HeldDir, name: &str, uppers: &[&File]) -> Result {
        raw.probe_publication(state, name, uppers)
    }
}

struct ThisHost;

impl HostChecks for ThisHost {
    fn check(&self, snapshot: &StoredSnapshot, runtime: &Runtime) -> Result {
        if runtime.hypervisor != Hypervisor::Kvm {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                "consuming instance restores require Linux/KVM",
            ));
        }
        crate::host::runtime::probe_hypervisor(runtime.hypervisor)?;
        let (id, digest, document) = snapshot.manifest().profile_record();
        cpu_profile::restore_generation(&id, &digest, document)?;
        Ok(())
    }

    fn memory(&self, memory: &File) -> Result {
        let page_size = crate::host::sys::instance_page_size().map_err(Exit::from_os_error)?;
        let hugetlb = nix::sys::statfs::fstatfs(memory)
            .map(|stat| stat.filesystem_type() == nix::sys::statfs::HUGETLBFS_MAGIC)
            .map_err(io::Error::from);
        let pagemap = (|| -> io::Result<()> {
            let file = File::open("/proc/self/pagemap")?;
            let probe = 0u8;
            let address = (&probe as *const u8) as usize as u64;
            let mut entry = [0u8; 8];
            file.read_exact_at(&mut entry, address / page_size * 8)
        })();
        memory_environment(page_size, hugetlb, pagemap)
    }
}

fn memory_environment(
    page_size: u64,
    hugetlb: io::Result<bool>,
    pagemap: io::Result<()>,
) -> Result {
    if page_size != 4096 {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "E_IC_HOST_PAGE_SIZE: in-place RAM requires 4-KiB base pages",
        ));
    }
    let hugetlb = hugetlb.map_err(|error| {
        Exit::error(
            ErrorCode::Io,
            format!("E_IC_MEMORY_FILESYSTEM: fstatfs failed: {error}"),
        )
    })?;
    if hugetlb {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "E_IC_HUGETLB: HugeTLB RAM backing is unsupported",
        ));
    }
    pagemap.map_err(|error| {
        Exit::error(
            ErrorCode::Unavailable,
            format!("E_IC_PAGEMAP_UNAVAILABLE: cannot open/read /proc/self/pagemap: {error}"),
        )
    })
}

/// Stable descriptors, imported configuration and a bound listener; not cloneable or reloadable.
pub(in crate::host::cli) struct Preflight {
    owned: OwnedInstance,
    snapshot: StoredSnapshot,
    state: HeldDir,
    wrapper: HeldDir,
    raw: HeldDir,
    config: OwnedFile,
    upper_files: Vec<File>,
    prepared: Prepared,
    ready_identity: (u64, u64),
}

/// Constructible only by the still-held initial preflight, never from a decoded transfer.
pub(in crate::host::cli) struct ArmAuthority(());

pub(super) fn report_durability(
    samples: Vec<crate::host::platform::durability::SyncSample>,
    success: bool,
) {
    let mut before = samples
        .iter()
        .filter(|sample| ["bootstrap", "transfer", "prepare", "arm"].contains(&sample.phase))
        .map(|sample| sample.nanos)
        .collect::<Vec<_>>();
    before.sort_unstable();
    let percentile = |percent: usize| {
        before
            .get(before.len().saturating_sub(1) * percent / 100)
            .copied()
            .unwrap_or(0)
    };
    let receipt = serde_json::json!({
        "success": success,
        "beforeBeginCount": before.len(),
        "fsyncP50Ns": percentile(50),
        "fsyncP95Ns": percentile(95),
        "samples": samples,
    });
    crate::host::cli::output::print_stderr(&format!("NVX-INSTANCE-DURABILITY: {receipt}"));
}

/// A failure before arm reconciles immediately; uncertainty never fabricates a return proof.
pub(in crate::host::cli) fn prepare(
    owned: OwnedInstance,
    state: &LockedState,
    runtime: &Runtime,
) -> Result<Preflight> {
    prepare_with(owned, state, runtime, &ThisHost)
}

fn prepare_with(
    owned: OwnedInstance,
    state: &LockedState,
    runtime: &Runtime,
    host: &impl HostChecks,
) -> Result<Preflight> {
    platform::durability::phase("prepare");
    let result: Result<_> = (|| {
        owned.require_reservation()?;
        let snapshot = owned.metadata(state)?;
        snapshot.manifest().check_instance_abi()?;
        let config = Config::restored_instance(
            &snapshot,
            &owned.transfer.source(),
            runtime.hypervisor.as_str(),
        )?;
        let vm_config =
            config.owned_vm_config(owned.transfer.artifact, owned.transfer.transaction)?;
        snapshot.accepts_instance(&vm_config, runtime, &HostTime::now()?)?;
        check_time(&snapshot)?;
        host.check(&snapshot, runtime)?;
        let directory = HeldDir::open(state.dir())?;
        let wrapper = HeldDir::open(&state.dir().join(SOURCE))?;
        let raw = HeldDir::open(&state.dir().join(OPENVMM_DIR))?;
        for name in [
            StateFile::Runtime.name(),
            StateFile::Journal.name(),
            StateFile::CapturePlan.name(),
            "openvmm-capture",
            "capture",
            StateFile::Log.name(),
            StateFile::Outcome.name(),
        ] {
            directory.absent(name)?;
        }
        let state_file = raw.open_file("state.bin", false)?;
        saved_state::check(state_file, snapshot.manifest())?;
        let upper_files = open_uppers(&owned, &raw)?;
        host.memory(&upper_files[0])?;
        probe_locks(&owned, &upper_files)?;
        host.publication(
            &raw,
            &directory,
            &probe_name(&owned),
            &upper_files.iter().collect::<Vec<_>>(),
        )?;
        let successor = vm::CapturePlan::instance_successor(&snapshot)?;
        let bytes = config.serialize()?;
        platform::write_private(&state.path(StateFile::Config), bytes.as_bytes())?;
        directory.sync()?;
        let config = OwnedFile::inspect(&directory, StateFile::Config.name(), None)?;
        let prepared = vm::create_instance(
            runtime,
            &vm_config,
            &snapshot,
            &VmDir::open(state.dir())?,
            successor,
            owned.transfer.transaction,
        )?;
        let ready_identity = platform::file_identity(&state.dir().join("restore-ready.sock"))
            .map_err(Exit::from_os_error)?;
        Ok((
            snapshot,
            directory,
            wrapper,
            raw,
            config,
            upper_files,
            prepared,
            ready_identity,
        ))
    })();
    match result {
        Ok((snapshot, directory, wrapper, raw, config, upper_files, prepared, ready_identity)) => {
            Ok(Preflight {
                owned,
                snapshot,
                state: directory,
                wrapper,
                raw,
                config,
                upper_files,
                prepared,
                ready_identity,
            })
        }
        Err(error) => {
            let cleanup = transfer::reconcile(state);
            Err(Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                format!(
                    "instance preparation refused before arming: {error}; reconciliation: {}",
                    match cleanup {
                        Ok(outcome) => format!("{outcome:?}"),
                        Err(error) => transfer::retained_message(state, &error),
                    }
                ),
            ))
        }
    }
}

fn check_time(snapshot: &StoredSnapshot) -> Result {
    let time = snapshot.manifest().time();
    if !(500_000_000..=10_000_000_000).contains(&time.tsc_frequency_hz)
        || time.tsc_tolerance_ppm != 250
        || time.apic_frequency_hz != 1_000_000_000
        || time.lineage == u32::MAX
    {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "instance time ABI rates or generation cannot be restored",
        ));
    }
    Ok(())
}

fn probe_name(owned: &OwnedInstance) -> String {
    format!(".nvx-instance-link-probe-{}", owned.transfer.transaction)
}

fn open_uppers(owned: &OwnedInstance, raw: &HeldDir) -> Result<Vec<File>> {
    ["memory.bin", "scratch.img"]
        .into_iter()
        .filter_map(|name| owned.transfer.upper(name))
        .map(|expected| {
            let file = raw.open_file(&expected.name, true)?;
            expected.verify_file(&file, 1)?;
            Ok(file)
        })
        .collect()
}

/// Locks are probes only, in the same RAM→scratch order as OpenVMM, then explicitly released.
fn probe_locks(owned: &OwnedInstance, files: &[File]) -> Result {
    let mut held: Vec<&File> = Vec::new();
    let result = (|| {
        for (file, name) in files.iter().zip(["memory.bin", "scratch.img"]) {
            file.try_lock().map_err(|error| {
                Exit::error(
                    ErrorCode::SandboxBusy,
                    format!("instance {name} has a competing holder: {error}"),
                )
            })?;
            held.push(file);
            owned
                .transfer
                .upper(name)
                .expect("opened only an inventoried upper")
                .verify_file(file, 1)?;
        }
        Ok(())
    })();
    for file in held.into_iter().rev() {
        file.unlock().map_err(Exit::from_os_error)?;
    }
    result
}

impl Preflight {
    fn arm(&mut self, state: &LockedState) -> Result {
        platform::claim_log(self.prepared.log()).map_err(Exit::from_os_error)?;
        platform::durability::phase("arm");
        self.owned
            .arm(state, self.prepared.log(), &ArmAuthority(()))
    }

    /// There is no reload path: only this still-held initial permit may arm and spawn.
    pub(super) fn launch(
        self,
        lock: &mut LifecycleLock,
        runtime: &Runtime,
        timeout: f64,
        spawn: impl FnOnce(Prepared) -> crate::Result<Launched>,
    ) -> Result<SavedVm> {
        let result = self.launch_inner(lock, runtime, timeout, spawn);
        match result {
            Ok(saved) => Ok(saved),
            Err(error) => {
                let reconciliation = transfer::reconcile(lock.locked());
                Err(Exit::error(
                    error.code().unwrap_or(ErrorCode::Io),
                    format!(
                        "{error}; instance reconciliation: {}",
                        match reconciliation {
                            Ok(transfer::Reconciled::Spent) =>
                                "source forfeited; no retry or cold fallback".to_owned(),
                            Ok(outcome) => format!("{outcome:?} before arming"),
                            Err(error) => transfer::retained_message(lock.locked(), &error),
                        }
                    ),
                ))
            }
        }
    }

    fn launch_inner(
        mut self,
        lock: &mut LifecycleLock,
        runtime: &Runtime,
        timeout: f64,
        spawn: impl FnOnce(Prepared) -> crate::Result<Launched>,
    ) -> Result<SavedVm> {
        use std::os::unix::fs::FileTypeExt;
        self.state.check()?;
        self.wrapper.check()?;
        self.raw.check()?;
        self.config.verify(&self.state, 1)?;
        let ready = std::fs::symlink_metadata(self.state.child("restore-ready.sock"))
            .map_err(Exit::from_os_error)?;
        if !ready.file_type().is_socket()
            || platform::file_identity(&self.state.child("restore-ready.sock"))
                .map_err(Exit::from_os_error)?
                != self.ready_identity
        {
            return Err(Exit::error(
                ErrorCode::Io,
                "the pre-arm restore-ready listener was replaced",
            ));
        }
        self.owned.metadata(lock.locked())?;
        self.snapshot.accepts_instance(
            &self.prepared_configuration()?,
            runtime,
            &HostTime::now()?,
        )?;
        probe_locks(&self.owned, &self.upper_files)?;
        self.arm(lock.locked())?;
        // All deterministic preparation and the restore-ready listener precede the durable arm.
        platform::durability::phase("begin-launch");
        let mut starting = lock
            .locked()
            .begin_launch(&self.prepared, &runtime.identity)?;
        let mut launched = match spawn(self.prepared) {
            Ok(launched) => launched,
            Err(error) => {
                drop(starting);
                lock.locked()
                    .recover(Instant::now() + crate::host::process::KILL_TIMEOUT)?;
                lock.clear_runtime()?;
                return Err(Exit::error(
                    error.code(),
                    format!("instance source forfeited after arm: {error}"),
                ));
            }
        };
        let saved = SavedVm {
            vm_dir: VmDir::open(&self.owned.transfer.state)?,
            endpoint: launched.outputs.endpoint.clone(),
            capability: *launched.capability.as_bytes(),
            process: launched.process.reference().clone(),
            runtime: runtime.identity.clone(),
        };
        platform::durability::phase("process-record");
        let ready = starting
            .record_process(&saved.process)
            .map_err(Exit::from)
            .and_then(|()| resume(&mut launched, timeout));
        if ready.is_ok() {
            platform::durability::phase("runtime-commit");
            starting.commit(&saved)?;
            return Ok(saved);
        }
        let error = ready.unwrap_err();
        drop(starting);
        let now = Instant::now();
        vm::stop(
            &launched.process,
            &launched.outputs,
            |_| false,
            now,
            now + crate::host::process::KILL_TIMEOUT,
        )?;
        let transfer::Arm::LaunchArmed { log } = self.owned.transfer.arm else {
            unreachable!("the launch was armed")
        };
        let error = forfeiture(&saved.vm_dir.path().join(StateFile::Log.name()), log, error);
        lock.clear_runtime()?;
        Err(error)
    }

    fn prepared_configuration(&self) -> Result<crate::host::config::VmConfig> {
        Config::restored_instance(
            &self.snapshot,
            &self.owned.transfer.source(),
            self.snapshot.key().hypervisor().as_str(),
        )?
        .owned_vm_config(
            self.owned.transfer.artifact,
            self.owned.transfer.transaction,
        )
    }
}

fn resume(launched: &mut Launched, timeout: f64) -> Result {
    let cancel = Cancel::new(false);
    let deadline = Deadline::after(timeout);
    thread::scope(|scope| {
        let (_running, ended) = mpsc::channel::<()>();
        scope.spawn(|| {
            let ended = ended;
            while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(RETRY_INTERVAL) {
                if platform::interrupted() || deadline.passed() {
                    cancel.store(true, Ordering::Release);
                }
            }
        });
        restore_driver::resume(launched, &cancel)
            .map(drop)
            .map_err(|error| {
                Exit::error(
                    ErrorCode::Exited,
                    format!("instance resume did not reach restored Ready: {error}"),
                )
            })
    })
}

/// D13's corruption/foreign-build exceptions remain irreversible, with a stable typed code.
fn forfeiture(log: &std::path::Path, expected: (u64, u64), error: Exit) -> Exit {
    let tail = platform::open_regular(log)
        .and_then(|file| {
            if platform::opened_file_identity(&file)? != expected {
                return Err(io::Error::other("the original instance log was replaced"));
            }
            let length = file.metadata()?.len();
            let size = length.min(64 * 1024);
            let mut bytes = vec![0; size as usize];
            file.read_exact_at(&mut bytes, length - size)?;
            Ok(bytes)
        })
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let (code, reason) = if tail.contains("E_PROFILE_DIGEST") {
        (
            ErrorCode::InstanceCpuProfileRejected,
            "CPU-profile metadata was rejected (D13 corruption/foreign-build exception)",
        )
    } else {
        (error.code().unwrap_or(ErrorCode::Exited), "restore failed")
    };
    let tail = tail
        .lines()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let tail = tail
        .chars()
        .rev()
        .take(2048)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    let tail = tail
        .chars()
        .map(|character| {
            if character.is_control() {
                character.escape_debug().to_string()
            } else {
                character.to_string()
            }
        })
        .collect::<String>();
    Exit::error(
        code,
        format!("instance source forfeited after arm; {reason}; {error}; {tail}"),
    )
}

#[cfg(test)]
pub(super) mod tests;
