//! Ctrl-C on Unix hosts: a `SIGINT` handler that records the interrupt, which the CLI polls, and
//! writes, and on Linux reads of input files, that the interrupt ends.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::BorrowedFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::errno::Errno;
use nix::libc;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

/// Whether a `SIGINT` arrived since [`watch_interrupts`] installed its handler.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// The longest, in milliseconds, that [`write_interruptibly`] and `write_until` wait for room in
/// their stream, and that `read_interruptibly` waits for input or for a lease to end, before it
/// checks for a `SIGINT`, or for its deadline, again.
const WAIT_SLICE_MS: u16 = 250;

/// The `SIGINT` handler, which only records the signal.
extern "C" fn record(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Records each `SIGINT` for [`interrupted`] instead of letting it terminate the process, as
/// Python's handler, which raises `KeyboardInterrupt`, does.
///
/// Like Python, it keeps a `SIGINT` that the process started with ignored: a caller that ignores
/// the signal for its children keeps it from interrupting them.
pub(crate) fn watch_interrupts() -> io::Result<()> {
    let mut current = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: a null action only reads the current disposition into `current`.
    Errno::result(unsafe { libc::sigaction(libc::SIGINT, ptr::null(), current.as_mut_ptr()) })?;
    // SAFETY: sigaction filled `current` in.
    if unsafe { current.assume_init() }.sa_sigaction == libc::SIG_IGN {
        return Ok(());
    }
    let action = SigAction::new(
        SigHandler::Handler(record),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe { sigaction(Signal::SIGINT, &action) }?;
    Ok(())
}

/// Returns whether a `SIGINT` arrived since [`watch_interrupts`].
pub(crate) fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Writes all of `data` to `stream`, such as standard output, and fails with
/// [`io::ErrorKind::Interrupted`] once a `SIGINT` has arrived, as a write of Python raises
/// `KeyboardInterrupt`, also while the stream waits for a reader that does not read.
///
/// The handler of [`watch_interrupts`] restarts the system calls that a `SIGINT` interrupts, so
/// a write that blocks would resume after it. Instead, this waits for room with `poll`, which a
/// signal ends, in slices of at most 250 ms, and writes at most `PIPE_BUF` bytes at once, which a
/// pipe with room takes without blocking, and which, on Linux, it sends to a socket without
/// waiting, as [`write_some`] does. Like the standard streams of the standard library, it
/// discards what it writes to a descriptor that is not open.
pub(crate) fn write_interruptibly(stream: BorrowedFd<'_>, data: &[u8]) -> io::Result<()> {
    write_with_room(stream, data, |_| {
        if interrupted() {
            Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"))
        } else {
            Ok(WAIT_SLICE_MS)
        }
    })
}

/// Writes all of `data` to `stream`, as [`write_interruptibly`] does, but fails with
/// [`io::ErrorKind::TimedOut`] once `deadline` passes before the stream has room for the rest,
/// which leaves in the stream what it took of `data`: a pipe takes `data` of at most `PIPE_BUF`
/// bytes whole or not at all, but a stream socket can take part of it. A `SIGINT` fails it with
/// [`io::ErrorKind::Interrupted`] only if `interruptible`, and only while it has written nothing:
/// once it has written part of `data`, it writes the rest, after a `SIGINT` too, so that a
/// `SIGINT` never cuts a record short. A command writes what says how it ended this way, after
/// Ctrl-C too, without waiting indefinitely for a reader that does not read. It changes no flag of
/// the stream's open file description, which other processes may share.
#[cfg(target_os = "linux")]
pub(crate) fn write_until(
    stream: BorrowedFd<'_>,
    data: &[u8],
    deadline: std::time::Instant,
    interruptible: bool,
) -> io::Result<()> {
    write_with_room(stream, data, |written| {
        if interruptible && written == 0 && interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the descriptor had no room before the deadline",
            ));
        }
        // Rounding up ends the last wait at the deadline rather than spinning before it.
        Ok(u16::try_from(left.as_nanos().div_ceil(1_000_000))
            .map_or(WAIT_SLICE_MS, |milliseconds| {
                milliseconds.min(WAIT_SLICE_MS)
            }))
    })
}

