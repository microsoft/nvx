use super::*;
use std::io::{BufRead, BufReader};
use std::os::fd::AsFd;

pub(super) fn check(cli: &mut Cli<'_>, root: &Path) -> Value {
    let state = root.join("s0");
    let scratch = root.join("s.ext4");
    fs::copy(&cli.inputs.scratch_template, &scratch).unwrap();
    cli.sandbox(
        "provision",
        &state,
        vec![
            "--hypervisor=kvm".into(),
            "--cpu-profile=host".into(),
            format!(
                "--layer=distro,{},{}",
                cli.inputs.image.display(),
                cli.inputs.image_uuid
            ),
            format!("--memory-mib={}", cli.inputs.memory_mib),
            format!("--scratch={}", scratch.display()),
        ],
        true,
    );
    cli.sandbox("start", &state, vec![], true);
    cli.shell(&state, "printf ordinary-stop-data >/var/tmp/c3-slow-stop");
    let producer = reference(&state);
    let _guard = Producer(producer.clone());
    let Opened::Running(process) = Process::open(&producer).unwrap() else {
        panic!("ordinary producer exited before stop");
    };
    let pidfd = process
        .exit_handle()
        .unwrap()
        .expect("gate requires a pidfd");
    let mut resume = Command::new("python3")
        .args([
            "-c",
            "import signal,time\nsignal.pidfd_send_signal(0,signal.SIGSTOP)\nprint('paused',flush=True)\ntime.sleep(1.5)\nsignal.pidfd_send_signal(0,signal.SIGCONT)",
        ])
        .stdin(Stdio::from(pidfd.as_fd().try_clone_to_owned().unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(resume.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "paused\n");
    let started = monotonic_ns();
    let stopped = cli.sandbox("stop", &state, vec!["--timeout=4".into()], true);
    let completed = monotonic_ns();
    let resumed = resume.wait_with_output().unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    assert!(!String::from_utf8_lossy(&stopped.stderr).contains("forcibly terminated"));
    assert!(
        completed - started >= 1_200_000_000,
        "the guest was not delayed"
    );
    assert!(process.has_exited().unwrap());
    assert!(!state.join("runtime.json").exists());
    cli.sandbox("start", &state, vec![], true);
    let _restart_guard = Producer(reference(&state));
    cli.shell(
        &state,
        "test \"$(cat /var/tmp/c3-slow-stop)\" = ordinary-stop-data",
    );
    cli.sandbox("stop", &state, vec![], true);
    cli.sandbox("deprovision", &state, vec![], true);
    json!({
        "gate": "ordinary-stop-slow-guest",
        "timeoutSeconds": 4,
        "guestPausedMs": 1500,
        "stopMs": (completed - started) as f64 / 1e6,
        "forced": false,
        "scratchSentinelPreservedAfterRestart": true,
    })
}
