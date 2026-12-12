//! The tests of the former `scripts/test_control_session.py`, on in-memory streams and on the
//! endpoints of each host, except those that the tests of [`crate::host::session`] cover.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::thread;
use std::time::Instant;

use super::*;
use crate::host::transport::HostConnection;
use crate::protocol::exec::{
    EXEC_CWD_PRESENT, EXEC_ENVIRONMENT_PRESENT, EXEC_EXTENDED, EXEC_INHERIT_DEFAULT_ENV,
};
use crate::protocol::v2::{Frame, Outcome, STDIN_WINDOW, VERSION};
use crate::protocol::{
    OUTER_DATA, OUTER_HEADER_LEN, OUTER_HOST_ATTACH, OUTER_READY, OUTER_RESET, decode_outer_header,
    encode_outer,
};

const CAPABILITY: [u8; CAPABILITY_LEN] = [7; CAPABILITY_LEN];
const INSTANCE: [u8; 16] = [0x11; 16];

/// The codes of the kinds of requests that version 2 shares with version 1, as its header holds
/// them, and those of an execution's standard input.
const PING: u8 = 0x01;
const EXEC: u8 = 0x02;
const CANCEL: u8 = 0x04;
const STDIN: u8 = 0x09;
const STDIN_END: u8 = 0x0a;

/// A `READY` of the protocol version, which acknowledges a request.
const READY: Frame<'static> = Frame::Ready {
    version: VERSION,
    activation: &[],
};

impl Session {
    fn from_connection(connection: HostConnection) -> Self {
        Self {
            inner: Some(Agent::from_session(connection.into())),
            probe: Arc::new(Probe::default()),
        }
    }

    fn connect(
        endpoint: &str,
        pid: u32,
        capability: &[u8; CAPABILITY_LEN],
        timeout: f64,
    ) -> Result<Self> {
        Self::connect_unless_exited(endpoint, pid, capability, timeout, || false, None)
    }

    /// Runs `request` as `exec` does, with a standard input that stays open, as a terminal's does,
    /// without Ctrl-C, and discards its output.
    fn run(&mut self, request: &ExecRequest, response_timeout: f64) -> Result<ExecResult> {
        let (_input, receiver) = mpsc::channel();
        self.exec_with(
            request,
            response_timeout,
            || receiver,
            || false,
            |_, _| Ok(()),
        )
    }

    /// Runs `request` as `exec` does, with the standard input that `chunks` hold, until its end,
    /// and without Ctrl-C, and returns how it ended and its standard output and error.
    fn run_with(
        &mut self,
        request: &ExecRequest,
        response_timeout: f64,
        chunks: &[&[u8]],
    ) -> (Result<ExecResult>, Vec<u8>, Vec<u8>) {
        let (input, receiver) = mpsc::channel();
        for chunk in chunks {
            input.send(Ok(chunk.to_vec())).unwrap();
        }
        drop(input);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let result = self.exec_with(
            request,
            response_timeout,
            || receiver,
            || false,
            |error, data| {
                (if error { &mut stderr } else { &mut stdout }).extend_from_slice(data);
                Ok(())
            },
        );
        (result, stdout, stderr)
    }
}

