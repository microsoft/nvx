use super::*;
use crate::host::process::{Opened, Process, ProcessRef};
use std::os::fd::AsFd;

mod ordinary_stop;
mod pilot;

fn monotonic_ns() -> u64 {
    let now = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).unwrap();
    now.tv_sec() as u64 * 1_000_000_000 + now.tv_nsec() as u64
}

fn reference(state: &Path) -> ProcessRef {
    let saved: Value =
        serde_json::from_slice(&fs::read(state.join("runtime.json")).unwrap()).unwrap();
    serde_json::from_value(saved["process"].clone()).unwrap()
}

fn no_temporaries(path: &Path) {
    if !path.exists() {
        return;
    }
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        assert!(
            !entry.file_name().to_string_lossy().starts_with(".openvmm-"),
            "producer temporary remains: {}",
            entry.path().display()
        );
        if entry.file_type().unwrap().is_dir() {
            no_temporaries(&entry.path());
        }
    }
}

struct Producer(ProcessRef);

impl Drop for Producer {
    fn drop(&mut self) {
        if let Ok(Opened::Running(process)) = Process::open(&self.0) {
            let _ = process.kill();
            let _ = process.wait(Instant::now() + Duration::from_secs(10));
        }
    }
}

fn restore(cli: &mut Cli<'_>, store: &Path, name: &str, state: &Path) -> f64 {
    let started = monotonic_ns();
    cli.call(
        vec![
            "snapshot".into(),
            "restore".into(),
            name.into(),
            "--store-dir".into(),
            store.display().to_string(),
            "--state-dir".into(),
            state.display().to_string(),
            "--timeout".into(),
            cli.inputs.timeout_seconds.to_string(),
            "--hypervisor=kvm".into(),
        ],
        true,
    );
    (monotonic_ns() - started) as f64 / 1e6
}

fn pause_after_ack(state: &Path, pidfd: &crate::host::process::ExitHandle) -> std::process::Child {
    Command::new("python3").args([
        "-c",
        "import json,signal,sys,time\np=sys.argv[1]\nend=time.monotonic()+60\nwhile time.monotonic()<end:\n try:\n  r=json.load(open(p))\n  if r.get('retirement')=='pending':\n   signal.pidfd_send_signal(0,signal.SIGSTOP)\n   break\n except FileNotFoundError: pass\n time.sleep(.0005)\nelse: raise RuntimeError('sealed report was not observed')",
        state.join("outcome.json").to_str().unwrap(),
    ]).stdin(Stdio::from(pidfd.as_fd().try_clone_to_owned().unwrap()))
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
}

