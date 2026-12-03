//! Explicit, bounded V7 barriers on the real daemon and API paths, never boot-token options.

use super::*;
use crate::guest::time::system::{PreparationToken, SUPPRESSION, SuppressionOwner};
use std::time::{Duration, Instant};

/// Explicit opt-in created only by the test command.
const ENABLED: &CStr = c"/run/nvx/time-test-suppression.enabled";
/// Most recent opted-in preparation's owner and timing evidence.
const PREPARATION: &CStr = c"/run/nvx/time-test-preparation";
/// Atomic replacement of preparation evidence.
const PREPARATION_TEMP: &CStr = c"/run/nvx/time-test-preparation.tmp";
/// Maximum test hold or wait; ordinary capture never takes this delay.
const MAX_HOLD_MS: u64 = 10_000;

/// Real step-7 points at which an explicitly armed one-shot barrier may hold.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarrierPoint {
    /// The daemon has observed queued work, before any worker claim.
    Queued,
    /// The claimed worker entered, before its restore checks and grace work.
    WorkerEntered,
    /// The releaser holds the suppression lock, before its first detector write.
    ReleaseLockHeld,
}

impl BarrierPoint {
    /// Restricts test commands to the three fixed points, never an arbitrary path.
    fn parse(name: &[u8]) -> Option<Self> {
        match name {
            b"queued" => Some(Self::Queued),
            b"worker-entered" => Some(Self::WorkerEntered),
            b"release-lock-held" => Some(Self::ReleaseLockHeld),
            _ => None,
        }
    }

    /// Returns the stable command and evidence name.
    fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::WorkerEntered => "worker-entered",
            Self::ReleaseLockHeld => "release-lock-held",
        }
    }

    /// Builds a private path from fixed point/suffix names.
    fn path(self, suffix: &str) -> CString {
        CString::new(format!("/run/nvx/time-test-{}.{}", self.name(), suffix))
            .expect("static barrier names contain no NUL")
    }
}