/// What a [`Recording`] transport records: the direction and timeout of each transfer.
type Transfers = Arc<Mutex<Vec<(&'static str, Option<Duration>)>>>;

/// One end of an in-memory stream, like one socket of `socket.socketpair()`: it reads what the
/// other end writes, reads the end of the stream once the other end is gone, and holds at most
/// `capacity` unread writes, after which a write waits for the reader until its timeout.
struct End {
    incoming: mpsc::Receiver<Vec<u8>>,
    outgoing: mpsc::SyncSender<Vec<u8>>,
    buffer: VecDeque<u8>,
}

fn stream_pair(capacity: usize) -> (End, End) {
    let (to_guest, from_host) = mpsc::sync_channel(capacity);
    let (to_host, from_guest) = mpsc::sync_channel(64);
    (
        End {
            incoming: from_guest,
            outgoing: to_guest,
            buffer: VecDeque::new(),
        },
        End {
            incoming: from_host,
            outgoing: to_host,
            buffer: VecDeque::new(),
        },
    )
}

impl Transport for End {
    fn read(&mut self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        if self.buffer.is_empty() {
            let chunk = match timeout {
                Some(timeout) => self.incoming.recv_timeout(timeout),
                None => self
                    .incoming
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
            };
            match chunk {
                Ok(chunk) => self.buffer.extend(chunk),
                Err(RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let count = buffer.len().min(self.buffer.len());
        for (byte, value) in buffer.iter_mut().zip(self.buffer.drain(..count)) {
            *byte = value;
        }
        Ok(count)
    }

    fn write_all(&mut self, data: &[u8], timeout: Option<Duration>) -> io::Result<()> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut chunk = data.to_vec();
        loop {
            match self.outgoing.try_send(chunk) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Err(TrySendError::Full(returned)) => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    chunk = returned;
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

/// The guest side of a session: OpenVMM's endpoint and the guest agent behind it.
struct Guest<T: Transport> {
    stream: T,
    sequence: u64,
}

impl<T: Transport> Guest<T> {
    fn new(stream: T) -> Self {
        Self {
            stream,
            sequence: 0,
        }
    }

    /// Reads `length` bytes, or returns `None` at the end of the stream.
    fn read_exact(&mut self, length: usize) -> Option<Vec<u8>> {
        let mut data = vec![0; length];
        let mut filled = 0;
        while filled < length {
            match self
                .stream
                .read(&mut data[filled..], Some(Duration::from_secs(10)))
            {
                Ok(0) | Err(_) => return None,
                Ok(count) => filled += count,
            }
        }
        Some(data)
    }

    /// Reads one outer record and returns its type and payload.
    fn record(&mut self) -> Option<(u8, Vec<u8>)> {
        let header = self.read_exact(OUTER_HEADER_LEN)?;
        let header = decode_outer_header(header.as_slice().try_into().unwrap()).unwrap();
        Some((header.record_type, self.read_exact(header.length)?))
    }

    /// Authenticates the host as OpenVMM's endpoint does.
    fn accept(&mut self) {
        let (record_type, payload) = self.record().unwrap();
        assert_eq!(
            (record_type, payload.as_slice()),
            (OUTER_HOST_ATTACH, &CAPABILITY[..])
        );
        let ready = encode_outer(OUTER_READY, &INSTANCE, 1, 0, &[]).unwrap();
        self.stream.write_all(&ready, None).unwrap();
    }

    /// Reads one application request and returns its kind, request ID, and payload.
    fn request(&mut self) -> (u8, u64, Vec<u8>) {
        let (record_type, frame) = self.record().unwrap();
        assert_eq!(record_type, OUTER_DATA);
        let (request_id, _) = Frame::decode(&frame).unwrap();
        (frame[5], request_id, frame[24..].to_vec())
    }

    /// Sends `frame` with `request_id`.
    fn send(&mut self, request_id: u64, frame: Frame<'_>) {
        self.send_raw(&frame.encode(request_id).unwrap());
    }

    /// Sends the bytes of a frame, which may break the protocol.
    fn send_raw(&mut self, frame: &[u8]) {
        self.sequence += 1;
        let record = encode_outer(OUTER_DATA, &INSTANCE, 1, self.sequence, frame).unwrap();
        self.stream.write_all(&record, None).unwrap();
    }
}

/// Returns a session attached over an in-memory stream to a guest that `serve` plays.
fn session_with(
    serve: impl FnOnce(&mut Guest<End>) + Send + 'static,
) -> (Session, thread::JoinHandle<()>) {
    let (host, guest) = stream_pair(64);
    let worker = thread::spawn(move || {
        let mut guest = Guest::new(guest);
        guest.accept();
        serve(&mut guest);
    });
    let session = Session::attach(Box::new(host), &CAPABILITY, 5.0, None).unwrap();
    (session, worker)
}

#[test]
fn an_owned_connection_keeps_its_authenticated_framing_without_another_attach() {
    let (host, guest) = stream_pair(64);
    let worker = thread::spawn(move || {
        let mut guest = Guest::new(guest);
        guest.accept();
        for expected in [17, 0] {
            let (kind, request_id, payload) = guest.request();
            assert_eq!(kind, PING);
            assert!(payload.is_empty());
            if expected != 0 {
                assert_eq!(request_id, expected);
            }
            guest.send(request_id, READY);
        }
    });
    let until = Instant::now() + Duration::from_secs(5);
    let mut connection = HostConnection::attach(Box::new(host), &CAPABILITY, until).unwrap();
    connection
        .send(&Frame::Ping.encode(17).unwrap(), Some(until))
        .unwrap();
    let reply = connection.receive(Some(until)).unwrap();
    assert_eq!(Frame::decode(&reply).unwrap(), (17, READY));
    let mut session = Session::from_connection(connection);
    session.ping(5.0).unwrap();
    worker.join().unwrap();
}

fn request(arguments: &[&str]) -> ExecRequest {
    ExecRequest {
        arguments: arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        timeout_ms: 0,
        cwd: None,
        environment: None,
        inherit_default_environment: false,
        isolate: false,
        limits: Default::default(),
    }
}

/// Returns the message of a failure.
fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Ok(value) => panic!("unexpected success: {value:?}"),
        Err(exit) => exit
            .message()
            .map_or_else(|| format!("{exit:?}"), str::to_owned),
    }
}

/// Returns the code and the message of a failure.
fn failure<T: std::fmt::Debug>(result: Result<T>) -> (ErrorCode, String) {
    match result {
        Ok(value) => panic!("unexpected success: {value:?}"),
        Err(exit) => match (exit.code(), exit.message()) {
            (Some(code), Some(message)) => (code, message.to_owned()),
            _ => panic!("not an error: {exit:?}"),
        },
    }
}

/// Returns the payload of the exec request of `workload`, which the guest answers.
fn exec_payload(workload: ExecRequest) -> Vec<u8> {
    let (sender, receiver) = mpsc::channel();
    let (mut session, worker) = session_with(move |guest| {
        let (kind, request_id, payload) = guest.request();
        assert_eq!(kind, EXEC);
        sender.send(payload).unwrap();
        guest.send(request_id, exit(0, Outcome::Exit));
    });
    session.run(&workload, 5.0).unwrap();
    worker.join().unwrap();
    receiver.recv().unwrap()
}

/// Returns the `EXIT` of an execution that ended with `outcome` and `status`.
fn exit(status: i32, outcome: Outcome) -> Frame<'static> {
    Frame::Exit { status, outcome }
}

/// Returns the bytes of an `EXIT` of `request_id` and `status` whose outcome is `text`, which
/// version 2 may not know.
fn exit_text(request_id: u64, status: i32, text: &[u8]) -> Vec<u8> {
    let length = u32::try_from(text.len()).unwrap();
    [
        b"NVXC".as_slice(),
        &[VERSION, 0x84, 0, 0],
        &request_id.to_le_bytes(),
        &status.to_le_bytes(),
        &length.to_le_bytes(),
        text,
    ]
    .concat()
}

fn u16_at(payload: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(payload[offset..offset + 2].try_into().unwrap())
}

fn u32_at(payload: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(payload[offset..offset + 4].try_into().unwrap())
}

/// Returns the length-prefixed values that start at `offset`, and the offset after them.
fn values(payload: &[u8], mut offset: usize, count: usize) -> (Vec<Vec<u8>>, usize) {
    let mut values = Vec::new();
    for _ in 0..count {
        let length = u32_at(payload, offset) as usize;
        values.push(payload[offset + 4..offset + 4 + length].to_vec());
        offset += 4 + length;
    }
    (values, offset)
}

#[test]
fn exec_streams_output_and_returns_bounded_status() {
    let (mut session, worker) = session_with(|guest| {
        let (kind, request_id, payload) = guest.request();
        assert_eq!(kind, EXEC);
        // The legacy request: the timeout, the argument count, and no extension.
        assert_eq!(
            (
                u32_at(&payload, 0),
                u16_at(&payload, 4),
                u16_at(&payload, 6)
            ),
            (5000, 3, 0)
        );
        // The command's standard input is empty, so the workload's ends at once.
        assert_eq!(guest.request(), (STDIN_END, request_id, Vec::new()));
        guest.send(request_id, Frame::Stdout(b"hello"));
        guest.send(request_id, Frame::Stderr(b"warning"));
        guest.send(request_id, exit(7, Outcome::Exit));
    });
    let mut workload = request(&["/bin/sh", "-c", "echo hello"]);
    workload.timeout_ms = 5000;
    let (result, stdout, stderr) = session.run_with(&workload, 5.0, &[]);
    worker.join().unwrap();
    assert_eq!(
        result.unwrap(),
        ExecResult {
            returncode: 7,
            category: "exit",
            stderr_end: Some(b'g'),
        }
    );
    assert_eq!((stdout, stderr), (b"hello".to_vec(), b"warning".to_vec()));
}

#[test]
fn exec_streams_output_past_the_old_cap() {
    // Version 1 forwarded at most 1 MiB of output; version 2 streams it whole.
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        assert_eq!(guest.request(), (STDIN_END, request_id, Vec::new()));
        let chunk = vec![b'x'; 60_000];
        for _ in 0..18 {
            guest.send(request_id, Frame::Stdout(&chunk));
        }
        guest.send(request_id, exit(0, Outcome::Exit));
    });
    let (result, stdout, stderr) = session.run_with(&request(&["/bin/true"]), 5.0, &[]);
    worker.join().unwrap();
    assert_eq!(result.unwrap().returncode, 0);
    assert_eq!(stdout, vec![b'x'; 18 * 60_000]);
    assert!(stderr.is_empty());
}

#[cfg(windows)]
#[test]
fn windows_console_exec_output_handles_non_utf8_code_pages() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host::cli::session::tests::windows_console_exec_output_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("NVX_TEST_PRIVATE_CONSOLE", "cp437")
        .creation_flags(CREATE_NEW_CONSOLE)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// Runs only as the parent's isolated-console helper, never in the shared test process: a
/// workload's output that is not UTF-8 reaches a console of code page 437, Windows' default, on
/// both standard streams, which show it as text.
#[cfg(windows)]
#[test]
#[ignore]
#[allow(unsafe_code)]
fn windows_console_exec_output_helper() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows_sys::Win32::System::Console::{
        CONSOLE_TEXTMODE_BUFFER, COORD, CreateConsoleScreenBuffer, GetConsoleProcessList,
        GetStdHandle, ReadConsoleOutputCharacterW, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleOutputCP, SetStdHandle,
    };

    assert_eq!(
        std::env::var("NVX_TEST_PRIVATE_CONSOLE").as_deref(),
        Ok("cp437")
    );
    let mut members = [0; 4];
    // SAFETY: the array is writable, and only this helper may belong to its new console.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) };
    assert_eq!((count, members[0]), (1, std::process::id()));
    // SAFETY: a private, inactive screen buffer has no inherited security attributes.
    let raw = unsafe {
        CreateConsoleScreenBuffer(
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            CONSOLE_TEXTMODE_BUFFER,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(raw, INVALID_HANDLE_VALUE);
    // SAFETY: CreateConsoleScreenBuffer returned this newly owned handle.
    let buffer = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
    let (mut session, worker) = session_with(|guest| {
        let (kind, request_id, _) = guest.request();
        assert_eq!(kind, EXEC);
        // The helper's standard input is the null device, so the workload's ends at once.
        assert_eq!(guest.request(), (STDIN_END, request_id, Vec::new()));
        // A character that two chunks split, bytes that are not UTF-8, on both streams, and a
        // sequence that the output leaves incomplete.
        guest.send(request_id, Frame::Stdout(b"caf\xc3"));
        guest.send(request_id, Frame::Stdout(b"\xa9|\xff\x80|"));
        guest.send(request_id, Frame::Stderr(b"err\xe2\x82"));
        guest.send(request_id, Frame::Stderr(b"\xac|\xff"));
        guest.send(request_id, Frame::Stdout(b"\xc3"));
        guest.send(request_id, exit(0, Outcome::Exit));
    });
    // SAFETY: these getters return the helper's own redirected standard streams.
    let redirected = unsafe {
        [
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        ]
    };
    // SAFETY: only this helper is attached, and the owned buffer remains open until restoration.
    unsafe {
        assert_ne!(SetConsoleOutputCP(437), 0);
        for stream in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            assert_ne!(SetStdHandle(stream, buffer.as_raw_handle().cast()), 0);
        }
    }
    let result = session.exec(&request(&["/bin/sh"]), 5.0);
    // SAFETY: restore the helper's pipes, so that a failed assertion reaches its parent.
    unsafe {
        assert_ne!(SetStdHandle(STD_OUTPUT_HANDLE, redirected[0]), 0);
        assert_ne!(SetStdHandle(STD_ERROR_HANDLE, redirected[1]), 0);
    }
    worker.join().unwrap();
    assert_eq!(result.unwrap().returncode, 0);
    let expected = "caf\u{e9}|\u{fffd}\u{fffd}|err\u{20ac}|\u{fffd}\u{fffd}";
    let mut actual = vec![0; expected.encode_utf16().count()];
    let mut read = 0;
    // SAFETY: the buffer is owned, and `actual` has room for the requested UTF-16 characters.
    assert_ne!(
        unsafe {
            ReadConsoleOutputCharacterW(
                buffer.as_raw_handle().cast(),
                actual.as_mut_ptr(),
                actual.len() as u32,
                COORD { X: 0, Y: 0 },
                &mut read,
            )
        },
        0
    );
    assert_eq!(read as usize, actual.len());
    assert_eq!(String::from_utf16(&actual).unwrap(), expected);
}

#[test]
fn exec_streams_its_standard_input_under_the_window_until_its_end() {
    let input: Vec<u8> = (0..120 * 1024).map(|index| (index % 251) as u8).collect();
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        // The guest acknowledges nothing until the window is full, or the input ended.
        let (mut received, mut outstanding) = (Vec::new(), 0);
        loop {
            match guest.request() {
                (STDIN, id, bytes) if id == request_id => {
                    outstanding += bytes.len();
                    assert!(outstanding <= STDIN_WINDOW as usize, "{outstanding}");
                    received.extend(bytes);
                }
                (STDIN_END, id, bytes) if id == request_id && bytes.is_empty() => break,
                request => panic!("unexpected request {request:?}"),
            }
            if outstanding == STDIN_WINDOW as usize {
                let count = u32::try_from(outstanding).unwrap();
                guest.send(request_id, Frame::StdinAck(count));
                outstanding = 0;
            }
        }
        if outstanding > 0 {
            let count = u32::try_from(outstanding).unwrap();
            guest.send(request_id, Frame::StdinAck(count));
        }
        for chunk in received.chunks(v2::MAX_PAYLOAD) {
            guest.send(request_id, Frame::Stdout(chunk));
        }
        guest.send(request_id, exit(0, Outcome::Exit));
    });
    let chunks: Vec<&[u8]> = input.chunks(40 * 1024).collect();
    let (result, stdout, _) = session.run_with(&request(&["/bin/cat"]), 5.0, &chunks);
    worker.join().unwrap();
    assert_eq!(result.unwrap().returncode, 0);
    assert_eq!(stdout, input);
}

