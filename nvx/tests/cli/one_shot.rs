//! The runs that launch OpenVMM on the terminal: the microVMs of `nvx run`. Each prints the
//! OpenVMM command as `>> COMMAND`, runs it with the standard streams, which carry the workload's
//! output, or OpenVMM's, byte for byte, and exits with OpenVMM's status. The runs of
//! `nvx sandbox run`, which execute their workload over NVXC, are [`crate::sandbox_run`]'s.

use std::path::Path;

use crate::harness::{
    Content, EXPLICIT_HYPERVISOR, OPENVMM, Root, UNRESOLVABLE, in_parallel, native,
};
use crate::openvmm::{
    NO_NETWORK, NetworkPolicy, Options, assert_outcome_report, child, cold_boot, share_token,
};

/// The outcome report that OpenVMM writes for a run that asks for one.
struct Report {
    /// Its path below the root.
    path: &'static str,
    /// The category of the outcome.
    category: &'static str,
    /// Its status code.
    status: i64,
    /// Its network policy.
    network: NetworkPolicy,
}

/// A run that launches OpenVMM, and how it ends.
struct Launch {
    /// The name of the case.
    name: &'static str,
    /// The files that the case writes below the root first, with their contents.
    files: Vec<(&'static str, Content)>,
    /// The files that the case removes from the root first.
    removed: Vec<&'static str>,
    /// The environment variables that the case sets, with placeholders.
    environment: Vec<(&'static str, String)>,
    /// The arguments after `--root ROOT`, with placeholders.
    arguments: Vec<String>,
    /// The options of the OpenVMM command, with placeholders.
    options: Options,
    /// The record of the arguments that the fake OpenVMM received, below the root, unless it
    /// refuses them.
    record: Option<&'static str>,
    /// The status with which the run exits.
    status: i32,
    /// What follows the `>> ` line on standard output: the output of the workload or OpenVMM.
    stdout: &'static str,
    /// What OpenVMM or its workload writes to standard error, with placeholders.
    stderr: &'static str,
    /// The outcome report that OpenVMM writes, if the run asks for one.
    report: Option<Report>,
    /// A specific checked-configuration refusal, with no OpenVMM launch.
    refusal: Option<&'static str>,
}

/// Returns the launch `name` of `arguments`, which starts OpenVMM with `options` and exits with
/// `status` and the output `stdout` of the workload or OpenVMM.
fn launch<S: ToString>(
    name: &'static str,
    arguments: impl IntoIterator<Item = S>,
    options: Options,
    status: i32,
    stdout: &'static str,
) -> Launch {
    Launch {
        name,
        files: Vec::new(),
        removed: Vec::new(),
        environment: Vec::new(),
        arguments: arguments
            .into_iter()
            .map(|argument| argument.to_string())
            .collect(),
        options,
        record: Some("build/fake-openvmm-.json"),
        status,
        stdout,
        stderr: "",
        report: None,
        refusal: None,
    }
}

impl Launch {
    fn refusing(mut self, message: &'static str) -> Self {
        self.refusal = Some(message);
        self.status = 1;
        self
    }

    /// Returns the case with the file `relative` written first, with `content`.
    fn with_file(mut self, (relative, content): (&'static str, Content)) -> Self {
        self.files.push((relative, content));
        self
    }

    /// Returns the case with the file `relative` removed first.
    fn without(mut self, relative: &'static str) -> Self {
        self.removed.push(relative);
        self
    }

    /// Returns the case with the variable `name` set to `value`.
    fn with_variable(mut self, name: &'static str, value: String) -> Self {
        self.environment.push((name, value));
        self
    }

    /// Returns the case whose OpenVMM records its arguments in `record`, or refuses them.
    fn recorded_in(mut self, record: Option<&'static str>) -> Self {
        self.record = record;
        self
    }

    /// Returns the case that writes `stderr` to standard error.
    fn with_stderr(mut self, stderr: &'static str) -> Self {
        self.stderr = stderr;
        self
    }

    /// Returns the case whose OpenVMM writes `report`.
    fn reporting(mut self, report: Report) -> Self {
        self.report = Some(report);
        self
    }
}

/// Returns whether the launch is a cold boot of `nvx run` that fails, which `run` follows with
/// its CPU-profile guidance on a host whose CPU no built-in profile serves, as
/// `run_guides_failed_cold_boots_on_cpus_that_no_built_in_profile_serves` checks.
fn fails_a_cold_boot(case: &Launch) -> bool {
    case.arguments
        .first()
        .is_some_and(|command| command == "run")
        && case.status != 0
}

/// Returns `nvx run OPTIONS`.
fn run(options: &[&str]) -> Vec<String> {
    ["run"]
        .iter()
        .chain(options)
        .map(|argument| (*argument).to_owned())
        .collect()
}

/// Returns the runs of `nvx run`.
fn run_launches() -> Vec<Launch> {
    let booted = "openvmm: booted the microVM\n";
    vec![
        launch("run: boot", run(&[]), cold_boot(), 0, booted),
        launch(
            "run: exit status",
            run(&["--cmdline", "fake_exit_status=7"]),
            cold_boot().with("--cmdline", ["fake_exit_status=7"]),
            7,
            booted,
        ),
        launch(
            "run: failed boot",
            run(&["--cmdline", "quiet fake_exit_status=1"]),
            cold_boot().with("--cmdline", ["quiet fake_exit_status=1"]),
            1,
            booted,
        ),
        launch(
            "run: Ubuntu",
            run(&["--guest", "ubuntu"]),
            cold_boot()
                .with("--memory", ["512M"])
                .with("--initrd", ["{root/build/initramfs-ubuntu.cpio.gz}"]),
            0,
            booted,
        )
        .with_file(("build/initramfs-ubuntu.cpio.gz", Content::Text("ubuntu\n"))),
        launch(
            "run: every boot option",
            run(&[
                "--hypervisor",
                EXPLICIT_HYPERVISOR,
                "--processors",
                "8",
                "--cpu-profile",
                "host",
                "--memory-mib",
                "256",
            ]),
            cold_boot()
                .with("--processors", ["8"])
                .with("--hypervisor", [EXPLICIT_HYPERVISOR])
                .with("--memory", ["256M"])
                .with("--cpu-profile", ["host"]),
            0,
            booted,
        ),
        launch(
            "run: outcome report",
            run(&["--outcome-report", "{root/reports/openvmm-run.json}"]),
            cold_boot().with("--microvm-report", ["{root/reports/openvmm-run.json}"]),
            0,
            booted,
        )
        .recorded_in(Some("build/fake-openvmm-reports.json"))
        .reporting(Report {
            path: "reports/openvmm-run.json",
            category: "success",
            status: 0,
            network: NO_NETWORK,
        }),
        launch(
            "run: network outcome report",
            run(&[
                "--net",
                "10.0.0.2/24",
                "--network-profile",
                "portable",
                "--network-egress",
                "deny",
                "--network-egress-allow",
                "10.0.0.0/8:tcp:443",
                "--host-loopback",
                "deny",
                "--outcome-report",
                "{root/reports/openvmm-run.json}",
            ]),
            cold_boot()
                .with("--net", ["10.0.0.2/24"])
                .with("--network-profile", ["portable"])
                .with("--network-egress", ["deny"])
                .with("--network-egress-allow", ["10.0.0.0/8:tcp:443"])
                .with("--host-loopback", ["deny"])
                .with("--microvm-report", ["{root/reports/openvmm-run.json}"]),
            0,
            booted,
        )
        .recorded_in(Some("build/fake-openvmm-reports.json"))
        .reporting(Report {
            path: "reports/openvmm-run.json",
            category: "success",
            status: 0,
            network: ("applied", "rules", 1, 0, "deny"),
        }),
        // OpenVMM resolves the relative policy paths of a run in its only share.
        launch(
            "run: one share",
            run(&[
                "--mount",
                "/data,{root/share},rw",
                "--mount-deny",
                "hidden",
                "--mount-allow",
                "hidden/shown",
                "--mount-write",
                "writable",
            ]),
            cold_boot()
                .with("--mount", ["/data,{root/share},rw"])
                .with("--mount-deny", ["hidden"])
                .with("--mount-allow", [native("hidden/shown")])
                .with("--mount-write", ["writable"]),
            0,
            booted,
        ),
        launch(
            "run: several shares and a file",
            run(&[
                "--mount",
                "/data,{root/share}",
                "--mount",
                "/single.txt,{root/single.txt}",
                "--mount-deny",
                "{root/share/hidden}",
                "--cmdline",
                "fake_exit_status=3",
            ]),
            cold_boot()
                .with("--mount-aggregate", ["/run/nvx/shares"])
                .with(
                    "--mount-child",
                    [
                        format!("{},{{root/share}},ro", child(0, "/data")),
                        format!("{},{{root/single.txt}},ro,file", child(1, "/single.txt")),
                    ],
                )
                .with("--mount-deny", ["{root/share/hidden}"])
                .kernel(&[
                    "fake_exit_status=3".to_owned(),
                    share_token(0, "/data", "ro", false),
                    share_token(1, "/single.txt", "ro", true),
                ]),
            3,
            booted,
        ),
        // OpenVMM refuses its command line, which it records only once it accepts it, with the
        // status of a usage error, which the run exits with.
        launch(
            "run: OpenVMM refuses its options",
            run(&["--host-loopback-forward", "tcp:8080:80"]),
            cold_boot().with("--host-loopback-forward", ["tcp:8080:80"]),
            2,
            "",
        )
        .with_stderr("openvmm: --host-loopback-forward requires explicit --host-loopback allow\n")
        .recorded_in(None)
        .refusing("network policy options require --net"),
        launch(
            "run: OpenVMM exits with a usage status",
            run(&["--cmdline", "fake_exit_on_start=2"]),
            cold_boot().with("--cmdline", ["fake_exit_on_start=2"]),
            2,
            "",
        )
        .with_stderr("openvmm: failing the launch as requested\n"),
        // A relative NVX_OPENVMM is relative to the working directory, and the command names it
        // by its absolute path.
        launch(
            "run: relative OpenVMM override",
            run(&[]),
            cold_boot(),
            0,
            booted,
        )
        .with_variable("NVX_OPENVMM", native(OPENVMM))
        .without("build/openvmm.provenance.json")
        .without("build/vmlinux.provenance.json")
        .without("build/initramfs.provenance.json"),
    ]
}

#[test]
fn one_shot_runs_exit_with_the_workload_or_openvmm_status() {
    let cases: Vec<Launch> = run_launches();
    let unserved =
        crate::reported_cpu()
            .as_ref()
            .is_some_and(|(vendor, family, model, stepping)| {
                !crate::served(vendor, *family, *model, *stepping)
            });
    in_parallel(&cases, |case| {
        let root = Root::new();
        for (relative, content) in &case.files {
            root.write_content(relative, *content);
        }
        for relative in &case.removed {
            root.remove(relative);
        }
        let arguments: Vec<&str> = case.arguments.iter().map(String::as_str).collect();
        let environment: Vec<(&str, &str)> = case
            .environment
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let cold = case
            .arguments
            .first()
            .is_some_and(|command| command == "run");
        let before = case.refusal.map(|_| root.snapshot());
        let outcome = root.nvx_with(&arguments, &environment);
        eprintln!("case: {}", case.name);
        if let Some(message) = case.refusal {
            assert_eq!(outcome.status, Some(case.status), "{}", outcome.describe());
            assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
            assert!(
                outcome.stderr().starts_with("error[unsupported]:"),
                "{}",
                outcome.describe()
            );
            assert!(outcome.stderr().contains(message), "{}", outcome.describe());
            assert_eq!(Some(root.snapshot()), before);
            return;
        }
        let expected_cold = cold.then(|| case.options.cold_run_expected(&root, "one-shot"));
        assert_eq!(outcome.status, Some(case.status), "{}", outcome.describe());
        let (command, rest) = outcome.command();
        // The workload's output follows the command byte for byte, as does OpenVMM's.
        assert_eq!(rest, case.stdout.as_bytes(), "{}", outcome.describe());
        let stderr = outcome.stderr();
        let guidance = stderr
            .strip_prefix(&root.expand(case.stderr))
            .unwrap_or_else(|| panic!("{}", outcome.describe()));
        if unserved && fails_a_cold_boot(case) {
            assert!(
                guidance.starts_with("nvx: no built-in CPU profile serves this host's CPU"),
                "{}",
                outcome.describe()
            );
        } else {
            assert_eq!(guidance, "", "{}", outcome.describe());
        }
        let (program, arguments) = command.split_first().unwrap();
        assert_eq!(
            *program,
            root.below(OPENVMM).to_str().unwrap(),
            "{}",
            case.name
        );
        // The `>> ` line splits back into the arguments that OpenVMM received.
        let mut options = Options::parse(arguments);
        let record = case.record.map(|record| {
            if cold {
                let report = std::path::Path::new(options.value("--microvm-report"));
                let token = report
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                format!("build/fake-openvmm-{token}.json")
            } else {
                record.to_owned()
            }
        });
        if let Some(record) = record {
            assert_eq!(root.openvmm_arguments(&record), arguments, "{}", case.name);
        }
        let expected = expected_cold
            .map(|expected| expected.unwrap())
            .unwrap_or_else(|| case.options.clone());
        if cold {
            options = options.normalized_cold_outputs(true);
        }
        expected.assert_matches(&root, &options, case.name);
        if let Some(report) = &case.report {
            assert_outcome_report(
                &root.json(report.path),
                options.value("--hypervisor"),
                ("run", report.category, report.status),
                report.network,
            );
        }
    });
}

#[test]
fn both_cold_modes_keep_their_foreground_output_and_owned_exit_status() {
    for (mode, caller, status, stdout) in [
        (
            "one-shot",
            "fake_exit_status=7",
            7,
            "openvmm: booted the microVM\n",
        ),
        ("managed", "fake_crash_after_ms=100", 3, ""),
    ] {
        let root = Root::new();
        let identity = if mode == "managed" {
            " nvx_identity=1001:1001"
        } else {
            ""
        };
        let outcome = root.nvx(&[
            "run",
            "--cmdline",
            &format!("{caller} nvx_mode={mode}{identity}"),
        ]);
        assert_eq!(outcome.status, Some(status), "{}", outcome.describe());
        let (command, output) = outcome.command();
        assert_eq!(output, stdout.as_bytes(), "{}", outcome.describe());
        assert_eq!(command[0], root.below(OPENVMM).to_str().unwrap());
        let mut expected = cold_boot()
            .with(
                "--cmdline",
                [format!(
                    "{caller}{}",
                    if identity.is_empty() { " " } else { "  " }
                )],
            )
            .cold_run_expected(&root, mode)
            .unwrap();
        if !identity.is_empty() {
            let line = format!("{}{identity}", expected.value("--cmdline"));
            expected = expected.with("--cmdline", [line]);
        }
        let actual = Options::parse(&command[1..]).normalized_cold_outputs(true);
        expected.assert_matches(&root, &actual, mode);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cold_terminal_runs_forward_raw_output_and_restore_the_callers_terminal() {
    use std::fs::File;
    use std::io::{self, Read};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::pty::openpty;
    use nix::sys::termios::{LocalFlags, OutputFlags, tcgetattr};

    for status in [0, 7] {
        let root = Root::new();
        let terminal = openpty(None, None).unwrap();
        let original = tcgetattr(&terminal.slave).unwrap();
        let mut process = root
            .command(&[
                "run",
                "--cmdline",
                &format!("fake_boot_delay_ms=250 fake_exit_status={status}"),
            ])
            .stdin(Stdio::from(terminal.slave.try_clone().unwrap()))
            .stdout(Stdio::from(terminal.slave.try_clone().unwrap()))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut observed_raw = false;
        while process.try_wait().unwrap().is_none() {
            let current = tcgetattr(&terminal.slave).unwrap();
            observed_raw |= !current
                .local_flags
                .intersects(LocalFlags::ICANON | LocalFlags::ECHO)
                && !current.output_flags.contains(OutputFlags::OPOST);
            if Instant::now() >= deadline {
                process.kill().unwrap();
                process.wait().unwrap();
                panic!("terminal run did not exit within its deadline");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let outcome = process.wait_with_output().unwrap();
        assert_eq!(
            outcome.status.code(),
            Some(status),
            "{}",
            String::from_utf8_lossy(&outcome.stderr)
        );
        assert!(observed_raw, "cold run left its terminal cooked");
        let restored = tcgetattr(&terminal.slave).unwrap();
        assert_eq!(restored.input_flags, original.input_flags);
        assert_eq!(restored.output_flags, original.output_flags);
        assert_eq!(restored.local_flags, original.local_flags);
        assert_eq!(restored.control_flags, original.control_flags);
        assert_eq!(restored.control_chars, original.control_chars);
        fcntl(&terminal.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
        let mut master = File::from(terminal.master);
        let mut output = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => output.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("cannot read terminal output: {error}"),
            }
        }
        assert!(
            output.ends_with(b"openvmm: booted the microVM\n"),
            "{output:?}"
        );
    }
}

fn gated_native(
    process: &mut std::process::Child,
    directory: &std::path::Path,
) -> nvx::host::process::Process {
    use nvx::host::process::{BootId, Opened, Process, ProcessRef};
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(10);
    let marker = directory.join("phase.json");
    while !marker.is_file() {
        assert!(
            process.try_wait().unwrap().is_none(),
            "the CLI exited before its gate"
        );
        if Instant::now() >= deadline {
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("the fake did not reach its foreground gate");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
    let pid = record["pid"].as_u64().unwrap().try_into().unwrap();
    let reference = ProcessRef {
        pid,
        start_time: start_time(pid),
        boot: BootId::current().unwrap(),
    };
    match Process::open(&reference).unwrap() {
        Opened::Running(process) => process,
        Opened::Exited(_) => panic!("the gated fake already exited"),
    }
}

/// Returns the start time of the gated fake, whose ID is `pid`, as a `ProcessRef` holds it: the
/// `starttime` field of `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn start_time(pid: u32) -> u64 {
    let stat =
        std::fs::read(format!("/proc/{pid}/stat")).expect("the gated fake must still be running");
    // The command name may hold spaces and parentheses, so the fields after it, from field 3,
    // start after the last closing parenthesis.
    let name_end = stat.iter().rposition(|&byte| byte == b')').unwrap();
    std::str::from_utf8(&stat[name_end + 1..])
        .unwrap()
        .split_whitespace()
        .nth(22 - 3)
        .unwrap()
        .parse()
        .unwrap()
}

/// Returns the start time of the gated fake, whose ID is `pid`, as a `ProcessRef` holds it: the
/// creation time of the process as a 64-bit `FILETIME`.
#[cfg(windows)]
fn start_time(pid: u32) -> u64 {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: OpenProcess has no memory-safety preconditions.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    assert!(
        !handle.is_null(),
        "the gated fake must still be running: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: the handle is open, and nothing else owns it.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut created = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exited = created;
    let mut kernel = created;
    let mut user = created;
    // SAFETY: the handle has query access, and every output pointer is valid.
    let queried = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    assert_ne!(queried, 0, "{}", std::io::Error::last_os_error());
    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
}

fn foreground_exits_promptly(
    process: &mut std::process::Child,
    native: &nvx::host::process::Process,
) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(3);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            native.kill().unwrap();
            assert!(
                native
                    .wait(Instant::now() + Duration::from_secs(2))
                    .unwrap()
                    .is_some()
            );
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("foreground cancellation waited for an attachment timeout");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        native
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap()
            .is_some()
    );
}

#[test]
fn forwarding_failure_stops_the_verified_vm_during_connect_and_handshake() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    for phase in ["connect", "handshake"] {
        let root = Root::new();
        let gate = root.below("build/foreground-gate");
        std::fs::create_dir(&gate).unwrap();
        let temporary = tempfile::Builder::new().prefix("nf3-").tempdir().unwrap();
        let mut process = root
            .command(&[
                "run",
                "--cmdline",
                &format!("nvx_mode=managed nvx_identity=1001:1001 fake_foreground_gate={phase}"),
            ])
            .env("NVX_TEST_FOREGROUND_GATE_DIR", &gate)
            .env("TMPDIR", temporary.path())
            .env("TMP", temporary.path())
            .env("TEMP", temporary.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        let mut command = String::new();
        stdout.read_line(&mut command).unwrap();
        assert!(command.starts_with(">> "), "{command}");
        let native = gated_native(&mut process, &gate);
        drop(stdout);
        std::fs::write(gate.join("release"), b"go").unwrap();
        foreground_exits_promptly(&mut process, &native);
        let output = process.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("error[io]:"), "{stderr}");
        assert!(!stderr.contains("timed out"), "{stderr}");
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
        println!(
            "NVX-FORWARD-FAILURE {}",
            serde_json::json!({
                "phase":phase, "native":native.reference(), "held_native_exited":true,
                "status":1, "original_io_error":true, "private_directory_removed":true,
                "completion_bound_seconds":3,
            })
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[allow(unsafe_code)]
fn terminal_ctrl_c_cancels_boot_and_handshake_and_restores_the_terminal() {
    use nix::pty::openpty;
    use nix::sys::termios::{LocalFlags, tcgetattr};
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    for phase in ["console", "handshake"] {
        let root = Root::new();
        let gate = root.below("build/foreground-gate");
        std::fs::create_dir(&gate).unwrap();
        let temporary = tempfile::Builder::new().prefix("nf3-").tempdir().unwrap();
        let terminal = openpty(None, None).unwrap();
        let original = tcgetattr(&terminal.slave).unwrap();
        let mut command = root.command(&[
            "run",
            "--cmdline",
            &format!("nvx_mode=managed nvx_identity=1001:1001 fake_foreground_gate={phase}"),
        ]);
        command
            .env("NVX_TEST_FOREGROUND_GATE_DIR", &gate)
            .env("TMPDIR", temporary.path())
            .stdin(Stdio::from(terminal.slave.try_clone().unwrap()))
            .stdout(Stdio::from(terminal.slave.try_clone().unwrap()))
            .stderr(Stdio::piped());
        // SAFETY: the isolated child's pre-exec hook uses only session/terminal syscalls.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()?;
                if nix::libc::ioctl(0, nix::libc::TIOCSCTTY, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut process = command.spawn().unwrap();
        let native = gated_native(&mut process, &gate);
        let deadline = Instant::now() + Duration::from_secs(2);
        let raw = loop {
            let mode = tcgetattr(&terminal.slave).unwrap();
            if mode.local_flags.contains(LocalFlags::ISIG)
                && !mode
                    .local_flags
                    .intersects(LocalFlags::ICANON | LocalFlags::ECHO)
            {
                break mode;
            }
            assert!(Instant::now() < deadline, "the terminal never became raw");
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut keyboard = File::from(terminal.master);
        keyboard.write_all(b"\x03").unwrap();
        foreground_exits_promptly(&mut process, &native);
        let output = process.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(130), "{output:?}");
        assert!(raw.local_flags.contains(LocalFlags::ISIG));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("error[io]:"));
        let restored = tcgetattr(&terminal.slave).unwrap();
        assert_eq!(restored.input_flags, original.input_flags);
        assert_eq!(restored.output_flags, original.output_flags);
        assert_eq!(restored.local_flags, original.local_flags);
        assert_eq!(restored.control_flags, original.control_flags);
        assert_eq!(restored.control_chars, original.control_chars);
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
        println!(
            "NVX-TERMINAL-CTRL-C {}",
            serde_json::json!({
                "phase":phase, "native":native.reference(), "terminal_keyboard_byte":3,
                "raw_isig":true, "terminal_restored":true, "status":130,
                "held_native_exited":true, "private_directory_removed":true,
            })
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[allow(unsafe_code)]
fn terminal_quit_and_suspend_keys_remain_guest_console_input() {
    use nix::pty::openpty;
    use nix::sys::termios::{LocalFlags, SpecialCharacterIndices, tcgetattr};
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let root = Root::new();
    let gate = root.below("build/foreground-gate");
    std::fs::create_dir(&gate).unwrap();
    let temporary = tempfile::Builder::new().prefix("nf3-").tempdir().unwrap();
    let terminal = openpty(None, None).unwrap();
    let original = tcgetattr(&terminal.slave).unwrap();
    let mut command = root.command(&["run", "--cmdline", "fake_foreground_gate=keys"]);
    command
        .env("NVX_TEST_FOREGROUND_GATE_DIR", &gate)
        .env("TMPDIR", temporary.path())
        .stdin(Stdio::from(terminal.slave.try_clone().unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the isolated child's pre-exec hook uses only session/terminal syscalls.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()?;
            if nix::libc::ioctl(0, nix::libc::TIOCSCTTY, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut process = command.spawn().unwrap();
    let mut stdout = BufReader::new(process.stdout.take().unwrap());
    let mut invocation = String::new();
    stdout.read_line(&mut invocation).unwrap();
    assert!(invocation.starts_with(">> "), "{invocation}");
    let native = gated_native(&mut process, &gate);
    let deadline = Instant::now() + Duration::from_secs(2);
    let raw = loop {
        let mode = tcgetattr(&terminal.slave).unwrap();
        if mode.local_flags.contains(LocalFlags::ISIG)
            && !mode
                .local_flags
                .intersects(LocalFlags::ICANON | LocalFlags::ECHO)
        {
            break mode;
        }
        assert!(Instant::now() < deadline, "the terminal never became raw");
        std::thread::sleep(Duration::from_millis(5));
    };
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let mut keys = [0; 2];
        let result = stdout.read_exact(&mut keys).map(|()| keys);
        sent.send(result).unwrap();
        stdout
    });
    let mut keyboard = File::from(terminal.master);
    keyboard.write_all(b"\x1c\x1a").unwrap();
    let echoed = received.recv_timeout(Duration::from_secs(2));
    if !matches!(echoed, Ok(Ok([0x1c, 0x1a]))) {
        native.kill().unwrap();
        assert!(
            native
                .wait(Instant::now() + Duration::from_secs(2))
                .unwrap()
                .is_some()
        );
        if process.try_wait().unwrap().is_none() {
            process.kill().unwrap();
        }
        process.wait().unwrap();
        reader.join().unwrap();
        panic!("signal keys did not reach the guest console: {echoed:?}");
    }
    let _stdout = reader.join().unwrap();
    assert!(process.try_wait().unwrap().is_none());
    keyboard.write_all(b"\x03").unwrap();
    foreground_exits_promptly(&mut process, &native);
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    for key in [
        SpecialCharacterIndices::VQUIT,
        SpecialCharacterIndices::VSUSP,
    ] {
        assert_eq!(raw.control_chars[key as usize], nix::libc::_POSIX_VDISABLE);
    }
    let restored = tcgetattr(&terminal.slave).unwrap();
    assert_eq!(restored.input_flags, original.input_flags);
    assert_eq!(restored.output_flags, original.output_flags);
    assert_eq!(restored.local_flags, original.local_flags);
    assert_eq!(restored.control_flags, original.control_flags);
    assert_eq!(restored.control_chars, original.control_chars);
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
    println!(
        "NVX-TERMINAL-SIGNAL-KEYS {}",
        serde_json::json!({
            "native":native.reference(), "terminal_keyboard_bytes":[28,26],
            "guest_console_echo":[28,26], "cli_kept_running":true, "raw_isig":true,
            "terminal_restored":true, "ctrl_c_status":130,
            "held_native_exited":true, "private_directory_removed":true,
        })
    );
}

#[test]
fn a_ctrl_c_byte_in_redirected_stdin_is_not_terminal_cancellation() {
    use std::io::Write;
    use std::process::Stdio;

    let root = Root::new();
    let mut process = root
        .command(&[
            "run",
            "--cmdline",
            "fake_boot_delay_ms=100 fake_exit_status=7",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process.stdin.take().unwrap().write_all(b"\x03").unwrap();
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
}

#[cfg(windows)]
#[test]
#[allow(unsafe_code)]
fn terminal_ctrl_c_cancels_boot_and_handshake_and_restores_the_terminal() {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTUPINFOEXW,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };

    struct Console(HPCON);
    impl Drop for Console {
        fn drop(&mut self) {
            // SAFETY: this test owns the pseudoconsole and continuously drains its output.
            unsafe { ClosePseudoConsole(self.0) };
        }
    }

    fn pipe() -> (OwnedHandle, OwnedHandle) {
        let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: the writable outputs receive two new, non-inheritable handles.
        assert_ne!(
            unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) },
            0
        );
        // SAFETY: only these wrappers own the handles returned by CreatePipe.
        unsafe {
            (
                OwnedHandle::from_raw_handle(read.cast()),
                OwnedHandle::from_raw_handle(write.cast()),
            )
        }
    }

    use std::os::windows::io::AsRawHandle;
    let directory = tempfile::tempdir().unwrap();
    let (input, keyboard) = pipe();
    let (screen, output) = pipe();
    let mut console = 0;
    // SAFETY: the pipe ends remain open throughout pseudoconsole creation.
    assert_eq!(
        unsafe {
            CreatePseudoConsole(
                COORD { X: 100, Y: 40 },
                input.as_raw_handle().cast(),
                output.as_raw_handle().cast(),
                0,
                &mut console,
            )
        },
        0
    );
    let console = Console(console);
    drop(input);
    drop(output);
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut screen = File::from(screen);
        let mut buffer = [0; 8192];
        loop {
            match screen.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error) if error.raw_os_error() == Some(109) => break,
                Err(error) => panic!("cannot drain the private pseudoconsole: {error}"),
            }
        }
        bytes
    });
    let mut bytes = 0;
    // SAFETY: the first call obtains the allocation size for one process attribute.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut bytes) };
    let mut attributes = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
    let attributes = attributes.as_mut_ptr().cast();
    // SAFETY: the aligned allocation has the requested size and remains live through creation.
    assert_ne!(
        unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut bytes) },
        0
    );
    // SAFETY: the pseudoconsole remains owned until its child and all of its output end.
    assert_ne!(
        unsafe {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console.0 as *const std::ffi::c_void,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        },
        0
    );
    let mut environment: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| {
            !name
                .to_string_lossy()
                .eq_ignore_ascii_case("NVX_TEST_RAW_TERMINAL_DIR")
        })
        .collect();
    environment.push((
        "NVX_TEST_RAW_TERMINAL_DIR".into(),
        directory.path().as_os_str().to_owned(),
    ));
    environment.sort_by_key(|(name, _)| name.to_string_lossy().to_ascii_uppercase());
    let mut block = Vec::new();
    for (name, value) in environment {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    let executable = std::env::current_exe().unwrap();
    let mut command: Vec<u16> = format!(
        "\"{}\" --exact one_shot::windows_terminal_ctrl_c_helper --ignored --nocapture --test-threads=1",
        executable.display()
    ).encode_utf16().chain([0]).collect();
    // SAFETY: both Win32 structs are plain data with valid all-zero initial states.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    let mut child: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes;
    // SAFETY: every buffer and attribute remains valid until CreateProcessW returns.
    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            block.as_ptr().cast(),
            std::ptr::null(),
            &startup.StartupInfo,
            &mut child,
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: initialization succeeded and process creation has finished using the list.
    unsafe { DeleteProcThreadAttributeList(attributes) };
    assert_ne!(created, 0, "{error}");
    // SAFETY: the successful call returned these two newly owned handles.
    let process = unsafe { OwnedHandle::from_raw_handle(child.hProcess.cast()) };
    drop(unsafe { OwnedHandle::from_raw_handle(child.hThread.cast()) });
    let mut keyboard = File::from(keyboard);
    for phase in ["console", "handshake"] {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.path().join(format!("{phase}.ready")).is_file() {
            // SAFETY: the handle still owns exactly the helper that this test created.
            assert_ne!(
                unsafe { WaitForSingleObject(child.hProcess, 0) },
                WAIT_OBJECT_0,
                "the private terminal helper exited before {phase}"
            );
            assert!(
                Instant::now() < deadline,
                "the terminal helper never reached {phase}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        keyboard.write_all(b"\x03").unwrap();
    }
    // SAFETY: the helper itself bounds each CLI cancellation and confirms its owned fake's exit.
    assert_eq!(
        unsafe { WaitForSingleObject(child.hProcess, 10_000) },
        WAIT_OBJECT_0
    );
    let mut status = 0;
    // SAFETY: the process handle and writable exit-code output remain valid.
    assert_ne!(
        unsafe { GetExitCodeProcess(child.hProcess, &mut status) },
        0
    );
    drop(keyboard);
    drop(console);
    let transcript = reader.join().unwrap();
    assert_eq!(status, 0, "{}", String::from_utf8_lossy(&transcript));
    for phase in ["console", "handshake"] {
        let receipt =
            std::fs::read_to_string(directory.path().join(format!("{phase}.json"))).unwrap();
        println!("NVX-TERMINAL-CTRL-C {receipt}");
    }
    drop(process);
}

#[cfg(windows)]
#[test]
#[ignore]
#[allow(unsafe_code)]
fn windows_terminal_ctrl_c_helper() {
    use std::os::windows::io::AsRawHandle;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Console::{
        CTRL_C_EVENT, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, GetConsoleMode,
        GetConsoleProcessList, SetConsoleCtrlHandler, SetConsoleMode,
    };

    unsafe extern "system" fn keep_helper(control: u32) -> windows_sys::core::BOOL {
        i32::from(control == CTRL_C_EVENT)
    }

    let directory = std::path::PathBuf::from(
        std::env::var_os("NVX_TEST_RAW_TERMINAL_DIR").expect("private pseudoconsole required"),
    );
    // A parent that ignores Ctrl-C, as one created with CREATE_NEW_PROCESS_GROUP does, passes
    // that on to this helper and to the CLI that it starts, which then never cancels.
    // SAFETY: this changes only the Ctrl-C processing of this helper and its later children.
    assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
    // SAFETY: this callback affects only this helper, not its children or any other console.
    assert_ne!(unsafe { SetConsoleCtrlHandler(Some(keep_helper), 1) }, 0);
    let mut members = [0; 8];
    // SAFETY: no CLI or VM exists yet; only this helper may belong to its private pseudoconsole.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) };
    assert_eq!(count, 1);
    assert_eq!(members[0], std::process::id());
    let console_input = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$")
        .unwrap();
    let input = console_input.as_raw_handle().cast();
    for phase in ["console", "handshake"] {
        let root = Root::new();
        let gate = root.below("build/foreground-gate");
        std::fs::create_dir(&gate).unwrap();
        let temporary = tempfile::Builder::new().prefix("nf3-").tempdir().unwrap();
        let mut entry = 0;
        // SAFETY: this opened console input belongs to the parent's verified private pseudoconsole.
        assert_ne!(
            unsafe { GetConsoleMode(input, &mut entry) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        // Enter with echo and processed input off, so that only an exact restore of the entry
        // mode, not one that sets the flags that raw mode clears, matches it after the CLI exits.
        let disabled = ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT;
        // SAFETY: the helper alone uses its private pseudoconsole before it starts the CLI.
        assert_ne!(
            unsafe { SetConsoleMode(input, (entry & !disabled) | ENABLE_LINE_INPUT) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        let mut original = 0;
        // SAFETY: this opened console input belongs to the parent's verified private pseudoconsole.
        assert_ne!(
            unsafe { GetConsoleMode(input, &mut original) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        assert_eq!(original & disabled, 0);
        assert_ne!(original & ENABLE_LINE_INPUT, 0);
        let mut process = root
            .command(&[
                "run",
                "--cmdline",
                &format!("nvx_mode=managed nvx_identity=1001:1001 fake_foreground_gate={phase}"),
            ])
            .env("NVX_TEST_FOREGROUND_GATE_DIR", &gate)
            .env("TMP", temporary.path())
            .env("TEMP", temporary.path())
            .stdin(Stdio::from(console_input.try_clone().unwrap()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let native = gated_native(&mut process, &gate);
        let deadline = Instant::now() + Duration::from_secs(2);
        let raw = loop {
            let mut mode = 0;
            // SAFETY: the helper retains its own console input handle while the CLI runs.
            assert_ne!(unsafe { GetConsoleMode(input, &mut mode) }, 0);
            // Raw mode clears processed input before the CLI enables interrupts again, so only
            // a raw mode with processed input proves that Ctrl-C cancels.
            if mode & (ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT) == 0
                && mode & ENABLE_PROCESSED_INPUT != 0
            {
                break mode;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut active_members = [0; 8];
        // SAFETY: admit a keyboard interrupt only for this helper and its two verified children.
        let active = unsafe {
            GetConsoleProcessList(active_members.as_mut_ptr(), active_members.len() as u32)
        };
        assert_eq!(active, 3);
        let mut expected = [std::process::id(), process.id(), native.reference().pid];
        expected.sort_unstable();
        active_members[..3].sort_unstable();
        assert_eq!(active_members[..3], expected);
        std::fs::write(directory.join(format!("{phase}.ready")), b"raw").unwrap();
        foreground_exits_promptly(&mut process, &native);
        let output = process.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(130), "{output:?}");
        assert_ne!(raw & ENABLE_PROCESSED_INPUT, 0);
        assert!(!String::from_utf8_lossy(&output.stderr).contains("error[io]:"));
        let mut restored = 0;
        // SAFETY: the helper survives Ctrl-C and reads the same pseudoconsole after CLI exit.
        assert_ne!(unsafe { GetConsoleMode(input, &mut restored) }, 0);
        assert_eq!(restored, original);
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
        let receipt = serde_json::json!({
            "phase":phase, "terminal_keyboard_byte":3, "raw_mode":raw,
            "original_mode":original, "restored_mode":restored, "status":130,
            "held_native_exited":native.has_exited().unwrap(), "private_directory_removed":true,
            "console_members_before_launch":count, "cli_exclusive_native_stop_causality":false,
            "verified_console_members_before_key":expected,
        });
        std::fs::write(directory.join(format!("{phase}.json")), receipt.to_string()).unwrap();
    }
}

#[test]
fn cold_runs_refuse_existing_and_missing_parent_reports_before_launch() {
    let root = Root::new();
    root.write("reports/existing.json", "keep\n");
    for (path, message) in [
        (
            "{root/reports/existing.json}",
            "error[outcome-report-exists]:",
        ),
        (
            "{root/missing/outcome.json}",
            "outcome report parent is not a plain directory",
        ),
    ] {
        let before = root.snapshot();
        let outcome = root.nvx(&["run", "--outcome-report", path]);
        assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        assert!(outcome.stderr().contains(message), "{}", outcome.describe());
        assert_eq!(root.snapshot(), before);
    }
}

/// A cold run publishes an outcome report under the longest file name that a host accepts, which
/// leaves no room for the report's name in that of its staging file, and leaves only the report.
#[test]
fn cold_runs_publish_an_outcome_report_of_the_longest_file_name() {
    use crate::harness::{HYPERVISOR, entries, longest_file_name};

    let root = Root::new();
    let name = longest_file_name(".json");
    let destination = format!("{{root/reports/{name}}}");
    let outcome = root.nvx(&run(&["--outcome-report", destination.as_str()]));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    assert_eq!(outcome.stderr(), "", "{}", outcome.describe());
    assert_eq!(entries(&root.below("reports")), [name.as_str()]);
    assert_outcome_report(
        &root.json(&format!("reports/{name}")),
        HYPERVISOR,
        ("run", "success", 0),
        NO_NETWORK,
    );
}

/// A cold run publishes its outcome report in the directory that its path names once a `..`
/// cancels the missing directory before it, as the CLI resolves every host path, on Linux as on
/// Windows, and creates no directory.
#[test]
fn cold_runs_publish_an_outcome_report_whose_path_cancels_a_missing_directory() {
    use crate::harness::{HYPERVISOR, entries};

    let root = Root::new();
    let outcome = root.nvx(&run(&[
        "--outcome-report",
        "{root/missing/../reports/outcome.json}",
    ]));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    assert_eq!(outcome.stderr(), "", "{}", outcome.describe());
    assert!(!root.below("missing").exists(), "{}", outcome.describe());
    assert_eq!(entries(&root.below("reports")), ["outcome.json"]);
    assert_outcome_report(
        &root.json("reports/outcome.json"),
        HYPERVISOR,
        ("run", "success", 0),
        NO_NETWORK,
    );
}

/// A cold run refuses, before it launches, an outcome report whose directory is a link, whether
/// the path names the link last or a `..` cancels a missing directory before or after it.
#[test]
fn cold_runs_refuse_a_report_directory_that_is_a_link_around_a_cancelled_directory() {
    let root = Root::new();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(root.below("reports"), root.below("reports-link"));
    #[cfg(windows)]
    let linked =
        std::os::windows::fs::symlink_dir(root.below("reports"), root.below("reports-link"));
    if let Err(error) = linked {
        // Windows creates one only with a privilege, or in Developer Mode.
        assert!(
            cfg!(windows) && error.raw_os_error() == Some(1314),
            "cannot create the link: {error}"
        );
        eprintln!("skipped: this host does not let the test create a symbolic link");
        return;
    }
    for path in [
        "{root/reports-link/outcome.json}",
        "{root/missing/../reports-link/outcome.json}",
        "{root/reports-link/missing/../outcome.json}",
    ] {
        let before = root.snapshot();
        let outcome = root.nvx(&["run", "--outcome-report", path]);
        assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        assert!(
            outcome
                .stderr()
                .contains("outcome report parent is not a plain directory"),
            "{}",
            outcome.describe()
        );
        assert_eq!(root.snapshot(), before);
    }
}

#[test]
fn cold_runs_refuse_a_colon_in_a_report_name_before_launch_only_on_windows() {
    // On Windows, `NAME:STREAM` names a stream of the file `NAME`, to which no report can be
    // linked; elsewhere, a colon is a character of the name.
    let root = Root::new();
    root.write("reports/keep.txt", "keep\n");
    let before = root.snapshot();
    let report = "{root/reports/outcome-06:30.json}";
    let outcome = root.nvx(&["run", "--outcome-report", report]);
    if cfg!(windows) {
        outcome.assert_error(
            "unsupported",
            &[
                "outcome report file name holds a colon",
                &root.expand(report),
            ],
        );
        assert_eq!(root.snapshot(), before);
    } else {
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
        assert!(
            root.below("reports/outcome-06:30.json").is_file(),
            "{}",
            outcome.describe()
        );
    }
}

#[test]
fn missing_cold_reports_do_not_replace_the_owned_child_status() {
    for line in [
        "fake_exit_on_start=3",
        "fake_crash_after_ms=100 nvx_mode=managed nvx_identity=1001:1001",
    ] {
        let root = Root::new();
        let outcome = root.nvx(&[
            "run",
            "--cmdline",
            line,
            "--outcome-report",
            "{root/reports/outcome.json}",
        ]);
        assert_eq!(outcome.status, Some(3), "{}", outcome.describe());
        assert!(
            outcome.stderr().contains("outcome.json"),
            "{}",
            outcome.describe()
        );
        assert!(!root.below("reports/outcome.json").exists());
    }
}

#[test]
fn cold_report_publication_never_clobbers_a_destination_created_during_boot() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    for symlink in [false, true]
        .into_iter()
        .filter(|symlink| !symlink || cfg!(unix))
    {
        let root = Root::new();
        let destination = root.below("reports/outcome.json");
        root.write("reports/victim.txt", "keep\n");
        let mut process = root
            .command(&[
                "run",
                "--cmdline",
                "fake_boot_delay_ms=250 fake_exit_status=7",
                "--outcome-report",
                destination.to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        let mut command = String::new();
        stdout.read_line(&mut command).unwrap();
        assert!(command.starts_with(">> "), "{command}");
        if symlink {
            #[cfg(unix)]
            std::os::unix::fs::symlink(root.below("reports/victim.txt"), &destination).unwrap();
        } else {
            root.write("reports/outcome.json", "keep\n");
        }
        let output = process.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("outcome report already exists"),
            "the publication failure must be reported"
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep\n");
        assert_eq!(
            std::fs::read(root.below("reports/victim.txt")).unwrap(),
            b"keep\n"
        );
        if symlink {
            assert!(
                std::fs::symlink_metadata(&destination)
                    .unwrap()
                    .is_symlink()
            );
        }
    }
}

#[test]
fn cold_console_backpressure_does_not_block_output_or_replace_the_child_status() {
    use std::io::{self, Write};
    use std::process::Stdio;

    let root = Root::new();
    let arguments = [
        "run",
        "--cmdline",
        "fake_boot_delay_ms=2500 fake_exit_status=7",
    ];
    let mut process = root
        .command(&arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = process.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(&vec![b'x'; 16 * 1024 * 1024]));
    let output = process.wait_with_output().unwrap();
    if let Err(error) = writer.join().unwrap() {
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe, "{error}");
    }
    let outcome = crate::harness::Outcome::new(
        arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        output,
    );
    assert_eq!(outcome.status, Some(7), "{}", outcome.describe());
    assert_eq!(
        outcome.command().1,
        b"openvmm: booted the microVM\n",
        "{}",
        outcome.describe()
    );
}

#[test]
fn cold_console_output_preserves_non_utf8_bytes() {
    let root = Root::new();
    let outcome = root.nvx(&[
        "run",
        "--cmdline",
        "fake_binary_console=1 fake_exit_status=7",
    ]);
    assert_eq!(outcome.status, Some(7), "{}", outcome.describe());
    assert_eq!(
        outcome.command().1,
        &[b'A', 0xff, 0x80, b'\n'],
        "{}",
        outcome.describe()
    );
}

#[test]
fn a_cold_spawn_without_a_child_removes_its_private_directory() {
    let root = Root::new();
    let temporary = tempfile::tempdir().unwrap();
    root.write("not-executable{exe}", "not an executable\n");
    let outcome = root.nvx_with(
        &["run"],
        &[
            ("NVX_OPENVMM", "{root/not-executable{exe}}"),
            ("TMPDIR", temporary.path().to_str().unwrap()),
            ("TMP", temporary.path().to_str().unwrap()),
            ("TEMP", temporary.path().to_str().unwrap()),
        ],
    );
    assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
    assert!(
        outcome.stderr().contains("error[io]: cannot spawn the VM"),
        "{}",
        outcome.describe()
    );
    assert_eq!(
        std::fs::read_dir(temporary.path()).unwrap().count(),
        0,
        "{}",
        outcome.describe()
    );
}

/// A cold run refuses a share that reaches the VM directory that it would create in the temporary
/// directory, which holds the VM's control socket and what OpenVMM writes, before it creates
/// anything, and accepts a share beside that directory.
#[test]
fn a_cold_run_refuses_a_share_of_its_vm_directory() {
    let root = Root::new();
    std::fs::create_dir_all(root.below("temporary/beside")).unwrap();
    let temporary = [
        ("TMPDIR", "{root/temporary}"),
        ("TMP", "{root/temporary}"),
        ("TEMP", "{root/temporary}"),
    ];
    let before = root.snapshot();
    root.nvx_with(&["run", "--mount", "/data,{root/temporary}"], &temporary)
        .assert_error("unsupported", &["overlaps the run's VM directory "]);
    assert_eq!(root.snapshot(), before);

    let outcome = root.nvx_with(
        &["run", "--mount", "/data,{root/temporary/beside}"],
        &temporary,
    );
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
}

/// A cold run whose temporary directory cannot be resolved fails before it creates anything, with
/// an I/O error that names the VM directory that it would create there, as the CLI's I/O errors
/// name the path that they concern, and as the run names it when a share needs it resolved.
#[test]
fn a_cold_run_names_the_vm_directory_that_it_cannot_resolve() {
    let root = Root::new();
    let temporary = [
        ("TMPDIR", UNRESOLVABLE),
        ("TMP", UNRESOLVABLE),
        ("TEMP", UNRESOLVABLE),
    ];
    let before = root.snapshot();
    let message = root.nvx_with(&["run"], &temporary).assert_error("io", &[]);
    // The directory's name ends in random digits, which the expected quoted path leaves open.
    let directory = format!(
        "{:?}",
        Path::new(&root.expand(UNRESOLVABLE)).join("nvx-run-")
    );
    assert!(
        message.starts_with(directory.trim_end_matches('"')),
        "{message}"
    );
    assert_eq!(root.snapshot(), before);
}

#[test]
fn managed_boot_diagnostics_arrive_before_the_control_endpoint() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;

    let root = Root::new();
    let gate = root.below("build/foreground-gate");
    std::fs::create_dir(&gate).unwrap();
    let mut process = root
        .command(&[
            "run",
            "--cmdline",
            "nvx_mode=managed nvx_identity=1001:1001 fake_boot_diagnostics=1 \
             fake_foreground_gate=boot fake_exit_during_attach=3",
        ])
        .env("NVX_TEST_FOREGROUND_GATE_DIR", &gate)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(process.stdout.take().unwrap());
    let mut command = String::new();
    stdout.read_line(&mut command).unwrap();
    assert!(command.starts_with(">> "), "{command}");
    let _native = gated_native(&mut process, &gate);
    let mut console = String::new();
    stdout.read_line(&mut console).unwrap();
    let mut stderr = process.stderr.take().unwrap();
    let mut log = [0; 12];
    stderr.read_exact(&mut log).unwrap();
    let attached = || {
        std::fs::read_dir(root.below("build"))
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with("-sessions.log")
            })
    };
    let before_attach = !attached();
    std::fs::write(gate.join("release"), b"go").unwrap();
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(console, "boot-console before control\n");
    assert_eq!(&log, b"boot-log:\xff\x80\xc3");
    assert!(
        attached(),
        "the managed control handshake was never exercised"
    );
    assert!(
        before_attach,
        "boot diagnostics were withheld until control attachment"
    );
}

#[test]
fn a_boot_gate_refuses_a_release_that_is_not_a_file() {
    let root = Root::new();
    root.write(
        "build/foreground-gate/release/child",
        "not a release file\n",
    );
    let outcome = root.nvx_with(
        &[
            "run",
            "--cmdline",
            "nvx_mode=managed nvx_identity=1001:1001 fake_foreground_gate=boot",
        ],
        &[(
            "NVX_TEST_FOREGROUND_GATE_DIR",
            "{root/build/foreground-gate}",
        )],
    );
    assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
    assert!(
        outcome
            .stderr()
            .contains("foreground gate release is not a file"),
        "{}",
        outcome.describe()
    );
}

#[test]
fn failed_managed_attachment_keeps_boot_diagnostics_before_cleanup() {
    let root = Root::new();
    let temporary = tempfile::tempdir().unwrap();
    let outcome = root.nvx_with(
        &[
            "run",
            "--cmdline",
            "nvx_mode=managed nvx_identity=1001:1001 fake_boot_diagnostics=1 \
             fake_refuse_attach=1",
        ],
        &[
            ("TMPDIR", temporary.path().to_str().unwrap()),
            ("TMP", temporary.path().to_str().unwrap()),
            ("TEMP", temporary.path().to_str().unwrap()),
        ],
    );
    assert_eq!(outcome.status, Some(1), "{:?}", outcome.status);
    assert_eq!(outcome.command().1, b"boot-console before control\n");
    assert!(outcome.stderr.starts_with(b"boot-log:\xff\x80\xc3"));
    assert!(
        outcome.stderr[b"boot-log:\xff\x80\xc3".len()..]
            .windows(b"error[".len())
            .any(|bytes| bytes == b"error["),
        "{:?}",
        outcome.stderr
    );
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
}

#[test]
fn redirected_boot_logs_preserve_invalid_bytes_and_an_incomplete_eof() {
    let root = Root::new();
    let outcome = root.nvx(&["run", "--cmdline", "fake_boot_diagnostics=1"]);
    assert_eq!(outcome.status, Some(0), "{:?}", outcome.status);
    assert_eq!(&outcome.stderr, b"boot-log:\xff\x80\xc3");
    assert_eq!(
        outcome.command().1,
        b"boot-console before control\nopenvmm: booted the microVM\n"
    );
}

#[cfg(windows)]
#[test]
fn cold_logs_render_invalid_utf8_in_a_real_windows_console() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "one_shot::windows_cold_log_console_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("NVX_TEST_COLD_LOG_CONSOLE", "cp437")
        .creation_flags(CREATE_NEW_CONSOLE)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// Runs only in the parent's new private console, never the shared test process.
#[cfg(windows)]
#[test]
#[ignore]
#[allow(unsafe_code)]
fn windows_cold_log_console_helper() {
    use std::fs::File;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Stdio;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows_sys::Win32::System::Console::{
        CONSOLE_TEXTMODE_BUFFER, COORD, CreateConsoleScreenBuffer, GetConsoleProcessList,
        ReadConsoleOutputCharacterW, SetConsoleOutputCP,
    };

    assert_eq!(
        std::env::var("NVX_TEST_COLD_LOG_CONSOLE").as_deref(),
        Ok("cp437")
    );
    let mut members = [0; 4];
    // SAFETY: this helper must be the sole member of its newly created console.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) };
    assert_eq!(count, 1);
    assert_eq!(members[0], std::process::id());
    // SAFETY: only this verified helper owns the private console's output code page.
    assert_ne!(unsafe { SetConsoleOutputCP(437) }, 0);
    // SAFETY: this creates a new, non-inheritable screen buffer owned by this helper.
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
    // SAFETY: the successful call returned this newly owned handle.
    let screen = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
    let root = Root::new();
    let arguments = [
        "run",
        "--cmdline",
        "fake_boot_diagnostics=1 fake_binary_console=1",
    ];
    let output = root
        .command(&arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::from(screen.try_clone().unwrap())))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let outcome = crate::harness::Outcome::new(
        arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        output,
    );
    assert_eq!(
        outcome.command().1,
        b"boot-console before control\nA\xff\x80\n"
    );
    let expected: Vec<u16> = "boot-log:\u{fffd}\u{fffd}\u{fffd}".encode_utf16().collect();
    let mut actual = vec![0; expected.len()];
    let mut read = 0;
    // SAFETY: the screen stays open and actual holds the requested UTF-16 characters.
    assert_ne!(
        unsafe {
            ReadConsoleOutputCharacterW(
                screen.as_raw_handle().cast(),
                actual.as_mut_ptr(),
                actual.len() as u32,
                COORD { X: 0, Y: 0 },
                &mut read,
            )
        },
        0
    );
    assert_eq!(read as usize, expected.len());
    assert_eq!(actual, expected);
}

#[test]
fn a_ready_console_stream_is_not_throttled_by_idle_sleeps() {
    use std::time::{Duration, Instant};

    let root = Root::new();
    let started = Instant::now();
    let outcome = root.nvx(&[
        "run",
        "--cmdline",
        "fake_console_bytes=8388608 fake_exit_status=7",
    ]);
    assert_eq!(outcome.status, Some(7), "the bulk-console run failed");
    let output = outcome.command().1;
    assert_eq!(output.len(), 8 * 1024 * 1024);
    assert!(output.iter().all(|&byte| byte == b'x'));
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "the ready console stream was throttled: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_foreground_output_error_keeps_the_requested_native_report() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let root = Root::new();
    let mut process = root
        .command(&[
            "run",
            "--cmdline",
            "fake_boot_delay_ms=100 fake_report_before_console=1",
        ])
        .arg("--outcome-report")
        .arg(root.below("reports/outcome.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(process.stdout.take().unwrap());
    let mut command = String::new();
    stdout.read_line(&mut command).unwrap();
    assert!(command.starts_with(">> "), "{command}");
    drop(stdout);
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("error[io]:"),
        "{output:?}"
    );
    assert_outcome_report(
        &root.json("reports/outcome.json"),
        crate::harness::HYPERVISOR,
        ("run", "success", 0),
        NO_NETWORK,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_cold_run_keeps_its_already_written_native_report() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let root = Root::new();
    let temporary = tempfile::Builder::new().prefix("nvx-c-").tempdir().unwrap();
    let mut process = root
        .command(&[
            "run",
            "--cmdline",
            "fake_boot_delay_ms=60000 fake_report_before_console=1",
        ])
        .arg("--outcome-report")
        .arg(root.below("reports/outcome.json"))
        .env("TMPDIR", temporary.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let original = loop {
        let report = std::fs::read_dir(temporary.path())
            .unwrap()
            .map(|entry| entry.unwrap().path().join("outcome.json"))
            .find(|path| path.is_file());
        if let Some(report) = report {
            let bytes = std::fs::read(report).unwrap();
            if bytes.ends_with(b"\n") && serde_json::from_slice::<serde_json::Value>(&bytes).is_ok()
            {
                break bytes;
            }
        }
        if process.try_wait().unwrap().is_some() {
            panic!(
                "the cold run exited before writing its report: {:?}",
                process.wait_with_output()
            );
        }
        if Instant::now() >= deadline {
            kill(
                Pid::from_raw(process.id().try_into().unwrap()),
                Signal::SIGINT,
            )
            .unwrap();
            let output = process.wait_with_output().unwrap();
            panic!("the fake did not write its early report: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    kill(
        Pid::from_raw(process.id().try_into().unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(
        std::fs::read(root.below("reports/outcome.json")).unwrap(),
        original
    );
    assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn cold_runs_keep_the_native_child_in_the_callers_session_and_process_group() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use nix::unistd::{Pid, getpgid, getsid};

    let root = Root::new();
    let process = root
        .command(&["run", "--cmdline", "fake_boot_delay_ms=500"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let caller = Pid::from_raw(process.id() as i32);
    let deadline = Instant::now() + Duration::from_secs(10);
    let child = loop {
        let children = std::fs::read_to_string(format!(
            "/proc/{}/task/{}/children",
            caller.as_raw(),
            caller.as_raw()
        ))
        .unwrap();
        let native = children.split_ascii_whitespace().find_map(|pid| {
            let arguments = match std::fs::read(format!("/proc/{pid}/cmdline")) {
                Ok(arguments) => arguments,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                Err(error) => panic!("cannot inspect the owned child {pid}: {error}"),
            };
            arguments
                .split(|byte| *byte == 0)
                .any(|argument| argument == b"--microvm-control-console")
                .then(|| Pid::from_raw(pid.parse().unwrap()))
        });
        if let Some(child) = native {
            break child;
        }
        assert!(
            Instant::now() < deadline,
            "the owned native child did not appear"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let caller_session = getsid(Some(caller)).unwrap();
    let caller_group = getpgid(Some(caller)).unwrap();
    let child_session = getsid(Some(child)).unwrap();
    let child_group = getpgid(Some(child)).unwrap();
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(child_session, caller_session);
    assert_eq!(child_group, caller_group);
}

/// A run leaves an outcome report that the caller can read whatever its umask, even one that
/// clears the owner's own permissions, and whose group's and others' permissions the caller's
/// umask narrows: OpenVMM starts with the caller's umask without the owner's bits.
#[cfg(target_os = "linux")]
#[test]
fn runs_leave_an_outcome_report_that_the_caller_reads_whatever_its_umask() {
    use crate::harness::{HYPERVISOR, json, mode};
    use crate::openvmm::FAKE_REPORT_MODE;

    for umask in [0o022, 0o400, 0o200, 0o777] {
        let root = Root::new();
        let outcome = root.nvx_with_umask(
            &run(&["--outcome-report", "{root/reports/openvmm-run.json}"]),
            umask,
        );
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
        let report = root.below("reports/openvmm-run.json");
        let (permissions, expected) = (mode(&report), FAKE_REPORT_MODE & !(umask & 0o077));
        assert_eq!(
            permissions, expected,
            "umask {umask:03o}: the report has mode {permissions:03o}, not {expected:03o}"
        );
        assert_outcome_report(
            &json(&report),
            HYPERVISOR,
            ("run", "success", 0),
            NO_NETWORK,
        );
    }
}
