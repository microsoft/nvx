//! Only an accepted request in this observing command can create a sealed publication proof.

use std::fs::{File, OpenOptions};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

use super::{CapturePlan, RetiringProducer, capture_monotonic_ns};
use crate::host::cli::deadline::RETRY_INTERVAL;
use crate::host::cli::store::{LockedState, StateFile};
use crate::host::config::DiskCapture;
use crate::host::platform;
use crate::host::process::{ExitHandle, Process};
use crate::host::report::{PendingCapture, UpperIdentity, pending_capture};
use crate::host::session::{CaptureResponse, ControlSession, SessionError};
use crate::host::snapshot::{
    CaptureContext, OPENVMM_DIR, WORKLOAD_CAPTURE_DIR, WORKLOAD_OUTPUT_DIR,
};
use crate::host::vm::VmDir;
use crate::protocol::CaptureMode;
use crate::{Error, Result};

/// Ephemeral proof of this command's accepted request, never an exit or recovery permit.
#[derive(Debug)]
pub(in crate::host) struct SealedCapture {
    state: PathBuf,
    state_identity: (u64, u64),
    context: CaptureContext,
    report: PendingCapture,
    _raw_pin: File,
    _upper_pins: Vec<File>,
}

impl SealedCapture {
    pub(in crate::host) fn check(&self, dir: &VmDir, context: &CaptureContext) -> Result<()> {
        if dir.path() != self.state
            || context != &self.context
            || platform::file_identity(dir.path()).map_err(owned_error)? != self.state_identity
        {
            return Err(Error::io(
                "the sealed capture belongs to another launch or STATE",
            ));
        }
        let raw = dir.path().join(WORKLOAD_CAPTURE_DIR);
        let raw = if raw.try_exists().map_err(owned_error)? {
            raw
        } else {
            dir.path().join(WORKLOAD_OUTPUT_DIR).join(OPENVMM_DIR)
        };
        check_raw(&raw, &self.report)?;
        if platform::opened_file_identity(&self._raw_pin).map_err(owned_error)?
            != self.report.raw_directory.pair()
        {
            return Err(Error::io("the pinned sealed directory changed"));
        }
        Ok(())
    }

    pub(in crate::host::cli) fn check_state(&self, state: &LockedState) -> Result<()> {
        let plan = state
            .capture_plan()?
            .ok_or_else(|| Error::io("capture plan is missing"))?;
        self.check(&VmDir::open(state.dir())?, &plan.context)?;
        if state.retiring_producer().map_err(cli_error)?.as_ref() != Some(&self.retiring()) {
            return Err(Error::io("the sealed capture's producer binding changed"));
        }
        Ok(())
    }

    pub(in crate::host::cli) fn upper(&self, name: &str) -> Option<&UpperIdentity> {
        self.report.uppers.get(name)
    }

    pub(in crate::host::cli) fn retiring(&self) -> RetiringProducer {
        let DiskCapture::Live { artifact_id, .. } = self.context.capture.disks else {
            unreachable!("a sealed workload capture is live");
        };
        RetiringProducer {
            process: self.report.producer.clone(),
            artifact_id,
            a_raw_mono_ns: self.report.a_raw_mono_ns,
        }
    }

    pub(in crate::host) fn producer_hint(&self) -> serde_json::Value {
        serde_json::json!({"state_dir": self.state, "process": self.report.producer})
    }
}

/// Registered before guest contact; a pre-existing report can only trigger retirement.
pub(in crate::host::cli) struct CaptureObservation<'a> {
    state: &'a LockedState,
    process: &'a Process,
    plan: CapturePlan,
    watcher: Option<Inotify>,
    exit: Option<ExitHandle>,
    send_time: Option<u64>,
    accepted: bool,
}

