//! Opt-in per-thread durability receipts. No paths, credentials or artifact bodies are recorded.

use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::time::Instant;

use serde::Serialize;

#[derive(Debug, Serialize)]
/// One observed sync syscall, including failures, grouped independently of pathname identity.
pub(in crate::host) struct SyncSample {
    /// The caller's durability phase, not a persisted transaction phase.
    pub(in crate::host) phase: &'static str,
    /// File versus directory durability.
    pub(in crate::host) kind: &'static str,
    /// Elapsed syscall time, not an end-to-end restore latency.
    pub(in crate::host) nanos: u128,
    /// Whether the sync reported success.
    pub(in crate::host) success: bool,
}

thread_local! {
    static TRACE: RefCell<Option<(&'static str, Vec<SyncSample>)>> = const { RefCell::new(None) };
}

/// Only an internal diagnostic caller enables recording; ordinary launches allocate no trace.
#[allow(
    dead_code,
    reason = "internal consuming-driver and later benchmark diagnostics"
)]
pub(in crate::host) struct SyncTrace(std::marker::PhantomData<std::rc::Rc<()>>);

#[allow(
    dead_code,
    reason = "internal consuming-driver and later benchmark diagnostics"
)]
impl SyncTrace {
    /// Starts recording on this thread; nested recordings are refused.
    pub(in crate::host) fn start() -> Self {
        TRACE.with(|trace| {
            assert!(trace.borrow().is_none(), "durability traces cannot nest");
            *trace.borrow_mut() = Some(("bootstrap", Vec::new()));
        });
        Self(std::marker::PhantomData)
    }

    /// Stops recording and transfers the operation samples to the diagnostic caller.
    pub(in crate::host) fn finish(self) -> Vec<SyncSample> {
        TRACE.with(|trace| {
            trace
                .borrow_mut()
                .take()
                .expect("active durability trace")
                .1
        })
    }
}

impl Drop for SyncTrace {
    fn drop(&mut self) {
        TRACE.with(|trace| *trace.borrow_mut() = None);
    }
}

#[allow(dead_code, reason = "consuming phases are currently Linux/CLI-only")]
/// Labels future samples without performing I/O or recording paths.
pub(in crate::host) fn phase(name: &'static str) {
    TRACE.with(|trace| {
        if let Some((phase, _)) = &mut *trace.borrow_mut() {
            *phase = name;
        }
    });
}

/// Performs exactly one existing sync, optionally recording its duration.
pub(in crate::host) fn sync(file: &File, kind: &'static str) -> io::Result<()> {
    #[cfg(test)]
    tests::before_sync(kind)?;
    if TRACE.with(|trace| trace.borrow().is_none()) {
        return file.sync_all();
    }

    let start = Instant::now();
    let result = file.sync_all();
    TRACE.with(|trace| {
        if let Some((phase, samples)) = &mut *trace.borrow_mut() {
            samples.push(SyncSample {
                phase,
                kind,
                nanos: start.elapsed().as_nanos(),
                success: result.is_ok(),
            });
        }
    });
    result
}

#[cfg(test)]
pub(in crate::host) mod tests;
