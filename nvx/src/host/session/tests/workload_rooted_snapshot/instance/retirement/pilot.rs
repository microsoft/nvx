use super::*;

const RESIDENT_MIB: u64 = 30 * 1024;
const DEPENDENT_TIMEOUT_SECONDS: u64 = 60;

fn resident_bytes(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix("Rss:").map(|value| {
                value
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    * 1024
            })
        })
        .unwrap()
}

fn upper_identity(path: &Path) -> Value {
    let (device, inode) = crate::host::platform::file_identity(path).unwrap();
    json!({"device": device, "inode": inode, "length": fs::metadata(path).unwrap().len()})
}

fn fill_resident_working_set(cli: &mut Cli<'_>, state: &Path) {
    let command = format!(
        r#"test "$(stat -c %d /dev/shm)" != "$(stat -c %d /tmp)"
for base in /dev/shm /tmp; do
d=$base/c3-resident
mkdir -p "$d"
dd if=/dev/zero bs=1M count=1 2>/dev/null | tr '\000' Z >"$d/bytes"
filled=1
while test "$filled" -lt $(({RESIDENT_MIB} / 2)); do
    amount=$filled
    remaining=$(({RESIDENT_MIB} / 2 - filled))
    if test "$amount" -gt "$remaining"; then amount=$remaining; fi
    dd if="$d/bytes" bs=1M count="$amount" 2>/dev/null >>"$d/bytes"
    filled=$((filled + amount))
done
test "$(wc -c <"$d/bytes")" -eq "$(({RESIDENT_MIB} / 2 * 1048576))"
test "$(tail -c 1 "$d/bytes")" = Z
done
printf c3-managed-retirement >/tmp/c3-pilot"#
    );
    cli.shell(state, &command);
}