fn capture(
    cli: &mut Cli<'_>,
    state: &Path,
    store: &Path,
    name: &str,
    tier: &str,
    mode: &str,
    force: bool,
) -> Value {
    let producer = reference(state);
    let _guard = Producer(producer.clone());
    let Opened::Running(process) = Process::open(&producer).unwrap() else {
        panic!("producer exited before capture");
    };
    let pidfd = process
        .exit_handle()
        .unwrap()
        .expect("KVM gate requires pidfds");
    let until = Instant::now() + Duration::from_secs_f64(cli.inputs.timeout_seconds);
    let waiter = std::thread::spawn(move || {
        assert!(
            process.wait(until).unwrap().is_some(),
            "producer exit is unproved"
        );
        monotonic_ns()
    });
    let stopper = force.then(|| pause_after_ack(state, &pidfd));
    let started = monotonic_ns();
    let output = cli.sandbox(
        "checkpoint",
        state,
        vec![
            "--store-dir".into(),
            store.display().to_string(),
            name.into(),
            "--tier".into(),
            tier.into(),
        ],
        true,
    );
    let completed = monotonic_ns();
    assert!(output.status.success());
    let report_path = state.join("outcome.json");
    let report_bytes = fs::read(&report_path).unwrap();
    let report: Value = serde_json::from_slice(&report_bytes).unwrap();
    let pending = crate::host::report::pending_capture(&report)
        .unwrap()
        .unwrap();
    assert_eq!(pending.producer, producer);
    assert!(pending.a_raw_mono_ns >= started);
    assert_eq!(
        pending.uppers.len(),
        2,
        "every gate producer has paired uppers"
    );
    assert!(state.join("runtime.json").exists());
    let snapshot = store
        .join("snapshots")
        .join(crate::hex::hex(name.as_bytes()));
    let raw = snapshot.join("openvmm");
    assert_eq!(
        crate::host::platform::file_identity(&raw).unwrap(),
        pending.raw_directory.pair()
    );
    let before = owned::checkpoint_evidence(&snapshot);
    for (name, expected) in &pending.uppers {
        assert_eq!(
            crate::host::platform::file_identity(&raw.join(name)).unwrap(),
            expected.pair()
        );
        assert_eq!(fs::metadata(raw.join(name)).unwrap().len(), expected.length);
    }
    let description: Value =
        serde_json::from_slice(&fs::read(snapshot.join("snapshot.json")).unwrap()).unwrap();
    assert_eq!(
        description["retiring_producer"]["process"],
        report["producer"]
    );
    assert_eq!(
        description["retiring_producer"]["state_dir"],
        state.to_str().unwrap()
    );
    let stopped = if let Some(stopper) = stopper {
        let stopped = stopper.wait_with_output().unwrap();
        assert!(stopped.status.success(), "{stopped:?}");
        Some(cli.sandbox("stop", state, vec![], true))
    } else {
        None
    };
    // The wait is deliberately after the checkpoint-return clock, and owns no log lock.
    let exited = waiter.join().unwrap();
    let stopped = stopped.unwrap_or_else(|| cli.sandbox("stop", state, vec![], true));
    let forced = String::from_utf8_lossy(&stopped.stderr).contains("forcibly retired");
    assert_eq!(forced, force);
    assert_eq!(
        owned::checkpoint_evidence(&snapshot),
        before,
        "exit changed a published upper"
    );
    assert_eq!(
        fs::read(&report_path).unwrap(),
        report_bytes,
        "capture success was rewritten"
    );
    no_temporaries(state);
    no_temporaries(store);
    assert!(!state.join("runtime.json").exists());
    json!({
        "mode": mode, "forced": forced, "captureCliExitStatus": output.status.code(),
        "captureStartMonoNs": started, "captureCompleteMonoNs": completed,
        "producerExitObservedMonoNs": exited,
        "captureMs": (completed - started) as f64 / 1e6,
        "exitMinusCliReturnNs": exited as i128 - completed as i128,
        "remainingRetirementWaitMs": exited.saturating_sub(completed) as f64 / 1e6,
        "producer": producer, "report": report, "uppersStableAfterExit": before,
        "rawChildExitStatus": null, "temporaryNamesAfterExit": [],
        "capturePlusNextRestoreMs": null,
    })
}

fn network_gates(cli: &mut Cli<'_>, root: &Path) -> Vec<Value> {
    let state = root.join("n0");
    let clone = root.join("n1");
    let store = root.join("n-store");
    let scratch = root.join("n.ext4");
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
            "--workload-snapshots".into(),
            "--workload-snapshot-hook=true".into(),
            "--net=192.0.2.2/24".into(),
            "--network-profile=portable".into(),
            "--network-egress=deny".into(),
            "--network-ingress=deny".into(),
            "--host-loopback=deny".into(),
        ],
        true,
    );
    cli.sandbox("start", &state, vec![], true);
    cli.shell(&state, "printf deny-all-continuation >/tmp/c3-network");
    let mut managed = capture(
        cli,
        &state,
        &store,
        "deny-all",
        "workload-start",
        "ColdMemfd",
        false,
    );
    assert_eq!(managed["report"]["network_policy"]["mode"], "deny-all");
    managed["networkGate"] = json!("managed-deny-all-checkpoint");
    restore(cli, &store, "deny-all", &clone);
    cli.shell(
        &clone,
        "test \"$(cat /tmp/c3-network)\" = deny-all-continuation",
    );
    cli.sandbox("stop", &clone, vec![], true);
    for path in [&clone, &state] {
        cli.sandbox("deprovision", path, vec![], true);
    }

    let template = cli.call(
        vec![
            "snapshot".into(),
            "capture".into(),
            "networked-template".into(),
            "--store-dir".into(),
            store.display().to_string(),
            "--hypervisor=kvm".into(),
            "--cpu-profile=host".into(),
            "--net=192.0.2.2/24".into(),
            format!("--memory-mib={}", cli.inputs.memory_mib),
            format!("--timeout={}", cli.inputs.timeout_seconds as u64),
        ],
        true,
    );
    let snapshot = StoredSnapshot::open(
        &store
            .join("snapshots")
            .join(crate::hex::hex(b"networked-template")),
    )
    .unwrap();
    assert!(snapshot.nic().is_some());
    no_temporaries(&store);
    vec![
        managed,
        json!({
            "networkGate": "store-template-capture-with-net",
            "captureCliExitStatus": template.status.code(),
            "nicCaptured": true,
            "completion": "exit",
        }),
    ]
}

