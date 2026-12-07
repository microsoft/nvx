use super::*;
use crate::host::config::{console_arguments, runtime_arguments};
use crate::host::restore::ReadyListener;
use crate::host::snapshot::{SnapshotTier, StoredSnapshot};
use std::ffi::OsString;
use std::process::{Command, Output, Stdio};

#[cfg(target_os = "linux")]
mod managed;
#[cfg(target_os = "linux")]
mod owned;
#[cfg(target_os = "linux")]
mod retirement;

struct Cli<'a> {
    inputs: &'a Inputs,
    receipts: Vec<Value>,
}

impl Cli<'_> {
    fn call(&mut self, arguments: Vec<String>, success: bool) -> Output {
        let cli = self
            .inputs
            .cli
            .as_ref()
            .expect("the scenario supplies the CLI");
        let mut command = Command::new(&cli[0]);
        command
            .args(&cli[1..])
            .args(&arguments)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let deadline =
            Instant::now() + Duration::from_secs_f64(2.0 * self.inputs.timeout_seconds + 30.0);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!("CLI timed out: {arguments:?}; {output:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = child.wait_with_output().unwrap();
        self.receipts.push(json!({
            "arguments": arguments, "status": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }));
        fs::write(
            self.inputs.vm_dir.join("cli-receipts.json"),
            serde_json::to_vec_pretty(&self.receipts).unwrap(),
        )
        .unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{arguments:?}: {output:?}"
        );
        output
    }

    fn sandbox(
        &mut self,
        operation: &str,
        state: &Path,
        options: Vec<String>,
        success: bool,
    ) -> Output {
        let mut args = vec![
            "sandbox".into(),
            operation.into(),
            "--state-dir".into(),
            state.display().to_string(),
            "--timeout".into(),
            self.inputs.timeout_seconds.to_string(),
        ];
        args.extend(options);
        self.call(args, success)
    }

    fn shell(&mut self, state: &Path, script: &str) -> String {
        String::from_utf8(
            self.sandbox(
                "exec",
                state,
                vec![
                    "--entrypoint=/bin/sh".into(),
                    "--arg=-ec".into(),
                    format!("--arg={script}"),
                ],
                true,
            )
            .stdout,
        )
        .unwrap()
    }

    fn checkpoint(
        &mut self,
        state: &Path,
        store: &Path,
        name: &str,
        tier: Option<&str>,
        success: bool,
    ) -> Output {
        let mut args = vec![
            "--store-dir".into(),
            store.display().to_string(),
            name.into(),
        ];
        if let Some(tier) = tier {
            args.extend(["--tier".into(), tier.into()]);
        }
        let output = self.sandbox("checkpoint", state, args, success);
        #[cfg(target_os = "linux")]
        if success {
            retire_producer(self, state);
        }
        output
    }
}

/// Existing chain checks are exit-dependent; keep their wait outside the capture call.
#[cfg(target_os = "linux")]
fn retire_producer(cli: &mut Cli<'_>, state: &Path) {
    let path = state.join("runtime.json");
    if !path.exists() {
        return;
    }
    let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let reference = serde_json::from_value(value["process"].clone()).unwrap();
    if let crate::host::process::Opened::Running(process) =
        crate::host::process::Process::open(&reference).unwrap()
    {
        assert!(
            process
                .wait(Instant::now() + Duration::from_secs_f64(cli.inputs.timeout_seconds))
                .unwrap()
                .is_some(),
            "producer retirement remains unproved"
        );
    }
    cli.sandbox("stop", state, vec![], true);
}

pub(super) fn retire_cold_aliases(source: &Path, artifact: &Path) {
    let memory = artifact.join("openvmm/memory.bin");
    let identity = crate::host::platform::file_identity(&memory).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".openvmm-microvm-memory-"))
        {
            assert_eq!(
                crate::host::platform::file_identity(&entry.path()).unwrap(),
                identity
            );
            fs::remove_file(entry.path()).unwrap();
        }
    }
    crate::host::platform::sync_dir(source).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(memory).unwrap().nlink(), 1);
    }
}

