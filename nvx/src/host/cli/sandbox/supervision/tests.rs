use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::unistd::pipe2;

use super::{Record, Supervision, last_record};
use crate::ErrorCode;
use crate::host::cli::sandbox::Options;
use crate::host::cli::session::ExecResult;
use crate::host::cli::{Exit, Result};
use crate::host::process::{BootId, ProcessRef};

/// Returns a pipe whose ends close on exec, so that no process that another test starts keeps
/// one open.
fn pipe() -> (OwnedFd, OwnedFd) {
    pipe2(OFlag::O_CLOEXEC).unwrap()
}

/// Returns the supervision of a run whose `--json-status-fd` is `status` and whose `--block-fd`
/// is `block`.
fn supervision(status: Option<&OwnedFd>, block: Option<&OwnedFd>) -> Supervision {
    Supervision::open(&Options {
        json_status_fd: status.map(AsRawFd::as_raw_fd),
        block_fd: block.map(AsRawFd::as_raw_fd),
        ..Options::default()
    })
    .unwrap()
    .expect("the options ask for supervision")
}

/// Returns the OpenVMM process that the ready records of the tests name.
fn openvmm() -> ProcessRef {
    ProcessRef {
        pid: 42,
        start_time: 7,
        boot: BootId::current().unwrap(),
    }
}

/// Returns the code and the message of `result`, which is an error.
fn error(result: Result) -> (ErrorCode, String) {
    match result {
        Err(Exit::Error { code, message }) => (code, message),
        other => panic!("not an error: {other:?}"),
    }
}

#[test]
fn a_release_writes_the_ready_record_and_then_waits_for_a_byte() {
    let (status_reader, status_writer) = pipe();
    let (block_reader, block_writer) = pipe();
    let supervision = supervision(Some(&status_writer), Some(&block_reader));
    // The run reads and writes its duplicates alone.
    drop((status_writer, block_reader));
    let (sent, released) = mpsc::channel();
    let supervisor = thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(File::from(status_reader))
            .read_line(&mut line)
            .unwrap();
        // A release that did not wait for the byte would return meanwhile.
        thread::sleep(Duration::from_millis(100));
        sent.send(Instant::now()).unwrap();
        File::from(block_writer).write_all(b"x").unwrap();
        line
    });
    supervision.release(&openvmm(), 60.0).unwrap();
    let returned = Instant::now();
    assert_eq!(
        supervisor.join().unwrap(),
        "{\"event\":\"ready\",\"openvmm\":{\"pid\":42,\"start_time\":7}}\n"
    );
    assert!(returned >= released.recv().unwrap());
}

#[test]
fn a_status_pipe_that_another_writer_fills_holds_no_write_of_the_run() {
    let (status_reader, status_writer) = pipe();
    let supervision = supervision(Some(&status_writer), None);
    let (_, status) = supervision.status.as_ref().expect("a status descriptor");
    let nonblocking = |descriptor: BorrowedFd<'_>| {
        OFlag::from_bits_retain(fcntl(descriptor, FcntlArg::F_GETFL).unwrap())
            .contains(OFlag::O_NONBLOCK)
    };
    // The run writes the pipe through a non-blocking description of its own, which leaves the
    // caller's as it was.
    assert!(nonblocking(status.as_fd()));
    assert!(!nonblocking(status_writer.as_fd()));
    // Another writer fills the pipe, as it can between `poll` and the run's write, which then
    // fails at once rather than waiting for the reader.
    let size = fcntl(&status_writer, FcntlArg::F_SETPIPE_SZ(4096)).unwrap();
    File::from(status_writer)
        .write_all(&vec![b'x'; usize::try_from(size).unwrap()])
        .unwrap();
    assert_eq!(nix::unistd::write(status, b"{}\n"), Err(Errno::EAGAIN));
    drop(status_reader);
}

#[test]
fn a_status_descriptor_is_a_pipe_or_a_socket() {
    // A socket, as each pipe of the standard streams that Node's `child_process` makes is, takes
    // the records as a pipe does.
    let (status, supervisor) = UnixStream::pair().unwrap();
    let status = OwnedFd::from(status);
    let supervision = supervision(Some(&status), None);
    drop(status);
    supervision.release(&openvmm(), 60.0).unwrap();
    let mut line = String::new();
    BufReader::new(supervisor).read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "{\"event\":\"ready\",\"openvmm\":{\"pid\":42,\"start_time\":7}}\n"
    );
    // Other files, whose writes could wait for room indefinitely, are refused.
    for file in [
        tempfile::tempfile().unwrap(),
        File::options().write(true).open("/dev/null").unwrap(),
    ] {
        let descriptor = file.as_raw_fd();
        let refused = Supervision::open(&Options {
            json_status_fd: Some(descriptor),
            ..Options::default()
        });
        assert_eq!(
            error(refused.map(|_| ())),
            (
                ErrorCode::Unsupported,
                format!("--json-status-fd {descriptor} is neither a pipe nor a socket")
            )
        );
    }
}

