use super::*;

thread_local! {
    static FAILURE: RefCell<Option<(&'static str, &'static str, usize)>> = const { RefCell::new(None) };
}

#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) struct FailSync {
    _trace: SyncTrace,
}

#[cfg(all(feature = "cli", target_os = "linux"))]
impl FailSync {
    pub(in crate::host) fn at(phase: &'static str, ordinal: usize) -> Self {
        Self::operation(phase, "sync", ordinal)
    }

    pub(in crate::host) fn operation(
        phase: &'static str,
        operation: &'static str,
        ordinal: usize,
    ) -> Self {
        let trace = SyncTrace::start();
        FAILURE.with(|failure| *failure.borrow_mut() = Some((phase, operation, ordinal)));
        Self { _trace: trace }
    }
}

#[cfg(all(feature = "cli", target_os = "linux"))]
impl Drop for FailSync {
    fn drop(&mut self) {
        FAILURE.with(|failure| *failure.borrow_mut() = None);
    }
}

pub(in crate::host) fn before_sync(_: &'static str) -> io::Result<()> {
    before_operation("sync")
}

pub(in crate::host) fn before_operation(operation: &'static str) -> io::Result<()> {
    let phase = TRACE.with(|trace| trace.borrow().as_ref().map(|trace| trace.0));
    FAILURE.with(|failure| {
        let mut failure = failure.borrow_mut();
        let Some((wanted, action, remaining)) = &mut *failure else {
            return Ok(());
        };
        if (*wanted != "*" && Some(*wanted) != phase) || *action != operation {
            return Ok(());
        }
        *remaining -= 1;
        if *remaining == 0 {
            *failure = None;
            Err(io::Error::from_raw_os_error(5))
        } else {
            Ok(())
        }
    })
}