#[test]
#[ignore = "boots VMs; run scripts/nvx.py test-microvm --scenario managed-producer-retirement"]
fn managed_producer_retirement() {
    let inputs: Inputs =
        serde_json::from_str(&std::env::var("NVX_WORKLOAD_ROOTED_SNAPSHOT").unwrap()).unwrap();
    assert_eq!(inputs.backend, "kvm");
    fs::create_dir(&inputs.vm_dir).unwrap();
    let mut cli = Cli {
        inputs: &inputs,
        receipts: vec![],
    };
    let root = inputs.vm_dir.parent().unwrap();
    let mut rows = Vec::new();
    for tier in ["workload-start", "instance-checkpoint"] {
        let prefix = if tier == "instance-checkpoint" {
            "i"
        } else {
            "r"
        };
        let store = root.join(format!("{prefix}-store"));
        let cold = root.join(format!("{prefix}0"));
        let resumed = root.join(format!("{prefix}1"));
        let terminal = root.join(format!("{prefix}2"));
        let scratch = root.join(format!("{prefix}.ext4"));
        fs::copy(&inputs.scratch_template, &scratch).unwrap();
        cli.sandbox(
            "provision",
            &cold,
            vec![
                "--hypervisor=kvm".into(),
                "--cpu-profile=host".into(),
                format!(
                    "--layer=distro,{},{}",
                    inputs.image.display(),
                    inputs.image_uuid
                ),
                format!("--memory-mib={}", inputs.memory_mib),
                format!("--scratch={}", scratch.display()),
                "--workload-snapshots".into(),
                format!("--tier={tier}"),
                "--workload-snapshot-hook=true".into(),
            ],
            true,
        );
        cli.sandbox("start", &cold, vec![], true);
        cli.shell(&cold, "printf c3-continuation >/tmp/c3-continuation");
        let mut first = capture(&mut cli, &cold, &store, "A", tier, "ColdMemfd", false);
        let ready = restore(&mut cli, &store, "A", &resumed);
        first["nextRestoreMs"] = json!(ready);
        first["capturePlusNextRestoreMs"] = json!(first["captureMs"].as_f64().unwrap() + ready);
        cli.shell(
            &resumed,
            "test \"$(cat /tmp/c3-continuation)\" = c3-continuation",
        );
        let mode = if tier == "instance-checkpoint" {
            "D10"
        } else {
            "M2"
        };
        let mut second = capture(&mut cli, &resumed, &store, "B", tier, mode, false);
        let ready = restore(&mut cli, &store, "B", &terminal);
        second["nextRestoreMs"] = json!(ready);
        second["capturePlusNextRestoreMs"] = json!(second["captureMs"].as_f64().unwrap() + ready);
        cli.shell(
            &terminal,
            "test \"$(cat /tmp/c3-continuation)\" = c3-continuation",
        );
        let forced = capture(&mut cli, &terminal, &store, "C", tier, mode, true);
        rows.extend([first, second, forced]);
        for state in [&cold, &resumed, &terminal] {
            cli.sandbox("deprovision", state, vec![], true);
        }
        fs::write(
            inputs.vm_dir.join("evidence.json"),
            serde_json::to_vec_pretty(&rows).unwrap(),
        )
        .unwrap();
    }
    rows.extend(network_gates(&mut cli, root));
    rows.push(ordinary_stop::check(&mut cli, root));
    fs::write(
        inputs.vm_dir.join("evidence.json"),
        serde_json::to_vec_pretty(&rows).unwrap(),
    )
    .unwrap();
}
