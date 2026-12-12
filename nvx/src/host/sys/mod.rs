//! Safe operating-system interface of Unix hosts.
//!
//! The other host modules deny unsafe code. On Unix, they reach the operating system through the
//! standard library or this module, which makes its system calls through `nix` and confines the
//! unsafe ones behind wrappers that establish their ownership and async-signal-safety invariants.
//! `nix` has no wrapper for `pidfd_open`, `pidfd_send_signal`, `close_range`, or `getdents64`, and
//! wraps `renameat2` only for glibc, so those go through `nix`'s re-export of libc, as does the
//! query of the `SIGINT` disposition that precedes the CLI's handler, and `umask`, whose `nix`
//! wrapper panics when a seccomp policy makes the call fail. The seccomp filters of the tests go
//! through libc's `prctl` too, since `nix` does not wrap seccomp. The Windows platform module
//! still calls `windows-sys` directly.

#[cfg(all(feature = "cli", target_os = "linux"))]
mod fs;
#[cfg(all(feature = "cli", target_os = "linux"))]
mod inherited;
#[cfg(feature = "cli")]
mod interrupt;
#[cfg(target_os = "linux")]
mod process;
#[cfg(target_os = "linux")]
mod socket;

#[cfg(target_os = "linux")]
pub(crate) use nix::errno::Errno;

#[cfg(all(feature = "cli", target_os = "linux"))]
pub(crate) use fs::rename_no_replace;
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(crate) use inherited::{
    DescriptorAccess, duplicate_inherited, inherited_open_for, reopen_nonblocking,
};
#[cfg(feature = "cli")]
pub(crate) use interrupt::{interrupted, watch_interrupts, write_interruptibly};
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(crate) use interrupt::{read_interruptibly, write_until};
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(crate) use process::inherit_only;
#[cfg(target_os = "linux")]
pub(crate) use process::{LAST_STANDARD_STREAM, PidFd, detach, process_exists};
#[cfg(target_os = "linux")]
pub(crate) use socket::{
    connect_nonblocking, peer_pid, send_nonblocking, wait_readable, wait_writable,
};

/// Permission bits of a mode that grant access to the group and to others, 0o077: those that a
/// file or directory private to its owner leaves clear, and that a umask withholds to keep what
/// a process creates private to its owner.
pub(crate) const GROUP_AND_OTHER_BITS: nix::sys::stat::Mode =
    nix::sys::stat::Mode::S_IRWXG.union(nix::sys::stat::Mode::S_IRWXO);

/// Rounds a finite wait up to milliseconds and caps it at the largest poll timeout.
/// `None` waits indefinitely.
#[cfg(target_os = "linux")]
fn poll_timeout(timeout: Option<std::time::Duration>) -> nix::poll::PollTimeout {
    use nix::poll::PollTimeout;

    let Some(timeout) = timeout else {
        return PollTimeout::NONE;
    };
    // Round up to avoid spinning on sub-millisecond waits. An unsigned value that does not fit
    // is too large, so retain the maximum finite wait rather than waiting indefinitely.
    match PollTimeout::try_from(timeout.as_nanos().div_ceil(1_000_000)) {
        Ok(timeout) => timeout,
        Err(_) => PollTimeout::MAX,
    }
}

#[cfg(test)]
pub(crate) mod tests;
