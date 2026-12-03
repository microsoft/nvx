//! Explicit, bounded V7 barriers on the real daemon and API paths, never boot-token options.

use super::*;
use crate::guest::time::system::{
    PreparationToken, PrivilegedOps, RealOps, SUPPRESSION, SuppressionOwner,
};
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

/// Explicit opt-in created only by the test command.
const ENABLED: &CStr = c"/run/nvx/time-test-suppression.enabled";
/// Most recent opted-in preparation's owner and timing evidence.
const PREPARATION: &CStr = c"/run/nvx/time-test-preparation";
/// Atomic replacement of preparation evidence.
const PREPARATION_TEMP: &CStr = c"/run/nvx/time-test-preparation.tmp";
/// Maximum test hold or wait; ordinary capture never takes this delay.
const MAX_HOLD_MS: u64 = 10_000;
/// Actual restore readiness/acknowledgement point before deferred handoff.
const READY: &CStr = c"/run/nvx/time-test-ready";
/// Actual completed detector release, sampled after record unlink.
const RELEASE: &CStr = c"/run/nvx/time-test-release";
/// The real bounded-grace waiter forked by synchronous repair.
const GRACE: &CStr = c"/run/nvx/time-test-grace";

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
            for suffix in ["hit", "done", "released"] {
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
            let path = point.path("released");
            let file = sys::CreatedFile::create(&path, false, system::PRIVATE_FILE_MODE)
                .map_err(failed)?;
            file.write_all(
                format!(
                    "point={} requested_ns={}\n",
                    point.name(),
                    clock_ns(sys::Clock::Monotonic)
                )
                .as_bytes(),
            )
            .map_err(failed)?;
            file.keep().map_err(failed)?;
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
            for suffix in ["arm", "hit", "done", "released"] {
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
    let hit_text = format!(
        "point={} owner={owner} actor_pid={} monotonic_ns={start} frozen={}\n",
        point.name(),
        sys::current_process().raw(),
        frozen(),
    );
    let hit = point.path("hit");
    let Ok(file) = sys::CreatedFile::create(&hit, false, system::PRIVATE_FILE_MODE) else {
        return;
    };
    let _ = file.write_all(hit_text.as_bytes());
    let _ = file.keep();
    console_trace("barrier-hit", &hit_text);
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
        let end = clock_ns(sys::Clock::Monotonic);
        let text = format!(
            "point={} owner={owner} actor_pid={} outcome={outcome} done_ns={end} elapsed_us={}\n",
            point.name(),
            sys::current_process().raw(),
            end.wrapping_sub(start) / super::super::NSEC_PER_USEC,
        );
        let _ = file.write_all(text.as_bytes());
        let _ = file.keep();
        console_trace("barrier-done", &text);
    }
}

/// Records actual API latency only after the test interface explicitly enabled evidence.
pub(crate) fn record_preparation(token: PreparationToken, start_ns: i64, cpu_us: i64) {
    if sys::path_exists(ENABLED) {
        let end = clock_ns(sys::Clock::Monotonic);
        let ready = sys::read_file(READY).unwrap_or_default();
        let ready = String::from_utf8_lossy(&ready);
        let fields: Vec<_> = ready.split_whitespace().collect();
        let value = |key| fields.iter().find_map(|field| field.strip_prefix(key));
        let ready_owner = value("owner=")
            .and_then(SuppressionOwner::parse)
            .filter(|owner| owner.time_generation == token.owner.time_generation);
        let ready_ns = ready_owner
            .and_then(|_| value("monotonic_ns="))
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let acknowledged = ready_owner
            .and_then(|_| value("acknowledged="))
            .unwrap_or("0");
        let text = format!(
            "owner={token} actor_pid={} adopted={} start_ns={start_ns} finished_ns={end} elapsed_us={} cpu_us={cpu_us} ready_ns={ready_ns} acknowledged={acknowledged} ready_to_start_us={}\n",
            sys::current_process().raw(),
            u8::from(token.superseded.is_some()),
            end.wrapping_sub(start_ns) / super::super::NSEC_PER_USEC,
            if ready_ns == 0 {
                -1
            } else {
                start_ns.wrapping_sub(ready_ns) / super::super::NSEC_PER_USEC
            },
        );
        let _ = system::replace_private_file(PREPARATION, PREPARATION_TEMP, text.as_bytes());
        console_trace("preparation", &text);
    }
}

