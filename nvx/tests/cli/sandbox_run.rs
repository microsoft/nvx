//! The runs of `nvx sandbox run`, each in a sandbox of its own, without a state directory: a
//! run launches the VM that a `provision` and a `start` of its options would launch, in a fresh
//! temporary VM directory, prints its OpenVMM command as `>> COMMAND`, executes its workload once
//! over NVXC with the execution options of `exec`, stops the VM as `stop` does, removes the VM
//! directory, and exits with the workload's status after the workload's output.

use std::fs;
use std::path::Path;

use serde_json::json;

use crate::harness::{
    HYPERVISOR, LAYER, LINE_END, OPENVMM, Outcome, Root, SCRATCH, Snapshot, UNRESOLVABLE, UUID,
    in_parallel,
};
use crate::lifecycle::{OWN_FILES, exported, mapped, own_files_root, share_host};
use crate::openvmm::{
    NO_NETWORK, Options, assert_opened_distro, assert_opened_images, assert_outcome_report,
    assert_stable_blocks, managed_run,
};

/// `--timeout` also bounds startup. Give the fake time to attach on a busy runner before
/// testing what happens when it ignores the stop request.
const IGNORED_STOP_TIMEOUT_SECS: &str = "5";

/// Returns `nvx sandbox run` of the distro layer and scratch image of the root with `options`.
fn sandbox_run(options: &[&str]) -> Vec<String> {
    ["sandbox", "run", "--layer", LAYER, "--scratch", SCRATCH]
        .iter()
        .chain(options)
        .map(|argument| (*argument).to_owned())
        .collect()
}

/// What a run printed of the VM that it launched.
struct Ran {
    /// The options of the OpenVMM command that it printed, with the outputs of its VM directory
    /// named as [`managed_run`] names them.
    options: Options,
    /// The name of its VM directory, which names the records of the fake OpenVMM.
    token: String,
}

/// Returns `snapshot`, a snapshot of a root, without the records of the fake OpenVMM, the outcome
/// reports, and the lock file of the root's downloads.
fn kept(snapshot: &Snapshot) -> Snapshot {
    snapshot
        .iter()
        .filter(|(path, _)| {
            !path.starts_with("build/fake-openvmm-")
                && !path.starts_with("reports/")
                && *path != "build/.nvx-download.lock"
        })
        .map(|(path, node)| (path.clone(), node.clone()))
        .collect()
}

/// Returns the options of the OpenVMM command that `outcome`, a run in `root`, printed, with the
/// outputs of its VM directory named as [`managed_run`] names them, once it has checked that the
/// run exited with `status` after the workload's standard output `stdout`, that the fake OpenVMM
/// received the command, and that the run left the root as it held `before`, but for the records
/// of the fake OpenVMM and the outcome reports: without a VM directory or a state directory.
fn assert_launched(
    root: &Root,
    before: &Snapshot,
    outcome: &Outcome,
    status: i32,
    stdout: &str,
) -> Ran {
    assert_eq!(outcome.status, Some(status), "{}", outcome.describe());
    let (command, rest) = outcome.command();
    assert_eq!(rest, stdout.as_bytes(), "{}", outcome.describe());
    let (program, arguments) = command.split_first().unwrap();
    assert_eq!(*program, root.below(OPENVMM).to_str().unwrap());
    let options = Options::parse(arguments);
    let report = Path::new(options.value("--microvm-report"));
    let token = report
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap()
        .to_owned();
    assert_eq!(
        root.openvmm_arguments(&format!("build/fake-openvmm-{token}.json")),
        arguments,
        "{}",
        outcome.describe()
    );
    assert_eq!(
        kept(&root.snapshot()),
        kept(before),
        "{}",
        outcome.describe()
    );
    Ran {
        options: options.normalized_run_outputs(),
        token,
    }
}

/// Asserts that `outcome`, a run in `root`, which held `before`, ran its workload as
/// [`assert_launched`] says, in a VM whose command line holds `nvx_sandbox=1` and the CLI's managed
/// mode, and no OpenVMM lifecycle or workload option, or token of the workload, and that the run
/// attached to the VM once, through which it executed its workload and then stopped the VM.
fn assert_ran(root: &Root, before: &Snapshot, outcome: &Outcome, status: i32, stdout: &str) -> Ran {
    let ran = assert_launched(root, before, outcome, status, stdout);
    for option in ["--microvm-lifecycle", "--microvm-workload-identity"] {
        assert!(
            ran.options.values(option).is_empty(),
            "{option}: {}",
            outcome.describe()
        );
    }
    assert_eq!(ran.options.value("--virtio-console"), "none");
    assert_eq!(ran.options.value("--guest-shutdown-action"), "exit");
    let line = ran.options.value("--cmdline");
    let tokens: Vec<&str> = line.split_ascii_whitespace().collect();
    assert_eq!(
        tokens
            .iter()
            .filter(|&&token| token == "nvx_sandbox=1")
            .count(),
        1,
        "{line}"
    );
    assert!(tokens.contains(&"nvx_mode=managed"), "{line}");
    // The workload is the execution's, which no token of the kernel command line carries.
    assert!(
        !tokens
            .iter()
            .any(|token| { token.starts_with("nvx_entrypoint=") || token.starts_with("nvx_arg=") }),
        "{line}"
    );
    assert_eq!(
        fs::read_to_string(root.below(&format!("build/fake-openvmm-{}-sessions.log", ran.token)))
            .unwrap(),
        "connection\n",
        "{}",
        outcome.describe()
    );
    ran
}