#[test]
fn ctrl_c_cancels_the_running_workload() {
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        guest.send(request_id, Frame::Stdout(b"started"));
        // Ctrl-C after the output: the guest ends the workload, which would outlive the session.
        assert_eq!(guest.request(), (CANCEL, request_id, Vec::new()));
    });
    let started = AtomicBool::new(false);
    let (_input, receiver) = mpsc::channel();
    let result = session.exec_with(
        &request(&["/bin/sleep", "60"]),
        5.0,
        || receiver,
        || started.load(Ordering::SeqCst),
        |_, _| {
            started.store(true, Ordering::SeqCst);
            Ok(())
        },
    );
    assert!(matches!(result, Err(Exit::Interrupted)), "{result:?}");
    worker.join().unwrap();
}

#[test]
fn a_failed_read_of_the_standard_input_cancels_the_workload() {
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        assert_eq!(guest.request(), (STDIN, request_id, b"partial".to_vec()));
        // No end of the input follows, which would let the workload take what it read as all.
        assert_eq!(guest.request(), (CANCEL, request_id, Vec::new()));
    });
    let (input, receiver) = mpsc::channel();
    input.send(Ok(b"partial".to_vec())).unwrap();
    input.send(Err(io::Error::other("read failed"))).unwrap();
    let result = session.exec_with(
        &request(&["/bin/cat"]),
        5.0,
        || receiver,
        || false,
        |_, _| Ok(()),
    );
    assert_eq!(message(result), "cannot read standard input: read failed");
    worker.join().unwrap();
}

#[test]
fn a_response_timeout_cancels_the_workload() {
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        // No frame follows. The host gives up, which would leave the workload running in the guest
        // for as long as the session lasts.
        assert_eq!(guest.request(), (CANCEL, request_id, Vec::new()));
    });
    let (_input, receiver) = mpsc::channel();
    let result = session.exec_with(
        &request(&["/bin/sleep", "60"]),
        0.3,
        || receiver,
        || false,
        |_, _| Ok(()),
    );
    assert_eq!(message(result), "managed control response timed out");
    worker.join().unwrap();
}

#[test]
fn a_response_timeout_stays_a_response_timeout_when_the_cancellation_cannot_be_sent() {
    let (host, guest) = stream_pair(1);
    let (release, released) = mpsc::channel::<()>();
    let worker = thread::spawn(move || {
        let mut guest = Guest::new(guest);
        guest.accept();
        // The guest reads nothing more, so the request fills the stream and the cancellation that
        // follows the host's timeout finds it full.
        let _ = released.recv_timeout(Duration::from_secs(10));
    });
    let mut session = Session::attach(Box::new(host), &CAPABILITY, 5.0, None).unwrap();
    let (_input, receiver) = mpsc::channel();
    let result = session.exec_with(
        &request(&["/bin/sleep", "60"]),
        0.3,
        || receiver,
        || false,
        |_, _| Ok(()),
    );
    assert_eq!(message(result), "managed control response timed out");
    release.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn a_failed_write_of_the_output_cancels_the_workload() {
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        guest.send(request_id, Frame::Stdout(b"lost"));
        // The host cannot write the output and gives up, but its session goes on: without the
        // cancellation, the workload would run until the session closes.
        assert_eq!(guest.request(), (CANCEL, request_id, Vec::new()));
    });
    let (_input, receiver) = mpsc::channel();
    let result = session.exec_with(
        &request(&["/bin/yes"]),
        5.0,
        || receiver,
        || false,
        |_, _| Err(io::ErrorKind::BrokenPipe.into()),
    );
    assert_eq!(
        failure(result),
        (
            ErrorCode::Io,
            io::Error::from(io::ErrorKind::BrokenPipe).to_string()
        )
    );
    worker.join().unwrap();
}

#[test]
fn exec_rejects_unbounded_or_relative_arguments() {
    let (mut session, worker) = session_with(|_| {});
    assert_eq!(
        message(session.run(&request(&["relative"]), 1.0)),
        "managed exec entrypoint must be absolute"
    );
    assert_eq!(
        message(session.run(&request(&["/bin/true"; 65]), 1.0)),
        "managed exec requires 1 through 64 arguments"
    );
    for argument in ["", "a\0b", &"a".repeat(4097)] {
        assert_eq!(
            message(session.run(&request(&["/bin/true", argument]), 1.0)),
            "managed exec argument is empty or exceeds 4096 bytes"
        );
    }
    drop(session);
    worker.join().unwrap();
}