fn trial(cli: &mut Cli<'_>, root: &Path, force: bool) -> Value {
    let label = if force { "hung" } else { "wait" };
    let state = root.join("p0");
    let successor = root.join("p1");
    let store = root.join("p-store");
    let evidence = cli.inputs.vm_dir.join(label);
    fs::create_dir(&evidence).unwrap();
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
            "--upper=ram".into(),
            "--workload-snapshots".into(),
            "--workload-snapshot-hook=true".into(),
        ],
        true,
    );
    cli.sandbox("start", &state, vec![], true);
    let producer = reference(&state);
    let _guard = Producer(producer.clone());
    fill_resident_working_set(cli, &state);
    let rss = resident_bytes(producer.pid);
    assert!(rss >= RESIDENT_MIB * (1 << 20), "resident RAM is unproved");
    let log_path = state.join("openvmm.log");
    let log_identity = crate::host::platform::file_identity(&log_path).unwrap();
    let Opened::Running(process) = Process::open(&producer).unwrap() else {
        panic!("resident producer exited before capture");
    };
    let pidfd = process
        .exit_handle()
        .unwrap()
        .expect("pilot requires a pidfd");
    let until = Instant::now() + Duration::from_secs_f64(cli.inputs.timeout_seconds);
    let waiter = std::thread::spawn(move || {
        assert!(process.wait(until).unwrap().is_some(), "unproved exit");
        monotonic_ns()
    });
    let stopper = force.then(|| pause_after_ack(&state, &pidfd));
    let started = monotonic_ns();
    let capture = cli.sandbox(
        "checkpoint",
        &state,
        vec![
            "--store-dir".into(),
            store.display().to_string(),
            "A".into(),
        ],
        true,
    );
    let completed = monotonic_ns();
    let report_bytes = fs::read(state.join("outcome.json")).unwrap();
    let report: Value = serde_json::from_slice(&report_bytes).unwrap();
    let pending = crate::host::report::pending_capture(&report)
        .unwrap()
        .unwrap();
    assert_eq!(pending.producer, producer);
    assert!(pending.a_raw_mono_ns >= started);
    assert_eq!(pending.uppers.len(), 1);
    if let Some(stopper) = stopper {
        let output = stopper.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    assert!(
        matches!(Process::open(&producer).unwrap(), Opened::Running(_)),
        "the dependent command must actually encounter a live producer"
    );
    let raw = store.join("snapshots/41/openvmm");
    let before = upper_identity(&raw.join("memory.bin"));
    let requested = monotonic_ns();
    let restored = cli.call(
        vec![
            "snapshot".into(),
            "restore".into(),
            "A".into(),
            "--store-dir".into(),
            store.display().to_string(),
            "--state-dir".into(),
            successor.display().to_string(),
            "--hypervisor=kvm".into(),
            format!("--timeout={DEPENDENT_TIMEOUT_SECONDS}"),
        ],
        true,
    );
    let ready = monotonic_ns();
    let exited = waiter.join().unwrap();
    let forced = String::from_utf8_lossy(&restored.stderr).contains("forcibly retired");
    assert_eq!(forced, force, "{restored:?}");
    assert!(
        requested < exited,
        "the D16 gate must wait on the original producer"
    );
    assert!(exited <= ready);
    assert!(!crate::host::platform::log_claim_held(&log_path, log_identity).unwrap());
    let grace_ns = cli.inputs.memory_mib * 1_000_000_000 / (4 * 1024);
    if force {
        assert!(
            exited >= pending.a_raw_mono_ns + grace_ns,
            "the paused producer must retain its full RAM-scaled grace"
        );
    } else {
        assert!(
            exited < pending.a_raw_mono_ns + grace_ns,
            "healthy retirement should fit its configured grace"
        );
    }
    assert!(ready - requested < DEPENDENT_TIMEOUT_SECONDS * 1_000_000_000);
    assert_eq!(upper_identity(&raw.join("memory.bin")), before);
    assert_eq!(fs::read(state.join("outcome.json")).unwrap(), report_bytes);
    assert!(
        state.join("runtime.json").exists(),
        "restore must not clean producer STATE"
    );
    cli.shell(
        &successor,
        &format!(
            "test \"$(cat /tmp/c3-pilot)\" = c3-managed-retirement; \
             for base in /dev/shm /tmp; do \
             test \"$(wc -c <$base/c3-resident/bytes)\" -eq $(({RESIDENT_MIB} / 2 * 1048576)); \
             test \"$(tail -c 1 $base/c3-resident/bytes)\" = Z; done"
        ),
    );
    let clone_stop = cli.sandbox("stop", &successor, vec![], true);
    assert!(!String::from_utf8_lossy(&clone_stop.stderr).contains("forcibly terminated"));
    for (source, name) in [(&state, "producer"), (&successor, "clone")] {
        let destination = evidence.join(name);
        fs::create_dir(&destination).unwrap();
        for name in ["openvmm.log", "outcome.json"] {
            fs::copy(source.join(name), destination.join(name)).unwrap();
        }
    }
    cli.sandbox("stop", &state, vec![], true);
    for source in [&successor, &state] {
        cli.sandbox("deprovision", source, vec![], true);
        assert!(!source.exists());
    }
    no_temporaries(&store);
    fs::remove_dir_all(&store).unwrap();
    crate::host::platform::sync_dir(root).unwrap();
    json!({
        "case": label, "configuredMemoryMiB": cli.inputs.memory_mib,
        "residentWorkingSetMiB": RESIDENT_MIB, "sourceRssBytes": rss,
        "producer": producer, "producerLogIdentity": log_identity,
        "captureCliExitStatus": capture.status.code(),
        "captureStartMonoNs": started, "captureCompleteMonoNs": completed,
        "aRawMonoNs": pending.a_raw_mono_ns, "producerExitObservedMonoNs": exited,
        "dependentStartMonoNs": requested, "dependentReadyMonoNs": ready,
        "dependentTimeoutSeconds": DEPENDENT_TIMEOUT_SECONDS,
        "graceMs": grace_ns as f64 / 1e6,
        "captureMs": (completed - started) as f64 / 1e6,
        "ackToVerifiedExitMs": (exited - pending.a_raw_mono_ns) as f64 / 1e6,
        "remainingRetirementMs": exited.saturating_sub(completed) as f64 / 1e6,
        "exitMinusCliReturnNs": exited as i128 - completed as i128,
        "immediateRestoreMs": (ready - requested) as f64 / 1e6,
        "capturePlusNextRestoreMs": (completed - started + ready - requested) as f64 / 1e6,
        "captureStartToNextReadyMs": (ready - started) as f64 / 1e6,
        "forced": forced, "rawChildExitStatus": null,
        "originalLogReleased": true, "immutableCaptureReport": report,
        "publishedUpperIdentity": before,
    })
}

#[test]
#[ignore = "large resident KVM pilot; run managed-producer-retirement-pilot explicitly"]
fn managed_producer_retirement_pilot() {
    let inputs: Inputs =
        serde_json::from_str(&std::env::var("NVX_WORKLOAD_ROOTED_SNAPSHOT").unwrap()).unwrap();
    assert_eq!(inputs.backend, "kvm");
    assert_eq!(
        inputs.memory_mib,
        32 * 1024,
        "pilot requires 32 GiB configured RAM"
    );
    fs::create_dir(&inputs.vm_dir).unwrap();
    let root = inputs.vm_dir.parent().unwrap();
    let mut cli = Cli {
        inputs: &inputs,
        receipts: vec![],
    };
    let mut rows = Vec::new();
    for force in [false, true] {
        rows.push(trial(&mut cli, root, force));
        fs::write(
            inputs.vm_dir.join("evidence.json"),
            serde_json::to_vec_pretty(&rows).unwrap(),
        )
        .unwrap();
    }
}
