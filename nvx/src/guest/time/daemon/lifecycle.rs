//! Owner-fenced scheduling, child collection and timeout release, independent of poll/signalfd.

use super::*;

/// A durable restore obligation scheduled on the daemon's monotonic clock.
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingRestore {
    /// Earliest idle-priority start.
    pub(super) due_ns: i64,
    /// Owner and checks to claim before starting a child.
    pub(super) work: RestoreObligation,
}

/// One known child and the deadlines for its promotion and fallback release.
#[derive(Clone, Copy, Debug)]
pub(super) struct RestoreWorker {
    /// The exact child PID, never a process-discovery pattern.
    pub(super) process: ProcessId,
    /// The running epoch that the child may release.
    pub(super) work: RestoreObligation,
    /// Promotion deadline, removed after promotion.
    pub(super) promote_ns: Option<i64>,
    /// Fallback release deadline, removed once handled.
    pub(super) release_ns: Option<i64>,
}

/// Pending, active and collection-only children; retired work never blocks a new child.
#[derive(Default)]
pub(super) struct RestoreJobs {
    /// Work waiting for its deferral and owner claim.
    pub(super) pending: Option<PendingRestore>,
    /// The one current worker, if any.
    pub(super) worker: Option<RestoreWorker>,
    /// Retired workers retain only their child-collection obligation, never release rights.
    pub(super) retired: Vec<ProcessId>,
}

/// Injectable paths, clock and exact-child operations of the real daemon coordinator.
pub(super) trait RestoreOps {
    /// The private suppression scope.
    fn suppression(&self) -> &system::Suppression<'_>;
    /// Current monotonic time.
    fn now_ns(&self) -> i64;
    /// Stall-timeout budget for a running worker.
    fn timeout_ns(&self) -> i64;
    /// Forks already-claimed work at idle priority.
    fn start(&mut self, work: RestoreObligation, due_ns: i64) -> Result<ProcessId, Vec<u8>>;
    /// Promotes the known worker to normal scheduling.
    fn promote(&mut self, process: ProcessId);
    /// Collects only the named child without waiting.
    fn reap(&mut self, process: ProcessId) -> Result<Option<ChildStatus>, Errno>;
    /// Conditionally cleans temporary policy and releases this owner's detectors.
    fn release(&mut self, owner: SuppressionOwner) -> Result<OwnerResult, Errno>;
    /// Retires only the old owner's temporary RCU policy.
    fn cleanup_temporary(&mut self, owner: SuppressionOwner);
    /// Reports an error only if this epoch still owns its diagnostic.
    fn failure(&mut self, owner: SuppressionOwner, detail: &[u8]);

    /// Tests an epoch under the same lock used by takeover and release.
    fn current(&self, owner: SuppressionOwner, released: bool) -> Result<bool, Errno> {
        self.suppression()
            .lock_if_owner(owner, released, None)
            .map(|result| matches!(result, OwnerResult::Current(_)))
    }
}