#[test]
fn exec_encodes_extended_cwd_and_environment_exactly() {
    let environment = ["EMPTY=", "SPACED=a b", "EQUALS=a=b", "UTF8=\u{2603}"];
    let cwd = "/tmp/space \u{2603}";
    let payload = exec_payload(ExecRequest {
        arguments: ["/bin/sh", "-c", "printf exact"]
            .map(str::to_owned)
            .to_vec(),
        timeout_ms: 0xFFFF_FFFF,
        cwd: Some(cwd.to_owned()),
        environment: Some(environment.map(str::to_owned).to_vec()),
        inherit_default_environment: false,
        isolate: false,
        limits: Default::default(),
    });
    assert_eq!(
        (
            u32_at(&payload, 0),
            u16_at(&payload, 4),
            u16_at(&payload, 6),
            u16_at(&payload, 8),
            u16_at(&payload, 10),
            u32_at(&payload, 12) as usize
        ),
        (
            0xFFFF_FFFF,
            3,
            EXEC_EXTENDED,
            EXEC_CWD_PRESENT | EXEC_ENVIRONMENT_PRESENT,
            4,
            cwd.len()
        )
    );
    let (arguments, offset) = values(&payload, 16, 3);
    assert_eq!(arguments, [&b"/bin/sh"[..], b"-c", b"printf exact"]);
    assert_eq!(&payload[offset..offset + cwd.len()], cwd.as_bytes());
    let (entries, end) = values(&payload, offset + cwd.len(), 4);
    assert_eq!(entries, environment.map(|entry| entry.as_bytes().to_vec()));
    assert_eq!(end, payload.len());
}

fn environment_payload(environment: Option<&[&str]>, inherit: bool) -> Vec<u8> {
    let mut workload = request(&["/bin/true"]);
    workload.environment =
        environment.map(|entries| entries.iter().map(|entry| (*entry).to_owned()).collect());
    workload.inherit_default_environment = inherit;
    exec_payload(workload)
}

#[test]
fn exec_distinguishes_omitted_and_empty_environment() {
    let omitted = environment_payload(None, false);
    let empty = environment_payload(Some(&[]), false);
    assert_eq!(u16_at(&omitted, 6), 0);
    assert_eq!(u16_at(&empty, 6), EXEC_EXTENDED);
    assert_eq!(u16_at(&empty, 8), EXEC_ENVIRONMENT_PRESENT);
    assert_eq!(u16_at(&empty, 10), 0);
}

#[test]
fn exec_layers_only_a_supplied_environment_over_the_defaults() {
    let layered_flags = EXEC_ENVIRONMENT_PRESENT | EXEC_INHERIT_DEFAULT_ENV;
    let fields = |payload: &[u8]| {
        (
            u16_at(payload, 6),
            u16_at(payload, 8),
            u16_at(payload, 10),
            u32_at(payload, 12),
        )
    };
    let layered = environment_payload(Some(&["A=1"]), true);
    assert_eq!(fields(&layered), (EXEC_EXTENDED, layered_flags, 1, 0));
    assert!(layered.ends_with(b"\x03\x00\x00\x00A=1"));
    let empty = environment_payload(Some(&[]), true);
    assert_eq!(fields(&empty), (EXEC_EXTENDED, layered_flags, 0, 0));
    let replaced = environment_payload(Some(&["A=1"]), false);
    assert_eq!(u16_at(&replaced, 8), EXEC_ENVIRONMENT_PRESENT);
    // An omitted environment already is the default one, so the request stays the legacy one,
    // which the guest agent accepts without an environment.
    assert_eq!(
        environment_payload(None, true),
        environment_payload(None, false)
    );
}

#[test]
fn exec_accepts_full_uint32_timeout_range_without_waiting() {
    for timeout in [0_u32, 3_600_001, 86_400_000, 0xFFFF_FFFF] {
        let mut workload = request(&["/bin/true"]);
        workload.timeout_ms = timeout;
        let started = Instant::now();
        assert_eq!(u32_at(&exec_payload(workload), 0), timeout);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

/// Returns a session whose guest reports how many bytes reach it before the end of the stream.
fn silent_session() -> (Session, thread::JoinHandle<()>, mpsc::Receiver<usize>) {
    let (sender, receiver) = mpsc::channel();
    let (session, worker) = session_with(move |guest| {
        let mut buffer = [0u8; 64];
        let count = guest.stream.read(&mut buffer, None).unwrap_or(0);
        sender.send(count).unwrap();
    });
    (session, worker, receiver)
}

#[test]
fn exec_rejects_invalid_execution_fields_before_sending() {
    let (mut session, worker, received) = silent_session();
    for cwd in [
        "",
        "relative",
        "/bad\0path",
        &format!("/{}", "a".repeat(4096)),
    ] {
        let mut workload = request(&["/bin/true"]);
        workload.cwd = Some(cwd.to_owned());
        assert_eq!(
            failure(session.run(&workload, 1.0)),
            (
                ErrorCode::Unsupported,
                "managed exec working directory must be an absolute path of at most 4096 bytes"
                    .to_owned()
            )
        );
    }
    let invalid = "managed exec environment entries must be non-empty KEY=VALUE strings of at \
                   most 4096 bytes";
    for (environment, expected) in [
        (&["MISSING_EQUALS"][..], invalid),
        (&["=empty-name"][..], invalid),
        (
            &["DUP=1", "DUP=2"][..],
            "managed exec environment contains duplicate key: DUP",
        ),
    ] {
        let mut workload = request(&["/bin/true"]);
        workload.environment = Some(
            environment
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
        );
        assert_eq!(message(session.run(&workload, 1.0)), expected);
    }
    // Nothing reached the guest, which reads the end of the stream.
    drop(session);
    worker.join().unwrap();
    assert_eq!(received.recv().unwrap(), 0);
}

#[test]
fn exec_rejects_invalid_response_timeout_before_sending() {
    let (mut session, worker, received) = silent_session();
    for timeout in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(
            message(session.run(&request(&["/bin/true"]), timeout)),
            "managed exec response timeout must be positive and finite"
        );
    }
    drop(session);
    worker.join().unwrap();
    assert_eq!(received.recv().unwrap(), 0);
}

#[test]
fn exec_rejects_unknown_exit_category() {
    // A cancellation, whose end this session never waits for, is not among the categories.
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        guest.send(request_id, exit(137, Outcome::Cancelled));
    });
    assert_eq!(
        message(session.run(&request(&["/bin/true"]), 5.0)),
        "managed guest returned an unsupported exit category"
    );
    worker.join().unwrap();
    // Version 2 knows no other outcome.
    for category in [&b"guest-provided-detail"[..], b"\xffexit", b"output-limit"] {
        let (mut session, worker) = session_with(move |guest| {
            let (_, request_id, _) = guest.request();
            guest.send_raw(&exit_text(request_id, 125, category));
        });
        assert_eq!(
            message(session.run(&request(&["/bin/true"]), 5.0)),
            "the NVXC frame of version 2 is malformed"
        );
        worker.join().unwrap();
    }
}

#[test]
fn exec_busy_refuses_the_request_without_ending_the_session() {
    let (mut session, worker) = session_with(|guest| {
        let (kind, id, _) = guest.request();
        assert_eq!(kind, EXEC);
        guest.send(id, Frame::Busy);
        let (kind, id, _) = guest.request();
        assert_eq!(kind, EXEC);
        guest.send(id, exit(0, Outcome::Exit));
    });
    let workload = request(&["/bin/true"]);
    assert_eq!(
        failure(session.run(&workload, 5.0)),
        (
            ErrorCode::ExecRefused,
            "managed guest rejected exec (status=16, category=busy)".to_owned()
        )
    );
    assert_eq!(session.run(&workload, 5.0).unwrap().returncode, 0);
    worker.join().unwrap();
}