#[test]
fn a_block_descriptor_that_ends_before_a_byte_withholds_the_workload() {
    let (block_reader, block_writer) = pipe();
    let descriptor = block_reader.as_raw_fd();
    let supervision = supervision(None, Some(&block_reader));
    drop((block_reader, block_writer));
    assert_eq!(
        error(supervision.release(&openvmm(), 60.0)),
        (
            ErrorCode::WorkloadWithheld,
            format!("--block-fd {descriptor} ended before it held a byte")
        )
    );
}

#[test]
fn a_block_descriptor_that_holds_no_byte_in_time_times_out() {
    let (block_reader, _block_writer) = pipe();
    let descriptor = block_reader.as_raw_fd();
    let supervision = supervision(None, Some(&block_reader));
    let started = Instant::now();
    assert_eq!(
        error(supervision.release(&openvmm(), 0.2)),
        (
            ErrorCode::TimedOut,
            format!("no byte arrived on --block-fd {descriptor} within 0.2 seconds")
        )
    );
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[test]
fn the_last_record_says_how_the_run_ended() {
    let exited: Result<Option<ExecResult>> = Ok(Some(ExecResult {
        returncode: 7,
        category: "exit",
        stderr_end: None,
    }));
    let withheld: Result<Option<ExecResult>> = Err(Exit::error(
        ErrorCode::WorkloadWithheld,
        "--block-fd 4 ended before it held a byte",
    ));
    let closed = Err(Exit::EndpointClosed);
    let interrupted = Err(Exit::Interrupted);
    let nothing = Ok(None);
    let interrupted_record = Some(r#"{"event":"interrupted"}"#);
    for (ended, after_interrupt, expected) in [
        (
            &exited,
            false,
            Some(r#"{"event":"exited","category":"exit","status_code":7}"#),
        ),
        (
            &withheld,
            false,
            Some(
                r#"{"event":"failed","code":"workload-withheld","message":"--block-fd 4 ended before it held a byte"}"#,
            ),
        ),
        (
            &closed,
            false,
            Some(
                r#"{"event":"failed","code":"endpoint-closed","message":"managed control endpoint closed"}"#,
            ),
        ),
        (&interrupted, false, interrupted_record),
        // Ctrl-C ends a run as interrupted, whatever else ended it.
        (&exited, true, interrupted_record),
        (&withheld, true, interrupted_record),
        // A dry run, which no supervisor supervises, runs nothing.
        (&nothing, false, None),
    ] {
        assert_eq!(
            last_record(ended, after_interrupt).map(|record| record.line()),
            expected.map(|record| format!("{record}\n")),
            "{ended:?}"
        );
    }
}

#[test]
fn a_failed_record_fits_in_one_write_of_a_pipe_whatever_its_message() {
    let record = |message: &str| {
        let ended: Result<Option<ExecResult>> = Err(Exit::error(ErrorCode::Io, message.to_owned()));
        last_record(&ended, false).unwrap().line()
    };
    let room = nix::libc::PIPE_BUF - record("").len();
    let fits = "x".repeat(room);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&record(&fits)).unwrap()["message"],
        fits.as_str()
    );
    // Messages of characters that JSON writes as they are, as escapes, and as several bytes.
    for message in [
        "x".repeat(room + 1),
        "x".repeat(3 * room),
        "\"\u{1}".repeat(room),
        "\u{e9}".repeat(room),
    ] {
        let line = record(&message);
        assert!(line.len() <= nix::libc::PIPE_BUF, "{}", line.len());
        let written: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(written["code"], "io");
        let kept = written["message"]
            .as_str()
            .unwrap()
            .strip_suffix('\u{2026}')
            .expect("a cut message ends with its mark");
        assert!(message.starts_with(kept), "{kept}");
        // The cut keeps the longest beginning of the message that fits.
        let next = message[kept.len()..].chars().next().unwrap();
        let longer = Record::Failed {
            code: "io",
            message: format!("{kept}{next}\u{2026}"),
        };
        assert!(longer.line().len() > nix::libc::PIPE_BUF, "{kept}");
    }
}

#[test]
fn finishing_writes_the_last_record() {
    let (status_reader, status_writer) = pipe();
    let supervision = supervision(Some(&status_writer), None);
    drop(status_writer);
    supervision.finish(&Ok(Some(ExecResult {
        returncode: 0,
        category: "exit",
        stderr_end: None,
    })));
    drop(supervision);
    let mut records = String::new();
    File::from(status_reader)
        .read_to_string(&mut records)
        .unwrap();
    assert_eq!(
        records,
        "{\"event\":\"exited\",\"category\":\"exit\",\"status_code\":0}\n"
    );
}
