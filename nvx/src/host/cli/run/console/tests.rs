//! The console connection yields to OpenVMM's confirmed exit and refuses an unverified peer.

use super::*;

#[test]
fn a_console_peer_exit_waits_for_the_owned_child_status() {
    let result = connect_before_exit::<()>(
        "unused",
        || {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer exited",
            ))
        },
        |timeout| Ok((!timeout.is_zero()).then_some(7)),
    );
    assert!(matches!(result, Ok(None)), "{result:?}");
}

#[test]
fn an_unverified_console_is_refused_while_the_owned_child_runs() {
    let result = connect_before_exit::<()>(
        "unused",
        || {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "wrong peer",
            ))
        },
        |_| Ok(None),
    );
    assert!(
        matches!(&result, Err(Exit::Error { code: ErrorCode::Io, message }) if message == "wrong peer"),
        "{result:?}"
    );
}