pub(super) fn raw_restore(
    inputs: &Inputs,
    runtime: &Runtime,
    artifact: &Path,
    path: &Path,
    extra: &[OsString],
) -> Running {
    let stored = StoredSnapshot::open(artifact).unwrap();
    assert_eq!(stored.key().tier(), SnapshotTier::InstanceCheckpoint);
    let workload = stored.key().workload().unwrap();
    vm::create_private_dir(path).unwrap();
    let dir = VmDir::open(path).unwrap();
    let mut config = configuration(inputs, None, None);
    config.view.hostname = workload.projection.hostname.clone();
    let prepared = vm::create(runtime, &config, None, &dir).unwrap();
    let raw = path.join("openvmm");
    fs::rename(artifact.join("openvmm"), &raw).unwrap();
    crate::host::platform::sync_dir(artifact).unwrap();
    crate::host::platform::sync_dir(path).unwrap();
    let ready = ReadyListener::bind(&dir).unwrap();
    let outputs = prepared.outputs();
    let console = format!("listen={}", outputs.console.as_ref().unwrap());
    let mut block = OsString::from("distro:file:");
    block.push(&workload.projection.lower.path);
    block.push(",ro");
    let mut arguments: Vec<OsString> = vec![
        "--single-process".into(),
        "--machine".into(),
        "microvm".into(),
        "--hypervisor".into(),
        "kvm".into(),
        "--restore-snapshot".into(),
        raw.into_os_string(),
        "--snapshot-memory-restore-mode".into(),
        "direct-claimed".into(),
        "--restore-generation-id".into(),
        workload.generation_id.to_string().into(),
        "--microvm-sandbox-block".into(),
        block,
        "--restore-ready-path".into(),
        ready.endpoint().into(),
    ];
    arguments.extend(console_arguments(
        &console,
        &outputs.endpoint,
        &outputs.outcome,
    ));
    arguments.extend(runtime_arguments(runtime).unwrap());
    arguments.extend_from_slice(extra);
    fs::write(
        path.join("raw-arguments.json"),
        serde_json::to_vec_pretty(
            &arguments
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    )
    .unwrap();
    let mut running = spawn_prepared(
        inputs,
        path,
        prepared.run_instead(runtime.openvmm.clone(), arguments),
    );
    running.launched.ready = Some(ready);
    let deadline = Instant::now() + running.timeout;
    let mut bytes = Vec::new();
    while running
        .launched
        .ready
        .as_mut()
        .unwrap()
        .receive(
            &running.launched.process,
            &mut bytes,
            4096,
            deadline.saturating_duration_since(Instant::now()),
        )
        .unwrap()
    {
        assert!(
            Instant::now() < deadline,
            "raw instance restore-ready timed out"
        );
    }
    crate::protocol::restore_ready::parse_ready_event(&bytes).unwrap();
    running
}

fn family_case(cli: &mut Cli<'_>, runtime: &Runtime, ram: bool, instance: bool) -> Value {
    let inputs = cli.inputs;
    let root = inputs.vm_dir.parent().unwrap();
    let label = format!(
        "{}-{}",
        if instance { "instance" } else { "clone" },
        if ram { "ram" } else { "scratch" }
    );
    let state = root.join(&label);
    let store = root.join("store");
    let scratch = root.join(format!("{label}.ext4"));
    let tier = if instance {
        "instance-checkpoint"
    } else {
        "workload-start"
    };
    let mut options = vec![
        "--hypervisor=kvm".into(),
        format!(
            "--cpu-profile={}",
            inputs.cpu_profile.as_deref().unwrap_or("host")
        ),
        format!(
            "--layer=distro,{},{}",
            inputs.image.display(),
            inputs.image_uuid
        ),
        format!("--memory-mib={}", inputs.memory_mib),
        "--hostname=instance-family".into(),
        "--workload-snapshots".into(),
        format!(
            "--workload-snapshot-hook={}",
            if instance {
                "printf unexpected >/dev/shm/nvx-v9/instance-hook; exit 97"
            } else {
                "d=/dev/shm/nvx-v9;a=$(cat $d/parent);b=$(cat $d/grandchild);\
                 sleep .02;test \"$a $b\" = \"$(cat $d/parent) $(cat $d/grandchild)\";\
                 printf '%s %s\\n' \"$a\" \"$b\" >$d/hook"
            }
        ),
    ];
    if instance {
        options.push(format!("--tier={tier}"));
    }
    if ram {
        options.push("--upper=ram".into());
    } else {
        fs::copy(&inputs.scratch_template, &scratch).unwrap();
        options.push(format!("--scratch={}", scratch.display()));
    }
    cli.sandbox("provision", &state, options, true);
    let record: Value =
        serde_json::from_slice(&fs::read(state.join("config.json")).unwrap()).unwrap();
    assert_eq!(record["format"], 10);
    assert_eq!(
        record["workload"]["tier"],
        if instance {
            "InstanceCheckpoint"
        } else {
            "WorkloadStart"
        }
    );
    if !ram {
        assert_eq!(
            record["workload"]["projection"]["root"]["upper"]["Scratch"]["restore_mode"],
            if instance {
                "DirectClaimed"
            } else {
                "PrivateCopy"
            }
        );
    }
    cli.sandbox("start", &state, vec![], true);
    let placement = cli.shell(&state, &TREE.replace("@GETRANDOM@", &random_probe()));
    assert_eq!(placement, "self=0::/nvx-workload\ninit=0::/\n");
    let identity = cli.shell(&state, "cat /etc/machine-id /proc/sys/kernel/hostname");
    let source_random = cli
        .sandbox(
            "exec",
            &state,
            vec!["--entrypoint=/tmp/nvx-v9-random".into()],
            true,
        )
        .stdout;
    assert_eq!(source_random.len(), 16);
    let command_line = cli.shell(&state, "cat /proc/cmdline");
    assert_eq!(
        command_line
            .split_ascii_whitespace()
            .filter(|token| token.starts_with("nvx_snapshot_tier="),)
            .collect::<Vec<_>>(),
        [format!("nvx_snapshot_tier={tier}")]
    );
    let live_plan: Value =
        serde_json::from_slice(&fs::read(state.join("capture-plan.json")).unwrap()).unwrap();
    assert_eq!(live_plan["format"], 1);
    assert_eq!(
        live_plan["context"]["capture"]["disks"]["Live"]["tier"],
        record["workload"]["tier"]
    );
    let wrong = if instance {
        "workload-start"
    } else {
        "instance-checkpoint"
    };
    let refusal = cli.checkpoint(&state, &store, "wrong", Some(wrong), false);
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("fixed family"));
    if instance {
        let refusal = cli.checkpoint(&state, &store, "plain", None, false);
        assert!(String::from_utf8_lossy(&refusal.stderr).contains("fixed family"));
    }
    cli.shell(&state, "test ! -e /dev/shm/nvx-v9/instance-hook; test ! -e /dev/shm/nvx-v9/hook; printf usable >/tmp/instance-family-upper");
    if !ram {
        assert_ne!(ext4_features(&scratch).1 & 4, 0);
    }
    cli.checkpoint(&state, &store, &label, instance.then_some(tier), true);
    let artifact = store
        .join("snapshots")
        .join(crate::hex::hex(label.as_bytes()));
    let stored = StoredSnapshot::open(&artifact).unwrap();
    assert_eq!(stored.key().tier().as_str(), tier);
    assert_eq!(stored.manifest().tier(), stored.key().tier());
    if !ram {
        assert_eq!(
            ext4_features(&artifact.join("openvmm/scratch.img")).1 & 4,
            0,
            "FIFREEZE must flush the ext4 journal before capture"
        );
    }
    let stored_key = stored.key().to_bytes();
    cli.sandbox("deprovision", &state, vec![], true);
    assert!(!state.exists());
    let target = root.join(format!("{label}-restored"));
    if instance {
        let refusal = cli.call(
            vec![
                "sandbox".into(),
                "run".into(),
                "--restore-snapshot".into(),
                label.clone(),
            ],
            false,
        );
        assert!(String::from_utf8_lossy(&refusal.stderr).contains("--restore-snapshot"));
        let refusal = cli.call(
            vec![
                "run".into(),
                "--restore-snapshot".into(),
                label.clone(),
                "--hypervisor=kvm".into(),
                "--store-dir".into(),
                store.display().to_string(),
                "--state-dir".into(),
                target.display().to_string(),
            ],
            false,
        );
        assert!(String::from_utf8_lossy(&refusal.stderr).contains("cannot reattach"));
        assert!(!target.exists());
        assert!(!artifact.join("openvmm/resume.claim").exists());
        assert_eq!(fs::read(artifact.join("key.bin")).unwrap(), stored_key);
        assert!(crate::host::snapshot::Snapshot::open(&artifact).is_err());
        let running = raw_restore(inputs, runtime, &artifact, &target, &[]);
        let timeout = running.timeout;
        let mut session = running.connect();
        assert_eq!(
            session.ready(Instant::now() + timeout).unwrap(),
            GuestRestoreReady::Resumed
        );
        assert_eq!(
            shell(
                &mut session,
                "cat /etc/machine-id /proc/sys/kernel/hostname",
                timeout
            ),
            identity
        );
        assert_eq!(
            shell(
                &mut session,
                "cat /tmp/instance-family-upper; test ! -e /dev/shm/nvx-v9/instance-hook",
                timeout
            ),
            "usable"
        );
        let deadline = Instant::now() + timeout;
        let time_state = loop {
            let state = shell(&mut session, "cat /run/nvx/time/state", timeout);
            if state.lines().any(|line| line == "restore_status=ok") {
                break state;
            }
            assert!(
                state.lines().any(|line| line == "restore_status=pending")
                    && Instant::now() < deadline,
                "{state}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            time_state.lines().any(|line| line == "generation=1"),
            "{time_state}"
        );
        let utc = shell(&mut session, "date +%s", timeout)
            .trim()
            .parse::<u64>()
            .unwrap();
        let host_utc = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            utc.abs_diff(host_utc) <= 10,
            "guest UTC {utc}, host UTC {host_utc}"
        );
        let random = exec(&mut session, vec!["/tmp/nvx-v9-random".into()], timeout);
        assert_eq!(random.len(), 16);
        let (before, after) = progressing(&mut session, timeout);
        running.stop(&mut session);
        json!({ "family": tier, "ram": ram, "identity": identity, "placement": placement,
            "time": time_state, "guestUtc": utc, "hostUtc": host_utc,
            "before": before, "after": after, "hookSkipped": true,
            "getrandom": crate::hex::hex(&random),
            "captureByte": 2, "ready": "02", "rawTestOnlyResume": true })
    } else {
        cli.call(
            vec![
                "snapshot".into(),
                "restore".into(),
                label,
                "--hypervisor=kvm".into(),
                "--store-dir".into(),
                store.display().to_string(),
                "--state-dir".into(),
                target.display().to_string(),
            ],
            true,
        );
        let clone_identity = cli.shell(&target, "cat /etc/machine-id /proc/sys/kernel/hostname");
        assert_ne!(clone_identity, identity);
        assert_eq!(clone_identity.lines().nth(1), Some("instance-family"));
        let hook = cli.shell(&target, "cat /dev/shm/nvx-v9/hook");
        assert_eq!(hook.split_whitespace().count(), 2);
        let random = cli
            .sandbox(
                "exec",
                &target,
                vec!["--entrypoint=/tmp/nvx-v9-random".into()],
                true,
            )
            .stdout;
        assert_eq!(random.len(), 16);
        assert_ne!(random, source_random);
        cli.shell(
            &target,
            "test -x /tmp/nvx-v9-random; test \"$(wc -c </etc/machine-id)\" = 33; printf usable",
        );
        cli.sandbox("stop", &target, vec![], true);
        cli.sandbox("deprovision", &target, vec![], true);
        json!({ "family": tier, "ram": ram, "sourceIdentity": identity, "cloneIdentity": clone_identity,
            "hook": hook, "getrandom": crate::hex::hex(&random), "sourceGetrandom": crate::hex::hex(&source_random) })
    }
}