#[test]
fn exec_refusal_keeps_status_category_and_diagnostic() {
    let diagnostic =
        b"nvx-managed-agent: cannot enter working directory /missing: No such file or directory\n";
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        assert_eq!(guest.request(), (STDIN_END, request_id, Vec::new()));
        guest.send(request_id, Frame::Stderr(diagnostic));
        let refusal = Frame::Error {
            status: 2,
            category: b"cwd-failed",
        };
        guest.send(request_id, refusal);
    });
    let mut workload = request(&["/bin/true"]);
    workload.cwd = Some("/missing".to_owned());
    let (result, stdout, stderr) = session.run_with(&workload, 5.0, &[]);
    assert_eq!(
        failure(result),
        (
            ErrorCode::ExecRefused,
            "managed guest rejected exec (status=2, category=cwd-failed)".to_owned()
        )
    );
    assert_eq!((stdout, stderr), (Vec::new(), diagnostic.to_vec()));
    worker.join().unwrap();
    // A category that is not UTF-8 is decoded with replacement characters.
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        let refusal = Frame::Error {
            status: 5,
            category: b"bad\xff",
        };
        guest.send(request_id, refusal);
    });
    assert_eq!(
        message(session.run(&request(&["/bin/true"]), 5.0)),
        "managed guest rejected exec (status=5, category=bad\u{fffd})"
    );
    worker.join().unwrap();
}

#[test]
fn session_reset_is_not_a_closed_endpoint() {
    // A reset comes from an OpenVMM that still serves the endpoint, so it must not look like the
    // closure with which OpenVMM shuts down.
    let (mut session, worker) = session_with(|guest| {
        let _ = guest.request();
        // The reset starts the session's next epoch, at the next sequence number of the host's
        // leg.
        let reset = encode_outer(OUTER_RESET, &INSTANCE, 2, guest.sequence + 1, &[]).unwrap();
        guest.stream.write_all(&reset, None).unwrap();
        let _ = guest.record();
    });
    let failure = session.ping(5.0).unwrap_err();
    assert!(
        matches!(
            &failure,
            Exit::Error { code: ErrorCode::Protocol, message }
                if message == "managed control session was reset"
        ),
        "{failure:?}"
    );
    drop(session);
    worker.join().unwrap();
}

/// A guest transport that answers each request at once, PING with READY, EXEC with an exit, and
/// STOP with STOPPED, records the direction and timeout of each transfer, and from the transfer
/// `from` on fails each transfer in the direction `failure` by timing out: the
/// `_RecordingStream` of the Python tests.
struct Recording {
    responses: VecDeque<u8>,
    sequence: u64,
    transfers: Transfers,
    failure: Option<(&'static str, usize)>,
}

impl Recording {
    fn new(failure: Option<(&'static str, usize)>) -> (Self, Transfers) {
        let transfers = Transfers::default();
        let transport = Self {
            responses: VecDeque::new(),
            sequence: 0,
            transfers: Arc::clone(&transfers),
            failure,
        };
        (transport, transfers)
    }

    fn transfer(&mut self, kind: &'static str, timeout: Option<Duration>) -> io::Result<()> {
        let mut transfers = self.transfers.lock().unwrap();
        let index = transfers.len();
        transfers.push((kind, timeout));
        match self.failure {
            Some((failing, from)) if failing == kind && index >= from => {
                Err(io::ErrorKind::TimedOut.into())
            }
            _ => Ok(()),
        }
    }
}

impl Transport for Recording {
    fn read(&mut self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        self.transfer("read", timeout)?;
        let count = buffer.len().min(self.responses.len());
        for (byte, value) in buffer.iter_mut().zip(self.responses.drain(..count)) {
            *byte = value;
        }
        Ok(count)
    }

    fn write_all(&mut self, data: &[u8], timeout: Option<Duration>) -> io::Result<()> {
        self.transfer("write", timeout)?;
        let header = decode_outer_header(data[..OUTER_HEADER_LEN].try_into().unwrap()).unwrap();
        let response = if header.record_type == OUTER_HOST_ATTACH {
            encode_outer(OUTER_READY, &INSTANCE, 1, 0, &[]).unwrap()
        } else {
            let request = &data[OUTER_HEADER_LEN..];
            let (request_id, _) = Frame::decode(request).unwrap();
            let response = match request[5] {
                PING => READY,
                EXEC => exit(0, Outcome::Exit),
                _ => Frame::Stopped,
            };
            self.sequence += 1;
            let frame = response.encode(request_id).unwrap();
            encode_outer(OUTER_DATA, &INSTANCE, 1, self.sequence, &frame).unwrap()
        };
        self.responses.extend(response);
        Ok(())
    }
}

#[test]
fn operations_bound_their_requests_by_their_deadlines() {
    // Issue #464: an operation's timeout bounds sending its request as well as receiving its
    // response, so attach, ping, exec, and stop each write within the time in which they then
    // read: no transfer gets more than what is left of its operation's timeout.
    let (transport, transfers) = Recording::new(None);
    let mut session = Session::attach(Box::new(transport), &CAPABILITY, 7.0, None).unwrap();
    let mut operations = vec![(7.0, transfers.lock().unwrap().split_off(0))];
    session.ping(5.0).unwrap();
    operations.push((5.0, transfers.lock().unwrap().split_off(0)));
    session.run(&request(&["/bin/true"]), 3.0).unwrap();
    operations.push((3.0, transfers.lock().unwrap().split_off(0)));
    session.stop(2.0).unwrap();
    operations.push((2.0, transfers.lock().unwrap().split_off(0)));
    for (timeout, recorded) in operations {
        let kinds: Vec<_> = recorded.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds.first(), Some(&"write"), "{kinds:?}");
        assert!(kinds[1..].iter().all(|kind| *kind == "read"), "{kinds:?}");
        for (kind, left) in recorded {
            let left = left.unwrap().as_secs_f64();
            // Like Python's, reads wait in slices of at most 250 ms, so that Ctrl-C ends them.
            let (least, most) = if kind == "write" {
                (timeout - 1.0, timeout)
            } else {
                (0.0, 0.25)
            };
            assert!(left > least && left <= most, "{kind}: {left} of {timeout}");
        }
    }
}

#[test]
fn failed_transfer_closes_the_session() {
    // A transfer that fails, as by timing out, may cut its record short, after which the
    // endpoint would frame every later record wrongly.
    for (failure, expected) in [
        ("write", "managed control request timed out"),
        ("read", "managed control response timed out"),
    ] {
        // The attachment's write and read succeed.
        let (transport, transfers) = Recording::new(Some((failure, 2)));
        let mut session = Session::attach(Box::new(transport), &CAPABILITY, 5.0, None).unwrap();
        assert_eq!(
            self::failure(session.ping(5.0)),
            (ErrorCode::TimedOut, expected.to_owned())
        );
        let count = transfers.lock().unwrap().len();
        assert_eq!(
            self::failure(session.run(&request(&["/bin/true"]), 5.0)),
            (
                ErrorCode::Protocol,
                "managed control session is closed".to_owned()
            )
        );
        assert_eq!(
            message(session.stop(5.0)),
            "managed control session is closed"
        );
        assert_eq!(transfers.lock().unwrap().len(), count);
    }
}

#[test]
fn request_to_a_stalled_endpoint_times_out_and_closes_the_session() {
    // Issue #464: a request that the endpoint does not read must not hold the operation past its
    // timeout.
    let (host, guest) = stream_pair(0);
    let (release, released) = mpsc::channel::<()>();
    let worker = thread::spawn(move || {
        let mut guest = Guest::new(guest);
        guest.accept();
        // The endpoint reads nothing more until the client gives up.
        let _ = released.recv_timeout(Duration::from_secs(10));
    });
    let mut session = Session::attach(Box::new(host), &CAPABILITY, 5.0, None).unwrap();
    let started = Instant::now();
    assert_eq!(
        message(session.run(&request(&["/bin/true"]), 0.25)),
        "managed control request timed out"
    );
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2250), "{elapsed:?}");
    assert_eq!(
        message(session.ping(5.0)),
        "managed control session is closed"
    );
    release.send(()).unwrap();
    worker.join().unwrap();
}

