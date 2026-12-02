use std::cell::Cell;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::mem;
#[cfg(feature = "cli")]
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(feature = "cli")]
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Foundation::{
    CompareObjectHandles, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, GetHandleInformation, HANDLE_FLAG_INHERIT,
    SetHandleInformation,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
use windows_sys::Win32::System::Registry::RRF_RT_REG_DWORD;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, PROCESS_DUP_HANDLE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, TerminateProcess,
};

#[cfg(feature = "cli")]
pub(crate) use super::endpoint::tests::disconnect_control;
pub(crate) use super::endpoint::tests::{accept_control, control_server};
use super::identity::status_error;
#[cfg(feature = "cli")]
use super::log_claim::log_job_processes;
use super::log_claim::{local_directory, log_job_id, log_job_name, object_name};
pub(crate) use super::private::tests::set_access;
pub(crate) use super::private::tests::{access, user_sid};
use super::process::{BOOT_ID_KEY, end_process, read_machine_value, wait_step};
use super::spawn::{command_line, mark_inheritable};
use super::*;
use crate::host::platform::inherit::{Inherited, lock_spawns};

pub(crate) fn wait_exit_handle(process: OwnedHandle, deadline: Instant) -> io::Result<bool> {
    super::process::ProcessHandle {
        process,
        terminate: false,
    }
    .wait(deadline)
    .map(|exited| exited.expect("Windows process handles always provide an exit event"))
}

impl ProcessHandle {
    pub(crate) fn wait_only(pid: u32) -> Self {
        Self {
            process: open_handle(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)
                .unwrap(),
            terminate: false,
        }
    }
}

thread_local! {
    /// What a spawn of this thread runs in its window, once its handles are inheritable and
    /// before it creates its process.
    static IN_WINDOW: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs what the test of this thread asked its spawns to run in their window, if anything.
pub(super) fn in_window() {
    IN_WINDOW.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook();
        }
    });
}

pub(crate) fn with_spawn_window<T>(
    hook: impl FnMut() + 'static,
    operation: impl FnOnce() -> T,
) -> T {
    IN_WINDOW.set(Some(Box::new(hook)));
    let result = operation();
    IN_WINDOW.set(None);
    result
}

pub(crate) fn inherits_file(pid: u32, value: usize, file: &fs::File) -> bool {
    // SAFETY: opens only the test's already verified child to inspect its handle table.
    let child = owned(unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) })
        .unwrap_or_else(|| panic!("cannot inspect the child: {}", io::Error::last_os_error()));
    holds(&child, value as HANDLE, file)
}

pub(crate) fn untrusted_log_job(log: &fs::File) -> OwnedHandle {
    let id = log_job_id(log).unwrap().unwrap();
    job_with_descriptor(&log_job_name(id), "D:P(A;;GA;;;WD)")
}

fn line(program: &str, arguments: &[&str]) -> String {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    let mut units = command_line(OsStr::new(program), &arguments).unwrap();
    assert_eq!(units.pop(), Some(0));
    String::from_utf16(&units).unwrap()
}

#[test]
fn a_process_that_is_exiting_counts_as_killed_before_its_exit_shows() {
    let denied = || Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
    let invalid = || Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32));
    // Windows refused to terminate a process whose exit began, which the handle does not
    // show yet.
    end_process(true, 7, denied, || Ok(false)).unwrap();
    // Other failures stand until the exit shows.
    let failure = end_process(true, 7, invalid, || Ok(false)).unwrap_err();
    assert_eq!(failure.raw_os_error(), Some(ERROR_INVALID_PARAMETER as i32));
    end_process(true, 7, invalid, || Ok(true)).unwrap();
    // Without terminate access, nothing is terminated, and only a shown exit succeeds.
    let refused = end_process(false, 7, || panic!("terminated"), || Ok(false)).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    end_process(false, 7, || panic!("terminated"), || Ok(true)).unwrap();
}

#[test]
fn a_registry_value_is_read_as_the_boot_identity_reads_it_and_a_missing_one_is_named() {
    let mut value = 0u32;
    let size = read_machine_value(BOOT_ID_KEY, "BootId", RRF_RT_REG_DWORD, &mut value).unwrap();
    assert_eq!(size, mem::size_of::<u32>());
    assert_eq!(u128::from(value).to_le_bytes(), boot_id().unwrap());

    let missing =
        read_machine_value(BOOT_ID_KEY, "nvx-missing", RRF_RT_REG_DWORD, &mut value).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    let message = missing.to_string();
    assert!(
        message.starts_with(&format!(
            "cannot read the registry value HKLM\\{BOOT_ID_KEY}\\nvx-missing: "
        )),
        "{message}"
    );
}

#[test]
fn a_restore_ready_client_that_closed_before_its_connection_was_accepted_is_read_to_its_end() {
    let pid = std::process::id();
    let receive_all = |listener: &mut ReadyListener| {
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while listener
            .receive(pid, &mut received, 64, Duration::from_millis(50))
            .unwrap()
        {
            assert!(Instant::now() < deadline, "the endpoint did not close");
        }
        received
    };
    // A fresh endpoint and its listener, as a restore binds them.
    let listen = || {
        let endpoint = format!(
            r"\\.\pipe\nvx-restore-ready-{}-{}",
            std::process::id(),
            crate::host::tests::unique_suffix()
        );
        let listener = ReadyListener::bind(&endpoint).unwrap();
        (endpoint, listener)
    };
    // A client that sent nothing, as a VMM that fails as it starts, and one that sent its
    // event, each closed before the listener accepted their connection: what they sent
    // remains to read, and then the end of the pipe.
    for sent in [&b""[..], b"the event\n"] {
        let (endpoint, mut listener) = listen();
        let mut client = fs::OpenOptions::new().write(true).open(&endpoint).unwrap();
        client.write_all(sent).unwrap();
        drop(client);
        assert_eq!(receive_all(&mut listener), sent);
    }
    // A client that closes once the listener accepted its connection.
    let (endpoint, mut listener) = listen();
    let client = fs::OpenOptions::new().write(true).open(&endpoint).unwrap();
    let mut received = Vec::new();
    assert!(
        listener
            .receive(pid, &mut received, 64, Duration::from_millis(50))
            .unwrap()
    );
    drop(client);
    assert_eq!(receive_all(&mut listener), b"");
}

#[test]
fn windows_refuses_to_terminate_a_process_that_exited_with_access_denied() {
    let mut child = spawn_locked(&mut sleeper()).unwrap();
    let pid = child.id();
    let start_time = process_start_time(pid).unwrap().unwrap();
    let process = open_process(pid, start_time).unwrap().unwrap();
    assert!(process.terminate);
    child.kill().unwrap();
    child.wait().unwrap();
    // SAFETY: the handle has terminate access.
    let terminated = unsafe { TerminateProcess(raw(&process.process), 1) } != 0;
    let error = io::Error::last_os_error();
    assert!(!terminated);
    assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    process.kill(pid).unwrap();
}

