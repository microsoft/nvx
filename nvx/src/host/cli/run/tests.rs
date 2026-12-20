//! Cold-run shares stay kernel tokens through the checked VM configuration; a restore takes the
//! restore options of `snapshot restore` and the network of its snapshot's NIC; a cold run removes
//! its VM directory with what its VM left in it.

use std::sync::mpsc;

use proptest::prelude::*;

use super::*;
use crate::protocol::cmdline::{self, parameters, virtio_mmio_devices};

/// Models the kernel's discovery of the filesystem, control console, and boot console around the
/// command line rendered by the actual cold VM configuration.
fn effective_command_line(config: &VmConfig) -> String {
    format!(
        "earlycon=xe9 console=hvc1 reboot=t panic=-1 {} \
         virtio_mmio.device=0x1000@0xd0001000:17 virtio_mmio.device=0x1000@0xd0002000:18 \
         virtio_mmio.device=0x1000@0xd0003000:19",
        config.kernel_command_line().unwrap()
    )
}

/// Returns a strategy for the last component of a guest target: mostly characters that a target
/// may hold, and now and then a NUL, a quote, or a character with a byte that Linux reads as
/// whitespace. U+00A0, U+00E0, and U+0120 end in the byte 0xa0 in UTF-8.
fn component() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            12 => prop::char::range('a', 'z'),
            3 => prop::sample::select(vec!['0', '-', '_', '\u{e9}', '\u{4e2d}']),
            1 => prop::sample::select(vec![
                '\0', '\t', '\n', ' ', '"', '\u{a0}', '\u{e0}', '\u{120}',
            ]),
        ],
        1..12,
    )
    .prop_map(String::from_iter)
}

#[test]
fn single_share_targets_must_remain_one_kernel_token() {
    let directory = tempfile::tempdir().unwrap();
    for separator in ['\0', '\t', '\n', ' ', '"', '\u{a0}', '\u{120}'] {
        let options = Options {
            mounts: vec![format!(
                "/workspace/a{separator}b,{}",
                directory.path().display()
            )],
            ..Options::default()
        };
        let rules = options.network.egress_rules().unwrap();
        assert!(cold_config(&options, &rules).is_err());
    }
}

#[test]
fn cold_share_command_lines_fit_the_kernel_budget_to_the_byte() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let mut options = Options {
        mounts: vec![
            format!("/a,{},ro", first.display()),
            format!("/b,{},rw", second.display()),
        ],
        ..Options::default()
    };
    let rules = options.network.egress_rules().unwrap();
    let base = cold_config(&options, &rules).unwrap();
    let fragment = export_tokens(base.filesystem.as_ref().unwrap());
    assert_eq!(
        fragment,
        " virtfs_dir=/run/nvx/hostfs/root virtfs_tag=microvm virtfs_mode=rw virtfs_aggregate=1"
    );
    let room = COMMAND_LINE_BUDGET - base.kernel_command_line().unwrap().len() - fragment.len() - 2;
    for unicode in [false, true] {
        options.cmdline = if unicode {
            "\u{e9}".repeat(room / 2) + &"x".repeat(room % 2)
        } else {
            "x".repeat(room)
        };
        let fitting = cold_config(&options, &rules).unwrap();
        assert_eq!(
            fitting.kernel_command_line().unwrap().len() + fragment.len() + 1,
            COMMAND_LINE_BUDGET
        );
        options.cmdline.push('x');
        assert!(cold_config(&options, &rules).is_err());
    }
}

#[test]
fn cold_command_lines_without_shares_fit_the_kernel_budget_to_the_byte() {
    let mut options = Options::default();
    let rules = options.network.egress_rules().unwrap();
    let base = cold_config(&options, &rules).unwrap();
    assert!(base.filesystem.is_none());
    // The caller's text joins the run's own tokens after a space, and a NUL ends the line.
    let room = COMMAND_LINE_BUDGET - base.kernel_command_line().unwrap().len() - 2;
    options.cmdline = "x".repeat(room);
    let fitting = cold_config(&options, &rules).unwrap();
    assert_eq!(
        fitting.kernel_command_line().unwrap().len() + 1,
        COMMAND_LINE_BUDGET
    );
    options.cmdline.push('x');
    let refused = cold_config(&options, &rules).err();
    assert!(
        matches!(
            &refused,
            Some(Exit::Error { code: ErrorCode::Unsupported, message })
                if message == "--cmdline exceeds the 1024-byte budget of the kernel command line; \
                               use shorter kernel parameters"
        ),
        "{refused:?}"
    );
}