/// Checks that a write to `client`, an endpoint's transport, ends by its deadline while
/// `endpoint` keeps reading, slowly: a request that the endpoint drains slowly must not hold the
/// operation past its timeout either, as Python's sends, which check their deadline before each
/// send, do not. The write is far larger than a request, since the buffers of an endpoint hold a
/// whole request.
#[cfg(any(target_os = "linux", windows))]
fn check_writes_to_a_slow_endpoint(
    mut client: Box<dyn Transport>,
    mut endpoint: impl io::Read + Send + 'static,
) {
    let reader = thread::spawn(move || {
        let mut buffer = vec![0u8; 16 * 1024];
        let mut read = 0;
        while let Ok(count @ 1..) = endpoint.read(&mut buffer) {
            read += count;
            thread::sleep(Duration::from_millis(5));
        }
        read
    });
    let data = vec![0u8; 16 * 1024 * 1024];
    let started = Instant::now();
    let error = client
        .write_all(&data, Some(Duration::from_millis(200)))
        .unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    drop(client);
    assert!(reader.join().unwrap() > 0, "the endpoint read nothing");
}

/// Checks the wait for `endpoint`, which never appears, of a cold run that checks after each
/// attempt whether the OpenVMM that it launched has exited, as
/// [`Session::connect_launched_cancellable`] checks it: an OpenVMM that exits ends the wait at
/// once, as a closed endpoint, rather than at the timeout, and one that runs on keeps it going
/// until the timeout.
#[cfg(any(unix, windows))]
fn check_waits_for_openvmm_that_exits(endpoint: &str) {
    let mut checks = 0;
    let started = Instant::now();
    let failure = Session::connect_unless_exited(
        endpoint,
        std::process::id(),
        &CAPABILITY,
        60.0,
        || {
            checks += 1;
            checks == 3
        },
        None,
    )
    .err()
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
    assert_eq!(checks, 3);
    let mut checks = 0;
    let started = Instant::now();
    let failure = Session::connect_unless_exited(
        endpoint,
        std::process::id(),
        &CAPABILITY,
        0.2,
        || {
            checks += 1;
            false
        },
        None,
    )
    .err()
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert_eq!(
        failure.message().unwrap(),
        format!("managed control endpoint did not become available: {endpoint}")
    );
    assert_ne!(checks, 0);
}

/// A process that runs for a minute unless it is killed, which dropping it kills and reaps.
#[cfg(any(target_os = "linux", windows))]
struct Sleeper(std::process::Child);

#[cfg(any(target_os = "linux", windows))]
impl Sleeper {
    /// Spawns the sleeper under a `SpawnLock`, so that on Windows it holds no handle of a VMM that
    /// another test spawns meanwhile.
    fn spawn() -> Self {
        let mut command = if cfg!(windows) {
            let mut command = std::process::Command::new("ping");
            command.args(["-n", "60", "127.0.0.1"]);
            command
        } else {
            let mut command = std::process::Command::new("sleep");
            command.arg("60");
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        Self(crate::host::tests::spawn_locked(&mut command).unwrap())
    }

    /// Returns the verified process of the sleeper.
    fn process(&self) -> Process {
        use crate::host::process::{BootId, Opened, ProcessRef};

        let reference = ProcessRef {
            pid: self.0.id(),
            start_time: platform::process_start_time(self.0.id()).unwrap().unwrap(),
            boot: BootId::current().unwrap(),
        };
        let Opened::Running(process) = Process::open(&reference).unwrap() else {
            panic!("the sleeper runs");
        };
        process
    }
}

#[cfg(any(target_os = "linux", windows))]
impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Checks the wait for `endpoint`, which never appears, of a cold run whose OpenVMM is the
/// verified process that [`Session::connect_launched_cancellable`] receives: the wait goes on
/// while the process runs, and ends at once, as a closed endpoint, once it exits, rather than at
/// the timeout.
#[cfg(any(target_os = "linux", windows))]
fn check_launched_waits_end_once_their_process_exits(endpoint: &str) {
    let mut sleeper = Sleeper::spawn();
    let process = sleeper.process();
    let started = Instant::now();
    let failure = thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            Session::connect_launched_cancellable(
                endpoint,
                &process,
                &CAPABILITY,
                60.0,
                AttachmentCancellation::default(),
            )
            .err()
        });
        thread::sleep(Duration::from_millis(500));
        let ended_early = waiting.is_finished();
        sleeper.0.kill().unwrap();
        sleeper.0.wait().unwrap();
        assert!(!ended_early, "the wait ended while OpenVMM ran");
        waiting.join().unwrap().unwrap()
    });
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
}

#[cfg(any(target_os = "linux", windows))]
fn check_forward_failure_during_connect(endpoint: &str) {
    let (attempted, attempt) = mpsc::sync_channel(1);
    let started = Instant::now();
    let result = super::super::run::attach_with_output(
        |cancellation| {
            Session::connect_unless_exited(
                endpoint,
                std::process::id(),
                &CAPABILITY,
                60.0,
                || {
                    let _ = attempted.try_send(());
                    false
                },
                Some(cancellation),
            )
        },
        || {
            attempt.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(Exit::error(ErrorCode::Io, "original forwarding failure"))
        },
    );
    assert_eq!(
        result.err().unwrap().message(),
        Some("original forwarding failure")
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[cfg(any(target_os = "linux", windows))]
fn check_forward_failure_during_handshake(
    client: Box<dyn Transport>,
    mut server: impl io::Read + Send + 'static,
) {
    let (waiting, wait) = mpsc::sync_channel(0);
    let (release, released) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut request = vec![0; OUTER_HEADER_LEN + CAPABILITY_LEN];
        server.read_exact(&mut request).unwrap();
        assert_eq!(
            decode_outer_header(request[..OUTER_HEADER_LEN].try_into().unwrap())
                .unwrap()
                .record_type,
            OUTER_HOST_ATTACH
        );
        waiting.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let started = Instant::now();
    let result = super::super::run::attach_with_output(
        move |cancellation| Session::attach(client, &CAPABILITY, 60.0, Some(cancellation)),
        || {
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(Exit::error(ErrorCode::Io, "original forwarding failure"))
        },
    );
    let elapsed = started.elapsed();
    release.send(()).unwrap();
    peer.join().unwrap();
    assert_eq!(
        result.err().unwrap().message(),
        Some("original forwarding failure")
    );
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

#[cfg(any(target_os = "linux", windows))]
fn check_cancellable_session_closes_failed_io(
    client: Box<dyn Transport>,
    server: impl Transport + 'static,
) {
    let (closed, closure) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut guest = Guest::new(server);
        guest.accept();
        let _ = guest.request();
        closed.send(guest.record().is_none()).unwrap();
    });
    let cancellation = AttachmentCancellation::default();
    let mut session =
        Session::attach(client, &CAPABILITY, 5.0, Some(cancellation.clone())).unwrap();
    assert_eq!(
        message(session.ping(0.05)),
        "managed control response timed out"
    );
    let observed = closure.recv_timeout(Duration::from_secs(1));
    drop(session);
    drop(cancellation);
    peer.join().unwrap();
    assert_eq!(observed, Ok(true));
}

#[test]
#[cfg(any(target_os = "linux", windows))]
fn cancellation_outlives_a_panic_that_poisons_its_lock() {
    let cancellation = AttachmentCancellation::default();
    let holder = cancellation.clone();
    let panicked = thread::spawn(move || {
        let _held = holder.transport.lock().unwrap();
        panic!("the attachment panics while it holds the lock");
    })
    .join();
    assert!(panicked.is_err());
    assert!(cancellation.transport.is_poisoned());
    cancellation.cancel().unwrap();
    cancellation.attached();
    assert_eq!(
        cancellation.check().unwrap_err().to_string(),
        "foreground attachment cancelled"
    );
}

#[test]
fn response_that_does_not_arrive_times_out() {
    let (mut session, worker) = session_with(|guest| {
        let _ = guest.request();
        // The guest answers nothing until the host gives up.
        let _ = guest.record();
    });
    let started = Instant::now();
    assert_eq!(
        message(session.ping(0.2)),
        "managed control response timed out"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(session);
    worker.join().unwrap();
}

#[test]
fn a_closed_endpoint_ends_the_operation_with_its_own_error() {
    // OpenVMM closes the endpoint as it tears the VM down, which start and stop tell apart from
    // other failures.
    let (mut session, worker) = session_with(|guest| {
        let _ = guest.record();
    });
    let failure = session.ping(5.0).unwrap_err();
    worker.join().unwrap();
    assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
    assert_eq!(failure.code(), Some(ErrorCode::EndpointClosed));
    assert_eq!(failure.message(), Some("managed control endpoint closed"));
    // So does a write to an endpoint that is gone.
    let (mut session, worker) = session_with(|_| {});
    worker.join().unwrap();
    let failure = session.stop(5.0).unwrap_err();
    assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
}

#[test]
fn protocol_violations_keep_the_messages_of_python() {
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        guest.send(request_id ^ 1, READY);
    });
    assert_eq!(
        message(session.ping(5.0)),
        "managed guest did not acknowledge readiness"
    );
    worker.join().unwrap();
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        guest.send(request_id ^ 1, Frame::Stdout(b"x"));
    });
    assert_eq!(
        message(session.run(&request(&["/bin/true"]), 5.0)),
        "managed guest returned a mismatched request ID"
    );
    worker.join().unwrap();
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        guest.send(request_id, READY);
    });
    assert_eq!(
        message(session.stop(5.0)),
        "managed guest did not acknowledge stop"
    );
    worker.join().unwrap();
    // An acknowledgement has no payload but the protocol version.
    let (mut session, worker) = session_with(|guest| {
        let (_, request_id, _) = guest.request();
        let ready = Frame::Ready {
            version: VERSION,
            activation: b"x",
        };
        guest.send(request_id, ready);
    });
    assert_eq!(
        message(session.ping(5.0)),
        "managed guest did not acknowledge readiness"
    );
    worker.join().unwrap();
}