#[test]
fn a_wait_sleeps_a_remainder_below_a_millisecond_instead_of_waiting_a_tick() {
    assert_eq!(wait_step(Duration::ZERO), (0, Duration::ZERO));
    for remainder in [Duration::from_micros(300), Duration::from_micros(999)] {
        assert_eq!(wait_step(remainder), (0, remainder));
    }
    assert_eq!(wait_step(Duration::from_micros(1_999)), (1, Duration::ZERO));
    let infinite = Duration::from_millis(u64::from(INFINITE));
    assert_eq!(wait_step(infinite), (INFINITE - 1, Duration::ZERO));
    assert_eq!(wait_step(Duration::MAX), (INFINITE - 1, Duration::ZERO));
}

#[test]
fn a_wait_with_less_than_a_millisecond_left_ends_at_its_deadline() {
    let mut child = spawn_locked(&mut sleeper()).unwrap();
    let pid = child.id();
    let start_time = process_start_time(pid).unwrap().unwrap();
    let process = open_process(pid, start_time).unwrap().unwrap();
    let started = Instant::now();
    let mut waits = Vec::new();
    for _ in 0..20 {
        let deadline = Instant::now() + Duration::from_micros(300);
        waits.push((process.wait(deadline), Instant::now() >= deadline));
    }
    let elapsed = started.elapsed();
    child.kill().unwrap();
    child.wait().unwrap();
    for (wait, ended_after_deadline) in waits {
        assert_eq!(wait.unwrap(), Some(false));
        assert!(ended_after_deadline);
    }
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert!(process.wait(Instant::now()).unwrap().unwrap());
}