/// Arms, releases, waits for, or inspects a bounded barrier through `nvx-time test` only.
pub(super) fn command(arguments: &[&[u8]], out: &mut dyn Write) -> Result<(), CommandError> {
    let [operation, point, rest @ ..] = arguments else {
        return Err(CommandError::Usage);
    };
    let point = BarrierPoint::parse(point).ok_or(CommandError::Usage)?;
    let failed = |_| CommandError::Operation;
    match (*operation, rest) {
        (b"arm", [timeout]) => {
            let timeout = parse_u64(timeout)
                .filter(|value| (1..=MAX_HOLD_MS).contains(value))
                .ok_or(CommandError::Usage)?;
            system::make_runtime_directories();
            if sys::path_exists(&point.path("hold")) || sys::path_exists(&point.path("arm")) {
                return Err(CommandError::Operation);
            }
            for suffix in ["hit", "done"] {
                let _ = sys::unlink(&point.path(suffix));
            }
            let enabled = sys::CreatedFile::create(ENABLED, false, system::PRIVATE_FILE_MODE)
                .map_err(failed)?;
            enabled.keep().map_err(failed)?;
            let path = point.path("arm");
            let arm =
                sys::CreatedFile::create(&path, true, system::PRIVATE_FILE_MODE).map_err(failed)?;
            arm.write_all(format!("{timeout}\n").as_bytes())
                .map_err(failed)?;
            arm.keep().map_err(failed)?;
            let _ = writeln!(out, "armed={} timeout_ms={timeout}", point.name());
            Ok(())
        }
        (b"release", []) => {
            match sys::unlink(&point.path("hold")) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(_) => return Err(CommandError::Operation),
            }
            Ok(())
        }
        (b"wait", []) => {
            let deadline = Instant::now() + Duration::from_millis(MAX_HOLD_MS);
            while Instant::now() < deadline {
                if let Ok(text) = sys::read_file(&point.path("hit"))
                    && !text.is_empty()
                {
                    let _ = out.write_all(&text);
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(CommandError::Operation)
        }
        (b"status", []) => {
            for suffix in ["arm", "hit", "done"] {
                if let Ok(text) = sys::read_file(&point.path(suffix)) {
                    let _ = write!(out, "{suffix}=");
                    let _ = out.write_all(&text);
                }
            }
            Ok(())
        }
        _ => Err(CommandError::Usage),
    }
}

/// Consumes one arm on the real path; supersession automatically retires non-lock-held barriers.
pub(crate) fn snapshot_barrier(point: BarrierPoint, owner: SuppressionOwner) {
    if !sys::path_exists(ENABLED) {
        return;
    }
    let arm = point.path("arm");
    let Ok(bytes) = sys::read_file(&arm) else {
        return;
    };
    let Some(timeout) = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| parse_u64(text.trim_end().as_bytes()))
        .filter(|value| (1..=MAX_HOLD_MS).contains(value))
    else {
        return;
    };
    if sys::unlink(&arm).is_err() {
        return;
    }
    let hold = point.path("hold");
    let Ok(file) = sys::CreatedFile::create(&hold, true, system::PRIVATE_FILE_MODE) else {
        return;
    };
    if file.keep().is_err() {
        return;
    }
    let start = clock_ns(sys::Clock::Monotonic);
    let hit = point.path("hit");
    let Ok(file) = sys::CreatedFile::create(&hit, false, system::PRIVATE_FILE_MODE) else {
        return;
    };
    let _ = file.write_all(
        format!(
            "point={} owner={owner} monotonic_ns={start}\n",
            point.name()
        )
        .as_bytes(),
    );
    let _ = file.keep();
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let outcome = loop {
        if !sys::path_exists(&hold) {
            break "released";
        }
        if point != BarrierPoint::ReleaseLockHeld
            && !matches!(
                SUPPRESSION.lock_if_owner(owner, false, None),
                Ok(system::OwnerResult::Current(_))
            )
        {
            break "superseded";
        }
        if Instant::now() >= deadline {
            break "timeout";
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let _ = sys::unlink(&hold);
    let done = point.path("done");
    if let Ok(file) = sys::CreatedFile::create(&done, false, system::PRIVATE_FILE_MODE) {
        let _ = file.write_all(
            format!(
                "point={} owner={owner} outcome={outcome} elapsed_us={}\n",
                point.name(),
                clock_ns(sys::Clock::Monotonic).wrapping_sub(start) / super::super::NSEC_PER_USEC,
            )
            .as_bytes(),
        );
        let _ = file.keep();
    }
}

/// Records actual API latency only after the test interface explicitly enabled evidence.
pub(crate) fn record_preparation(token: PreparationToken, elapsed_us: i64, cpu_us: i64) {
    if sys::path_exists(ENABLED) {
        let _ = system::replace_private_file(
            PREPARATION,
            PREPARATION_TEMP,
            format!(
                "owner={token} adopted={} elapsed_us={elapsed_us} cpu_us={cpu_us}\n",
                u8::from(token.superseded.is_some())
            )
            .as_bytes(),
        );
    }
}

/// Inspects owners and actual detector values without waiting for pending restore checks.
pub(super) fn state(out: &mut dyn Write) -> Result<(), CommandError> {
    for (name, path) in [
        ("suppression", c"/run/nvx/time-suppression"),
        ("preparation", PREPARATION),
    ] {
        let _ = writeln!(out, "{name}-begin");
        match sys::read_file(path) {
            Ok(text) => {
                let _ = out.write_all(&text);
            }
            Err(Errno::ENOENT) => {
                let _ = writeln!(out, "absent");
            }
            Err(_) => return Err(CommandError::Operation),
        }
        let _ = writeln!(out, "{name}-end");
    }
    for (name, path) in [
        ("rcu", sys::kernel::RCU_STALL_SUPPRESS),
        ("watchdog", sys::kernel::SOFT_WATCHDOG),
        ("hung_task", sys::kernel::HUNG_TASK_TIMEOUT),
        ("rcu_normal", sys::kernel::RCU_NORMAL),
    ] {
        match sys::read_number::<i64>(path) {
            Ok(value) => {
                let _ = writeln!(out, "{name}={value}");
            }
            Err(Errno::ENOENT) => {
                let _ = writeln!(out, "{name}=absent");
            }
            Err(_) => return Err(CommandError::Operation),
        }
    }
    let state = system::state_load().map_err(|_| CommandError::Operation)?;
    let _ = out.write_all(state.status_markers(false).as_bytes());
    Ok(())
}