impl RestoreJobs {
    /// Returns the next active deadline for poll, excluding work blocked by a current child.
    pub(super) fn deadline(&self) -> Option<i64> {
        [
            self.worker.and_then(|worker| worker.promote_ns),
            self.worker.and_then(|worker| worker.release_ns),
            self.pending
                .filter(|_| self.worker.is_none())
                .map(|pending| pending.due_ns),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Removes stale pending work and separates stale children from current work.
    fn retire(&mut self, ops: &mut impl RestoreOps) {
        if let Some(worker) = self.worker {
            match ops.current(worker.work.owner, true) {
                Ok(true) => {}
                Ok(false) => {
                    self.worker = None;
                    self.retired.push(worker.process);
                    ops.cleanup_temporary(worker.work.owner);
                }
                Err(error) => ops.failure(
                    worker.work.owner,
                    &system::describe(b"read restore owner: ", error),
                ),
            }
        }
        if let Some(pending) = self.pending {
            match ops.current(pending.work.owner, false) {
                Ok(true) => {}
                Ok(false) => self.pending = None,
                Err(error) => {
                    self.pending = None;
                    ops.failure(
                        pending.work.owner,
                        &system::describe(b"read pending restore owner: ", error),
                    );
                }
            }
        }
    }

    /// Retires old epochs before considering a new fork. Neither an old grace period nor an
    /// unreaped old child can hold the next restore behind it.
    pub(super) fn advance(&mut self, ops: &mut impl RestoreOps) -> bool {
        self.retire(ops);
        let restart = self.reap(ops);
        let now = ops.now_ns();
        if self.worker.is_none()
            && let Some(pending) = self.pending.filter(|pending| now >= pending.due_ns)
        {
            self.pending = None;
            match ops.suppression().claim_restore(pending.work) {
                Ok(OwnerResult::Current(work)) => match ops.start(work, pending.due_ns) {
                    Ok(process) => {
                        self.worker = Some(RestoreWorker {
                            process,
                            work,
                            promote_ns: Some(pending.due_ns.wrapping_add(IDLE_BOUND_NS)),
                            release_ns: Some(ops.now_ns().wrapping_add(ops.timeout_ns())),
                        });
                    }
                    Err(detail) => {
                        let _ = ops.release(work.owner);
                        ops.failure(work.owner, &detail);
                    }
                },
                Ok(OwnerResult::Superseded) => {}
                Err(error) => ops.failure(
                    pending.work.owner,
                    &system::describe(b"claim restore work: ", error),
                ),
            }
        }
        let now = ops.now_ns();
        if let Some(worker) = &mut self.worker {
            if worker.promote_ns.is_some_and(|due| now >= due) {
                worker.promote_ns = None;
                ops.promote(worker.process);
            }
            if worker.release_ns.is_some_and(|due| now >= due) {
                worker.release_ns = None;
                if let Err(error) = ops.release(worker.work.owner) {
                    ops.failure(
                        worker.work.owner,
                        &system::describe(b"restore detectors: ", error),
                    );
                }
            }
        }
        restart
    }

    /// Collects known children and reports whether the current discipline should restart.
    fn reap(&mut self, ops: &mut impl RestoreOps) -> bool {
        self.retired
            .retain(|&process| matches!(ops.reap(process), Ok(None) | Err(Errno::EINTR)));
        let Some(worker) = self.worker else {
            return false;
        };
        let status = match ops.reap(worker.process) {
            Ok(Some(status)) => status,
            Ok(None) | Err(Errno::EINTR) => return false,
            Err(error) => {
                self.worker = None;
                ops.failure(
                    worker.work.owner,
                    &system::describe(b"collect restore worker: ", error),
                );
                return false;
            }
        };
        self.worker = None;
        match ops.current(worker.work.owner, true) {
            Ok(true) => {}
            Ok(false) => {
                ops.cleanup_temporary(worker.work.owner);
                return false;
            }
            Err(error) => {
                ops.failure(
                    worker.work.owner,
                    &system::describe(b"read completed restore owner: ", error),
                );
                return false;
            }
        }
        if !matches!(status, ChildStatus::Exited(_)) {
            let _ = ops.release(worker.work.owner);
            ops.failure(
                worker.work.owner,
                format!("the restore work ended with {status:?}").as_bytes(),
            );
        }
        true
    }
}

/// The real daemon's clock, owner paths and child operations.
pub(super) struct LiveRestoreOps<'a> {
    /// Diagnostics and privileged operations of the daemon.
    pub(super) runtime: &'a Runtime<'a>,
}

impl RestoreOps for LiveRestoreOps<'_> {
    fn suppression(&self) -> &system::Suppression<'_> {
        self.runtime.suppression()
    }

    fn now_ns(&self) -> i64 {
        clock_ns(sys::Clock::Monotonic)
    }

    fn timeout_ns(&self) -> i64 {
        sys::read_number::<i64>(kernel::RCU_STALL_TIMEOUT).unwrap_or(DEFAULT_STALL_TIMEOUT_S)
            * NSEC_PER_SEC
    }

    fn start(&mut self, work: RestoreObligation, due_ns: i64) -> Result<ProcessId, Vec<u8>> {
        let cpu_start = cpu_time_ns();
        let mut timing = RestoreTiming {
            start_ns: due_ns,
            readiness_us: work.readiness_us,
            prior_cpu_ns: 0,
            cpu_base_ns: 0,
            fork_reader: None,
        };
        match fork_deferred_restore(cpu_start, &mut timing, || {}) {
            Ok(ForkResult::Child) => {
                let result = restore_work(self.runtime, work, false, &timing);
                sys::exit_immediately(match result {
                    RestoreWork::Completed => 0,
                    RestoreWork::Superseded => 2,
                    RestoreWork::Failed => 1,
                });
            }
            Ok(ForkResult::Parent(process)) => Ok(process),
            Err(error) => Err(format!("cannot start the restore work: {error}").into_bytes()),
        }
    }

    fn promote(&mut self, process: ProcessId) {
        sys::set_scheduling_policy(Some(process), sys::SchedulingPolicy::Normal);
    }

    fn reap(&mut self, process: ProcessId) -> Result<Option<ChildStatus>, Errno> {
        sys::try_wait(process)
    }

    fn release(&mut self, owner: SuppressionOwner) -> Result<OwnerResult, Errno> {
        restore_rcu_setting(owner)?;
        release_suppression(owner)
    }

    fn cleanup_temporary(&mut self, owner: SuppressionOwner) {
        let _ = restore_rcu_setting(owner);
    }

    fn failure(&mut self, owner: SuppressionOwner, detail: &[u8]) {
        let runtime = Runtime::new(self.runtime.ops, self.runtime.report_only())
            .with_restore_owner(self.suppression(), owner);
        runtime.inherit_async_output(self.runtime);
        runtime.set_generation(owner.time_generation);
        runtime.repair_failure(ViolationCode::RepairSuppression, detail);
    }
}