#[test]
fn runs_of_every_format_and_upper_execute_once_and_stop_their_vm() {
    let mut cases = Vec::new();
    for format in ["erofs", "gpt"] {
        for (upper, cap, expected_cap) in [
            ("scratch", None, None),
            ("ram", None, Some(50)),
            ("ram", Some("37"), Some(37)),
        ] {
            cases.push((format, upper, cap, expected_cap));
        }
    }
    in_parallel(&cases, |&(format, upper, cap, expected_cap)| {
        let context = format!("{format}/{upper}/{cap:?}");
        let root = Root::new();
        let mut arguments = vec![
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--layer-format",
            format,
            "--upper",
            upper,
        ];
        if upper == "scratch" {
            arguments.extend(["--scratch", SCRATCH]);
        } else {
            // A RAM upper needs no scratch image.
            root.remove("scratch.ext4");
        }
        if let Some(cap) = cap {
            arguments.extend(["--ram-upper-percent", cap]);
        }
        arguments.extend([
            "--entrypoint",
            "/bin/echo",
            "--arg",
            "hello",
            "--arg",
            "world",
            "--outcome-report",
            "{root/reports/run.json}",
        ]);
        let before = root.snapshot();
        let outcome = root.nvx(&arguments);
        let mut ran = assert_ran(&root, &before, &outcome, 0, "hello world\n");
        assert!(outcome.stderr.is_empty(), "{}", outcome.describe());
        assert_stable_blocks(
            &root,
            &ran.options.take("--microvm-sandbox-block"),
            upper == "scratch",
        );
        if upper == "scratch" {
            assert_opened_images(&root, &ran.token);
        } else {
            assert_opened_distro(&root, &ran.token);
        }
        let line = ran.options.value("--cmdline");
        let tokens: Vec<&str> = line.split_ascii_whitespace().collect();
        assert!(
            tokens.contains(&format!("nvx_layer=distro,0xd0003000,{format}:{UUID}").as_str()),
            "{context}: {line}"
        );
        if let Some(cap) = expected_cap {
            assert!(
                tokens.contains(&format!("nvx_ram_upper_percent={cap}").as_str()),
                "{context}: {line}"
            );
            assert!(
                tokens.contains(&"nvx_overlay_upper=ramfs"),
                "{context}: {line}"
            );
            assert!(
                !tokens.iter().any(|token| token.starts_with("nvx_scratch")),
                "{context}: {line}"
            );
        } else {
            assert!(
                tokens.contains(&"nvx_scratch=0xd0006000,ext4"),
                "{context}: {line}"
            );
            assert!(
                !tokens
                    .iter()
                    .any(|token| token.starts_with("nvx_ram_upper_percent=")),
                "{context}: {line}"
            );
        }
        // The guest stopped the VM, as `stop` asks it to, and the run forwards OpenVMM's report.
        assert_outcome_report(
            &root.json("reports/run.json"),
            HYPERVISOR,
            ("run", "success", 0),
            NO_NETWORK,
        );
    });
}

#[test]
fn runs_execute_their_workload_with_the_options_of_exec() {
    let path = "/usr/sbin:/usr/bin:/sbin:/bin\n";
    let cases: [(&[&str], i32, &str, &str); 9] = [
        (&["--entrypoint", "/bin/pwd"], 0, "/\n", ""),
        (
            &["--entrypoint", "/bin/pwd", "--cwd", "/tmp"],
            0,
            "/tmp\n",
            "",
        ),
        (
            &[
                "--entrypoint",
                "/usr/bin/env",
                "--environment",
                "A=1",
                "--environment",
                "B=two words",
            ],
            0,
            "A=1\nB=two words\n",
            "",
        ),
        (
            &[
                "--entrypoint",
                "/usr/bin/env",
                "--environment-file",
                "{root/env.json}",
            ],
            0,
            "X=1\nY=two words\n",
            "",
        ),
        // The guest's default environment, without an environment of the run, beneath it with
        // --inherit-default-environment, and replaced by it otherwise.
        (
            &["--entrypoint", "/usr/bin/printenv", "--arg", "PATH"],
            0,
            path,
            "",
        ),
        (
            &[
                "--entrypoint",
                "/usr/bin/printenv",
                "--arg",
                "PATH",
                "--environment",
                "A=1",
                "--inherit-default-environment",
            ],
            0,
            path,
            "",
        ),
        (
            &[
                "--entrypoint",
                "/usr/bin/printenv",
                "--arg",
                "PATH",
                "--environment",
                "A=1",
            ],
            1,
            "",
            "",
        ),
        // The arguments may hold whitespace, and the workload's status and standard error reach
        // the caller.
        (
            &[
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                "--arg",
                "echo two  words; echoerr oops; exit 7",
            ],
            7,
            "two  words\n",
            "oops\n",
        ),
        (
            &[
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                "--arg",
                "sleep 60000",
                "--exec-timeout-ms",
                "50",
            ],
            124,
            "",
            "",
        ),
    ];
    in_parallel(&cases, |&(options, status, stdout, stderr)| {
        let root = Root::new();
        root.write("env.json", r#"["X=1","Y=two words"]"#);
        let before = root.snapshot();
        let outcome = root.nvx(&sandbox_run(options));
        assert_ran(&root, &before, &outcome, status, stdout);
        assert_eq!(outcome.stderr(), stderr, "{}", outcome.describe());
    });
}

#[test]
fn runs_map_their_shares_before_they_execute_their_workload() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--mount",
        "/data,{root/share}",
        "--entrypoint",
        "/bin/pwd",
        "--cwd",
        "/data",
    ]));
    let mut ran = assert_ran(&root, &before, &outcome, 0, "/data\n");
    assert!(outcome.stderr.is_empty(), "{}", outcome.describe());
    // The VM is the one that a start of the same sandbox launches.
    assert_stable_blocks(&root, &ran.options.take("--microvm-sandbox-block"), true);
    let mut expected = exported(managed_run(), &["0,{root/share},ro"]).persistent_expected();
    expected.take("--microvm-sandbox-block");
    expected.assert_matches(&root, &ran.options, "one share");
    assert_eq!(
        root.json(&format!("build/fake-openvmm-{}-maps.json", ran.token)),
        json!([mapped("0", "/data", true, true)])
    );
}