#[test]
fn cold_command_lines_that_hide_the_appended_devices_are_refused() {
    // Linux ends its parameters at a `--` after a vertical tab or the byte 0xa0, which ends
    // U+00E0 in UTF-8, as after any whitespace, and would never read the virtio-mmio devices
    // that OpenVMM appends after the command line.
    for user in ["quiet -- init", "quiet\u{b}--", "quiet \u{e0}--"] {
        let options = Options {
            cmdline: user.to_owned(),
            ..Options::default()
        };
        let rules = options.network.egress_rules().unwrap();
        assert!(cold_config(&options, &rules).is_err(), "{user:?}");
    }
    let options = Options {
        cmdline: "quiet\u{b}--x".to_owned(),
        ..Options::default()
    };
    let rules = options.network.egress_rules().unwrap();
    let config = cold_config(&options, &rules).unwrap();
    assert_eq!(
        virtio_mmio_devices(effective_command_line(&config).as_bytes()).count(),
        3
    );
}

#[test]
fn cold_preflight_defers_installable_sources_but_the_launch_checks_them() {
    let directory = tempfile::tempdir().unwrap();
    for (name, file) in [("build", false), ("vmlinux", true)] {
        let source = directory.path().join(name);
        let options = Options {
            mounts: vec![format!("/workspace,{},ro", source.display())],
            ..Options::default()
        };
        let rules = options.network.egress_rules().unwrap();
        cold_preflight(&options, &rules).unwrap();
        assert!(cold_config(&options, &rules).is_err());
        if file {
            fs::write(&source, b"installed kernel").unwrap();
        } else {
            fs::create_dir(&source).unwrap();
        }
        let config = cold_config(&options, &rules).unwrap();
        let export = config.filesystem.unwrap();
        assert_eq!(export.children[0].file, file);
        assert_eq!(
            export.children[0].root,
            filesystem::canonicalize(&source).unwrap()
        );
    }
}

/// Returns the options of `run ARGUMENTS`.
fn run_options(arguments: &[&str]) -> Options {
    let arguments: Vec<String> = arguments
        .iter()
        .map(|&argument| argument.to_owned())
        .collect();
    let (options, unrecognized) = parse(&arguments).unwrap();
    assert!(unrecognized.is_empty(), "{unrecognized:?}");
    options
}

#[test]
fn arm_cold_boot_requires_a_native_host_and_matching_hypervisor() {
    assert!(native_arm_backend("aarch64", "linux", "kvm"));
    assert!(native_arm_backend("aarch64", "windows", "whp"));
    assert!(!native_arm_backend("aarch64", "linux", "whp"));
    assert!(!native_arm_backend("aarch64", "linux", "mshv"));
    assert!(!native_arm_backend("aarch64", "windows", "kvm"));
    assert!(!native_arm_backend("x86_64", "linux", "kvm"));
    assert!(!native_arm_backend("x86_64", "windows", "whp"));
}

#[test]
fn guest_architecture_is_explicit_in_split_and_attached_options() {
    assert_eq!(Options::default().architecture, GuestArchitecture::X86_64);
    for arguments in [
        vec!["--architecture", "aarch64"],
        vec!["--architecture=aarch64"],
    ] {
        assert_eq!(
            run_options(&arguments).architecture,
            GuestArchitecture::Aarch64
        );
    }
    let arguments = vec!["--architecture=arm64".to_owned()];
    assert!(parse(&arguments).is_err());
}

