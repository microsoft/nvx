use super::owned::{checkpoint_evidence, continuation, upper};
use super::*;
use std::io::BufRead;
use std::process::Child;

struct Streaming(Option<Child>);

impl Streaming {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
    fn finish(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn restore(cli: &mut Cli<'_>, store: &Path, name: &str, state: &Path, success: bool) -> Output {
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
        success,
    )
}

fn two_restore_attempts(
    cli: &mut Cli<'_>,
    store: &Path,
    active: &mut PathBuf,
    loser: &mut PathBuf,
) -> Output {
    let arguments = cli.inputs.cli.as_ref().unwrap();
    let spawn = |state: &Path| {
        let args = vec![
            "snapshot".to_owned(),
            "restore".into(),
            "A".into(),
            "--store-dir".into(),
            store.display().to_string(),
            "--state-dir".into(),
            state.display().to_string(),
            "--timeout".into(),
            cli.inputs.timeout_seconds.to_string(),
            "--hypervisor=kvm".into(),
        ];
        let child = Command::new(&arguments[0])
            .args(&arguments[1..])
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        (Streaming(Some(child)), args)
    };
    let (mut first, first_args) = spawn(active);
    let (mut second, second_args) = spawn(loser);
    let deadline =
        Instant::now() + Duration::from_secs_f64(2.0 * cli.inputs.timeout_seconds + 30.0);
    while first.child().try_wait().unwrap().is_none()
        || second.child().try_wait().unwrap().is_none()
    {
        assert!(Instant::now() < deadline, "restore attempts timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let first_output = first.finish();
    let second_output = second.finish();
    for (args, output) in [(first_args, &first_output), (second_args, &second_output)] {
        cli.receipts
            .push(json!({"arguments": args, "status": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr)}));
    }
    fs::write(
        cli.inputs.vm_dir.join("cli-receipts.json"),
        serde_json::to_vec_pretty(&cli.receipts).unwrap(),
    )
    .unwrap();
    assert_ne!(
        first_output.status.success(),
        second_output.status.success(),
        "exactly one restore must consume A"
    );
    let (winner, failed) = if first_output.status.success() {
        (first_output, second_output)
    } else {
        std::mem::swap(active, loser);
        (second_output, first_output)
    };
    assert!(String::from_utf8_lossy(&failed.stderr).contains("consumed by sandbox"));
    if loser.exists() {
        assert!(
            String::from_utf8_lossy(&failed.stderr)
                .trim_end()
                .ends_with("; instance reconciliation: no STATE transaction was created")
        );
        for name in [
            "openvmm",
            "openvmm.log",
            "runtime.json",
            "restore-transfer.json",
        ] {
            assert!(!loser.join(name).exists(), "losing restore owned {name}");
        }
        cli.sandbox("deprovision", loser, vec![], true);
    }
    winner
}

fn release(cli: &mut Cli<'_>, store: &Path, name: &str, success: bool) {
    cli.call(
        vec![
            "snapshot".into(),
            "release".into(),
            name.into(),
            "--store-dir".into(),
            store.display().to_string(),
        ],
        success,
    );
}

fn durability(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stderr);
    let receipt: Value = serde_json::from_str(
        text.lines()
            .find_map(|line| line.strip_prefix("NVX-INSTANCE-DURABILITY: "))
            .unwrap_or_else(|| panic!("no public durability receipt: {text}")),
    )
    .unwrap();
    assert_eq!(receipt["success"], true);
    let before = receipt["samples"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|sample| {
            matches!(
                sample["phase"].as_str(),
                Some("bootstrap" | "transfer" | "prepare" | "arm")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(receipt["beforeBeginCount"], before.len());
    assert!(!before.is_empty());
    assert!(before.iter().all(|sample| sample["success"] == true));
    receipt
}

fn installed_runtime(cli: &mut Cli<'_>) -> RuntimeIdentity {
    let paths: Value =
        serde_json::from_slice(&cli.call(vec!["artifacts".into()], true).stdout).unwrap();
    crate::host::artifacts::ArtifactDir::from_dir(paths["root"].as_str().unwrap())
        .unwrap()
        .runtime_identity()
        .unwrap()
}

fn reject_foreign_runtime(cli: &mut Cli<'_>, store: &Path, state: &Path, actual: &RuntimeIdentity) {
    let path = store.join("snapshots/41");
    let bytes = fs::read(path.join("key.bin")).unwrap();
    let snapshot = StoredSnapshot::open(&path).unwrap();
    let mut wrong = actual.clone();
    wrong.openvmm = crate::host::snapshot::tests::artifact('d');
    assert_ne!(&wrong, actual);
    let mut key = snapshot.key().clone();
    key.set_runtime_identity(wrong);
    fs::write(path.join("key.bin"), key.to_bytes()).unwrap();
    let output = restore(cli, store, "A", state, false);
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("runtime identity"), "{message}");
    assert!(message.contains("Returned"), "{message}");
    assert!(!state.join("openvmm.log").exists());
    assert!(!path.join("openvmm/resume.claim").exists());
    assert!(!store.join("transfers/41.json").exists());
    fs::write(path.join("key.bin"), bytes).unwrap();
    cli.sandbox("deprovision", state, vec![], true);
}

fn refuse_streaming_exec(cli: &mut Cli<'_>, state: &Path, store: &Path) {
    let arguments = cli.inputs.cli.as_ref().unwrap();
    let child = Command::new(&arguments[0])
        .args(&arguments[1..])
        .args([
            "sandbox",
            "exec",
            "--state-dir",
            state.to_str().unwrap(),
            "--entrypoint=/bin/sh",
            "--arg=-ec",
            "--arg=printf 'STREAM-READY\\n'; sleep 2",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = Streaming(Some(child));
    let stdout = child.child().stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .unwrap();
        let _ = send.send(line);
    });
    assert_eq!(
        receive
            .recv_timeout(Duration::from_secs_f64(cli.inputs.timeout_seconds))
            .unwrap(),
        "STREAM-READY\n"
    );
    let refusal = cli.checkpoint(state, store, "streamed", Some("instance-checkpoint"), false);
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("streaming"));
    let until = Instant::now() + Duration::from_secs_f64(cli.inputs.timeout_seconds);
    loop {
        if let Some(status) = child.child().try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
    }
    reader.join().unwrap();
    assert!(!store.join("snapshots/73747265616d6564").exists());
}

fn chain(cli: &mut Cli<'_>, ram: bool) -> Value {
    let inputs = cli.inputs;
    let root = inputs.vm_dir.parent().unwrap();
    let prefix = if ram { "mr" } else { "ms" };
    let store = root.join(format!("{prefix}-store"));
    let cold = root.join(format!("{prefix}0"));
    let scratch = root.join(format!("{prefix}.ext4"));
    let mut states = [
        root.join(format!("{prefix}1")),
        root.join(format!("{prefix}2")),
        root.join(format!("{prefix}3")),
    ];
    let mut rejected = root.join(format!("{prefix}x"));
    let rejected_after = root.join(format!("{prefix}y"));
    let wrong_runtime = root.join(format!("{prefix}bad"));
    let one_off_state = root.join(format!("{prefix}once"));
    let mut options = vec![
        "--hypervisor=kvm".into(),
        "--cpu-profile=host".into(),
        format!(
            "--layer=distro,{},{}",
            inputs.image.display(),
            inputs.image_uuid
        ),
        format!("--memory-mib={}", inputs.memory_mib),
        "--hostname=managed-instance".into(),
        "--workload-snapshots".into(),
        "--tier=instance-checkpoint".into(),
        "--workload-snapshot-hook=printf wrong >/dev/shm/instance-hook; exit 97".into(),
    ];
    if ram {
        options.push("--upper=ram".into());
    } else {
        fs::copy(&inputs.scratch_template, &scratch).unwrap();
        options.push(format!("--scratch={}", scratch.display()));
    }
    cli.sandbox("provision", &cold, options, true);
    cli.sandbox("start", &cold, vec![], true);
    cli.shell(&cold, &TREE.replace("@GETRANDOM@", &random_probe()));
    cli.shell(&cold, "printf continuation >/tmp/owned-upper");
    let identity = cli.shell(&cold, "cat /etc/machine-id /proc/sys/kernel/hostname");
    let refused = cli.checkpoint(&cold, &store, "default", None, false);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("fixed family"));
    cli.checkpoint(&cold, &store, "A", Some("instance-checkpoint"), true);
    cli.sandbox("deprovision", &cold, vec![], true);
    let a_path = store.join("snapshots/41");
    let a = checkpoint_evidence(&a_path);
    let actual = installed_runtime(cli);
    assert_eq!(
        StoredSnapshot::open(&a_path).unwrap().key().runtime(),
        &actual
    );
    let one_off = cli.call(
        vec![
            "run".into(),
            "--restore-snapshot".into(),
            "A".into(),
            "--store-dir".into(),
            store.display().to_string(),
            "--state-dir".into(),
            one_off_state.display().to_string(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&one_off.stderr).contains("cannot reattach"));
    assert!(!one_off_state.exists());
    reject_foreign_runtime(cli, &store, &wrong_runtime, &actual);
    assert_eq!(checkpoint_evidence(&a_path), a);
    let first = two_restore_attempts(cli, &store, &mut states[0], &mut rejected);
    let first_syncs = durability(&first);
    assert!(!a_path.exists());
    assert!(states[0].join("openvmm/resume.claim").exists());
    assert_eq!(
        upper(&states[0].join("openvmm/memory.bin"))["inode"],
        a["ram"]["inode"]
    );
    let second = restore(cli, &store, "A", &rejected_after, false);
    assert!(String::from_utf8_lossy(&second.stderr).contains("consumed by sandbox"));
    assert!(!rejected_after.exists());
    release(cli, &store, "A", false);
    refuse_streaming_exec(cli, &states[0], &store);
    let continued1 = continuation(cli, &states[0], &identity);
    let default = cli.checkpoint(&states[0], &store, "default", None, false);
    assert!(String::from_utf8_lossy(&default.stderr).contains("fixed family"));
    cli.checkpoint(&states[0], &store, "B", Some("instance-checkpoint"), true);
    assert!(store.join("transfers/41.json").exists());
    assert!(states[0].join("restore-transfer.json").exists());
    assert!(!states[0].join("openvmm").exists());
    release(cli, &store, "A", false);
    let b_path = store.join("snapshots/42");
    let b = checkpoint_evidence(&b_path);
    let second_syncs = durability(&restore(cli, &store, "B", &states[1], true));
    cli.sandbox("deprovision", &states[0], vec![], true);
    release(cli, &store, "A", true);
    let continued2 = continuation(cli, &states[1], &identity);
    cli.checkpoint(&states[1], &store, "A", Some("instance-checkpoint"), true);
    let c = checkpoint_evidence(&a_path);
    release(cli, &store, "A", true);
    assert_eq!(checkpoint_evidence(&a_path), c);
    let third_syncs = durability(&restore(cli, &store, "A", &states[2], true));
    cli.sandbox("deprovision", &states[1], vec![], true);
    let continued3 = continuation(cli, &states[2], &identity);
    for checkpoint in [&a, &b, &c] {
        assert_eq!(checkpoint["ram"]["inode"], a["ram"]["inode"]);
        assert_eq!(checkpoint["ram"]["links"], 1);
        if !ram {
            assert_eq!(checkpoint["scratch"]["inode"], a["scratch"]["inode"]);
            assert_eq!(checkpoint["scratch"]["links"], 1);
        }
    }
    assert_ne!(a["artifact"], b["artifact"]);
    assert_ne!(b["artifact"], c["artifact"]);
    assert_ne!(a["artifact"], c["artifact"]);
    if ram {
        assert_eq!(a["generation"], b["generation"]);
        assert_eq!(b["generation"], c["generation"]);
    } else {
        assert_ne!(a["generation"], b["generation"]);
        assert_ne!(b["generation"], c["generation"]);
        assert_ne!(a["generation"], c["generation"]);
    }
    let live_start = cli.sandbox("start", &states[2], vec![], false);
    assert!(String::from_utf8_lossy(&live_start.stderr).contains("already running"));
    cli.sandbox("stop", &states[2], vec![], true);
    let old_log = fs::read(states[2].join("openvmm.log")).unwrap();
    let spent = cli.sandbox("start", &states[2], vec![], false);
    assert!(String::from_utf8_lossy(&spent.stderr).contains("spent"));
    assert_eq!(fs::read(states[2].join("openvmm.log")).unwrap(), old_log);
    cli.sandbox("deprovision", &states[2], vec![], true);
    for state in states.iter().chain([
        &cold,
        &rejected,
        &rejected_after,
        &wrong_runtime,
        &one_off_state,
    ]) {
        assert!(!state.exists(), "stray STATE {}", state.display());
    }
    for directory in ["transfers", "snapshots", "staging"] {
        assert_eq!(
            fs::read_dir(store.join(directory)).unwrap().count(),
            0,
            "stray store entry in {directory}"
        );
    }
    json!({
        "ramUpper": ram, "A": a, "B": b, "C_reusing_A_name": c,
        "installedRuntime": actual,
        "installedRuntimeMismatchRefused": true,
        "durability": [first_syncs, second_syncs, third_syncs],
        "continuations": [continued1, continued2, continued3],
        "defaultTierRefused": true, "streamingExecRefused": true,
        "oneOffRestoreRefused": true,
        "secondRestoreWithoutState": true, "receiptSurvivesPublication": true,
        "twoRestoreAttemptsSingleConsume": true,
        "deprovisionReleasesWhileSuccessorRuns": true, "releaseIsStrictAndNonDestructive": true,
        "nameReused": true, "spentStartNoColdFallback": true,
        "noStrayState": true, "noStrayStore": true,
    })
}

#[test]
#[ignore = "boots VMs; run scripts/nvx.py test-microvm --scenario managed-instance-checkpoint-chain"]
fn managed_instance_checkpoint_chain() {
    let inputs: Inputs =
        serde_json::from_str(&std::env::var("NVX_WORKLOAD_ROOTED_SNAPSHOT").unwrap()).unwrap();
    assert_eq!(inputs.backend, "kvm");
    fs::create_dir(&inputs.vm_dir).unwrap();
    let mut cli = Cli {
        inputs: &inputs,
        receipts: vec![],
    };
    let mut cases = Vec::new();
    for ram in [true, false] {
        cases.push(chain(&mut cli, ram));
        fs::write(
            inputs.vm_dir.join("evidence.json"),
            serde_json::to_vec_pretty(&cases).unwrap(),
        )
        .unwrap();
    }
}
