use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use super::*;
use crate::guest::init::{Exec, ExecRequest, StartFailure};
use crate::guest::managed_agent::cgroup::ExecutionCgroup;
use crate::protocol::exec::ResourceLimits;

const RUNNING: u8 = 0;
const OOM: u8 = 1;
const EMPTY: u8 = 2;

struct TestLeaf {
    directory: std::fs::File,
    phase: Arc<AtomicU8>,
}

impl ExecutionCgroup for TestLeaf {
    fn directory(&self) -> Result<FileDescriptor, Errno> {
        let file = self
            .directory
            .try_clone()
            .map_err(|error| sys::errno_of(&error))?;
        Ok(FileDescriptor::from_owned(file.into()))
    }

    fn oom_killed(&self) -> Result<bool, Errno> {
        Ok(self.phase.load(Ordering::Acquire) != RUNNING)
    }

    fn kill(&self) -> Result<(), Errno> {
        assert_eq!(self.phase.load(Ordering::Acquire), OOM);
        Ok(())
    }

    fn remove_if_empty(&mut self) -> Result<bool, Errno> {
        Ok(self.phase.load(Ordering::Acquire) == EMPTY)
    }
}

#[test]
fn oom_retires_open_pipes_without_blocking_control_or_reusing_a_busy_leaf() -> TestResult {
    if super::super::super::tests::isolate_process_test(
        "NVX_DISPATCH_DRAINING_CGROUP",
        "guest::managed_agent::dispatch::tests::retirement::oom_retires_open_pipes_without_blocking_control_or_reusing_a_busy_leaf",
    ) {
        return Ok(());
    }
    let _process = super::super::super::tests::PROCESS_TEST_LOCK.lock()?;
    fn start(mut request: ExecRequest) -> Result<Exec, StartFailure> {
        // The test directory stands in for atomic kernel placement. The child
        // and its input/output pipes are real.
        drop(request.cgroup.take());
        Exec::start_simulated(request, None)
    }
    for stop_while_populated in [false, true] {
        let (temporary, mut system) = TestSystem::with_direct();
        let phase = Arc::new(AtomicU8::new(RUNNING));
        system.cgroup = Some(Box::new(TestLeaf {
            directory: std::fs::File::open(temporary.path())?,
            phase: Arc::clone(&phase),
        }));
        system.direct_starter = Some(start);
        let mut harness = Harness::with_system(system, 0);
        harness
            .host
            .set_read_timeout(Some(Duration::from_secs(10)))?;
        let payload = encode_exec_payload(&Workload {
            argv: ["/bin/sh", "-c", "printf ready; exec cat"]
                .map(str::to_owned)
                .into(),
            timeout_ms: 0,
            cwd: None,
            environment: WorkloadEnvironment::Default,
            isolate: false,
            limits: ResourceLimits {
                memory_max: std::num::NonZeroU64::new(8192),
                pids_max: None,
            },
        })?;
        harness.send(41, APP_EXEC, &payload);
        assert_eq!(
            harness.next_response(),
            response(APP_STDOUT, 41, 0, b"ready")
        );
        phase.store(OOM, Ordering::Release);
        assert_eq!(
            harness.next_response(),
            response(APP_EXIT, 41, 137, b"out-of-memory")
        );
        assert_eq!(harness.request(APP_PING, &[]).kind, APP_READY);
        let next = exec_payload(None);
        assert_eq!(harness.request(APP_EXEC, &next).kind, APP_BUSY);
        if !stop_while_populated {
            phase.store(EMPTY, Ordering::Release);
            assert_eq!(harness.request(APP_PING, &[]).kind, APP_READY);
            assert_eq!(
                harness.request(APP_EXEC, &next),
                response(APP_EXIT, 42, 0, b"exit")
            );
        }
        assert!(harness.stop().diagnostics.is_empty());
    }
    Ok(())
}