/// A run refuses a share that reaches the image, scratch image, OpenVMM, kernel, or initramfs of
/// its VM before it launches anything, as `start` does. It has no state directory, so a share of
/// a directory that would be a sandbox's state directory is one like any other.
#[test]
fn runs_refuse_shares_of_their_own_files() {
    in_parallel(&OWN_FILES, |&(host, name)| {
        let root = own_files_root();
        fs::create_dir_all(root.below("control/state/inside")).unwrap();
        let host = share_host(&root, host);
        let layer = format!("distro,{{root/images/distro.erofs}},{UUID}");
        let mount = format!("/data,{host}");
        let arguments = [
            "sandbox",
            "run",
            "--layer",
            &layer,
            "--scratch",
            "{root/upper/scratch.ext4}",
            "--mount",
            &mount,
            "--entrypoint",
            "/bin/pwd",
            "--cwd",
            "/data",
        ];
        let before = root.snapshot();
        let outcome = root.nvx(&arguments);
        if name == "state directory" {
            assert_ran(&root, &before, &outcome, 0, "/data\n");
        } else {
            outcome.assert_error("unsupported", &[&format!("overlaps the sandbox's {name} ")]);
            assert_eq!(root.snapshot(), before, "{host}");
        }
    });
}

/// A run runs the OpenVMM that `NVX_OPENVMM` names, if set, rather than the root's, so it refuses a
/// share that reaches that one too, through which the workload could change what the host runs.
#[test]
fn a_run_refuses_a_share_of_the_openvmm_that_the_variable_names() {
    let root = Root::new();
    root.write("tools/openvmm{exe}", "openvmm\n");
    let before = root.snapshot();
    root.nvx_with(
        &sandbox_run(&["--mount", "/data,{root/tools}"]),
        &[("NVX_OPENVMM", "{root/tools/openvmm{exe}}")],
    )
    .assert_error("unsupported", &["overlaps the sandbox's OpenVMM "]);
    assert_eq!(root.snapshot(), before);
}

/// A run refuses a share that reaches the VM directory that it would create in the temporary
/// directory, which holds what OpenVMM writes, as `start` refuses one of a state directory.
#[test]
fn a_run_refuses_a_share_of_its_vm_directory() {
    let root = Root::new();
    fs::create_dir(root.below("temporary")).unwrap();
    let before = root.snapshot();
    root.nvx_with(
        &sandbox_run(&["--mount", "/data,{root/temporary}"]),
        &[
            ("TMPDIR", "{root/temporary}"),
            ("TMP", "{root/temporary}"),
            ("TEMP", "{root/temporary}"),
        ],
    )
    .assert_error("unsupported", &["overlaps the sandbox's VM directory "]);
    assert_eq!(root.snapshot(), before);
}

/// A run whose temporary directory cannot be resolved fails before it creates anything, with an I/O
/// error that names the VM directory that it would create there, as a cold run's does.
#[test]
fn a_run_names_the_vm_directory_that_it_cannot_resolve() {
    let root = Root::new();
    let before = root.snapshot();
    let message = root
        .nvx_with(
            &sandbox_run(&[]),
            &[
                ("TMPDIR", UNRESOLVABLE),
                ("TMP", UNRESOLVABLE),
                ("TEMP", UNRESOLVABLE),
            ],
        )
        .assert_error("io", &[]);
    // The directory's name ends in random digits, which the expected quoted path leaves open.
    let directory = format!(
        "{:?}",
        Path::new(&root.expand(UNRESOLVABLE)).join("nvx-sandbox-run-")
    );
    assert!(
        message.starts_with(directory.trim_end_matches('"')),
        "{message}"
    );
    assert_eq!(root.snapshot(), before);
}

#[test]
fn a_run_whose_guest_exits_during_startup_fails_as_a_start_does() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/pwd",
        "--cmdline",
        "fake_exit_during_attach=5",
        "--outcome-report",
        "{root/reports/run.json}",
    ]));
    assert_launched(&root, &before, &outcome, 1, "");
    assert_eq!(
        outcome.stderr(),
        format!("error[exited]: OpenVMM exited during startup: guest-exit status 5{LINE_END}")
    );
    assert_outcome_report(
        &root.json("reports/run.json"),
        HYPERVISOR,
        ("run", "guest-exit", 5),
        NO_NETWORK,
    );
}

/// A run whose OpenVMM fails on its own during startup, as one whose VM worker cannot set up the
/// io-uring of a disk does, fails with the end of OpenVMM's log, from its fatal error, which says
/// why, since the run removes the log with its VM directory.
#[test]
fn a_run_whose_openvmm_fails_during_startup_quotes_the_end_of_its_log() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/pwd",
        "--cmdline",
        "fake_vmm_failure=1",
        "--outcome-report",
        "{root/reports/run.json}",
    ]));
    assert_launched(&root, &before, &outcome, 1, "");
    assert_eq!(
        outcome.stderr(),
        format!(
            "error[exited]: OpenVMM exited during startup: vmm-failure status 1; OpenVMM's log \
             ends with: fatal error: failed to launch vm worker\\n\\nCaused by:\\n    0: failed \
             to launch worker\\n    1: failed to resolve resource of type virtio:virtio-blk\\n    \
             2: failed to resolve resource of type disk_handle:block\\n    3: failed to create \
             new device\\n    4: failed to set up io-uring\\n    5: Cannot allocate memory (os \
             error 12){LINE_END}"
        )
    );
    assert_outcome_report(
        &root.json("reports/run.json"),
        HYPERVISOR,
        ("run", "vmm-failure", 1),
        NO_NETWORK,
    );
}

/// A run streams its workload's standard input, which the command's ends, and its output.
#[test]
fn a_run_streams_its_standard_input_and_output() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx_with_input(
        &sandbox_run(&[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "cat; echoerr ended",
        ]),
        b"line one\nline two\n",
    );
    assert_ran(&root, &before, &outcome, 0, "line one\nline two\n");
    assert_eq!(outcome.stderr(), "ended\n", "{}", outcome.describe());
}

