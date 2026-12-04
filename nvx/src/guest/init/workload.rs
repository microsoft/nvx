//! The one owner of workload/scratch freezing, rooted capture, repair and checked cleanup.

use std::io;
use std::time::{Duration, Instant};

use crate::guest::snapshot::{
    self, CaptureCause, CaptureFailure, CaptureStage, Captured, Devices, Disks, Disposition,
    MachineRepair, RestoreMode, WorkloadUpper,
};
use crate::guest::sys::{self, Errno, FileDescriptor};
use crate::guest::view::MachineId;

use super::freezer::WorkloadFreezer;
use super::rooted::Roots;
use super::{CaptureDriver, CaptureStep, FAILURE};

const THAW_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct Workload {
    pub(super) roots: Roots,
    pub(super) freezer: WorkloadFreezer,
    pub(super) hostname: Vec<u8>,
    pub(super) hook: String,
    pub(super) family: Option<Family>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    WorkloadStart,
    InstanceCheckpoint,
}

impl Family {
    pub(super) fn from_token(token: Option<&[u8]>) -> Option<Self> {
        match token {
            Some(b"workload-start") => Some(Self::WorkloadStart),
            Some(b"instance-checkpoint") => Some(Self::InstanceCheckpoint),
            _ => None,
        }
    }
}

impl Workload {
    pub(super) fn perform(
        &mut self,
        request_id: u64,
        deadline: Instant,
        driver: &mut impl CaptureDriver,
    ) -> Result<CaptureStep, Errno> {
        coordinate(
            &mut Live {
                roots: &self.roots,
                freezer: &mut self.freezer,
                scratch: FrozenScratch {
                    descriptor: self.roots.scratch.as_ref(),
                    frozen: false,
                },
                hostname: &self.hostname,
                hook: &self.hook,
                family: self.family,
                driver,
            },
            request_id,
            deadline,
        )
    }
}

trait Operations {
    fn freeze_workload(&mut self, deadline: Instant) -> Result<(), Errno>;
    fn admitting(&self) -> bool;
    fn enter_initramfs(&mut self) -> Result<(), Errno>;
    fn freeze_scratch(&mut self, deadline: Instant) -> Result<(), Errno>;
    fn acknowledge(&mut self, request_id: u64) -> Result<(), Errno>;
    fn capture(&mut self, deadline: Instant) -> Result<Captured, CaptureFailure>;
    fn enter_workload(&mut self) -> Result<(), Errno>;
    fn thaw_scratch(&mut self) -> Result<(), Errno>;
    fn thaw_workload(&mut self, deadline: Instant) -> Result<(), Errno>;
}

struct FrozenWorkload<'a, O>(&'a mut O);

impl<O: Operations> FrozenWorkload<'_, O> {
    fn cleanup(self) -> Result<(), Errno> {
        self.0.enter_workload()?;
        self.0.thaw_scratch()?;
        self.0.thaw_workload(Instant::now() + THAW_TIMEOUT)
    }
}

fn coordinate(
    operations: &mut impl Operations,
    request_id: u64,
    deadline: Instant,
) -> Result<CaptureStep, Errno> {
    if let Err(error) = operations.freeze_workload(deadline) {
        return Ok(if operations.admitting() {
            CaptureStep::Refused { request_id, error }
        } else {
            failed_cleanup(request_id, error)
        });
    }
    let frozen = FrozenWorkload(operations);
    let prepared = sys::FileLock::check_deadline(Some(deadline))
        .and_then(|()| frozen.0.enter_initramfs())
        .and_then(|()| frozen.0.freeze_scratch(deadline))
        .and_then(|()| sys::FileLock::check_deadline(Some(deadline)));
    if let Err(error) = prepared {
        return Ok(match frozen.cleanup() {
            Ok(()) => CaptureStep::Refused { request_id, error },
            Err(error) => failed_cleanup(request_id, error),
        });
    }
    if let Err(error) = frozen.0.acknowledge(request_id) {
        return match frozen.cleanup() {
            Ok(()) => Err(error),
            Err(error) => Ok(failed_cleanup(request_id, error)),
        };
    }
    let result = frozen.0.capture(deadline);
    if matches!(
        &result,
        Err(CaptureFailure {
            disposition: Disposition::MustEnd { .. },
            ..
        })
    ) {
        return Ok(CaptureStep::Returned { request_id, result });
    }
    if let Err(error) = frozen.cleanup() {
        return Ok(failed_cleanup(request_id, error));
    }
    Ok(CaptureStep::Returned { request_id, result })
}