#[test]
fn a_rejected_capability_keeps_the_message_of_python() {
    let session = Session {
        inner: None,
        probe: Arc::new(Probe::default()),
    };
    let exit = session.failure(&AgentError::from(
        crate::host::session::SessionError::AuthenticationFailed,
    ));
    assert_eq!(exit.code(), Some(ErrorCode::Protocol));
    assert_eq!(
        exit.message(),
        Some("control capability authentication failed")
    );
}

/// The endpoints of POSIX hosts: Unix-domain sockets that this process serves.
#[cfg(unix)]
mod endpoints {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    use super::*;

    /// The server side of a Unix-domain socket.
    struct Server(UnixStream);

    impl Transport for Server {
        fn read(&mut self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
            self.0.set_read_timeout(timeout)?;
            self.0.read(buffer)
        }

        fn write_all(&mut self, data: &[u8], _timeout: Option<Duration>) -> io::Result<()> {
            self.0.write_all(data)
        }
    }

    /// Serves `serve` on a fresh endpoint and returns a session connected to it.
    fn connected(
        serve: impl FnOnce(&mut Guest<Server>) + Send + 'static,
    ) -> (Session, thread::JoinHandle<()>, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut guest = Guest::new(Server(stream));
            guest.accept();
            serve(&mut guest);
        });
        let session =
            Session::connect(path.to_str().unwrap(), std::process::id(), &CAPABILITY, 5.0).unwrap();
        (session, worker, directory)
    }

    #[test]
    fn read_reports_a_closed_endpoint() {
        let (mut session, worker, _directory) = connected(|guest| {
            let _ = guest.record();
        });
        let failure = session.ping(5.0).unwrap_err();
        worker.join().unwrap();
        assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
    }

    #[test]
    fn reset_and_broken_pipe_report_a_closed_endpoint() {
        // OpenVMM may close the socket before it reads everything that the client sent, which
        // resets the client's reads, and a later write fails with a broken pipe.
        let (mut session, worker, _directory) = connected(|guest| {
            let _ = guest.read_exact(OUTER_HEADER_LEN);
        });
        let mut workload = request(&["/bin/true"]);
        workload
            .arguments
            .extend(std::iter::repeat_n("a".repeat(4000), 10));
        let failure = session.run(&workload, 5.0).unwrap_err();
        worker.join().unwrap();
        assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
        let (mut session, worker, _directory) = connected(|_| {});
        worker.join().unwrap();
        let failure = session.stop(5.0).unwrap_err();
        assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
    }

    #[test]
    fn endpoints_that_never_appear_time_out_with_their_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        let started = Instant::now();
        let failure =
            Session::connect(path.to_str().unwrap(), std::process::id(), &CAPABILITY, 0.2)
                .err()
                .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(
            failure.message().unwrap(),
            format!(
                "managed control endpoint did not become available: {}",
                path.display()
            )
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn unsupported_peer_verification_fails_without_retrying() {
        use std::process::{Command, Stdio};

        let child = "NVX_TEST_CLI_CONTROL_PIDFD_DENIAL";
        let Some(errno) = std::env::var_os(child) else {
            for errno in [nix::libc::ENOPROTOOPT, nix::libc::EPERM, nix::libc::EACCES] {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "host::cli::session::tests::endpoints::unsupported_peer_verification_fails_without_retrying",
                        "--nocapture",
                    ])
                    .env(child, errno.to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                crate::host::sys::tests::refuse_peer_pidfd_on_spawn(&mut command, errno);
                let output = crate::host::tests::spawn_locked(&mut command)
                    .unwrap()
                    .wait_with_output()
                    .unwrap();
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout)
                            .contains(&format!("NVX_CLI_CONTROL_PIDFD_REFUSED {errno}")),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let errno: i32 = errno.to_str().unwrap().parse().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let mut checks = 0;
        let failure = Session::connect_unless_exited(
            path.to_str().unwrap(),
            std::process::id(),
            &CAPABILITY,
            60.0,
            || {
                checks += 1;
                checks == 2
            },
            None,
        )
        .err()
        .expect("unsupported peer verification must fail before authentication");
        assert_eq!(failure.code(), Some(ErrorCode::Io));
        assert!(failure.message().unwrap().contains("SO_PEERPIDFD"));
        assert_eq!(checks, 0, "a permanent verification failure must not retry");
        println!("NVX_CLI_CONTROL_PIDFD_REFUSED {errno}");
    }

    #[test]
    fn waits_for_an_endpoint_end_once_openvmm_exits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        check_waits_for_openvmm_that_exits(path.to_str().unwrap());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn launched_waits_end_once_their_process_exits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        check_launched_waits_end_once_their_process_exits(path.to_str().unwrap());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn forward_failure_cancels_the_connection_before_its_timeout() {
        let directory = tempfile::tempdir().unwrap();
        check_forward_failure_during_connect(
            directory.path().join("control.sock").to_str().unwrap(),
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn forward_failure_cancels_a_handshake_while_the_peer_remains_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let client = platform::connect_endpoint(
            path.to_str().unwrap(),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        let (server, _) = listener.accept().unwrap();
        check_forward_failure_during_handshake(client, server);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn zero_console_polls_do_not_install_a_blocking_socket_timeout() {
        let (stream, mut server) = UnixStream::pair().unwrap();
        let inspect = stream.try_clone().unwrap();
        let mut client = platform::transport_from_handle(stream.into()).unwrap();
        for _ in 0..3 {
            assert_eq!(
                client
                    .read(&mut [0], Some(Duration::ZERO))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(inspect.read_timeout().unwrap(), None);
        }
        server.write_all(b"c").unwrap();
        let mut byte = [0];
        assert_eq!(client.read(&mut byte, Some(Duration::ZERO)).unwrap(), 1);
        assert_eq!(&byte, b"c");
        drop(server);
        assert_eq!(client.read(&mut byte, Some(Duration::ZERO)).unwrap(), 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn successful_attachment_does_not_keep_failed_session_io_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let client = platform::connect_endpoint(
            path.to_str().unwrap(),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        let (server, _) = listener.accept().unwrap();
        check_cancellable_session_closes_failed_io(client, Server(server));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn writes_to_a_slow_endpoint_end_by_their_deadline() {
        // A blocking send restarts its timeout whenever the endpoint makes room.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let client = platform::connect_endpoint(
            path.to_str().unwrap(),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        let (endpoint, _) = listener.accept().unwrap();
        check_writes_to_a_slow_endpoint(client, endpoint);
    }
}

/// The endpoints of Windows hosts: named pipes that this process serves, through the Win32 calls
/// that the standard library lacks.
#[cfg(windows)]
#[allow(unsafe_code)]
mod endpoints {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};

    use windows_sys::Win32::Foundation::{
        ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use super::*;

    /// The server side of a named pipe.
    struct Server(File);

    impl Transport for Server {
        fn read(&mut self, buffer: &mut [u8], _timeout: Option<Duration>) -> io::Result<usize> {
            match self.0.read(buffer) {
                // ERROR_BROKEN_PIPE: the client closed its end.
                Err(error) if error.raw_os_error() == Some(109) => Ok(0),
                result => result,
            }
        }

        fn write_all(&mut self, data: &[u8], _timeout: Option<Duration>) -> io::Result<()> {
            self.0.write_all(data)
        }
    }

    /// Creates a named pipe that this process serves, and returns its name and server end.
    fn create_pipe() -> (String, File) {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).unwrap();
        let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        let name = format!(r"\\.\pipe\nvx-cli-session-test-{id}");
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                65_536,
                65_536,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE);
        // SAFETY: CreateNamedPipeW returned a fresh handle that nothing else owns.
        (name, unsafe { File::from_raw_handle(handle) })
    }

    /// Waits for the client of a pipe.
    fn accept(server: &File) {
        // SAFETY: the handle is the open server end of a pipe.
        let connected = unsafe { ConnectNamedPipe(server.as_raw_handle(), std::ptr::null_mut()) };
        // SAFETY: reads the calling thread's last error.
        assert!(connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED);
    }

    /// Serves `serve` on a fresh pipe and returns a session connected to it.
    fn connected(
        serve: impl FnOnce(&mut Guest<Server>) + Send + 'static,
    ) -> (Session, thread::JoinHandle<()>) {
        let (name, server) = create_pipe();
        let worker = thread::spawn(move || {
            accept(&server);
            let mut guest = Guest::new(Server(server));
            guest.accept();
            serve(&mut guest);
        });
        let endpoint = name.replace('\\', "/");
        let session = Session::connect(&endpoint, std::process::id(), &CAPABILITY, 5.0).unwrap();
        (session, worker)
    }

    #[test]
    fn write_reports_a_closed_endpoint() {
        // OpenVMM closes the pipe as it tears the VM down.
        let (mut session, worker) = connected(|_| {});
        worker.join().unwrap();
        let failure = session.ping(5.0).unwrap_err();
        assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
    }

    #[test]
    fn read_reports_a_closed_endpoint_after_its_data() {
        let (mut session, worker) = connected(|guest| {
            let (_, request_id, _) = guest.request();
            guest.send(request_id, READY);
            let _ = guest.request();
        });
        session.ping(5.0).unwrap();
        let failure = session.ping(5.0).unwrap_err();
        worker.join().unwrap();
        assert!(matches!(failure, Exit::EndpointClosed), "{failure:?}");
    }

    #[test]
    fn read_times_out_and_closes_the_session() {
        let (release, released) = mpsc::channel::<()>();
        let (mut session, worker) = connected(move |guest| {
            let _ = guest.request();
            let _ = released.recv_timeout(Duration::from_secs(10));
        });
        let started = Instant::now();
        assert_eq!(
            message(session.ping(0.1)),
            "managed control response timed out"
        );
        assert!(started.elapsed() < Duration::from_millis(2100));
        release.send(()).unwrap();
        worker.join().unwrap();
        // Like Python's session, a session whose transfer failed is closed.
        assert_eq!(
            message(session.ping(5.0)),
            "managed control session is closed"
        );
    }

    #[test]
    fn endpoints_that_never_appear_time_out_with_their_path() {
        let started = Instant::now();
        let failure = Session::connect(
            r"\\.\pipe\nvx-cli-session-test-missing",
            std::process::id(),
            &CAPABILITY,
            0.2,
        )
        .err()
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(
            failure.message().unwrap(),
            r"managed control endpoint did not become available: \\.\pipe\nvx-cli-session-test-missing"
        );
    }

    #[test]
    fn waits_for_an_endpoint_end_once_openvmm_exits() {
        check_waits_for_openvmm_that_exits(r"\\.\pipe\nvx-cli-session-test-exited");
    }

    #[test]
    fn launched_waits_end_once_their_process_exits() {
        check_launched_waits_end_once_their_process_exits(
            r"\\.\pipe\nvx-cli-session-test-launched-exited",
        );
    }

    #[test]
    fn forward_failure_cancels_the_connection_before_its_timeout() {
        check_forward_failure_during_connect(r"\\.\pipe\nvx-cli-session-test-cancelled");
    }

    #[test]
    fn forward_failure_cancels_a_handshake_while_the_peer_remains_open() {
        let (name, server) = create_pipe();
        let accepted = thread::spawn(move || {
            accept(&server);
            server
        });
        let client = platform::connect_endpoint(
            &name.replace('\\', "/"),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        check_forward_failure_during_handshake(client, accepted.join().unwrap());
    }

    #[test]
    fn zero_console_polls_preserve_ready_bytes_and_peer_exit() {
        let (name, server) = create_pipe();
        let accepted = thread::spawn(move || {
            accept(&server);
            server
        });
        let mut client = platform::connect_endpoint(
            &name.replace('\\', "/"),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        let mut server = accepted.join().unwrap();
        for _ in 0..3 {
            assert_eq!(
                client
                    .read(&mut [0], Some(Duration::ZERO))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
        }
        server.write_all(b"c").unwrap();
        let mut byte = [0];
        assert_eq!(client.read(&mut byte, Some(Duration::ZERO)).unwrap(), 1);
        assert_eq!(&byte, b"c");
        drop(server);
        assert_eq!(client.read(&mut byte, Some(Duration::ZERO)).unwrap(), 0);
    }

    #[test]
    fn successful_attachment_does_not_keep_failed_session_io_open() {
        let (name, server) = create_pipe();
        let accepted = thread::spawn(move || {
            accept(&server);
            server
        });
        let client = platform::connect_endpoint(
            &name.replace('\\', "/"),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        check_cancellable_session_closes_failed_io(client, Server(accepted.join().unwrap()));
    }

    #[test]
    fn writes_to_a_slow_endpoint_end_by_their_deadline() {
        let (name, server) = create_pipe();
        let accepted = thread::spawn(move || {
            accept(&server);
            server
        });
        let client = platform::connect_endpoint(
            &name.replace('\\', "/"),
            std::process::id(),
            Duration::from_secs(5),
        )
        .unwrap();
        check_writes_to_a_slow_endpoint(client, accepted.join().unwrap());
    }
}