#[test]
fn a_run_whose_workload_the_guest_refuses_stops_its_vm() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/pwd",
        "--cwd",
        "/missing",
        "--outcome-report",
        "{root/reports/run.json}",
    ]));
    assert_ran(&root, &before, &outcome, 1, "");
    // The guest agent's diagnostic streams before the refusal, which the run reports.
    assert_eq!(
        outcome.stderr(),
        format!(
            "nvx-managed-agent: cannot enter working directory /missing: No such file or \
             directory\nerror[exec-refused]: managed guest rejected exec (status=2, \
             category=cwd-failed){LINE_END}"
        )
    );
    assert_outcome_report(
        &root.json("reports/run.json"),
        HYPERVISOR,
        ("run", "success", 0),
        NO_NETWORK,
    );
}

/// A run whose guest closes its control endpoint as it stops, before its acknowledgement leaves,
/// waits up to `--timeout` for its VM to exit, as a stop does, rather than forcing it down at
/// once: the VM exits on its own with its report, and the run warns only of the failed request.
#[test]
fn a_run_waits_for_a_vm_whose_endpoint_closes_as_it_stops() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/echo",
        "--arg",
        "once",
        "--cmdline",
        "fake_drop_stop=1 fake_exit_delay_ms=500",
        "--outcome-report",
        "{root/reports/run.json}",
    ]));
    assert_ran(&root, &before, &outcome, 0, "once\n");
    assert_eq!(
        outcome.stderr(),
        format!(
            "warning: managed guest shutdown failed: managed control endpoint closed{LINE_END}"
        ),
        "{}",
        outcome.describe()
    );
    assert_outcome_report(
        &root.json("reports/run.json"),
        HYPERVISOR,
        ("run", "success", 0),
        NO_NETWORK,
    );
}

/// A run whose workload outlives `--timeout` fails with `timed-out`, after a warning that names,
/// by its message, why the run could not ask the guest to shut down: the timeout closed the
/// control session. `--timeout` also bounds startup, so it gives the fake time to attach.
#[test]
fn a_run_whose_workload_outlives_its_timeout_names_its_failures_by_their_messages() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        "sleep 60000",
        "--timeout",
        IGNORED_STOP_TIMEOUT_SECS,
    ]));
    assert_ran(&root, &before, &outcome, 1, "");
    assert_eq!(
        outcome.stderr(),
        format!(
            "warning: managed guest shutdown failed: managed control session is \
             closed{LINE_END}error[timed-out]: managed control response timed out{LINE_END}"
        ),
        "{}",
        outcome.describe()
    );
}

/// A run whose VM does not stop when asked to forces it down once `--timeout` has passed, and
/// warns that it did, but exits with its workload's status all the same.
#[test]
fn a_run_forces_down_a_vm_that_does_not_stop() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/echo",
        "--arg",
        "once",
        "--timeout",
        IGNORED_STOP_TIMEOUT_SECS,
        "--cmdline",
        "fake_ignore_stop=1",
    ]));
    assert_ran(&root, &before, &outcome, 0, "once\n");
    let stderr = outcome.stderr();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{}", outcome.describe());
    assert!(
        lines[0].starts_with("warning: managed guest shutdown failed: "),
        "{}",
        outcome.describe()
    );
    assert_eq!(
        lines[1],
        "warning: OpenVMM was forcibly terminated after the run",
        "{}",
        outcome.describe()
    );
}

/// A run's own warnings start a line of their own after standard error that its workload left
/// without a line end, which the run otherwise leaves as it is.
#[test]
fn a_runs_warnings_start_lines_of_their_own_after_its_workloads_output() {
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        "printerr partial",
        "--timeout",
        IGNORED_STOP_TIMEOUT_SECS,
        "--cmdline",
        "fake_ignore_stop=1",
    ]));
    assert_ran(&root, &before, &outcome, 0, "");
    let stderr = outcome.stderr();
    assert!(
        stderr.starts_with(&format!(
            "partial{LINE_END}warning: managed guest shutdown failed: "
        )),
        "{}",
        outcome.describe()
    );
    assert!(
        stderr.ends_with(&format!(
            "{LINE_END}warning: OpenVMM was forcibly terminated after the run{LINE_END}"
        )),
        "{}",
        outcome.describe()
    );
    let root = Root::new();
    let before = root.snapshot();
    let outcome = root.nvx(&sandbox_run(&[
        "--entrypoint",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        "printerr partial",
    ]));
    assert_ran(&root, &before, &outcome, 0, "");
    assert_eq!(outcome.stderr(), "partial", "{}", outcome.describe());
}

/// A run forwards an outcome report that the caller can read whatever its umask, even one that
/// clears the owner's own permissions, and whose group's and others' permissions the caller's
/// umask narrows: OpenVMM starts with the caller's umask without the owner's bits, and the run
/// keeps the permissions of OpenVMM's report.
#[cfg(target_os = "linux")]
#[test]
fn runs_forward_an_outcome_report_that_the_caller_reads_whatever_its_umask() {
    use crate::harness::mode;
    use crate::openvmm::FAKE_REPORT_MODE;

    for umask in [0o022, 0o400, 0o200, 0o777] {
        let root = Root::new();
        let outcome = root.nvx_with_umask(
            &sandbox_run(&[
                "--entrypoint",
                "/bin/echo",
                "--arg",
                "once",
                "--outcome-report",
                "{root/reports/run.json}",
            ]),
            umask,
        );
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
        let report = root.below("reports/run.json");
        let (permissions, expected) = (mode(&report), FAKE_REPORT_MODE & !(umask & 0o077));
        assert_eq!(
            permissions, expected,
            "umask {umask:03o}: the report has mode {permissions:03o}, not {expected:03o}"
        );
        assert_outcome_report(
            &root.json("reports/run.json"),
            HYPERVISOR,
            ("run", "success", 0),
            NO_NETWORK,
        );
    }
}