impl<'a> CaptureObservation<'a> {
    pub(in crate::host::cli) fn new(state: &'a LockedState, process: &'a Process) -> Result<Self> {
        require_no_report(state)?;
        let watcher = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)
            .and_then(|watcher| {
                watcher.add_watch(
                    state.dir(),
                    AddWatchFlags::IN_MOVED_TO
                        | AddWatchFlags::IN_CLOSE_WRITE
                        | AddWatchFlags::IN_DELETE_SELF
                        | AddWatchFlags::IN_MOVE_SELF,
                )?;
                Ok(watcher)
            })
            .ok();
        require_no_report(state)?;
        let plan = state
            .capture_plan()?
            .ok_or_else(|| Error::io("capture plan is missing"))?;
        Ok(Self {
            state,
            process,
            plan,
            watcher,
            exit: process.exit_handle().ok().flatten(),
            send_time: None,
            accepted: false,
        })
    }

    pub(in crate::host::cli) fn request(
        &mut self,
        session: &mut ControlSession,
        until: Instant,
    ) -> std::result::Result<CaptureResponse, SessionError> {
        let response = session.capture_response_on_send(CaptureMode::Workload, until, || {
            require_no_report(self.state)
                .map_err(|error| SessionError::Protocol(error.to_string()))?;
            self.send_time = Some(
                capture_monotonic_ns()
                    .map_err(|error| SessionError::Io(std::io::Error::other(error.to_string())))?,
            );
            Ok(())
        })?;
        self.accepted = matches!(response, CaptureResponse::Accepted(_));
        Ok(response)
    }

    pub(in crate::host::cli) fn pending(&self) -> Result<Option<SealedCapture>> {
        if !self.accepted || self.exit.is_none() {
            return Ok(None);
        }
        let Some(bytes) = super::super::files::read(self.state, StateFile::Outcome)? else {
            return Ok(None);
        };
        if bytes.len() > 4096 {
            return Err(Error::io("sealed capture report exceeds its bound"));
        }
        let value = serde_json::from_slice(&bytes)
            .map_err(|error| Error::io("sealed capture report is malformed").with_source(error))?;
        let Some(report) = pending_capture(&value)? else {
            return Ok(None);
        };
        let retiring = self
            .state
            .retiring_producer()
            .map_err(cli_error)?
            .ok_or_else(|| Error::io("the sealed producer cannot be validated"))?;
        if !retiring.follows_request(
            self.send_time
                .expect("only an accepted sent request adopts a report"),
        ) {
            return Err(Error::exited(
                "an older capture report cannot finish this request",
            ));
        }
        if retiring.process != *self.process.reference()
            || report.producer != retiring.process
            || retiring.a_raw_mono_ns != report.a_raw_mono_ns
        {
            return Err(Error::io("the sealed report belongs to another producer"));
        }
        let current = self
            .state
            .capture_plan()?
            .ok_or_else(|| Error::io("capture plan is missing"))?;
        if current
            .publication
            .as_ref()
            .and_then(|publication| publication.owned.as_ref())
            .is_some_and(|owned| owned.abandoned)
        {
            return Err(Error::exited(
                "an abandoned capture cannot adopt a sealed report",
            ));
        }
        if current.context != self.plan.context || current.process != self.plan.process {
            return Err(Error::io("the capture launch changed while observing"));
        }
        if !self.process.has_exited().map_err(owned_error)? {
            let saved = self
                .state
                .runtime()?
                .ok_or_else(|| Error::io("capture runtime is missing"))?;
            match current.check_held_producer(self.state, &saved, self.process) {
                Ok(true) => {}
                Ok(false) if !self.process.has_exited().map_err(owned_error)? => return Ok(None),
                Err(error) if !self.process.has_exited().map_err(owned_error)? => {
                    return Err(error);
                }
                _ => {}
            }
        }
        let raw = self.state.dir().join(WORKLOAD_CAPTURE_DIR);
        check_raw(&raw, &report)?;
        let raw_pin = OpenOptions::new()
            .read(true)
            .custom_flags((nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_NOFOLLOW).bits())
            .open(&raw)
            .map_err(owned_error)?;
        let mut upper_pins = Vec::new();
        for (name, expected) in &report.uppers {
            let file = platform::open_regular(&raw.join(name)).map_err(owned_error)?;
            if platform::opened_file_identity(&file).map_err(owned_error)? != expected.pair()
                || file.metadata().map_err(owned_error)?.len() != expected.length
            {
                return Err(Error::io("the sealed upper changed before pinning"));
            }
            upper_pins.push(file);
        }
        Ok(Some(SealedCapture {
            state: self.state.dir().to_owned(),
            state_identity: platform::file_identity(self.state.dir()).map_err(owned_error)?,
            context: self.plan.context.clone(),
            report,
            _raw_pin: raw_pin,
            _upper_pins: upper_pins,
        }))
    }

    pub(in crate::host::cli) fn wait_activity(
        &mut self,
        session: Option<&ControlSession>,
        until: Instant,
    ) -> Result<()> {
        {
            let mut fds = Vec::new();
            if let Some(watcher) = &self.watcher {
                fds.push(PollFd::new(watcher.as_fd(), PollFlags::POLLIN));
            }
            if let Some(exit) = &self.exit {
                fds.push(PollFd::new(exit.as_fd(), PollFlags::POLLIN));
            }
            if let Some(fd) = session.and_then(|session| session.connection.as_fd()) {
                fds.push(PollFd::new(fd, PollFlags::POLLIN));
            }
            let left = until
                .saturating_duration_since(Instant::now())
                .min(RETRY_INTERVAL);
            let timeout = PollTimeout::try_from(left).unwrap_or(PollTimeout::ZERO);
            match poll(&mut fds, timeout) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(error) => return Err(owned_error(error)),
            }
        }
        if let Some(watcher) = &self.watcher
            && let Err(error) = watcher.read_events()
            && error != nix::errno::Errno::EAGAIN
        {
            self.watcher = None;
        }
        Ok(())
    }
}

fn require_no_report(state: &LockedState) -> Result<()> {
    if state.retiring_producer().map_err(cli_error)?.is_some() {
        return Err(Error::exited(
            "the previous capture producer is retiring; cleanup only",
        ));
    }
    Ok(())
}

fn check_raw(path: &Path, report: &PendingCapture) -> Result<()> {
    if platform::check_snapshot_dir(path)
        .map_err(owned_error)?
        .is_some()
        || platform::file_identity(path).map_err(owned_error)? != report.raw_directory.pair()
    {
        return Err(Error::io("the sealed raw directory was replaced"));
    }
    for (name, expected) in &report.uppers {
        let file = platform::open_regular(&path.join(name)).map_err(owned_error)?;
        if platform::opened_file_identity(&file).map_err(owned_error)? != expected.pair()
            || file.metadata().map_err(owned_error)?.len() != expected.length
        {
            return Err(Error::io("the sealed upper was replaced or resized"));
        }
    }
    Ok(())
}

fn owned_error(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::io("cannot inspect or observe the sealed capture").with_source(error)
}

fn cli_error(error: crate::host::cli::Exit) -> Error {
    Error::io(error.to_string())
}

#[cfg(test)]
mod tests;
