use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::sys::socket::{setsockopt, sockopt};
use nix::unistd::pipe2;

use super::write_until;

/// Returns what `reader`, the read end of a pipe, holds once its write ends are closed.
fn drained(reader: OwnedFd) -> Vec<u8> {
    let mut held = Vec::new();
    File::from(reader).read_to_end(&mut held).unwrap();
    held
}

#[test]
fn a_bounded_write_writes_all_that_its_stream_takes() {
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
    // More than the `PIPE_BUF` bytes of one write, which a reader drains as they arrive,
    // whatever a pipe of this host holds.
    let data: Vec<u8> = (0..10_000_u32).map(|index| (index % 251) as u8).collect();
    let drainer = thread::spawn(move || drained(reader));
    for interruptible in [false, true] {
        write_until(
            writer.as_fd(),
            &data,
            Instant::now() + Duration::from_secs(60),
            interruptible,
        )
        .unwrap();
    }
    drop(writer);
    assert_eq!(drainer.join().unwrap(), [&data[..], &data[..]].concat());
}

#[test]
fn a_bounded_write_gives_up_at_its_deadline_on_a_stream_without_room() {
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
    // A pipe that a reader that stopped reading left full.
    let size = fcntl(&writer, FcntlArg::F_SETPIPE_SZ(4096)).unwrap();
    let filler = vec![b'x'; usize::try_from(size).unwrap()];
    File::from(writer.try_clone().unwrap())
        .write_all(&filler)
        .unwrap();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(200);
    let error = write_until(
        writer.as_fd(),
        b"{\"event\":\"interrupted\"}\n",
        deadline,
        false,
    )
    .unwrap_err();
    let ended = Instant::now();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    assert!(ended >= deadline, "{:?}", ended - started);
    assert!(
        ended - started < Duration::from_secs(10),
        "{:?}",
        ended - started
    );
    drop(writer);
    assert_eq!(drained(reader), filler);
}

#[test]
fn a_bounded_write_gives_up_at_its_deadline_on_a_socket_with_too_little_room() {
    let (writer, mut reader) = UnixStream::pair().unwrap();
    // The smallest send buffer, to which Linux raises 1024 bytes, holding a byte that a reader
    // that stopped reading left: `poll` finds room in it, but too little for a record, which a
    // blocking write would wait for the reader to make.
    setsockopt(&writer, sockopt::SndBuf, &1024).unwrap();
    (&writer).write_all(b"x").unwrap();
    let mut record = vec![b'r'; libc::PIPE_BUF - 1];
    record.push(b'\n');
    let started = Instant::now();
    let deadline = started + Duration::from_millis(200);
    let (sender, finished) = mpsc::channel();
    let written = record.clone();
    let writing = thread::spawn(move || {
        let result = write_until(writer.as_fd(), &written, deadline, false);
        sender.send(Instant::now()).unwrap();
        result
    });
    let Ok(ended) = finished.recv_timeout(Duration::from_secs(10)) else {
        // Closing the reader frees a write that waits for it, so that the test fails rather
        // than hangs.
        drop(reader);
        let _ = writing.join();
        panic!("the write waited for room past its deadline");
    };
    let error = writing.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    assert!(ended >= deadline, "{:?}", ended - started);
    // The socket took the beginning of the record alone, which its reader finds without the
    // record's newline once the writer has closed it.
    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    let taken = received.strip_prefix(b"x").unwrap();
    assert!(
        !taken.is_empty() && taken.len() < record.len(),
        "{}",
        taken.len()
    );
    assert!(record.starts_with(taken));
}
