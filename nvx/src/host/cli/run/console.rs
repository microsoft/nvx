//! The boot console of the foreground of `run`: the connection to the console endpoint that
//! OpenVMM serves, and the thread that forwards standard input to it.

use std::io::{self, Read};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{FOREGROUND_POLL, TRANSFER_BUFFER_LEN};
use crate::ErrorCode;
use crate::host::cli::{Exit, Result, check_interrupt};
use crate::host::platform::{self, Transport};
use crate::host::vm;

/// The longest that one attempt to connect to the VM console's named pipe blocks before the
/// foreground checks again whether OpenVMM has exited.
#[cfg(not(target_os = "linux"))]
const CONSOLE_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(250);
/// The longest that a cold run waits for OpenVMM to serve its console endpoint.
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest wait for OpenVMM's exit status after a console connection fails for good: peer
/// authentication may observe OpenVMM's exit just before its status becomes available.
const PEER_EXIT_WAIT: Duration = Duration::from_millis(250);

pub(super) fn connect_running(
    launched: &mut vm::Launched,
    endpoint: &str,
) -> Result<Option<Box<dyn Transport>>> {
    let pid = launched.process.reference().pid;
    // On Linux, OpenVMM may write its console output and exit before the console's peer check.
    #[cfg(target_os = "linux")]
    let connect = || platform::connect_child_endpoint(endpoint, pid);
    #[cfg(not(target_os = "linux"))]
    let connect = || platform::connect_endpoint(endpoint, pid, CONSOLE_ATTEMPT_TIMEOUT);
    connect_before_exit(endpoint, connect, |timeout| launched.wait_status(timeout))
}

/// Connects to the verified endpoint, or yields to the owned child's confirmed exit.
fn connect_before_exit<T>(
    endpoint: &str,
    mut connect: impl FnMut() -> io::Result<T>,
    mut wait_status: impl FnMut(Duration) -> io::Result<Option<i32>>,
) -> Result<Option<T>> {
    let deadline = Instant::now() + CONSOLE_TIMEOUT;
    loop {
        check_interrupt()?;
        if wait_status(Duration::ZERO)
            .map_err(Exit::from_os_error)?
            .is_some()
        {
            return Ok(None);
        }
        let error = match connect() {
            Ok(transport) => return Ok(Some(transport)),
            Err(error) => error,
        };
        let retry = matches!(
            error.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::TimedOut
                | io::ErrorKind::WouldBlock
        );
        // Peer authentication may observe exit just before the child status becomes available.
        let exit_wait = if retry {
            Duration::ZERO
        } else {
            PEER_EXIT_WAIT.min(deadline.saturating_duration_since(Instant::now()))
        };
        if wait_status(exit_wait)
            .map_err(Exit::from_os_error)?
            .is_some()
        {
            return Ok(None);
        }
        if !retry {
            return Err(Exit::from_os_error(error));
        }
        if Instant::now() >= deadline {
            return Err(Exit::error(
                ErrorCode::TimedOut,
                format!("VM console endpoint did not become available: {endpoint}"),
            ));
        }
        thread::sleep(FOREGROUND_POLL);
    }
}

pub(super) type InputCompletion = mpsc::Receiver<io::Result<()>>;

pub(super) fn console_input(
    console: Box<dyn Transport>,
) -> Result<(Box<dyn Transport>, InputCompletion)> {
    #[cfg(any(target_os = "linux", windows))]
    {
        let duplicate = || {
            console
                .try_clone_handle()
                .map_err(Exit::from_os_error)?
                .ok_or_else(|| {
                    Exit::error(
                        ErrorCode::Unsupported,
                        "the VM console cannot be duplicated",
                    )
                })
        };
        let reader = duplicate()?;
        let writer = duplicate()?;
        drop(console);
        let reader = platform::transport_from_handle(reader).map_err(Exit::from_os_error)?;
        let mut writer = platform::transport_from_handle(writer).map_err(Exit::from_os_error)?;
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("nvx-run-input".to_owned())
            .spawn(move || {
                let result = (|| {
                    let mut stdin = io::stdin().lock();
                    let mut buffer = [0; TRANSFER_BUFFER_LEN];
                    loop {
                        let count = stdin.read(&mut buffer)?;
                        if count == 0 {
                            return Ok(());
                        }
                        match writer.write_all(&buffer[..count], None) {
                            Ok(()) => {}
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::BrokenPipe
                                        | io::ErrorKind::ConnectionReset
                                        | io::ErrorKind::WriteZero
                                ) =>
                            {
                                return Ok(());
                            }
                            Err(error) => return Err(error),
                        }
                    }
                })();
                let _ = sender.send(result);
            })
            .map_err(Exit::from_os_error)?;
        Ok((reader, receiver))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        drop(console);
        Err(Exit::error(
            ErrorCode::Unsupported,
            "foreground console I/O requires a supported NVX host",
        ))
    }
}

#[cfg(test)]
mod tests;