#[test]
#[ignore = "boots VMs; run scripts/nvx.py test-microvm --scenario instance-family-snapshot"]
fn instance_family_snapshot() {
    let inputs: Inputs =
        serde_json::from_str(&std::env::var("NVX_WORKLOAD_ROOTED_SNAPSHOT").unwrap()).unwrap();
    assert_eq!(inputs.backend, "kvm");
    fs::create_dir(&inputs.vm_dir).unwrap();
    assert_eq!(
        crate::protocol::encode_capture_payload(CaptureMode::Workload),
        [2]
    );
    let runtime = runtime(&inputs);
    let mut cli = Cli {
        inputs: &inputs,
        receipts: vec![],
    };
    for tier in ["workload-start", "instance-checkpoint"] {
        let state = inputs
            .vm_dir
            .parent()
            .unwrap()
            .join(format!("no-opt-in-{tier}"));
        let refusal = cli.sandbox("provision", &state, vec![format!("--tier={tier}")], false);
        assert!(String::from_utf8_lossy(&refusal.stderr).contains("--workload-snapshots"));
        assert!(!state.exists());
    }
    let mut cases = Vec::new();
    for instance in [false, true] {
        for ram in [true, false] {
            cases.push(family_case(&mut cli, &runtime, ram, instance));
            fs::write(
                inputs.vm_dir.join("evidence.json"),
                serde_json::to_vec_pretty(&cases).unwrap(),
            )
            .unwrap();
        }
    }
    let adopted = adopted_rollback_case(&inputs, &runtime, true);
    fs::write(
        inputs.vm_dir.join("evidence.json"),
        serde_json::to_vec_pretty(&json!({
            "families": cases, "instanceAdoptedRollback": adopted,
        }))
        .unwrap(),
    )
    .unwrap();
}