/// Reads the real workload freezer state without depending on which fixture owns the cgroup.
fn frozen() -> String {
    let read = |bytes: Vec<u8>| {
        String::from_utf8_lossy(&bytes)
            .lines()
            .find_map(|line| line.strip_prefix("frozen ").map(str::to_owned))
    };
    for path in [
        c"/sys/fs/cgroup/nvx-workload/cgroup.events",
        c"/sys/fs/cgroup/container/cgroup.events",
    ] {
        if let Ok(bytes) = sys::read_file(path)
            && let Some(value) = read(bytes)
        {
            return value;
        }
    }
    // Rooted PID 1 owns a detached cgroup mount. Inspect only its own known event
    // descriptors; opening unrelated pipe descriptors could block this test observation.
    if let Ok(entries) = fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            if target.contains("nvx-workload")
                && (target.ends_with("/cgroup.events")
                    || target.ends_with("/cgroup.events (deleted)"))
                && let Ok(bytes) = fs::read(entry.path())
                && let Some(value) = read(bytes)
            {
                return value;
            }
        }
    }
    "absent".to_owned()
}

/// Keeps opt-in evidence off command stdout, which carries opaque preparation tokens.
fn console_trace(kind: &str, text: &str) {
    RealOps.write_console(
        b"\n",
        format!("NVX-TIME-SUPPRESSION {kind} {text}").as_bytes(),
        None,
    );
}

/// Persists and prints opt-in evidence from a real protocol point.
fn point(path: &CStr, kind: &str, text: String) {
    if sys::path_exists(ENABLED) {
        if let Ok(temporary) = CString::new([path.to_bytes(), b".tmp"].concat()) {
            let _ = system::replace_private_file(path, &temporary, text.as_bytes());
        }
        console_trace(kind, &text);
    }
}

/// Samples the actual readiness point, distinguishing an acknowledgement from an ungated finish.
pub(crate) fn record_ready(owner: SuppressionOwner, acknowledged: bool) {
    if !sys::path_exists(ENABLED) {
        return;
    }
    point(
        READY,
        "ready",
        format!(
            "owner={owner} actor_pid={} acknowledged={} monotonic_ns={}\n",
            sys::current_process().raw(),
            u8::from(acknowledged),
            clock_ns(sys::Clock::Monotonic),
        ),
    );
}

/// Samples release only after the actual detector writes and suppression-record unlink.
pub(crate) fn record_release(owner: SuppressionOwner) {
    if !sys::path_exists(ENABLED) {
        return;
    }
    point(
        RELEASE,
        "release",
        format!(
            "owner={owner} actor_pid={} monotonic_ns={} record_present={} frozen={}\n",
            sys::current_process().raw(),
            clock_ns(sys::Clock::Monotonic),
            u8::from(sys::path_exists(c"/run/nvx/time-suppression")),
            frozen(),
        ),
    );
}

/// Records the real grace waiter process rather than a host VM-worker PID.
pub(crate) fn record_grace(owner: SuppressionOwner, process: sys::ProcessId) {
    if !sys::path_exists(ENABLED) {
        return;
    }
    point(
        GRACE,
        "grace",
        format!(
            "owner={owner} actor_pid={} waiter_pid={} monotonic_ns={}\n",
            sys::current_process().raw(),
            process.raw(),
            clock_ns(sys::Clock::Monotonic),
        ),
    );
}