#[test]
fn arm_full_command_line_includes_bootstrap_network_export_and_nul_to_the_byte() {
    let directory = tempfile::tempdir().unwrap();
    for processors in [1, 8] {
        for network in [false, true] {
            let mut options = Options {
                architecture: GuestArchitecture::Aarch64,
                processors,
                cmdline: "x".to_owned(),
                mounts: vec![format!("/workspace,{},rw", directory.path().display())],
                ..Options::default()
            };
            if network {
                options.network.net = Some("10.0.0.2/24".to_owned());
                options.network.network_profile = Some("portable");
            }
            let rules = options.network.egress_rules().unwrap();
            let base = cold_config(&options, &rules).unwrap();
            let rendered = arm_effective_command_line(&base).unwrap();
            assert!(rendered.starts_with("earlycon=nvx-mmio,0xd1000000 console=hvc1 "));
            assert!(rendered.contains(&format!(" nr_cpus={processors} nvx_control_tty=hvc2")));
            assert!(!rendered.contains("virtio_mmio.device="));
            assert!(rendered.ends_with(&export_tokens(base.filesystem.as_ref().unwrap())));
            assert_eq!(rendered.contains(" virtnet_ip="), network);
            assert_eq!(rendered.contains(" virtnet_ip6="), network);
            let room = 2048 - rendered.len();
            for unicode in [false, true] {
                options.cmdline = if unicode {
                    "\u{e9}".repeat(room / 2) + &"x".repeat(room % 2)
                } else {
                    "x".repeat(room)
                };
                let config = cold_config(&options, &rules).unwrap();
                assert_eq!(arm_effective_command_line(&config).unwrap().len() + 1, 2048);
                options.cmdline.push('x');
                let error = cold_config(&options, &rules).unwrap_err();
                assert!(error.message().unwrap().contains("2048 bytes"), "{error:?}");
            }
        }
    }
}

#[test]
fn restore_inputs_parse_as_those_of_snapshot_restore() {
    let inputs = [
        "--state-dir",
        "state",
        "--layer",
        "distro,image.img,11111111-1111-1111-1111-111111111111",
        "--layer-format",
        "gpt",
        "--upper",
        "ram",
        "--ram-upper-percent",
        "30",
        "--entrypoint",
        "/bin/echo",
        "--arg",
        "restored",
        "--hostname",
        "restored",
        "--workload-user",
        "1000:1001",
        "--timeout",
        "5",
    ];
    let restore = run_options(&[&["--restore-snapshot", "base"][..], &inputs].concat()).restore;
    let provision: Vec<String> = std::iter::once("provision")
        .chain(inputs)
        .map(str::to_owned)
        .collect();
    let (expected, unrecognized) = sandbox::parse(&provision).unwrap();
    assert!(unrecognized.is_empty());
    assert_eq!(restore, expected);
}

#[test]
fn a_restore_takes_the_nic_of_its_snapshot_with_the_policy_of_its_options() {
    let nic = NicConfig {
        guest_network: crate::net::Ipv4Cidr::parse("10.42.0.2/24").unwrap(),
    };
    let network = |arguments: &[&str]| run_options(arguments).network;
    // A snapshot without a NIC takes no network option, and one with a NIC needs the profile.
    for (arguments, nic, refusal) in [
        (&["--network-egress", "deny"][..], None, "no NIC"),
        (&["--network-profile", "portable"][..], None, "no NIC"),
        (&[][..], Some(nic), "needs --network-profile"),
        (
            &["--network-egress", "deny"][..],
            Some(nic),
            "needs --network-profile",
        ),
    ] {
        let error = restored_network(network(arguments), nic).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
        assert!(error.message().unwrap().contains(refusal), "{error:?}");
    }
    assert_eq!(
        restored_network(NetworkOptions::default(), None).unwrap(),
        NetworkOptions::default()
    );
    // The NIC keeps the address of the snapshot, and its policy is the restore's own.
    let options = network(&["--network-profile", "portable", "--network-egress", "deny"]);
    let restored = restored_network(options.clone(), Some(nic)).unwrap();
    assert_eq!(
        restored,
        NetworkOptions {
            net: Some("10.42.0.2/24".to_owned()),
            ..options
        }
    );
}

#[test]
fn attachment_keeps_forwarding_until_the_handshake_completes() {
    let (observed, progress) = mpsc::sync_channel(0);
    let mut sent = false;
    let result = attach_with_output(
        move |_| {
            progress.recv_timeout(Duration::from_secs(2)).unwrap();
            Ok(7)
        },
        || {
            if !sent {
                observed.send(()).unwrap();
                sent = true;
                Ok(true)
            } else {
                Ok(false)
            }
        },
    );
    assert!(matches!(result, Ok(7)));
    assert!(sent);
}

