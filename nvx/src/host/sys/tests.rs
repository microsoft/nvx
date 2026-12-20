#[cfg(target_os = "linux")]
pub(crate) use super::process::tests::{
    clear_close_on_exec, mark_listed_descriptors_on_spawn, refuse_peer_pidfd_on_spawn,
    refuse_umask_on_spawn,
};

#[cfg(target_os = "linux")]
#[test]
fn poll_timeouts_round_up_and_saturate_without_becoming_infinite() {
    use std::time::Duration;

    use nix::poll::PollTimeout;

    for (duration, expected) in [
        (None, PollTimeout::NONE),
        (Some(Duration::ZERO), PollTimeout::ZERO),
        (Some(Duration::from_nanos(1)), PollTimeout::from(1u8)),
        (Some(Duration::from_millis(1)), PollTimeout::from(1u8)),
        (
            Some(Duration::from_nanos(1_000_001)),
            PollTimeout::from(2u8),
        ),
        (Some(Duration::from_millis(2_147_483_647)), PollTimeout::MAX),
        (
            Some(Duration::from_nanos(2_147_483_647_000_001)),
            PollTimeout::MAX,
        ),
        (Some(Duration::from_millis(2_147_483_648)), PollTimeout::MAX),
        (Some(Duration::MAX), PollTimeout::MAX),
    ] {
        assert_eq!(super::poll_timeout(duration), expected, "{duration:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nonblocking_sends_preserve_short_writes_backpressure_and_closed_errors() {
    use std::io::{self, Read};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use nix::fcntl::{FcntlArg, fcntl};
    use nix::sys::socket::{setsockopt, sockopt};

    let _capture_spawns = crate::host::tests::blockless_capture_spawn_guard();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    setsockopt(&stream, sockopt::SndBuf, &4096usize).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let flags = fcntl(stream.as_fd(), FcntlArg::F_GETFL).unwrap();
    let data = vec![37; 65_536];
    assert_eq!(super::try_send_nonblocking(&stream, &[]).unwrap(), 0);
    let sent = super::try_send_nonblocking(&stream, &data).unwrap();
    assert!(sent > 0 && sent < data.len());
    let blocked = super::try_send_nonblocking(&stream, &data).unwrap_err();
    assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fcntl(stream.as_fd(), FcntlArg::F_GETFL).unwrap(), flags);
    let mut received = vec![0; sent];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(received, data[..sent]);
    drop(peer);
    let closed = super::try_send_nonblocking(&stream, b"x").unwrap_err();
    assert_eq!(closed.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(
        closed.raw_os_error(),
        io::Error::from(super::Errno::EPIPE).raw_os_error()
    );
    assert_eq!(super::try_send_nonblocking(&stream, &[]).unwrap(), 0);
    assert_eq!(fcntl(stream.as_fd(), FcntlArg::F_GETFL).unwrap(), flags);
}