/// Returns a blocked FLOCK writer on the exact filesystem device and inode.
fn lock_waiters(text: &str, device: u64, inode: u64) -> Vec<u32> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if !fields.contains(&"->") {
                return None;
            }
            let index = fields.iter().position(|field| *field == "FLOCK")?;
            if fields.get(index + 2)? != &"WRITE" {
                return None;
            }
            let parts: Vec<_> = fields.get(index + 4)?.split(':').collect();
            if parts.len() != 3
                || u64::from_str_radix(parts[0], 16).ok()? != nix::sys::stat::major(device)
                || u64::from_str_radix(parts[1], 16).ok()? != nix::sys::stat::minor(device)
                || parts[2].parse::<u64>().ok()? != inode
            {
                return None;
            }
            fields.get(index + 3)?.parse().ok()
        })
        .collect()
}

/// Waits for kernel evidence that pre-capture is actually blocked on the suppression lock.
pub(super) fn waiter(arguments: &[&[u8]], out: &mut dyn Write) -> Result<(), CommandError> {
    let [timeout] = arguments else {
        return Err(CommandError::Usage);
    };
    let timeout = parse_u64(timeout)
        .filter(|value| (1..=MAX_HOLD_MS).contains(value))
        .ok_or(CommandError::Usage)?;
    let metadata =
        fs::metadata("/run/nvx/time-suppression.lock").map_err(|_| CommandError::Operation)?;
    let deadline = Instant::now() + Duration::from_millis(timeout);
    while Instant::now() < deadline {
        let text = fs::read_to_string("/proc/locks").map_err(|_| CommandError::Operation)?;
        for pid in lock_waiters(&text, metadata.dev(), metadata.ino()) {
            let Ok(command) = fs::read(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            if !command
                .split(|byte| *byte == 0)
                .any(|argument| argument == b"pre-capture")
            {
                continue;
            }
            let _ = writeln!(
                out,
                "NVX-TIME-FLOCK-WAITER pid={pid} inode={} device_major={} device_minor={} observed_ns={}",
                metadata.ino(),
                nix::sys::stat::major(metadata.dev()),
                nix::sys::stat::minor(metadata.dev()),
                clock_ns(sys::Clock::Monotonic)
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err(CommandError::Operation)
}

/// Emits actual detector/record/status values at a named guest observation point.
pub(super) fn observe(arguments: &[&[u8]], out: &mut dyn Write) -> Result<(), CommandError> {
    let [name] = arguments else {
        return Err(CommandError::Usage);
    };
    if name.is_empty()
        || name.len() > 32
        || !name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    {
        return Err(CommandError::Usage);
    }
    let value = |path| match sys::read_number::<i64>(path) {
        Ok(value) => Ok(value.to_string()),
        Err(Errno::ENOENT) => Ok("absent".to_owned()),
        Err(_) => Err(CommandError::Operation),
    };
    let state = system::state_load().map_err(|_| CommandError::Operation)?;
    let _ = writeln!(
        out,
        "NVX-TIME-SUPPRESSION-OBS name={} monotonic_ns={} record_present={} rcu={} watchdog={} hung_task={} generation={} restore_status={} capture_generation={} frozen={}",
        String::from_utf8_lossy(name),
        clock_ns(sys::Clock::Monotonic),
        u8::from(sys::path_exists(c"/run/nvx/time-suppression")),
        value(sys::kernel::RCU_STALL_SUPPRESS)?,
        value(sys::kernel::SOFT_WATCHDOG)?,
        value(sys::kernel::HUNG_TASK_TIMEOUT)?,
        state.generation,
        state
            .check(Phase::Restore)
            .and_then(|check| check.status)
            .map_or("none".to_owned(), |status| status.to_string()),
        state
            .check(Phase::Capture)
            .map_or(0, |check| check.generation),
        frozen()
    );
    Ok(())
}

/// Inspects owners and actual detector values without waiting for pending restore checks.
pub(super) fn state(out: &mut dyn Write) -> Result<(), CommandError> {
    for (name, path) in [
        ("suppression", c"/run/nvx/time-suppression"),
        ("preparation", PREPARATION),
        ("ready", READY),
        ("release", RELEASE),
        ("grace", GRACE),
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

#[cfg(test)]
mod tests;