#[test]
fn failed_attachment_drains_output_that_arrived_with_its_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let complete = AtomicBool::new(false);
    let mut drained = 0;
    let result = attach_with_output::<()>(
        |_| {
            complete.store(true, Ordering::SeqCst);
            Err(Exit::error(ErrorCode::Protocol, "attachment refused"))
        },
        || {
            if complete.load(Ordering::SeqCst) && drained < 3 {
                drained += 1;
                Ok(true)
            } else {
                Ok(false)
            }
        },
    );
    assert!(
        matches!(&result, Err(Exit::Error { code: ErrorCode::Protocol, message }) if message == "attachment refused"),
        "{result:?}"
    );
    assert_eq!(drained, 3);
}

#[test]
fn ready_logs_poll_the_console_without_waiting_and_still_serve_it_each_pass() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    struct Console(Arc<Mutex<Vec<Option<Duration>>>>);
    impl Transport for Console {
        fn read(&mut self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
            let mut reads = self.0.lock().unwrap();
            reads.push(timeout);
            if reads.len() == 2 {
                buffer[0] = b'c';
                Ok(1)
            } else {
                Err(io::ErrorKind::TimedOut.into())
            }
        }

        fn write_all(&mut self, _: &[u8], _: Option<Duration>) -> io::Result<()> {
            unreachable!("this is the console reader")
        }
    }

    fn accept(_: &[u8]) -> io::Result<()> {
        Ok(())
    }

    let mut log = tempfile::NamedTempFile::new().unwrap();
    log.write_all(&vec![b'l'; 3 * 8192]).unwrap();
    log.flush().unwrap();
    let mut reader = File::open(log.path()).unwrap();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let mut output = ForegroundOutput::new(&mut reader);
    output.stderr.write = accept;
    output.stdout.write = accept;
    output.console = Some(Box::new(Console(Arc::clone(&reads))));
    for _ in 0..3 {
        assert!(output.forward().unwrap());
    }
    assert!(!output.forward().unwrap());
    assert_eq!(
        *reads.lock().unwrap(),
        [
            Some(Duration::ZERO),
            Some(Duration::ZERO),
            Some(Duration::ZERO),
            Some(Duration::from_millis(10)),
        ]
    );
}

#[cfg(windows)]
const REDIRECTED_CONSOLE_BYTES: &[u8] = b"nvx-raw:\xff\x80\xc3";

#[cfg(windows)]
#[test]
fn windows_console_output_handles_non_utf8_code_pages() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host::cli::run::tests::windows_console_output_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("NVX_TEST_PRIVATE_CONSOLE", "cp437")
        .creation_flags(CREATE_NEW_CONSOLE)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        output
            .stdout
            .windows(REDIRECTED_CONSOLE_BYTES.len())
            .any(|bytes| bytes == REDIRECTED_CONSOLE_BYTES),
        "{output:?}"
    );
    assert!(
        output
            .stderr
            .windows(REDIRECTED_CONSOLE_BYTES.len())
            .any(|bytes| bytes == REDIRECTED_CONSOLE_BYTES),
        "{output:?}"
    );
}