fn failed_cleanup(request_id: u64, error: Errno) -> CaptureStep {
    CaptureStep::Returned {
        request_id,
        result: Err(CaptureFailure {
            stage: CaptureStage::Fence,
            cause: CaptureCause::Io(error.into()),
            disposition: Disposition::MustEnd { status: FAILURE },
        }),
    }
}

struct FrozenScratch<'a> {
    descriptor: Option<&'a FileDescriptor>,
    frozen: bool,
}

impl FrozenScratch<'_> {
    fn freeze(&mut self, deadline: Instant) -> Result<(), Errno> {
        let Some(descriptor) = self.descriptor else {
            return Ok(());
        };
        sys::FileLock::check_deadline(Some(deadline))?;
        descriptor.sync_file_system()?;
        sys::FileLock::check_deadline(Some(deadline))?;
        sys::freeze_file_system(descriptor)?;
        self.frozen = true;
        sys::FileLock::check_deadline(Some(deadline))
    }

    fn thaw(&mut self) -> Result<(), Errno> {
        if self.frozen {
            sys::thaw_file_system(self.descriptor.expect("a frozen scratch has a descriptor"))?;
            self.frozen = false;
        }
        Ok(())
    }
}

struct Live<'a, D> {
    roots: &'a Roots,
    freezer: &'a mut WorkloadFreezer,
    scratch: FrozenScratch<'a>,
    hostname: &'a [u8],
    hook: &'a str,
    family: Option<Family>,
    driver: &'a mut D,
}

impl<D: CaptureDriver> Operations for Live<'_, D> {
    fn freeze_workload(&mut self, deadline: Instant) -> Result<(), Errno> {
        self.freezer.freeze_until(deadline).map_err(|failure| {
            super::report_capture(failure);
            failure.cause
        })
    }

    fn admitting(&self) -> bool {
        self.freezer.admit().is_ok()
    }

    fn enter_initramfs(&mut self) -> Result<(), Errno> {
        self.roots.enter_initramfs()
    }

    fn freeze_scratch(&mut self, deadline: Instant) -> Result<(), Errno> {
        self.scratch.freeze(deadline)
    }

    fn acknowledge(&mut self, request_id: u64) -> Result<(), Errno> {
        self.driver.acknowledge(request_id)
    }

    fn capture(&mut self, deadline: Instant) -> Result<Captured, CaptureFailure> {
        let upper = if self.scratch.descriptor.is_some() {
            WorkloadUpper::Scratch
        } else {
            WorkloadUpper::Ram
        };
        let mut machine = Machine {
            roots: self.roots,
            hostname: self.hostname,
            hook: self.hook,
            driver: self.driver,
        };
        snapshot::capture(
            &Devices {
                distro: crate::protocol::root::DISTRO_MMIO_BASE,
                scratch: crate::protocol::root::SCRATCH_MMIO_BASE,
                filesystem_tag: "microvm".into(),
            },
            Disks::Workload { upper },
            match self.family {
                Some(Family::InstanceCheckpoint) => RestoreMode::ResumeMachine,
                _ => RestoreMode::RestoreMachine(&mut machine),
            },
            deadline,
        )
    }

    fn enter_workload(&mut self) -> Result<(), Errno> {
        self.roots.enter_workload()
    }

    fn thaw_scratch(&mut self) -> Result<(), Errno> {
        self.scratch.thaw()
    }

    fn thaw_workload(&mut self, deadline: Instant) -> Result<(), Errno> {
        self.freezer.thaw(deadline)
    }
}

struct Machine<'a, D> {
    roots: &'a Roots,
    hostname: &'a [u8],
    hook: &'a str,
    driver: &'a mut D,
}

impl<D: CaptureDriver> MachineRepair for Machine<'_, D> {
    fn refresh_identity(&mut self) -> io::Result<()> {
        MachineId::refresh(&self.roots.machine_id)?;
        sys::set_hostname(self.hostname)?;
        Ok(())
    }

    fn runtime_hook(&mut self) -> io::Result<()> {
        if !self.hook.is_empty() {
            self.driver.runtime_hook(&self.roots.workload, self.hook)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