#[test]
fn command_lines_follow_the_c_runtime_rules() {
    assert_eq!(
        line(r"C:\Program Files\openvmm.exe", &["--a", "b c", ""]),
        r#""C:\Program Files\openvmm.exe" --a "b c" """#
    );
    assert_eq!(line("x", &[r#"say "hi""#]), r#""x" "say \"hi\"""#);
    assert_eq!(line("x", &[r#"a"b"#]), r#""x" a\"b"#);
    assert_eq!(line("x", &[r"dir\ with\"]), r#""x" "dir\ with\\""#);
    assert_eq!(line("x", &[r"a\\b"]), r#""x" a\\b"#);
    assert!(command_line(OsStr::new("x"), &[OsString::from("a\0b")]).is_err());
}

#[test]
fn children_inherit_only_their_standard_handles() {
    // An inheritable pipe stands in for a caller's own redirected standard output.
    let (mut leaked_reader, leaked_writer) = io::pipe().unwrap();
    let leaked = OwnedHandle::from(leaked_writer);
    // SAFETY: the handle is open and owned above.
    assert_ne!(
        unsafe { SetHandleInformation(raw(&leaked), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
        0
    );
    let (stdin, _stdin_writer) = io::pipe().unwrap();
    let (_stdout_reader, stdout) = io::pipe().unwrap();
    let stderr = stdout.try_clone().unwrap();
    let system = std::env::var_os("SystemRoot").unwrap();
    let cmd = Path::new(&system).join("System32").join("cmd.exe");
    let child = spawn_with_stdio(
        &cmd,
        &[OsString::from("/c"), OsString::from("ping -n 30 127.0.0.1")],
        &std::env::temp_dir(),
        [stdin.into(), stdout.into(), stderr.into()],
        &[],
        SpawnMode::Detached {
            breakaway_from_job: false,
        },
        None,
    )
    .unwrap();

    // The running child holds no copy of the leaked pipe, so closing ours ends it.
    drop(leaked);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut rest = Vec::new();
        let _ = sender.send(leaked_reader.read_to_end(&mut rest).map(|_| rest));
    });
    let rest = receiver.recv_timeout(Duration::from_secs(5));
    child.terminate_and_wait().unwrap();
    assert!(
        rest.expect("the child inherited the caller's pipe")
            .unwrap()
            .is_empty()
    );
}

/// Returns whether the handle `value` of `process` refers to the object that `ours` holds, as
/// a handle that the process inherited from this one does, under the same value.
fn holds(process: &OwnedHandle, value: HANDLE, ours: &impl AsRawHandle) -> bool {
    let mut copy = ptr::null_mut();
    // SAFETY: the process handle has full access, the value is only looked up in that
    // process, and the output pointer is valid.
    let duplicated = unsafe {
        DuplicateHandle(
            raw(process),
            value,
            GetCurrentProcess(),
            &mut copy,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } != 0;
    // A value that names no handle of the process names none of ours.
    let Some(copy) = duplicated.then(|| owned(copy)).flatten() else {
        return false;
    };
    // SAFETY: both handles are open.
    unsafe { CompareObjectHandles(raw(&copy), ours.as_raw_handle() as HANDLE) != 0 }
}

/// Returns whether `handle` is inheritable.
fn inheritable(handle: &impl AsRawHandle) -> bool {
    let mut flags = 0;
    // SAFETY: the handle is open, and the output pointer is valid.
    let read = unsafe { GetHandleInformation(handle.as_raw_handle() as HANDLE, &mut flags) };
    assert_ne!(read, 0, "{}", io::Error::last_os_error());
    flags & HANDLE_FLAG_INHERIT != 0
}

/// Makes `handle` inheritable, as native code or a parent may have left it.
fn make_inheritable(handle: &impl AsRawHandle) {
    // SAFETY: the handle is open.
    let set = unsafe {
        SetHandleInformation(
            handle.as_raw_handle() as HANDLE,
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    };
    assert_ne!(set, 0, "{}", io::Error::last_os_error());
}

#[test]
fn marking_a_handle_inheritable_sets_its_flag_or_reports_the_failure() {
    let (_reader, writer) = io::pipe().unwrap();
    assert!(!inheritable(&writer));
    mark_inheritable(raw(&writer)).unwrap();
    assert!(inheritable(&writer));

    let error = mark_inheritable(ptr::null_mut()).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(ERROR_INVALID_HANDLE as i32));
}

#[test]
fn children_inherit_the_allowed_handles_while_they_are_created() {
    let (_allowed_reader, allowed) = io::pipe().unwrap();
    // A handle that was inheritable before the spawn stays so.
    let (_kept_reader, kept) = io::pipe().unwrap();
    make_inheritable(&kept);
    let (_other_reader, other) = io::pipe().unwrap();
    make_inheritable(&other);
    assert!(!inheritable(&allowed));
    let (stdin, _stdin_writer) = io::pipe().unwrap();
    let (_stdout_reader, stdout) = io::pipe().unwrap();
    let stderr = stdout.try_clone().unwrap();
    let system = std::env::var_os("SystemRoot").unwrap();
    let ping = Path::new(&system).join("System32").join("PING.EXE");
    // A handle that the list names twice is inherited once.
    let inherit = [
        Inherited::new(&allowed),
        Inherited::new(&kept),
        Inherited::new(&allowed),
    ];
    let child = spawn_with_stdio(
        &ping,
        &["-n", "30", "127.0.0.1"].map(OsString::from),
        &std::env::temp_dir(),
        [stdin.into(), stdout.into(), stderr.into()],
        &inherit,
        SpawnMode::Detached {
            breakaway_from_job: false,
        },
        None,
    )
    .unwrap();
    let value = |handle: &io::PipeWriter| handle.as_raw_handle() as HANDLE;
    let (allowed_held, kept_held, other_held) = (
        holds(&child.process, value(&allowed), &allowed),
        holds(&child.process, value(&kept), &kept),
        holds(&child.process, value(&other), &other),
    );
    let (allowed_inheritable, kept_inheritable) = (inheritable(&allowed), inheritable(&kept));
    child.terminate_and_wait().unwrap();
    assert!(
        allowed_held && kept_held,
        "an allowed handle was not inherited"
    );
    assert!(!other_held, "a handle that was not allowed was inherited");
    assert!(!allowed_inheritable && kept_inheritable);
}

#[test]
fn batch_files_are_refused_before_cmd_could_read_their_arguments() {
    // Batch files that would leave a marker if they ran, with an argument that cmd.exe would
    // read as a second command.
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("ran");
    let injected = directory.path().join("injected");
    let arguments = [OsString::from(format!("x&echo>{}", injected.display()))];
    // A file named only `.cmd` is a batch file too, and Windows drops the trailing dot of a
    // name, so the last path names `trailing.cmd`.
    for (name, program) in [
        ("plain.cmd", "plain.cmd"),
        ("SHOUT.BAT", "SHOUT.BAT"),
        (".cmd", ".cmd"),
        ("trailing.cmd", "trailing.cmd."),
    ] {
        let script = format!("@echo ran>\"{}\"\r\n", marker.display());
        std::fs::write(directory.path().join(name), script).unwrap();
        let program = directory.path().join(program);
        let refused = |result: io::Result<LaunchedProcess>| {
            let error = result.err().expect("a batch file started");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        };
        let (stdin, _stdin_writer) = io::pipe().unwrap();
        let (_stdout_reader, stdout) = io::pipe().unwrap();
        let stderr = stdout.try_clone().unwrap();
        refused(spawn_with_stdio(
            &program,
            &arguments,
            directory.path(),
            [stdin.into(), stdout.into(), stderr.into()],
            &[],
            SpawnMode::Detached {
                breakaway_from_job: false,
            },
            None,
        ));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(!marker.exists() && !injected.exists());
}

#[test]
fn programs_whose_paths_pass_the_legacy_limit_start() {
    // `CreateProcessW` takes an application name of `MAX_PATH` or more UTF-16 code units, with
    // its NUL, only in the extended-length form.
    let directory = tempfile::tempdir().unwrap();
    let mut deep = directory.path().to_path_buf();
    while deep.as_os_str().encode_wide().count() < MAX_PATH as usize {
        deep.push("d".repeat(40));
    }
    fs::create_dir_all(&deep).unwrap();
    let system = std::env::var_os("SystemRoot").unwrap();
    let program = deep.join("cmd.exe");
    fs::copy(
        Path::new(&system).join("System32").join("cmd.exe"),
        &program,
    )
    .unwrap();
    let (stdin, _stdin_writer) = io::pipe().unwrap();
    let (_stdout_reader, stdout) = io::pipe().unwrap();
    let stderr = stdout.try_clone().unwrap();
    let child = spawn_with_stdio(
        &program,
        &["/c", "exit 7"].map(OsString::from),
        &std::env::temp_dir(),
        [stdin.into(), stdout.into(), stderr.into()],
        &[],
        SpawnMode::Detached {
            breakaway_from_job: false,
        },
        None,
    )
    .unwrap();
    assert_eq!(
        child.wait_timeout(Duration::from_secs(30)).unwrap(),
        Some(7)
    );
}

#[test]
fn concurrent_spawns_that_allow_one_handle_all_inherit_it_and_restore_it() {
    /// Threads that spawn at once.
    const THREADS: usize = 4;
    /// Spawns of each thread.
    const SPAWNS: usize = 16;
    let (_shared_reader, shared) = io::pipe().unwrap();
    assert!(!inheritable(&shared));
    let system = std::env::var_os("SystemRoot").unwrap();
    let ping = Path::new(&system).join("System32").join("PING.EXE");
    // Each spawn reads the handle's inheritability while others may have made it inheritable
    // for their own spawns, and must neither take that for the handle's own nor find the
    // handle no longer inheritable when it creates its process.
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let value = shared.as_raw_handle() as HANDLE;
                for _ in 0..SPAWNS {
                    let (stdin, _stdin_writer) = io::pipe().unwrap();
                    let (_stdout_reader, stdout) = io::pipe().unwrap();
                    let stderr = stdout.try_clone().unwrap();
                    let child = spawn_with_stdio(
                        &ping,
                        &["-n", "30", "127.0.0.1"].map(OsString::from),
                        &std::env::temp_dir(),
                        [stdin.into(), stdout.into(), stderr.into()],
                        &[Inherited::new(&shared)],
                        SpawnMode::Detached {
                            breakaway_from_job: false,
                        },
                        None,
                    )
                    .unwrap();
                    let held = holds(&child.process, value, &shared);
                    child.terminate_and_wait().unwrap();
                    assert!(held, "a spawn did not inherit the allowed handle");
                }
            });
        }
    });
    assert!(
        !inheritable(&shared),
        "the spawns left the handle inheritable"
    );
}

#[test]
fn a_spawn_that_panics_in_its_window_restores_the_handles_and_lets_other_spawns_run() {
    /// Spawns a stand-in VMM, `cmd /c exit 0`, that is allowed the handles `inherit`.
    fn stand_in(inherit: &[Inherited<'_>]) -> io::Result<LaunchedProcess> {
        let system = std::env::var_os("SystemRoot").unwrap();
        let cmd = Path::new(&system).join("System32").join("cmd.exe");
        let (stdin, _stdin_writer) = io::pipe()?;
        let (_stdout_reader, stdout) = io::pipe()?;
        let stderr = stdout.try_clone()?;
        spawn_with_stdio(
            &cmd,
            &["/c", "exit", "0"].map(OsString::from),
            &std::env::temp_dir(),
            [stdin.into(), stdout.into(), stderr.into()],
            inherit,
            SpawnMode::Detached {
                breakaway_from_job: false,
            },
            None,
        )
    }

    let (_shared_reader, shared) = io::pipe().unwrap();
    // The panic unwinds out of the window with the handles inheritable and the lock held,
    // which it poisons, and this thread lives on.
    IN_WINDOW.set(Some(Box::new(|| panic!("a panic in the window"))));
    let panicked = std::panic::catch_unwind(|| stand_in(&[Inherited::new(&shared)])).is_err();
    IN_WINDOW.set(None);
    assert!(panicked, "the spawn did not panic in its window");
    assert!(
        !inheritable(&shared),
        "the spawn left the handle inheritable"
    );
    // Another thread's spawn takes the lock all the same.
    let (sender, spawned) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(stand_in(&[]));
    });
    let other = spawned
        .recv_timeout(WINDOW_TIMEOUT)
        .expect("a spawn after the panic did not take the lock")
        .unwrap();
    other
        .terminate_and_wait()
        .expect("the stand-in did not exit");
}

/// The longest wait of the tests of a spawn's window.
const WINDOW_TIMEOUT: Duration = Duration::from_secs(30);

/// A process that a test spawned, which is killed and waited for when it is dropped, also
/// when the test fails.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Returns a command that runs for a minute, without standard streams.
fn sleeper() -> std::process::Command {
    let mut command = std::process::Command::new("ping");
    command
        .args(["-n", "60", "127.0.0.1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

/// Spawns `command` under a `SpawnLock`, which it releases once the process exists, so that
/// the process inherits no handle that a spawn of a VMM makes inheritable meanwhile.
fn spawn_locked(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    let _lock = lock_spawns();
    command.spawn()
}

/// A spawn of a stand-in VMM, with a log as its standard output and error, as the crate's spawn
/// of a VMM passes the VMM its launch's log, that another thread runs and holds in
/// its window, with the log's handles inheritable, until it is released.
#[cfg(feature = "cli")]
struct HeldSpawn {
    /// The log.
    log: std::path::PathBuf,
    /// The log's identity, as its claim is checked.
    identity: (u64, u64),
    /// Releases the spawn from its window when it sends, or when it is dropped.
    release: std::sync::mpsc::Sender<()>,
    /// The thread of the spawn, which returns the stand-in.
    spawn: thread::JoinHandle<io::Result<LaunchedProcess>>,
}

#[cfg(feature = "cli")]
impl HeldSpawn {
    /// Starts the spawn of `cmd /c exit 0`, outside any job, with its log in `directory`, and
    /// returns once it is in its window.
    fn start(directory: &Path) -> Self {
        let system = std::env::var_os("SystemRoot").unwrap();
        let cmd = Path::new(&system).join("System32").join("cmd.exe");
        Self::start_with(directory, cmd, &["/c", "exit", "0"], false)
    }

    /// Starts the spawn of a stand-in that runs for a minute, `ping`, in the job of its log,
    /// as the crate's spawn of a VMM starts it, with its log in `directory`, and returns once it
    /// is in its window.
    fn start_in_job(directory: &Path) -> Self {
        let system = std::env::var_os("SystemRoot").unwrap();
        let ping = Path::new(&system).join("System32").join("PING.EXE");
        Self::start_with(directory, ping, &["-n", "60", "127.0.0.1"], true)
    }

    /// Starts the spawn of `program` with `arguments`, in the job of its log if `in_job`, with
    /// its log in `directory`, and returns once it is in its window.
    fn start_with(
        directory: &Path,
        program: std::path::PathBuf,
        arguments: &[&str],
        in_job: bool,
    ) -> Self {
        let log = directory.join("vmm.log");
        let file = fs::File::create(&log).unwrap();
        let identity = file_identity(&log).unwrap();
        let job = in_job.then(|| {
            create_log_job(&file)
                .unwrap()
                .expect("a log on a disk volume has a job")
        });
        let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        let (entered, in_window) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let spawn = thread::spawn(move || {
            IN_WINDOW.set(Some(Box::new(move || {
                let _ = entered.send(());
                // A test that fails drops its sender, which ends the wait.
                let _ = released.recv_timeout(WINDOW_TIMEOUT);
            })));
            let (stdin, _stdin_writer) = io::pipe()?;
            let stderr = file.try_clone()?;
            spawn_with_stdio(
                &program,
                &arguments,
                &std::env::temp_dir(),
                [stdin.into(), file.into(), stderr.into()],
                &[],
                SpawnMode::Detached {
                    breakaway_from_job: false,
                },
                job,
            )
        });
        in_window
            .recv_timeout(WINDOW_TIMEOUT)
            .expect("the spawn did not reach its window");
        Self {
            log,
            identity,
            release,
            spawn,
        }
    }

    /// Releases the spawn from its window, and returns the stand-in once it is created, with
    /// the log and its identity.
    fn stand_in(self) -> (LaunchedProcess, std::path::PathBuf, (u64, u64)) {
        let _ = self.release.send(());
        let stand_in = self.spawn.join().unwrap().unwrap();
        (stand_in, self.log, self.identity)
    }

    /// Releases the spawn from its window, and returns once the stand-in has exited, with the
    /// log and its identity.
    fn finish(self) -> (std::path::PathBuf, (u64, u64)) {
        let (stand_in, log, identity) = self.stand_in();
        stand_in
            .terminate_and_wait()
            .expect("the stand-in did not exit");
        (log, identity)
    }
}

/// Returns whether the claim on the log `log`, the file `identity`, is released within
/// `timeout`.
#[cfg(feature = "cli")]
pub(crate) fn claim_released_within(log: &Path, identity: (u64, u64), timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !log_claim_held(log, identity).unwrap() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(feature = "cli")]
#[test]
fn a_process_spawned_under_the_spawn_lock_does_not_inherit_a_vmms_log() {
    let directory = tempfile::tempdir().unwrap();
    let held = HeldSpawn::start(directory.path());
    // The spawn of the other process waits for the window to close.
    let other = thread::spawn(|| spawn_locked(&mut sleeper()).map(Running));
    thread::sleep(Duration::from_millis(500));
    let waited = !other.is_finished();
    let (log, identity) = held.finish();
    let mut other = other.join().unwrap().unwrap();
    // The log's claim is released once the stand-in has exited, while the other process
    // runs.
    let released = claim_released_within(&log, identity, WINDOW_TIMEOUT);
    let running = other.0.try_wait().unwrap().is_none();
    drop(other);
    assert!(
        waited,
        "a spawn under the spawn lock did not wait for the window"
    );
    assert!(
        released,
        "a process spawned under the spawn lock held the log"
    );
    assert!(
        running,
        "the process spawned under the spawn lock exited early"
    );
}

#[cfg(feature = "cli")]
#[test]
fn a_process_spawned_without_the_spawn_lock_in_a_window_holds_the_vmms_log() {
    let directory = tempfile::tempdir().unwrap();
    let held = HeldSpawn::start(directory.path());
    // `std::process::Command` passes the process every handle of this one that is
    // inheritable, the log's among them in the window.
    let other = sleeper().spawn().map(Running);
    let (log, identity) = held.finish();
    let mut other = other.unwrap();
    // The stand-in ran outside a job, so the log's handles are its claim, which the process
    // holds after the stand-in has exited, for longer than a recovery checks a held claim
    // again, as long as it runs.
    let kept = !claim_released_within(&log, identity, Duration::from_secs(2));
    let running = other.0.try_wait().unwrap().is_none();
    drop(other);
    let released = claim_released_within(&log, identity, WINDOW_TIMEOUT);
    assert!(running, "the process spawned in the window exited early");
    assert!(kept, "a process spawned in the window did not hold the log");
    assert!(released, "the log stayed held after the process exited");
}

#[cfg(feature = "cli")]
#[test]
fn a_process_spawned_in_the_window_of_a_vmm_in_its_logs_job_holds_the_log_but_not_its_claim() {
    let directory = tempfile::tempdir().unwrap();
    let held = HeldSpawn::start_in_job(directory.path());
    // The process inherits the log in the window, and the job's handle with it, but does not
    // join the job.
    let other = sleeper().spawn().map(Running);
    let (stand_in, log, identity) = held.stand_in();
    let mut other = other.unwrap();
    let held_while_running = log_claim_held(&log, identity).unwrap();
    stand_in
        .terminate_and_wait()
        .expect("the stand-in did not exit");
    // Once the stand-in has exited, the job holds no process, and the claim is released, while
    // the process still holds the log.
    let released = claim_released_within(&log, identity, WINDOW_TIMEOUT);
    let holds = held_open(&log);
    let running = other.0.try_wait().unwrap().is_none();
    drop(other);
    assert!(running, "the process spawned in the window exited early");
    assert!(
        held_while_running,
        "the claim was released while the stand-in ran in its log's job"
    );
    assert!(
        holds,
        "the process spawned in the window did not hold the log"
    );
    assert!(
        released,
        "a process spawned in the window held the claim of a VMM in its log's job"
    );
}

#[test]
fn a_log_has_one_job_at_a_time() {
    let directory = tempfile::tempdir().unwrap();
    let log = fs::File::create(directory.path().join("vmm.log")).unwrap();
    let job = create_log_job(&log)
        .unwrap()
        .expect("a log on a disk volume has a job");
    let error = create_log_job(&log).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    // A job that no process holds is gone.
    drop(job);
    assert!(create_log_job(&log).unwrap().is_some());
}

/// Creates a job object named `name`, NUL-terminated, whose security descriptor is `sddl`, in
/// the security descriptor definition language.
fn job_with_descriptor(name: &[u16], sddl: &str) -> OwnedHandle {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };

    let sddl = wide(sddl);
    let mut descriptor = ptr::null_mut();
    // SAFETY: the string is NUL-terminated, and the output pointer is valid.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    };
    assert_ne!(converted, 0, "{}", io::Error::last_os_error());
    let attributes = SECURITY_ATTRIBUTES {
        nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: the name is NUL-terminated, and the attributes hold a valid descriptor.
    let job = owned(unsafe { CreateJobObjectW(&attributes, name.as_ptr()) });
    // SAFETY: the conversion allocated the descriptor, which nothing uses any more.
    unsafe { LocalFree(descriptor) };
    job.unwrap_or_else(|| panic!("cannot create a job: {}", io::Error::last_os_error()))
}

#[cfg(feature = "cli")]
#[test]
fn a_job_that_is_not_the_users_under_the_name_of_a_logs_job_is_not_the_logs() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("vmm.log");
    let log = fs::File::create(&path).unwrap();
    let identity = file_identity(&path).unwrap();
    let id = opened_file_id(&log).unwrap();
    // As jobs of other users look to this one: one that allows it nothing, and one that allows
    // every user, whose processes another user could choose.
    for sddl in ["D:P", "D:P(A;;GA;;;WD)"] {
        let other = job_with_descriptor(&log_job_name(id), sddl);
        // A spawn starts the VMM without a job rather than in that one...
        assert!(create_log_job(&log).unwrap().is_none(), "{sddl}");
        // ...and the claim is the log's handles, which this test holds, whatever that job
        // holds: none of its processes.
        assert_eq!(log_job_processes(id).unwrap(), None, "{sddl}");
        assert!(log_claim_held(&path, identity).unwrap(), "{sddl}");
        drop(other);
    }
    drop(log);
    assert!(!log_claim_held(&path, identity).unwrap());
}

#[cfg(feature = "cli")]
#[test]
fn an_object_of_another_type_under_the_name_of_a_logs_job_is_not_the_logs() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("vmm.log");
    let log = fs::File::create(&path).unwrap();
    let identity = file_identity(&path).unwrap();
    let id = opened_file_id(&log).unwrap();
    let name = log_job_name(id);
    // An event shares the namespace of jobs, so both the creation and the opening of a job
    // under its name fail, with ERROR_INVALID_HANDLE.
    // SAFETY: the name is NUL-terminated.
    let event = owned(unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) })
        .unwrap_or_else(|| panic!("cannot create an event: {}", io::Error::last_os_error()));
    // A spawn starts the VMM without a job...
    assert!(create_log_job(&log).unwrap().is_none());
    // ...and the claim is the log's handles, which this test holds.
    assert_eq!(log_job_processes(id).unwrap(), None);
    assert!(log_claim_held(&path, identity).unwrap());
    drop(log);
    assert!(!log_claim_held(&path, identity).unwrap());
    drop(event);
}

/// Puts a symbolic link of the object manager under the name `name` of the `Local\`
/// namespace, NUL-terminated, to the object that the object manager names `target`, as
/// another user that may create objects in the namespace could, and returns it: the link
/// lasts until it is closed.
fn local_link(name: &[u16], target: &[u16]) -> OwnedHandle {
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Win32::Foundation::{NTSTATUS, OBJ_CASE_INSENSITIVE, UNICODE_STRING};

    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtCreateSymbolicLinkObject(
            link: *mut HANDLE,
            access: u32,
            attributes: *const OBJECT_ATTRIBUTES,
            target: *const UNICODE_STRING,
        ) -> NTSTATUS;
    }
    /// Every right to a symbolic link, which `ntifs.h` defines.
    const SYMBOLIC_LINK_ALL_ACCESS: u32 = 0x000f_0001;

    let name = name.strip_suffix(&[0]).unwrap_or(name);
    let separator = name
        .iter()
        .rposition(|&unit| unit == u16::from(b'\\'))
        .unwrap();
    let mut path = local_directory().unwrap();
    path.extend_from_slice(&name[separator..]);
    let string = |units: &[u16]| UNICODE_STRING {
        Length: u16::try_from(mem::size_of_val(units)).unwrap(),
        MaximumLength: u16::try_from(mem::size_of_val(units)).unwrap(),
        Buffer: units.as_ptr().cast_mut(),
    };
    let (path_string, target_string) = (string(&path), string(target));
    let attributes = OBJECT_ATTRIBUTES {
        Length: mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        ObjectName: &path_string,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..OBJECT_ATTRIBUTES::default()
    };
    let mut link = ptr::null_mut();
    // SAFETY: the attributes, the names that they and the target point to, and the output
    // outlive the call.
    let status = unsafe {
        NtCreateSymbolicLinkObject(
            &mut link,
            SYMBOLIC_LINK_ALL_ACCESS,
            &attributes,
            &target_string,
        )
    };
    assert!(
        status >= 0,
        "cannot create a link: {}",
        status_error(status)
    );
    owned(link).unwrap()
}

#[test]
fn vm_spawns_refuse_untrusted_log_job_names_before_creating_a_child() {
    use crate::host::spawn::{self, VmmCommand};
    use crate::protocol::CAPABILITY_LEN;

    let directory = tempfile::tempdir().unwrap();
    let log = fs::File::create(directory.path().join("vmm.log")).unwrap();
    let id = log_job_id(&log).unwrap().unwrap();
    let name = log_job_name(id);
    let system = std::env::var_os("SystemRoot").unwrap();
    let command = VmmCommand {
        program: Path::new(&system).join("System32").join("cmd.exe"),
        arguments: ["/c", "exit", "0"].map(OsString::from).to_vec(),
        working_dir: directory.path().to_path_buf(),
        breakaway_from_job: false,
        inherit: Vec::new(),
    };
    let refused = || {
        let entered = Rc::new(Cell::new(false));
        let observed = Rc::clone(&entered);
        let result = with_spawn_window(
            move || observed.set(true),
            || {
                spawn::spawn_vm_with_mode(
                    &command,
                    &[7; CAPABILITY_LEN],
                    log.try_clone().unwrap(),
                    false,
                )
            },
        );
        let error = match result {
            Err(error) => error,
            Ok(child) => {
                child
                    .kill_and_confirm_exit()
                    .expect("the unexpected child did not exit");
                panic!("an untrusted log-job name started a child");
            }
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(
            !entered.get(),
            "a refused spawn entered the creation window"
        );
    };

    for sddl in ["D:P", "D:P(A;;GA;;;WD)"] {
        let other = job_with_descriptor(&name, sddl);
        refused();
        drop(other);
    }
    // SAFETY: the name is NUL-terminated; this event occupies only this test's fresh log name.
    let event = owned(unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) }).unwrap();
    refused();
    drop(event);

    let other_log = fs::File::create(directory.path().join("other.log")).unwrap();
    let other = create_log_job(&other_log).unwrap().unwrap();
    let link = local_link(&name, &object_name(raw(&other)).unwrap());
    refused();
    drop(link);
    drop(other);
    let elsewhere: Vec<u16> = local_directory()
        .unwrap()
        .into_iter()
        .chain(format!(r"\nvx-vm-spawn-{:032x}", id.1).encode_utf16())
        .collect();
    let link = local_link(&name, &elsewhere);
    refused();
    drop(link);

    let entered = Rc::new(Cell::new(false));
    let observed = Rc::clone(&entered);
    let child = with_spawn_window(
        move || observed.set(true),
        || spawn::spawn_vm_with_mode(&command, &[7; CAPABILITY_LEN], log, false),
    )
    .unwrap();
    child
        .kill_and_confirm_exit()
        .expect("the trusted child did not exit");
    assert!(
        entered.get(),
        "the successful spawn bypassed the observation"
    );
}

#[cfg(feature = "cli")]
#[test]
fn what_a_link_under_the_name_of_a_logs_job_leads_to_is_not_the_logs() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("vmm.log");
    let log = fs::File::create(&path).unwrap();
    let identity = file_identity(&path).unwrap();
    let id = opened_file_id(&log).unwrap();
    let name = log_job_name(id);
    // An empty job of the user, as that of another log whose VMM has exited while a process
    // spawned in its window still holds the job.
    let other = fs::File::create(directory.path().join("other.log")).unwrap();
    let other = create_log_job(&other)
        .unwrap()
        .expect("a log on a disk volume has a job");
    // A link under the name of the log's job, which no job holds, to that one.
    let link = local_link(&name, &object_name(raw(&other)).unwrap());
    // A claim check leaves the job that the link leads to aside, and the claim is the log's
    // handles, which this test holds, where that empty job would have released it...
    assert_eq!(log_job_processes(id).unwrap(), None);
    assert!(log_claim_held(&path, identity).unwrap());
    // ...and a spawn starts the VMM without a job, rather than in the other log's.
    assert!(create_log_job(&log).unwrap().is_none());
    drop(link);
    // A link into a directory that does not exist leads to no object at all.
    let directory_name = local_directory().unwrap();
    let missing: Vec<u16> = directory_name
        .iter()
        .copied()
        .chain(format!(r"\nvx-missing-{:032x}\job", id.1).encode_utf16())
        .collect();
    let link = local_link(&name, &missing);
    assert_eq!(log_job_processes(id).unwrap(), None);
    assert!(log_claim_held(&path, identity).unwrap());
    assert!(create_log_job(&log).unwrap().is_none());
    drop(link);
    // A link to a name that no object holds leads the creation of a job there, which a spawn
    // drops, and a claim check, which finds no job at the end of the link, follows the log's
    // handles.
    let elsewhere: Vec<u16> = directory_name
        .iter()
        .copied()
        .chain(format!(r"\nvx-elsewhere-{:032x}", id.1).encode_utf16())
        .collect();
    let link = local_link(&name, &elsewhere);
    assert!(create_log_job(&log).unwrap().is_none());
    assert_eq!(log_job_processes(id).unwrap(), None);
    assert!(log_claim_held(&path, identity).unwrap());
    drop(link);
    // Without the links, the log takes a job of its own.
    drop(other);
    assert!(create_log_job(&log).unwrap().is_some());
    drop(log);
    assert!(!log_claim_held(&path, identity).unwrap());
}

#[cfg(feature = "cli")]
#[test]
fn a_log_is_released_once_no_reader_or_writer_holds_it_open() {
    use windows_sys::Win32::Storage::FileSystem::DELETE;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("vmm.log");
    let log = fs::File::create(&path).unwrap();
    assert!(!log_released(&path).unwrap());
    drop(log);
    let reader = fs::File::open(&path).unwrap();
    assert!(!log_released(&path).unwrap());
    drop(reader);
    // The run removing its log and another run checking for abandonment must share deletion.
    let deleting = OpenOptions::new().access_mode(DELETE).open(&path).unwrap();
    assert!(log_released(&path).unwrap());
    drop(deleting);
    assert!(log_released(&path).unwrap());
    let missing = log_released(&directory.path().join("missing.log")).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
}

#[cfg(feature = "cli")]
#[test]
fn a_vmm_never_starts_outside_a_job_that_a_claim_check_takes_for_its_logs() {
    let directory = tempfile::tempdir().unwrap();
    let log = fs::File::create(directory.path().join("vmm.log")).unwrap();
    let id = opened_file_id(&log).unwrap();
    // A job of the user that allows the user to query it alone, which a creation of the log's
    // job cannot open, but which a claim check takes for the log's.
    let job = job_with_descriptor(&log_job_name(id), "D:P(A;;0x20004;;;OW)");
    assert_eq!(log_job_processes(id).unwrap(), Some(0));
    let error = create_log_job(&log).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    drop(job);
    assert!(create_log_job(&log).unwrap().is_some());
}

#[test]
fn a_vmm_whose_log_is_no_file_of_a_disk_volume_is_refused() {
    use crate::host::spawn::{self, VmmCommand};
    use crate::protocol::CAPABILITY_LEN;

    let null = OpenOptions::new().write(true).open("NUL").unwrap();
    assert!(create_log_job(&null).unwrap().is_none());
    let (_reader, writer) = io::pipe().unwrap();
    let pipe = fs::File::from(OwnedHandle::from(writer));
    assert!(create_log_job(&pipe).unwrap().is_none());
    // A pipe has an identity that a claim check can match, but no file ID: a claim check, as
    // a spawn does, takes it for a log without a job.
    #[cfg(feature = "cli")]
    assert!(opened_file_identity(&pipe).is_ok());
    assert_eq!(log_job_id(&null).unwrap(), None);
    assert_eq!(log_job_id(&pipe).unwrap(), None);
    let system = std::env::var_os("SystemRoot").unwrap();
    let cmd = Path::new(&system).join("System32").join("cmd.exe");
    let command = VmmCommand {
        program: cmd,
        arguments: ["/c", "exit", "0"].map(OsString::from).to_vec(),
        working_dir: std::env::temp_dir(),
        breakaway_from_job: false,
        inherit: Vec::new(),
    };
    for log in [null, pipe] {
        let error = match spawn::spawn_vm_with_mode(&command, &[7; CAPABILITY_LEN], log, false) {
            Err(error) => error,
            Ok(child) => {
                child
                    .kill_and_confirm_exit()
                    .expect("the unexpected child did not exit");
                panic!("a spawn accepted a log without a job");
            }
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }
}

#[test]
fn the_jobs_of_logs_whose_file_ids_share_their_low_64_bits_are_distinct() {
    // ReFS keeps the 128-bit file IDs of its files unique, but not their low 64 bits, which
    // its file indices are, and every store of a session names its jobs in one namespace.
    assert_ne!(log_job_name((7, 1)), log_job_name((7, (1 << 64) | 1)));
    assert_ne!(log_job_name((7, 1)), log_job_name((8, 1)));
}

/// Returns whether any process holds the file at `path` open: an open that shares nothing
/// then fails with a sharing violation.
#[cfg(feature = "cli")]
fn held_open(path: &Path) -> bool {
    match OpenOptions::new().read(true).share_mode(0).open(path) {
        Ok(_) => false,
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => true,
        Err(error) => panic!("cannot open {}: {error}", path.display()),
    }
}

#[test]
fn a_thread_that_holds_the_spawn_lock_spawns_under_it_until_its_last_lock_is_dropped() {
    let first = lock_spawns();
    let second = lock_spawns();
    // Neither a spawn of a VMM nor a spawn under the lock waits for the thread's own hold.
    let (stdin, _stdin_writer) = io::pipe().unwrap();
    let (_stdout_reader, stdout) = io::pipe().unwrap();
    let stderr = stdout.try_clone().unwrap();
    let system = std::env::var_os("SystemRoot").unwrap();
    let cmd = Path::new(&system).join("System32").join("cmd.exe");
    let vmm = spawn_with_stdio(
        &cmd,
        &["/c", "exit", "0"].map(OsString::from),
        &std::env::temp_dir(),
        [stdin.into(), stdout.into(), stderr.into()],
        &[],
        SpawnMode::Detached {
            breakaway_from_job: false,
        },
        None,
    )
    .unwrap();
    let other = spawn_locked(&mut sleeper()).map(Running).unwrap();
    // The hold lasts until the thread's last lock is dropped, whichever that is.
    let (taken, acquired) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        let _lock = lock_spawns();
        let _ = taken.send(());
    });
    drop(first);
    let early = acquired.recv_timeout(Duration::from_millis(200)).is_ok();
    drop(second);
    let late = acquired.recv_timeout(WINDOW_TIMEOUT).is_ok();
    waiter.join().unwrap();
    vmm.terminate_and_wait().expect("the stand-in did not exit");
    drop(other);
    assert!(
        !early,
        "another thread took the lock while this one held it"
    );
    assert!(late, "another thread could not take the lock once released");
}

#[test]
fn a_foreground_child_ends_with_its_spawn_and_a_detached_one_outlives_it() {
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    let directory = tempfile::tempdir().unwrap();
    let system = std::env::var_os("SystemRoot").unwrap();
    let ping = Path::new(&system).join("System32").join("PING.EXE");
    // A stand-in that runs for a minute in the job of its log, as the spawn of a VMM starts it,
    // and a handle of this test to that job.
    let start = |name: &str, mode| {
        let log = fs::File::create(directory.path().join(name)).unwrap();
        let job = create_log_job(&log)
            .unwrap()
            .expect("a log on a disk volume has a job");
        let log_job = job.try_clone().unwrap();
        let (stdin, _stdin_writer) = io::pipe().unwrap();
        let stderr = log.try_clone().unwrap();
        let child = spawn_with_stdio(
            &ping,
            &["-n", "60", "127.0.0.1"].map(OsString::from),
            &std::env::temp_dir(),
            [stdin.into(), log.into(), stderr.into()],
            &[],
            mode,
            Some(job),
        )
        .unwrap();
        (child, log_job)
    };
    let (foreground, log_job) = start("foreground.log", SpawnMode::Foreground);
    let (detached, _) = start(
        "detached.log",
        SpawnMode::Detached {
            breakaway_from_job: false,
        },
    );
    let (foreground_process, _) = foreground.pin().unwrap();
    let (detached_process, _) = detached.pin().unwrap();
    // The foreground child's own job nests in the job of its log, which the child stays in.
    let mut in_log_job = 0;
    // SAFETY: both handles are open, and the output pointer is valid.
    let queried = unsafe {
        IsProcessInJob(
            raw(&foreground_process.process),
            raw(&log_job),
            &mut in_log_job,
        )
    } != 0;
    // Releasing the spawn of the foreground child closes its job, which ends it, but leaves the
    // detached child running.
    drop(foreground);
    let ended = foreground_process
        .wait(Instant::now() + WINDOW_TIMEOUT)
        .unwrap();
    let running = detached_process.wait(Instant::now()).unwrap();
    detached
        .terminate_and_wait()
        .expect("the detached child did not exit");
    assert!(queried, "{}", io::Error::last_os_error());
    assert_ne!(
        in_log_job, 0,
        "the foreground child left the job of its log"
    );
    assert_eq!(
        ended,
        Some(true),
        "the foreground child outlived the spawn that held its job"
    );
    assert_eq!(
        running,
        Some(false),
        "the detached child ended with its spawn"
    );
}

/// A process whose exit a debugger, a thread of the test, holds once the exit has begun, as
/// Windows holds the exit of a terminated process until a driver completes or cancels its pending
/// I/O: Windows signals the exit of a debugged process only once its debugger continues the event
/// of that exit, which this one does when it is released, or dropped.
pub(crate) struct HeldExit {
    /// The process, held with every access, to end it when the test did not.
    process: OwnedHandle,
    /// The process's ID.
    pid: u32,
    /// Lets the process exit when it sends or is dropped.
    release: Option<std::sync::mpsc::Sender<()>>,
    /// The debugger.
    debugger: Option<thread::JoinHandle<()>>,
}

impl HeldExit {
    /// Starts `PING.EXE`, which runs for a minute, under a debugger that holds its exit.
    pub(crate) fn start() -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, DBG_CONTINUE};
        use windows_sys::Win32::System::Diagnostics::Debug::{
            CREATE_PROCESS_DEBUG_EVENT, ContinueDebugEvent, DEBUG_EVENT, EXIT_PROCESS_DEBUG_EVENT,
            LOAD_DLL_DEBUG_EVENT, WaitForDebugEvent,
        };
        use windows_sys::Win32::System::Threading::{
            CREATE_NO_WINDOW, CreateProcessW, DEBUG_ONLY_THIS_PROCESS, PROCESS_INFORMATION,
            STARTUPINFOW,
        };

        let (started, debuggee) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        // A debugger receives the events of a process on the thread that started it.
        let debugger = thread::spawn(move || {
            let system = std::env::var_os("SystemRoot").unwrap();
            let ping = Path::new(&system).join("System32").join("PING.EXE");
            let arguments = ["-n", "60", "127.0.0.1"].map(OsString::from);
            let mut command_line = match command_line(ping.as_os_str(), &arguments) {
                Ok(line) => line,
                Err(error) => {
                    let _ = started.send(Err(error));
                    return;
                }
            };
            let startup = STARTUPINFOW {
                cb: mem::size_of::<STARTUPINFOW>() as u32,
                ..Default::default()
            };
            let mut information = PROCESS_INFORMATION::default();
            // SAFETY: the command line is mutable and NUL-terminated, the structures outlive the
            // call, and the child inherits no handle.
            let created = unsafe {
                CreateProcessW(
                    ptr::null(),
                    command_line.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    DEBUG_ONLY_THIS_PROCESS | CREATE_NO_WINDOW,
                    ptr::null(),
                    ptr::null(),
                    &startup,
                    &mut information,
                )
            } != 0;
            if !created {
                let _ = started.send(Err(io::Error::last_os_error()));
                return;
            }
            drop(owned(information.hThread));
            let process = owned(information.hProcess).expect("CreateProcessW returned a process");
            let _ = started.send(Ok((process, information.dwProcessId)));
            loop {
                let mut event = DEBUG_EVENT::default();
                // SAFETY: the output pointer is valid.
                if unsafe { WaitForDebugEvent(&mut event, INFINITE) } == 0 {
                    return;
                }
                match event.dwDebugEventCode {
                    // SAFETY: the union holds the information of the event's code, whose file
                    // handle the debugger closes.
                    CREATE_PROCESS_DEBUG_EVENT => unsafe {
                        CloseHandle(event.u.CreateProcessInfo.hFile);
                    },
                    // SAFETY: as above.
                    LOAD_DLL_DEBUG_EVENT => unsafe {
                        CloseHandle(event.u.LoadDll.hFile);
                    },
                    EXIT_PROCESS_DEBUG_EVENT => {
                        let _ = released.recv();
                    }
                    _ => {}
                }
                // SAFETY: the event is this thread's debuggee's.
                unsafe { ContinueDebugEvent(event.dwProcessId, event.dwThreadId, DBG_CONTINUE) };
                if event.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT {
                    return;
                }
            }
        });
        let (process, pid) = debuggee.recv().unwrap().unwrap();
        Self {
            process,
            pid,
            release: Some(release),
            debugger: Some(debugger),
        }
    }

    /// Returns the process's ID.
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Returns whether the process has begun its exit, as its termination begins it, although
    /// the debugger holds the exit.
    #[cfg(feature = "cli")]
    pub(crate) fn exiting(&self) -> bool {
        use windows_sys::Win32::Foundation::STILL_ACTIVE;
        use windows_sys::Win32::System::Threading::GetExitCodeProcess;

        let mut status = 0u32;
        // SAFETY: the handle has every access, and the output pointer is valid.
        assert_ne!(
            unsafe { GetExitCodeProcess(raw(&self.process), &mut status) },
            0
        );
        status != STILL_ACTIVE as u32
    }

    /// Lets the process exit, once it has begun to, and waits for its debugger to end.
    pub(crate) fn release(&mut self) {
        drop(self.release.take());
        if let Some(debugger) = self.debugger.take() {
            debugger.join().unwrap();
        }
    }
}