/// Writes all of `data` to `stream`, waiting for room with `poll` before each write for as many
/// milliseconds as `wait` returns, given how many bytes of `data` were written, unless it fails,
/// and writing at most `PIPE_BUF` bytes at once, which a pipe with room takes without blocking,
/// with [`write_some`], which does not wait in a socket either. Another writer of a pipe can take
/// its room between `poll` and the write, which then waits for the reader, unless the stream is a
/// non-blocking description of the pipe, whose write fails with `EAGAIN`, after which this waits
/// for room again. It discards what it writes to a descriptor that is not open.
fn write_with_room(
    stream: BorrowedFd<'_>,
    data: &[u8],
    mut wait: impl FnMut(usize) -> io::Result<u16>,
) -> io::Result<()> {
    let mut written = 0;
    while written < data.len() {
        let mut descriptors = [PollFd::new(stream, PollFlags::POLLOUT)];
        match poll(&mut descriptors, wait(written)?) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        let rest = &data[written..];
        // An error or hang-up that `poll` reports surfaces as the write's error.
        match write_some(stream, &rest[..rest.len().min(libc::PIPE_BUF)]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => written += count,
            Err(Errno::EINTR | Errno::EAGAIN) => {}
            Err(Errno::EBADF) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Writes what `stream`, in which `poll` found room, takes of `chunk`, and returns how much that
/// was.
///
/// On Linux, it sends `chunk` to a socket with `MSG_DONTWAIT`, which takes what fits and waits for
/// nothing, without changing the flags of the socket's open file description: a socket in which
/// `poll` finds room can still lack room for the chunk, such as a Unix socket whose small send
/// buffer holds a byte, and a write would then wait for its reader, whatever a `SIGINT` or a
/// deadline does. It writes `chunk` to any other stream.
fn write_some(stream: BorrowedFd<'_>, chunk: &[u8]) -> nix::Result<usize> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        use nix::sys::socket::{MsgFlags, send};

        let flags = MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_NOSIGNAL;
        match send(stream.as_raw_fd(), chunk, flags) {
            Err(Errno::ENOTSOCK) => {}
            sent => return sent,
        }
    }
    nix::unistd::write(stream, chunk)
}

/// Reads at most `limit` bytes of the file at `path`, and fails with
/// [`io::ErrorKind::Interrupted`] once a `SIGINT` has arrived while it waits for the file, as a
/// read of Python raises `KeyboardInterrupt`: for a FIFO's writer, for the input of a terminal,
/// such as `/dev/stdin`, or for the end of another process's lease of the file.
///
/// The handler of [`watch_interrupts`] restarts the system calls that a `SIGINT` interrupts, so
/// an open of a FIFO that waits for a writer, or a read that waits for input, would resume after
/// it. Instead, this opens the file with `O_NONBLOCK`, which does not wait for a FIFO's writer,
/// and tries the open again every 250 ms while another process holds a lease of the file, which
/// a non-blocking open fails on rather than waits for. A regular file, which never waits for
/// input, then reads as after a blocking open. Other files read without blocking, and before each
/// read this waits for input with `poll`, which a signal ends, in slices of at most 250 ms. Linux
/// reports a FIFO that no writer has opened since the open as neither readable nor hung up, so
/// the read waits for a writer, as a blocking open does, and ends once the writers have closed
/// it. The open makes a file description of its own, also of `/dev/stdin`, whose
/// `/proc/self/fd/0` Linux opens anew, so no other description of the file becomes non-blocking.
#[cfg(target_os = "linux")]
pub(crate) fn read_interruptibly(path: &std::path::Path, limit: u64) -> io::Result<Vec<u8>> {
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::thread;
    use std::time::Duration;

    use nix::fcntl::{FcntlArg, OFlag, fcntl};

    /// The most bytes that one read takes.
    const READ_BYTES: usize = 64 * 1024;

    let file = loop {
        if interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        match OpenOptions::new()
            .read(true)
            .custom_flags(OFlag::O_NONBLOCK.bits())
            .open(path)
        {
            Ok(file) => break file,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(WAIT_SLICE_MS.into()));
            }
            Err(error) => return Err(error),
        }
    };
    let mut data = Vec::new();
    if file.metadata()?.is_file() {
        let flags = OFlag::from_bits_retain(fcntl(&file, FcntlArg::F_GETFL)?);
        fcntl(
            &file,
            FcntlArg::F_SETFL(flags.difference(OFlag::O_NONBLOCK)),
        )?;
        (&file).take(limit).read_to_end(&mut data)?;
        return Ok(data);
    }
    let mut buffer = vec![0; READ_BYTES];
    let mut left = limit;
    while left > 0 {
        if interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        let mut descriptors = [PollFd::new(file.as_fd(), PollFlags::POLLIN)];
        match poll(&mut descriptors, WAIT_SLICE_MS) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        // An error or hang-up that `poll` reports surfaces as the read's error or end of file.
        let room = usize::try_from(left).map_or(READ_BYTES, |left| left.min(READ_BYTES));
        match (&file).read(&mut buffer[..room]) {
            Ok(0) => break,
            Ok(count) => {
                data.extend_from_slice(&buffer[..count]);
                left -= count as u64;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(data)
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
