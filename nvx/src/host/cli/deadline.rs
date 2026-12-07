//! Deadlines with Python's float seconds, as `nvx.py` computes them with `time.monotonic()`.

use std::thread;
use std::time::{Duration, Instant};

use super::{Result, check_interrupt};

/// The longest that a wait sleeps between checks for Ctrl-C and for the condition it awaits.
pub(super) const RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// How far ahead [`Deadline::instant`] puts a deadline that never passes: a century of 365-day
/// years, far longer than any `nvx` process runs, so a wait until then never ends for its
/// deadline. It is also far inside the range of an [`Instant`] on the hosts that nvx supports,
/// so adding it to the current time does not overflow into the fallback that would end the wait
/// at once.
const UNBOUNDED_SPAN: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// A point in time `timeout` seconds after it was taken, or none when that is beyond what an
/// [`Instant`] holds, which then never passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Deadline(Option<Instant>);

impl Deadline {
    #[cfg(target_os = "linux")]
    pub(super) fn at(instant: Instant) -> Self {
        Self(Some(instant))
    }

    /// Returns the deadline `seconds` from now: `time.monotonic() + seconds`.
    pub(super) fn after(seconds: f64) -> Self {
        Self(
            Duration::try_from_secs_f64(seconds)
                .ok()
                .and_then(|duration| Instant::now().checked_add(duration)),
        )
    }

    /// Returns the time left, which is zero once the deadline has passed, or `None` if the
    /// deadline never passes.
    pub(super) fn remaining(self) -> Option<Duration> {
        self.0
            .map(|instant| instant.saturating_duration_since(Instant::now()))
    }

    /// Returns how long one step of a wait that the deadline bounds may take: the time left, at
    /// most `interval`, or `interval` if the deadline never passes.
    pub(super) fn slice(self, interval: Duration) -> Duration {
        slice_of(self.remaining(), interval)
    }

    /// Returns when one step of a wait that the deadline bounds ends, for a wait that takes an
    /// [`Instant`]: the deadline's [`instant`](Self::instant), or `interval` from now if that
    /// comes first. An `interval` beyond what an [`Instant`] holds ends the step at the deadline.
    pub(super) fn slice_end(self, interval: Duration) -> Instant {
        let deadline = self.instant();
        Instant::now()
            .checked_add(interval)
            .map_or(deadline, |end| end.min(deadline))
    }

    /// Returns whether the deadline has passed: `time.monotonic() >= deadline`.
    pub(super) fn passed(self) -> bool {
        self.0.is_some_and(|instant| Instant::now() >= instant)
    }

    /// Returns the deadline as an [`Instant`], which for a deadline that never passes is
    /// [`UNBOUNDED_SPAN`] away.
    pub(super) fn instant(self) -> Instant {
        self.0.unwrap_or_else(|| {
            let now = Instant::now();
            now.checked_add(UNBOUNDED_SPAN).unwrap_or(now)
        })
    }

    /// Waits for the next retry of a step that the deadline bounds, as `_pause` does: returns
    /// `false` at once if the deadline has passed, and otherwise sleeps for `interval` or the
    /// time left, whichever is shorter, and returns whether time is left. Fails if Ctrl-C
    /// arrives.
    pub(super) fn pause(self, interval: Duration) -> Result<bool> {
        let remaining = self.remaining();
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return Ok(false);
        }
        sleep(slice_of(remaining, interval))?;
        Ok(!self.passed())
    }
}

/// Returns [`Deadline::slice`] for the time `remaining`, as [`Deadline::remaining`] read it, so
/// that a caller that has read it already measures the slice from the same instant.
fn slice_of(remaining: Option<Duration>, interval: Duration) -> Duration {
    remaining.map_or(interval, |remaining| remaining.min(interval))
}

/// Sleeps for `duration`, as `time.sleep` does, failing if Ctrl-C arrives meanwhile.
pub(super) fn sleep(duration: Duration) -> Result {
    let end = Instant::now().checked_add(duration);
    loop {
        check_interrupt()?;
        let left = end.map_or(RETRY_INTERVAL, |end| {
            end.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(RETRY_INTERVAL));
    }
}

#[cfg(test)]
mod tests;