/// The runs of `nvx sandbox run` under a supervisor, which passes the run the ends of pipes or of
/// sockets as `--json-status-fd` and `--block-fd`, on Linux, the one host that takes them.
#[cfg(target_os = "linux")]
mod supervised {
    use std::fs::File;
    use std::io::{BufRead, BufReader, Lines, Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::{Pid, pipe2};
    use serde_json::{Value, json};

    use super::*;

    /// The workload of the runs that leaves a trace on the host once it runs: the root's `ran`.
    const TRACED: [&str; 5] = [
        "--entrypoint",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        "touch {root/ran}; echo out; exit 7",
    ];

    /// Makes `command` pass its process `passed`, descriptors that close on exec, under their
    /// numbers.
    fn pass(command: &mut Command, passed: Vec<i32>) {
        // SAFETY: the hook makes async-signal-safe system calls alone and allocates nothing, as
        // code that runs between fork and exec must.
        unsafe {
            command.pre_exec(move || {
                for &descriptor in &passed {
                    if nix::libc::fcntl(descriptor, nix::libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }

    /// What carries the records and the release of a supervised run.
    #[derive(Clone, Copy)]
    enum Channel {
        /// Pipes, as a shell or Python's `os.pipe` makes them.
        Pipes,
        /// Unix stream sockets, as the pipes of a child's standard streams that Node's
        /// `child_process` makes are.
        Sockets,
    }

    /// A run of `nvx sandbox run` that a supervisor started, with the ends of the pipes or the
    /// sockets that the supervisor kept.
    struct Supervised {
        /// The run.
        child: Child,
        /// The arguments of the run after `--root ROOT`, with their placeholders replaced.
        arguments: Vec<String>,
        /// The records that the run writes to `--json-status-fd`, if it was passed one.
        records: Option<Lines<BufReader<File>>>,
        /// The supervisor's end of the pipe or the socket of `--block-fd`, if the run was passed
        /// one, through which the supervisor releases the workload.
        release: Option<File>,
        /// The descriptor of `--block-fd`, if passed.
        block: Option<i32>,
        /// The pipes or the sockets of the descriptors, as `/proc` names them: `pipe:[INODE]` or
        /// `socket:[INODE]`.
        streams: Vec<String>,
    }

    impl Supervised {
        /// Starts `nvx sandbox run` of `options` in `root`, with the write end of a pipe as
        /// `--json-status-fd` if `status`, and the read end of another as `--block-fd` if
        /// `block`.
        fn start(root: &Root, options: &[&str], status: bool, block: bool) -> Self {
            Self::start_through(Channel::Pipes, root, options, status, block)
        }

        /// Starts `nvx sandbox run` of `options` in `root`, as [`start`](Self::start) does, but
        /// through the pipes or the sockets that `channel` names.
        fn start_through(
            channel: Channel,
            root: &Root,
            options: &[&str],
            status: bool,
            block: bool,
        ) -> Self {
            // The ends close on exec, so that no process that another test starts keeps one
            // open; the run alone inherits its ends.
            let pipe = || -> (OwnedFd, OwnedFd) {
                match channel {
                    Channel::Pipes => pipe2(OFlag::O_CLOEXEC).unwrap(),
                    Channel::Sockets => {
                        let (reader, writer) = UnixStream::pair().unwrap();
                        (reader.into(), writer.into())
                    }
                }
            };
            let kind = match channel {
                Channel::Pipes => "pipe",
                Channel::Sockets => "socket",
            };
            let (status, block) = (status.then(pipe), block.then(pipe));
            let mut options: Vec<String> =
                options.iter().map(|&option| option.to_owned()).collect();
            let mut passed = Vec::new();
            let mut streams = Vec::new();
            for (option, end) in [
                (
                    "--json-status-fd",
                    status.as_ref().map(|(_, writer)| writer),
                ),
                ("--block-fd", block.as_ref().map(|(reader, _)| reader)),
            ] {
                if let Some(end) = end {
                    options.extend([option.to_owned(), end.as_raw_fd().to_string()]);
                    passed.push(end.as_raw_fd());
                    let inode = File::from(end.try_clone().unwrap())
                        .metadata()
                        .unwrap()
                        .ino();
                    streams.push(format!("{kind}:[{inode}]"));
                }
            }
            let options: Vec<&str> = options.iter().map(String::as_str).collect();
            let arguments: Vec<String> = sandbox_run(&options)
                .iter()
                .map(|argument| root.expand(argument))
                .collect();
            let mut command = root.command(&arguments);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            pass(&mut command, passed);
            let child = command.spawn().unwrap();
            // The supervisor keeps the other ends alone, so that the run's end of each pipe ends
            // it.
            let records = status.map(|(reader, _)| BufReader::new(File::from(reader)).lines());
            let descriptor = block.as_ref().map(|(reader, _)| reader.as_raw_fd());
            let release = block.map(|(_, writer)| File::from(writer));
            Self {
                child,
                arguments,
                records,
                release,
                block: descriptor,
                streams,
            }
        }

        /// Returns the next record that the run wrote, or `None` once the run has closed its
        /// descriptor.
        fn record(&mut self) -> Option<Value> {
            let line = self.records.as_mut().expect("a status descriptor").next()?;
            Some(serde_json::from_str(&line.unwrap()).unwrap())
        }

        /// Releases the workload with a byte.
        fn release(&mut self) {
            self.release
                .take()
                .expect("a block descriptor")
                .write_all(b"x")
                .unwrap();
        }

        /// Withholds the workload: closes the supervisor's end of `--block-fd` without a byte.
        fn withhold(&mut self) {
            drop(self.release.take().expect("a block descriptor"));
        }

        /// Waits for the run to end, and returns how it ended, with the records that it wrote
        /// that the supervisor had not read. The supervisor keeps a pipe of `--block-fd` that it
        /// neither released nor withheld open until then.
        fn finish(mut self) -> (Outcome, Vec<Value>) {
            let output = self.child.wait_with_output().unwrap();
            let records = self
                .records
                .take()
                .map(|lines| {
                    lines
                        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
                        .collect()
                })
                .unwrap_or_default();
            (Outcome::new(self.arguments, output), records)
        }
    }

    /// Returns the start time of the process `pid`, if it exists, a zombie included: the
    /// `starttime` field of `/proc/PID/stat`, in clock ticks since boot.
    fn start_time(pid: u64) -> Option<u64> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The fields after the name, which parentheses enclose, start with the third.
        let (_, fields) = stat.rsplit_once(')')?;
        fields.split_whitespace().nth(22 - 3)?.parse().ok()
    }

    /// Returns the pipes and the sockets that the process `pid` holds open, as `/proc` names them.
    fn streams(pid: u64) -> Vec<String> {
        fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .filter_map(|entry| fs::read_link(entry.unwrap().path()).ok())
            .map(|target| target.to_string_lossy().into_owned())
            .filter(|target| target.starts_with("pipe:") || target.starts_with("socket:"))
            .collect()
    }

    /// A supervised run of the traced workload whose status pipe holds as little as a pipe can,
    /// which the supervisor fills once it has read the ready record, and then stops reading.
    struct Stalled {
        /// The run.
        child: Child,
        /// The arguments of the run after `--root ROOT`, with their placeholders replaced.
        arguments: Vec<String>,
        /// The status pipe, which holds the filler, then what the run writes once it has room.
        records: BufReader<File>,
        /// What the supervisor filled the status pipe with.
        filler: Vec<u8>,
        /// The end of the pipe of `--block-fd`, through which the supervisor releases the
        /// workload.
        release: File,
        /// The descriptor of `--json-status-fd`.
        status: i32,
        /// The process ID and the start time of OpenVMM, as the ready record names them.
        openvmm: (u64, u64),
    }

    impl Stalled {
        /// Starts the run in `root`, reads its ready record, and fills its status pipe.
        fn start(root: &Root) -> Self {
            let (status_reader, status_writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
            let (block_reader, block_writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
            let size = fcntl(&status_writer, FcntlArg::F_SETPIPE_SZ(4096)).unwrap();
            let status = status_writer.as_raw_fd();
            let (status_text, block_text) =
                (status.to_string(), block_reader.as_raw_fd().to_string());
            let options: Vec<&str> = TRACED
                .into_iter()
                .chain(["--json-status-fd", &status_text, "--block-fd", &block_text])
                .collect();
            let arguments: Vec<String> = sandbox_run(&options)
                .iter()
                .map(|argument| root.expand(argument))
                .collect();
            let mut command = root.command(&arguments);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            pass(&mut command, vec![status, block_reader.as_raw_fd()]);
            let child = command.spawn().unwrap();
            drop(block_reader);
            let mut records = BufReader::new(File::from(status_reader));
            let mut ready = String::new();
            records.read_line(&mut ready).unwrap();
            let ready: Value = serde_json::from_str(&ready).unwrap();
            assert_eq!(ready["event"], "ready", "{ready}");
            let openvmm = &ready["openvmm"];
            let filler = vec![b'x'; usize::try_from(size).unwrap()];
            File::from(status_writer).write_all(&filler).unwrap();
            Self {
                child,
                arguments,
                records,
                filler,
                release: File::from(block_writer),
                status,
                openvmm: (
                    openvmm["pid"].as_u64().unwrap(),
                    openvmm["start_time"].as_u64().unwrap(),
                ),
            }
        }

        /// Sends the run Ctrl-C.
        fn interrupt(&self) {
            kill(
                Pid::from_raw(i32::try_from(self.child.id()).unwrap()),
                Signal::SIGINT,
            )
            .unwrap();
        }

        /// Waits up to a minute for the run to end, as [`ended`] does, and returns how it ended,
        /// with what its status pipe holds that the supervisor has not read.
        fn finish(self) -> (Outcome, Vec<u8>) {
            let Self {
                child,
                arguments,
                mut records,
                release,
                ..
            } = self;
            let outcome = ended(child, arguments);
            drop(release);
            let mut held = Vec::new();
            records.read_to_end(&mut held).unwrap();
            (outcome, held)
        }
    }

    /// Waits up to a minute for `child`, a run of `nvx` with `arguments`, to end, and returns how
    /// it ended. A run that does not end in time fails the test rather than holding it.
    fn ended(mut child: Child, arguments: Vec<String>) -> Outcome {
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(60) {
                child.kill().unwrap();
                panic!("the run did not end within a minute");
            }
            thread::sleep(Duration::from_millis(50));
        }
        Outcome::new(arguments, child.wait_with_output().unwrap())
    }

    #[test]
    fn a_supervised_run_reports_its_vm_and_runs_its_workload_once_released() {
        released(Channel::Pipes);
    }

    #[test]
    fn a_run_supervised_through_sockets_runs_its_workload_once_released() {
        released(Channel::Sockets);
    }

    /// Checks that a run supervised through `channel` reports its VM, whose OpenVMM inherits
    /// neither descriptor, and runs its workload once released.
    fn released(channel: Channel) {
        let root = Root::new();
        let mut run = Supervised::start_through(channel, &root, &TRACED, true, true);
        let ready = run.record().expect("the run reports its VM");
        let pid = ready["openvmm"]["pid"].as_u64().unwrap();
        assert_eq!(
            ready,
            json!({"event": "ready", "openvmm": {"pid": pid, "start_time": start_time(pid).unwrap()}})
        );
        // The record names the OpenVMM process of the VM, which inherits neither descriptor.
        let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        assert_eq!(
            command.split(|&byte| byte == 0).next().unwrap(),
            root.below(OPENVMM).as_os_str().as_bytes()
        );
        let held = streams(pid);
        assert!(
            run.streams.iter().all(|stream| !held.contains(stream)),
            "OpenVMM holds {held:?}"
        );
        // The workload waits for its release.
        thread::sleep(Duration::from_millis(300));
        assert!(!root.below("ran").exists());
        run.release();
        let (outcome, records) = run.finish();
        assert_eq!(outcome.status, Some(7), "{}", outcome.describe());
        assert_eq!(outcome.stdout(), "out\n", "{}", outcome.describe());
        assert_eq!(outcome.stderr(), "", "{}", outcome.describe());
        assert_eq!(
            records,
            [json!({"event": "exited", "category": "exit", "status_code": 7})]
        );
        assert!(root.below("ran").exists());
    }

    #[test]
    fn a_supervised_run_whose_block_descriptor_ends_withholds_its_workload() {
        withheld(Channel::Pipes);
    }

    #[test]
    fn a_run_supervised_through_sockets_whose_block_descriptor_ends_withholds_its_workload() {
        withheld(Channel::Sockets);
    }

    /// Checks that a run supervised through `channel`, whose block descriptor ends without a
    /// byte, withholds its workload.
    fn withheld(channel: Channel) {
        let root = Root::new();
        let mut run = Supervised::start_through(channel, &root, &TRACED, true, true);
        let block = run.block.unwrap();
        assert_eq!(run.record().unwrap()["event"], "ready");
        run.withhold();
        let (outcome, records) = run.finish();
        let message = format!("--block-fd {block} ended before it held a byte");
        assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        // The run stopped its VM as after any other failure, without a warning.
        assert_eq!(
            outcome.stderr(),
            format!("error[workload-withheld]: {message}{LINE_END}")
        );
        assert_eq!(
            records,
            [json!({"event": "failed", "code": "workload-withheld", "message": message})]
        );
        assert!(!root.below("ran").exists());
    }

    #[test]
    fn a_run_that_reports_its_status_reports_how_it_ended() {
        // Without a block descriptor, the workload runs once the VM is ready.
        let root = Root::new();
        let mut run = Supervised::start(
            &root,
            &[
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                "--arg",
                "sleep 60000",
                "--exec-timeout-ms",
                "50",
            ],
            true,
            false,
        );
        assert_eq!(run.record().unwrap()["event"], "ready");
        let (outcome, records) = run.finish();
        assert_eq!(outcome.status, Some(124), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        assert_eq!(
            records,
            [json!({"event": "exited", "category": "timeout", "status_code": 124})]
        );
        // A VM that exits before it is ready gets no ready record.
        let root = Root::new();
        let run = Supervised::start(
            &root,
            &[
                "--entrypoint",
                "/bin/pwd",
                "--cmdline",
                "fake_exit_during_attach=5",
            ],
            true,
            false,
        );
        let (outcome, records) = run.finish();
        let message = "OpenVMM exited during startup: guest-exit status 5";
        assert_eq!(
            outcome.stderr(),
            format!("error[exited]: {message}{LINE_END}"),
            "{}",
            outcome.describe()
        );
        assert_eq!(
            records,
            [json!({"event": "failed", "code": "exited", "message": message})]
        );
    }

    #[test]
    fn ctrl_c_ends_a_supervised_run_that_waits_for_its_release() {
        let root = Root::new();
        let mut run = Supervised::start(&root, &TRACED, true, true);
        assert_eq!(run.record().unwrap()["event"], "ready");
        let pid = Pid::from_raw(i32::try_from(run.child.id()).unwrap());
        kill(pid, Signal::SIGINT).unwrap();
        let (outcome, records) = run.finish();
        assert_eq!(outcome.status, Some(130), "{}", outcome.describe());
        assert_eq!(outcome.stderr(), format!("Interrupted{LINE_END}"));
        assert_eq!(records, [json!({"event": "interrupted"})]);
        assert!(!root.below("ran").exists());
    }

    /// Ctrl-C ends a run whose status descriptor has no room for its last record, as when its
    /// supervisor stopped reading: the run waits at most 10 seconds for room, warns that it
    /// cannot write the record, and exits with status 130.
    #[test]
    fn ctrl_c_ends_a_run_whose_status_descriptor_has_no_room_for_its_last_record() {
        let root = Root::new();
        let run = Stalled::start(&root);
        let (status, filler) = (run.status, run.filler.clone());
        run.interrupt();
        let interrupted = Instant::now();
        let (outcome, held) = run.finish();
        let elapsed = interrupted.elapsed();
        assert_eq!(outcome.status, Some(130), "{}", outcome.describe());
        assert_eq!(
            outcome.stderr(),
            format!(
                "warning: cannot write to --json-status-fd {status}: it had no room for the \
                 last record within 10s{LINE_END}Interrupted{LINE_END}"
            )
        );
        assert!(elapsed < Duration::from_secs(30), "{elapsed:?}");
        // The pipe holds the filler alone once the run, its last writer, has ended.
        assert_eq!(held, filler);
        assert!(!root.below("ran").exists());
    }

    /// Ctrl-C that arrives while a run waits for room for its last record, which says how its
    /// workload exited, makes the record report Ctrl-C instead, as the run then ends: with
    /// status 130.
    #[test]
    fn ctrl_c_while_the_last_record_waits_for_room_makes_it_report_ctrl_c() {
        let root = Root::new();
        let mut run = Stalled::start(&root);
        run.release.write_all(b"x").unwrap();
        // The run reaches its last record once its workload has run and its VM has exited.
        let (pid, started) = run.openvmm;
        let deadline = Instant::now() + Duration::from_secs(60);
        while start_time(pid) == Some(started) {
            assert!(
                Instant::now() < deadline,
                "OpenVMM outlived the workload by a minute"
            );
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_secs(1));
        run.interrupt();
        // The run takes Ctrl-C in before the supervisor reads again, which gives it room.
        thread::sleep(Duration::from_millis(500));
        let mut read = vec![0; run.filler.len()];
        run.records.read_exact(&mut read).unwrap();
        assert_eq!(read, run.filler);
        let (outcome, held) = run.finish();
        assert_eq!(outcome.status, Some(130), "{}", outcome.describe());
        assert_eq!(outcome.stdout(), "out\n", "{}", outcome.describe());
        assert_eq!(outcome.stderr(), format!("Interrupted{LINE_END}"));
        assert_eq!(
            String::from_utf8(held).unwrap(),
            "{\"event\":\"interrupted\"}\n"
        );
        assert!(root.below("ran").exists());
    }

    /// A run whose error is too long for a record records it in one write of a pipe, `PIPE_BUF`
    /// bytes, with the beginning of the message that it reports, so that a supervisor that reads
    /// its records only once it has ended reads a whole record, even from a pipe of one page.
    #[test]
    fn a_run_records_an_error_too_long_for_a_record_in_one_write() {
        let root = Root::new();
        let (status_reader, status_writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
        fcntl(&status_writer, FcntlArg::F_SETPIPE_SZ(4096)).unwrap();
        // A path of file names that each fit a file name, which no file has.
        let missing = root.below(&vec!["m".repeat(200); 20].join("/"));
        let status = status_writer.as_raw_fd().to_string();
        let arguments: Vec<String> = sandbox_run(&[
            "--json-status-fd",
            &status,
            "--environment-file",
            missing.to_str().unwrap(),
        ])
        .iter()
        .map(|argument| root.expand(argument))
        .collect();
        let mut command = root.command(&arguments);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        pass(&mut command, vec![status_writer.as_raw_fd()]);
        let child = command.spawn().unwrap();
        drop(status_writer);
        let outcome = ended(child, arguments);
        let message = outcome.assert_error("unsupported", &["environment"]);
        let mut records = String::new();
        File::from(status_reader)
            .read_to_string(&mut records)
            .unwrap();
        assert!(records.len() <= nix::libc::PIPE_BUF, "{}", records.len());
        let record: Value =
            serde_json::from_str(records.strip_suffix('\n').expect("a whole record")).unwrap();
        assert_eq!(record["event"], "failed");
        assert_eq!(record["code"], "unsupported");
        let kept = record["message"]
            .as_str()
            .unwrap()
            .strip_suffix('\u{2026}')
            .expect("a cut message ends with its mark");
        assert!(
            kept.len() < message.len() && message.starts_with(kept),
            "{kept}"
        );
    }

    /// A run whose supervisor stopped reading its records warns that it cannot write the last
    /// one on a line of its own, after standard error that the workload left without a line end,
    /// and without an empty line once the run's own warnings have ended that line.
    #[test]
    fn a_last_record_that_the_run_cannot_write_is_warned_of_on_a_line_of_its_own() {
        for warned in [false, true] {
            let root = Root::new();
            let mut options = vec![
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                "--arg",
                "printerr partial",
            ];
            if warned {
                // A VM that ignores its stop makes the run warn after the workload's output.
                options.extend([
                    "--timeout",
                    IGNORED_STOP_TIMEOUT_SECS,
                    "--cmdline",
                    "fake_ignore_stop=1",
                ]);
            }
            let mut run = Supervised::start(&root, &options, true, true);
            let status = run
                .arguments
                .iter()
                .skip_while(|argument| *argument != "--json-status-fd")
                .nth(1)
                .unwrap()
                .clone();
            assert_eq!(run.record().unwrap()["event"], "ready");
            // The supervisor stops reading before it releases the workload, so the last record,
            // which follows the workload, finds no reader.
            drop(run.records.take());
            run.release();
            let (outcome, _) = run.finish();
            assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
            let stderr = outcome.stderr();
            let lines: Vec<&str> = stderr
                .strip_suffix(LINE_END)
                .unwrap_or_else(|| panic!("{}", outcome.describe()))
                .split(LINE_END)
                .collect();
            assert_eq!(lines[0], "partial", "{}", outcome.describe());
            assert!(
                lines.iter().all(|line| !line.is_empty()),
                "{}",
                outcome.describe()
            );
            let warning = format!("warning: cannot write to --json-status-fd {status}: ");
            // The warning comes last, after the run's own, if any.
            assert!(
                lines[lines.len() - 1].starts_with(&warning),
                "{}",
                outcome.describe()
            );
            assert_eq!(lines.len() > 2, warned, "{}", outcome.describe());
        }
    }

    /// A run that waits for its release, but reports no status, prints its OpenVMM command as any
    /// other run does, and a byte that arrives before its VM is ready releases its workload once
    /// the VM is.
    #[test]
    fn a_run_released_before_its_vm_is_ready_runs_its_workload_once_it_is() {
        let root = Root::new();
        let before = root.snapshot();
        let mut run = Supervised::start(
            &root,
            &["--entrypoint", "/bin/echo", "--arg", "once"],
            false,
            true,
        );
        run.release();
        let (outcome, records) = run.finish();
        assert!(records.is_empty());
        assert_ran(&root, &before, &outcome, 0, "once\n");
    }

    /// A run checks both descriptors before it duplicates either, so it refuses a block
    /// descriptor that it never inherited even as the lowest free number, which a duplicate of its
    /// status descriptor, open for reading too, would otherwise take and pass the check with.
    #[test]
    fn a_block_descriptor_that_the_run_never_inherited_is_refused_even_as_the_lowest_free_one() {
        use std::os::unix::net::UnixStream;

        /// The number of the status descriptor in the run, above those that the run lacks.
        const STATUS: i32 = 9;

        let root = Root::new();
        let before = root.snapshot();
        let (status, mut supervisor) = UnixStream::pair().unwrap();
        let arguments: Vec<String> =
            sandbox_run(&["--json-status-fd", &STATUS.to_string(), "--block-fd", "3"])
                .iter()
                .map(|argument| root.expand(argument))
                .collect();
        let mut command = root.command(&arguments);
        let passed = status.as_raw_fd();
        // SAFETY: the hook makes async-signal-safe system calls alone and allocates nothing, as
        // code that runs between fork and exec must.
        unsafe {
            command.pre_exec(move || {
                // The run holds the status socket, which is open for reading and writing, as
                // STATUS, and no descriptor from 3 up to it, so that 3 is the lowest free number.
                let moved = if passed == STATUS {
                    nix::libc::fcntl(STATUS, nix::libc::F_SETFD, 0)
                } else {
                    nix::libc::dup2(passed, STATUS)
                };
                if moved == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                for descriptor in 3..STATUS {
                    nix::libc::close(descriptor);
                }
                Ok(())
            });
        }
        let outcome = Outcome::new(arguments, command.output().unwrap());
        drop(status);
        outcome.assert_error(
            "unsupported",
            &["--block-fd 3 is not a descriptor open for reading"],
        );
        let mut records = Vec::new();
        supervisor.read_to_end(&mut records).unwrap();
        assert!(records.is_empty(), "{}", String::from_utf8_lossy(&records));
        assert_eq!(root.snapshot(), before);
    }
}