/// Runs only as the parent's isolated-console helper, never in the shared test process.
#[cfg(windows)]
#[test]
#[ignore]
#[allow(unsafe_code)]
fn windows_console_output_helper() {
    use std::io::{IsTerminal, Read, Seek, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows_sys::Win32::System::Console::{
        CONSOLE_TEXTMODE_BUFFER, COORD, CTRL_C_EVENT, CreateConsoleScreenBuffer,
        GenerateConsoleCtrlEvent, GetConsoleOutputCP, GetConsoleProcessList, GetStdHandle,
        ReadConsoleOutputCharacterW, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
        SetConsoleCursorPosition, SetConsoleOutputCP, SetStdHandle,
    };

    /// Restores the helper's private console and its original redirected standard streams.
    struct RestoreConsole {
        /// The original borrowed standard-output handle.
        stdout: HANDLE,
        /// The original borrowed standard-error handle.
        stderr: HANDLE,
        /// The private console's original output code page.
        code_page: u32,
    }
    impl Drop for RestoreConsole {
        fn drop(&mut self) {
            // SAFETY: both settings belong to this isolated helper, and stdout stays open.
            unsafe {
                assert_ne!(SetStdHandle(STD_OUTPUT_HANDLE, self.stdout), 0);
                assert_ne!(SetStdHandle(STD_ERROR_HANDLE, self.stderr), 0);
                assert_ne!(SetConsoleOutputCP(self.code_page), 0);
            }
        }
    }

    assert_eq!(
        std::env::var("NVX_TEST_PRIVATE_CONSOLE").as_deref(),
        Ok("cp437")
    );
    let mut members = [0; 4];
    // SAFETY: the array is writable, and only this helper may belong to its new console.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) };
    assert_eq!(count, 1);
    assert_eq!(members[0], std::process::id());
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
    let mut file = tempfile::tempfile().unwrap();
    io::stdout().flush().unwrap();
    // SAFETY: these getters return the helper's own current console settings.
    let _restore = RestoreConsole {
        stdout: unsafe { GetStdHandle(STD_OUTPUT_HANDLE) },
        stderr: unsafe { GetStdHandle(STD_ERROR_HANDLE) },
        code_page: unsafe { GetConsoleOutputCP() },
    };
    assert!(!io::stdout().is_terminal());
    let mut redirected = ConsoleOutput::new();
    redirected.write_all(REDIRECTED_CONSOLE_BYTES).unwrap();
    redirected.finish().unwrap();
    let mut redirected = ConsoleOutput::stderr();
    redirected.write_all(REDIRECTED_CONSOLE_BYTES).unwrap();
    redirected.finish().unwrap();
    // SAFETY: the file is owned and remains open until stdout has been restored.
    unsafe {
        assert_ne!(
            SetStdHandle(STD_OUTPUT_HANDLE, file.as_raw_handle().cast()),
            0
        );
    }
    assert!(!io::stdout().is_terminal());
    let mut redirected = ConsoleOutput::new();
    redirected.write_all(REDIRECTED_CONSOLE_BYTES).unwrap();
    redirected.finish().unwrap();
    file.rewind().unwrap();
    let mut redirected_bytes = Vec::new();
    file.read_to_end(&mut redirected_bytes).unwrap();
    assert_eq!(redirected_bytes, REDIRECTED_CONSOLE_BYTES);
    // SAFETY: only this helper is attached, and the owned buffer remains open until restoration.
    unsafe {
        assert_ne!(SetConsoleOutputCP(437), 0);
        assert_ne!(
            SetStdHandle(STD_OUTPUT_HANDLE, buffer.as_raw_handle().cast()),
            0
        );
    }
    let mut console = ConsoleOutput::new();
    for chunk in [
        b"caf\xc3".as_slice(),
        b"\xa9 \xe2".as_slice(),
        b"\x82\xac|A\xff\x80|".as_slice(),
        b"\xc3".as_slice(),
        b"A".as_slice(),
    ] {
        console.write_all(chunk).unwrap();
    }
    console.finish().unwrap();
    for incomplete in [b"\xc3".as_slice(), b"\xe2\x82", b"\xf0\x9f\x92"] {
        let mut console = ConsoleOutput::new();
        console.write_all(b"|").unwrap();
        console.write_all(incomplete).unwrap();
        console.finish().unwrap();
    }
    let expected: Vec<u16> =
        "caf\u{e9} \u{20ac}|A\u{fffd}\u{fffd}|\u{fffd}A|\u{fffd}|\u{fffd}|\u{fffd}"
            .encode_utf16()
            .collect();
    let mut actual = vec![0; expected.len()];
    let mut read = 0;
    // SAFETY: the buffer is owned, and actual has room for the requested UTF-16 characters.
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
    assert_eq!(read as usize, expected.len());
    assert_eq!(actual, expected);

    let mut raw = tempfile::tempfile().unwrap();
    // SAFETY: this helper owns every changed handle, and restores them before closing files.
    unsafe {
        assert_ne!(
            SetStdHandle(STD_ERROR_HANDLE, raw.as_raw_handle().cast()),
            0
        );
    }
    let mut log = tempfile::NamedTempFile::new().unwrap();
    let mut reader = File::open(log.path()).unwrap();
    let mut output = ForegroundOutput::new(&mut reader);
    log.write_all(REDIRECTED_CONSOLE_BYTES).unwrap();
    log.flush().unwrap();
    output.finish().unwrap();
    raw.rewind().unwrap();
    let mut bytes = Vec::new();
    raw.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, REDIRECTED_CONSOLE_BYTES);

    // SAFETY: the screen buffer belongs only to this helper's verified private console.
    unsafe {
        assert_ne!(
            SetStdHandle(STD_ERROR_HANDLE, buffer.as_raw_handle().cast()),
            0
        );
        assert_ne!(
            SetConsoleCursorPosition(buffer.as_raw_handle().cast(), COORD { X: 0, Y: 0 }),
            0
        );
    }
    let mut log = tempfile::NamedTempFile::new().unwrap();
    let mut reader = File::open(log.path()).unwrap();
    let mut output = ForegroundOutput::new(&mut reader);
    for chunk in [
        b"caf\xc3".as_slice(),
        b"\xa9 \xe2".as_slice(),
        b"\x82\xac|A\xff\x80|".as_slice(),
        b"\xc3".as_slice(),
        b"A".as_slice(),
    ] {
        log.write_all(chunk).unwrap();
        log.flush().unwrap();
        assert!(output.forward().unwrap());
    }
    output.finish().unwrap();
    for incomplete in [b"\xc3".as_slice(), b"\xe2\x82", b"\xf0\x9f\x92"] {
        log.write_all(b"|").unwrap();
        log.write_all(incomplete).unwrap();
        log.flush().unwrap();
        output.finish().unwrap();
    }
    let mut actual = vec![0; expected.len()];
    let mut read = 0;
    // SAFETY: the owned buffer and writable output have the same valid bounds as above.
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
    assert_eq!(read as usize, expected.len());
    assert_eq!(actual, expected);

    // A parent that ignores Ctrl-C, as one created with CREATE_NEW_PROCESS_GROUP does, passes
    // that on to this helper, whose handlers would then never see the event below.
    // SAFETY: this changes only the Ctrl-C processing of this helper, alone in its console.
    assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
    platform::watch_interrupts().unwrap();
    // SAFETY: verify the event can reach only this helper in its private console.
    let count = unsafe { GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) };
    assert_eq!(count, 1);
    assert_eq!(members[0], std::process::id());
    // SAFETY: this console contains only the helper; no VM or foreign process is signaled.
    assert_ne!(unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) }, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !platform::interrupted() {
        assert!(
            Instant::now() < deadline,
            "the private Ctrl-C was not recorded"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let mut log = tempfile::NamedTempFile::new().unwrap();
    log.write_all(b"pending stopped log").unwrap();
    log.flush().unwrap();
    let mut reader = File::open(log.path()).unwrap();
    let mut output = ForegroundOutput::new(&mut reader);
    assert!(matches!(
        finish_foreground(&mut output, Err(Exit::Interrupted)),
        Err(Exit::Interrupted)
    ));
    let mut trailing = [0; 24];
    let mut read = 0;
    // SAFETY: inspect the same owned buffer immediately after the prior verified output.
    assert_ne!(
        unsafe {
            ReadConsoleOutputCharacterW(
                buffer.as_raw_handle().cast(),
                trailing.as_mut_ptr(),
                trailing.len() as u32,
                COORD {
                    X: expected.len() as i16,
                    Y: 0,
                },
                &mut read,
            )
        },
        0
    );
    // SAFETY: restore the helper's borrowed pipes so a failed assertion is visible to its parent.
    unsafe {
        assert_ne!(SetStdHandle(STD_OUTPUT_HANDLE, _restore.stdout), 0);
        assert_ne!(SetStdHandle(STD_ERROR_HANDLE, _restore.stderr), 0);
    }
    assert_eq!(read as usize, trailing.len());
    assert!(
        trailing
            .iter()
            .all(|character| *character == u16::from(b' ')),
        "interrupted output printed a secondary diagnostic: {trailing:?}"
    );
}

proptest! {
    /// A target that `run` accepts stays inside its share's `nvx_share=` token, which the kernel
    /// reads as one parameter. Linux splits a parameter at a byte that it reads as whitespace,
    /// stops at a NUL, and reads everything after a lone quote as part of the parameter, so a
    /// target with one of them would split its token, or hide the virtio-mmio devices that OpenVMM
    /// describes after the shares from the guest's kernel (microsoft/nvx#798).
    #[test]
    fn share_tokens_hide_no_virtio_mmio_device(
        components in prop::collection::vec(component(), 2..5),
    ) {
        let directory = tempfile::tempdir().unwrap();
        let roots: Vec<_> = (0..components.len()).map(|index| directory.path().join(format!("host-{index}"))).collect();
        for root in &roots { std::fs::create_dir(root).unwrap(); }
        let options = Options {
            mounts: components
                .iter()
                .enumerate()
                .map(|(index, component)| format!("/share-{index}/{component},{},rw", roots[index].display()))
                .collect(),
            ..Options::default()
        };
        let rules = options.network.egress_rules().unwrap();
        let result = cold_config(&options, &rules);
        let separated = components.iter().any(|component| {
            component
                .bytes()
                .any(|byte| matches!(byte, b'\0' | b'"') || cmdline::is_space(byte))
        });
        prop_assert_eq!(result.is_err(), separated);
        if let Ok(config) = result {
            let line = effective_command_line(&config);
            let read: Vec<String> = parameters(line.as_bytes())
                .map(|parameter| {
                    let mut text = parameter.name.to_vec();
                    if let Some(value) = parameter.value {
                        text.push(b'=');
                        text.extend_from_slice(value);
                    }
                    String::from_utf8_lossy(&text).into_owned()
                })
                .collect();
            prop_assert_eq!(read, line.split(' ').collect::<Vec<_>>());
            prop_assert_eq!(virtio_mmio_devices(line.as_bytes()).count(), 3);
        }
    }

    #[test]
    fn aggregate_policy_paths_must_be_absolute(relative in "[a-z]{1,20}") {
        for option in ["--mount-deny", "--mount-allow", "--mount-write"] {
            let arguments = [
                "--mount", "/first,first",
                "--mount", "/second,second",
                option, &relative,
            ].map(str::to_owned);
            let (options, _) = parse(&arguments).unwrap();
            let rules = options.network.egress_rules().unwrap();
            prop_assert!(cold_config(&options, &rules).is_err());
        }
    }
}

/// A cold run removes its VM directory with the staging file of an outcome report that OpenVMM
/// did not finish writing, as one that the run forced down can leave, and keeps a directory that
/// holds a file of another name.
#[test]
fn a_cold_run_removes_its_vm_directory_with_a_report_s_staging_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("vm");
    for (staging, removed) in [(".tmpA1b2C3", true), ("other", false)] {
        vm::create_private_dir(&path).unwrap();
        for name in ["openvmm.log", "outcome.json", staging] {
            fs::write(path.join(name), "").unwrap();
        }
        let result = remove_vm_directory(&VmDir::open(&path).unwrap());
        assert_eq!(result.is_ok(), removed, "{staging}: {result:?}");
        assert_eq!(path.exists(), !removed, "{staging}");
        if !removed {
            assert!(path.join(staging).exists(), "{staging}");
            fs::remove_dir_all(&path).unwrap();
        }
    }
}

/// `--processors` takes exactly the decimal text of each count that a microVM takes, and refuses
/// any other value, a differently spelled supported count included, with the counts as choices.
#[test]
fn processors_take_exactly_the_decimal_text_of_each_microvm_count() {
    for count in PROCESSOR_COUNTS {
        assert_eq!(processors(&count.to_string()), Ok(count));
    }
    for value in ["3", "0", "16", "01", "+2", " 4", "8 ", "", "four"] {
        assert_eq!(
            processors(value),
            Err(format!(
                "invalid choice: {value:?} (choose from \"1\", \"2\", \"4\", \"8\")"
            )),
        );
    }
}