impl Drop for HeldExit {
    fn drop(&mut self) {
        if self.debugger.is_some() {
            // A process that the test did not end begins its exit, which its debugger then lets
            // it finish.
            // SAFETY: the handle has every access.
            unsafe { TerminateProcess(raw(&self.process), 1) };
            self.release();
        }
    }
}

/// The variable that marks the test helper that [`in_private_console`] runs.
#[cfg(feature = "cli")]
const PRIVATE_CONSOLE: &str = "NVX_TEST_PRIVATE_CONSOLE";

/// Runs `test`, an ignored test of this test executable, in a console of its own, where it may
/// raise Ctrl-C, which reaches every process of a console, with [`interrupt_private_console`],
/// and returns its output.
#[cfg(feature = "cli")]
pub(crate) fn in_private_console(test: &str) -> std::process::Output {
    use std::os::windows::process::CommandExt;

    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PRIVATE_CONSOLE, "interrupt")
        .creation_flags(CREATE_NEW_CONSOLE)
        .output()
        .unwrap()
}

/// Records Ctrl-C for [`interrupted`] in the test helper that [`in_private_console`] runs, once
/// it has checked that the helper is alone in its console.
#[cfg(feature = "cli")]
pub(crate) fn watch_private_interrupts() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    assert_eq!(
        std::env::var(PRIVATE_CONSOLE).as_deref(),
        Ok("interrupt"),
        "only a test in a console of its own raises Ctrl-C"
    );
    assert_alone_in_console();
    // A parent that ignores Ctrl-C, as one created with CREATE_NEW_PROCESS_GROUP does, passes
    // that on to the helper, whose handler would then never see the event.
    // SAFETY: this changes only the Ctrl-C processing of the helper, alone in its console.
    assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
    watch_interrupts().unwrap();
}

/// Raises Ctrl-C in the console of the test helper that [`in_private_console`] runs, once it
/// has checked that the helper is alone there, and waits until [`interrupted`] records it.
#[cfg(feature = "cli")]
pub(crate) fn interrupt_private_console() {
    use windows_sys::Win32::System::Console::{CTRL_C_EVENT, GenerateConsoleCtrlEvent};

    assert_alone_in_console();
    // SAFETY: the console holds the helper alone, so the event reaches no other process.
    assert_ne!(unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) }, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !interrupted() {
        assert!(Instant::now() < deadline, "Ctrl-C was not recorded");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Checks that the console of this process holds no other process.
#[cfg(feature = "cli")]
fn assert_alone_in_console() {
    use windows_sys::Win32::System::Console::GetConsoleProcessList;

    let mut members = [0u32; 4];
    // SAFETY: the array is writable for its length.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) };
    assert_eq!(count, 1, "the console holds other processes: {members:?}");
    assert_eq!(members[0], std::process::id());
}
