use super::*;
use crate::host::cli::{checkpoint_instance, consume_instance};
use crate::host::process::{Opened, Process};
use crate::host::vm::SavedVm;
use std::os::unix::fs::MetadataExt;

struct Managed(SavedVm);

impl Drop for Managed {
    fn drop(&mut self) {
        if let Ok(Opened::Running(process)) = Process::open(&self.0.process) {
            let _ = process.kill();
            let _ = process.wait(Instant::now() + Duration::from_secs(10));
        }
    }
}

fn saved(state: &Path) -> SavedVm {
    let value: Value =
        serde_json::from_slice(&fs::read(state.join("runtime.json")).unwrap()).unwrap();
    SavedVm {
        vm_dir: VmDir::open(state).unwrap(),
        endpoint: value["endpoint"].as_str().unwrap().to_owned(),
        capability: serde_json::from_value(value["capability"].clone()).unwrap(),
        process: serde_json::from_value(value["process"].clone()).unwrap(),
        runtime: serde_json::from_value(value["runtime"].clone()).unwrap(),
    }
}

pub(super) fn upper(path: &Path) -> Value {
    let metadata = fs::metadata(path).unwrap();
    json!({"device": metadata.dev(), "inode": metadata.ino(), "length": metadata.len(), "links": metadata.nlink()})
}

pub(super) fn checkpoint_evidence(path: &Path) -> Value {
    let stored = StoredSnapshot::open(path).unwrap();
    let workload = stored.key().workload().unwrap();
    json!({
        "artifact": workload.artifact_id.to_string(),
        "generation": workload.generation_id.to_string(),
        "ram": upper(&path.join("openvmm/memory.bin")),
        "scratch": stored.key().scratch().map(|_| upper(&path.join("openvmm/scratch.img"))),
    })
}

fn counters(cli: &mut Cli<'_>, state: &Path) -> Vec<u64> {
    cli.shell(
        state,
        "cat /dev/shm/nvx-v9/parent /dev/shm/nvx-v9/grandchild",
    )
    .split_whitespace()
    .map(|word| word.parse().unwrap())
    .collect()
}

pub(super) fn continuation(cli: &mut Cli<'_>, state: &Path, identity: &str) -> Value {
    assert_eq!(
        cli.shell(state, "cat /etc/machine-id /proc/sys/kernel/hostname"),
        identity
    );
    cli.shell(
        state,
        "test ! -e /dev/shm/instance-hook; test \"$(cat /tmp/owned-upper)\" = continuation",
    );
    let before = counters(cli, state);
    let deadline = Instant::now() + Duration::from_secs_f64(cli.inputs.timeout_seconds);
    let after = loop {
        let next = counters(cli, state);
        if next.iter().zip(&before).all(|(next, before)| next > before) {
            break next;
        }
        assert!(
            Instant::now() < deadline,
            "detached instance actors did not continue"
        );
        std::thread::sleep(Duration::from_millis(30));
    };
    json!({"identity": identity, "before": before, "after": after})
}

fn clean_log(state: &Path) {
    let log = fs::read_to_string(state.join("openvmm.log")).unwrap();
    assert!(!log.contains("E_IC_"), "{log}");
    assert!(!log.contains("E_PROFILE_"), "{log}");
}

fn consume_owned(
    store: &Path,
    name: &str,
    state: &Path,
    runtime: &Runtime,
    timeout: f64,
) -> crate::Result<Managed> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let directory = state.to_owned();
    let receipt = store
        .join("transfers")
        .join(format!("{}.json", crate::hex::hex(name.as_bytes())));
    let observer = std::thread::spawn(move || {
        loop {
            if directory.join("openvmm/resume.claim").exists() {
                for path in [directory.join("restore-transfer.json"), receipt] {
                    let record: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                    assert!(
                        record["arm"].get("LaunchArmed").is_some(),
                        "claim preceded both arms: {record}"
                    );
                }
                return true;
            }
            if done.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let restored = consume_instance(store, name, state, runtime, timeout).map(Managed);
    finished.store(true, Ordering::Release);
    let claimed = observer.join().unwrap();
    if restored.is_ok() {
        assert!(claimed);
        clean_log(state);
    }
    restored
}

fn before_staging(state: &Path, staged: &Path) -> crate::Result<()> {
    let report: Value =
        serde_json::from_slice(&fs::read(state.join("outcome.json")).unwrap()).unwrap();
    if report["retirement"] == "pending" {
        let source = state.join("openvmm");
        assert!(!source.join("memory.bin").exists());
        assert!(!source.join("scratch.img").exists());
        for name in ["manifest.bin", "state.bin", "resume.claim"] {
            assert!(source.join(name).exists(), "{name} stays exit-only");
        }
        assert!(state.join("instance-source").exists());
    } else {
        assert!(!state.join("openvmm").exists(), "A still has its raw name");
        assert!(
            !state.join("instance-source").exists(),
            "A still has its wrapper name"
        );
    }
    assert_eq!(fs::read_dir(staged).unwrap().count(), 0);
    for name in ["memory.bin", "scratch.img"] {
        let path = state.join("capture/openvmm").join(name);
        if path.exists() {
            assert_eq!(fs::metadata(path).unwrap().nlink(), 1);
        }
    }
    Ok(())
}

fn chain(cli: &mut Cli<'_>, ram: bool) -> Value {
    let inputs = cli.inputs;
    let root = inputs.vm_dir.parent().unwrap();
    let prefix = if ram { "ir" } else { "is" };
    let store = root.join(format!("{prefix}-store"));
    let cold = root.join(format!("{prefix}0"));
    let scratch = root.join(format!("{prefix}.ext4"));
    let mut options = vec![
        "--hypervisor=kvm".into(),
        "--cpu-profile=host".into(),
        format!(
            "--layer=distro,{},{}",
            inputs.image.display(),
            inputs.image_uuid
        ),
        format!("--memory-mib={}", inputs.memory_mib),
        "--hostname=owned-instance".into(),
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
    let _cold_process = Managed(saved(&cold));
    assert_eq!(
        cli.shell(&cold, &TREE.replace("@GETRANDOM@", &random_probe())),
        "self=0::/nvx-workload\ninit=0::/\n"
    );
    cli.shell(&cold, "printf continuation >/tmp/owned-upper");
    let identity = cli.shell(&cold, "cat /etc/machine-id /proc/sys/kernel/hostname");
    cli.checkpoint(&cold, &store, "A", Some("instance-checkpoint"), true);
    clean_log(&cold);
    let a_path = store.join("snapshots/41");
    let a = checkpoint_evidence(&a_path);
    assert_eq!(a["ram"]["links"], 1);
    if !ram {
        assert_eq!(a["scratch"]["links"], 1);
        assert_ne!(
            upper(&scratch)["inode"],
            a["scratch"]["inode"],
            "cold external scratch must be copied"
        );
    }
    cli.sandbox("deprovision", &cold, vec![], true);
    let stored = StoredSnapshot::open(&a_path).unwrap();
    let runtime = Runtime {
        identity: stored.key().runtime().clone(),
        ..runtime(inputs)
    };
    let s1 = root.join(format!("{prefix}1"));
    let s2 = root.join(format!("{prefix}2"));
    let s3 = root.join(format!("{prefix}3"));
    let returning = root.join(format!("{prefix}r"));
    let upper_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(a_path.join("openvmm/memory.bin"))
        .unwrap();
    upper_lock.try_lock().unwrap();
    let refused = consume_owned(&store, "A", &returning, &runtime, inputs.timeout_seconds)
        .err()
        .unwrap();
    upper_lock.unlock().unwrap();
    assert!(
        refused.to_string().contains("competing holder"),
        "{refused}"
    );
    assert!(refused.to_string().contains("Returned"), "{refused}");
    assert_eq!(checkpoint_evidence(&a_path), a);
    assert!(!a_path.join("openvmm/resume.claim").exists());
    assert!(!store.join("transfers/41.json").exists());
    for name in [
        "openvmm.log",
        "runtime.json",
        "launch.json",
        "openvmm",
        "instance-source",
        "restore-transfer.json",
    ] {
        assert!(
            !returning.join(name).exists(),
            "NotArmed refusal created {name}"
        );
    }
    cli.sandbox("deprovision", &returning, vec![], true);
    assert!(!returning.exists());
    let durability = crate::host::platform::durability::SyncTrace::start();
    let vm1 = consume_owned(&store, "A", &s1, &runtime, inputs.timeout_seconds).unwrap();
    let syncs = durability.finish();
    assert!(!a_path.exists());
    assert!(s1.join("openvmm/resume.claim").exists());
    assert_eq!(
        upper(&s1.join("openvmm/memory.bin"))["inode"],
        a["ram"]["inode"]
    );
    let rejected_state = root.join(format!("{prefix}x"));
    let refusal = consume_instance(
        &store,
        "A",
        &rejected_state,
        &runtime,
        inputs.timeout_seconds,
    )
    .unwrap_err();
    assert!(refusal.to_string().contains("consumed by sandbox"));
    assert!(!rejected_state.exists());
    let first = continuation(cli, &s1, &identity);
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_str();
    checkpoint_instance(
        &s1,
        &store,
        "B",
        repo,
        inputs.timeout_seconds,
        before_staging,
    )
    .unwrap();
    retire_producer(cli, &s1);
    clean_log(&s1);
    assert!(matches!(
        Process::open(&vm1.0.process).unwrap(),
        Opened::Exited(_)
    ));
    assert!(!s1.join("openvmm").exists());
    assert!(!s1.join("instance-source").exists());
    assert!(s1.join("restore-transfer.json").exists());
    assert!(
        store.join("transfers/41.json").exists(),
        "retirement must not release A"
    );
    let b_path = store.join("snapshots/42");
    let b = checkpoint_evidence(&b_path);
    assert_eq!(b["ram"]["inode"], a["ram"]["inode"]);
    assert_eq!(b["ram"]["links"], 1);
    assert_ne!(b["artifact"], a["artifact"]);
    if ram {
        assert_eq!(b["generation"], a["generation"]);
    } else {
        assert_eq!(b["scratch"]["inode"], a["scratch"]["inode"]);
        assert_eq!(b["scratch"]["links"], 1);
        assert_ne!(b["generation"], a["generation"]);
    }
    let vm2 = consume_owned(&store, "B", &s2, &runtime, inputs.timeout_seconds).unwrap();
    // B holds both original upper inodes: deprovision must use A's launch/log, not B's locks.
    cli.sandbox("deprovision", &s1, vec![], true);
    assert!(!store.join("transfers/41.json").exists());
    assert!(matches!(
        Process::open(&vm2.0.process).unwrap(),
        Opened::Running(_)
    ));
    let second = continuation(cli, &s2, &identity);
    // C may reuse A's released name, but it has a new artifact ID and scratch generation.
    checkpoint_instance(
        &s2,
        &store,
        "A",
        repo,
        inputs.timeout_seconds,
        before_staging,
    )
    .unwrap();
    retire_producer(cli, &s2);
    clean_log(&s2);
    let c = checkpoint_evidence(&a_path);
    assert_eq!(c["ram"]["inode"], a["ram"]["inode"]);
    assert_eq!(c["ram"]["links"], 1);
    assert_ne!(c["artifact"], a["artifact"]);
    assert_ne!(c["artifact"], b["artifact"]);
    if ram {
        assert_eq!(c["generation"], a["generation"]);
    } else {
        assert_eq!(c["scratch"]["inode"], a["scratch"]["inode"]);
        assert_eq!(c["scratch"]["links"], 1);
        assert_ne!(c["generation"], b["generation"]);
    }
    let vm3 = consume_owned(&store, "A", &s3, &runtime, inputs.timeout_seconds).unwrap();
    cli.sandbox("deprovision", &s2, vec![], true);
    let third = continuation(cli, &s3, &identity);
    let running_start = cli.sandbox("start", &s3, vec![], false);
    assert!(String::from_utf8_lossy(&running_start.stderr).contains("already running"));
    cli.sandbox("stop", &s3, vec![], true);
    let log = fs::read(s3.join("openvmm.log")).unwrap();
    let stopped_start = cli.sandbox("start", &s3, vec![], false);
    assert!(String::from_utf8_lossy(&stopped_start.stderr).contains("spent"));
    assert_eq!(
        fs::read(s3.join("openvmm.log")).unwrap(),
        log,
        "start cold-booted a spent source"
    );
    assert!(matches!(
        Process::open(&vm3.0.process).unwrap(),
        Opened::Exited(_)
    ));
    assert!(!s3.join("runtime.json").exists());
    clean_log(&s3);
    cli.sandbox("deprovision", &s3, vec![], true);
    for state in [&cold, &returning, &s1, &s2, &s3] {
        assert!(!state.exists(), "stray STATE: {}", state.display());
    }
    assert_eq!(fs::read_dir(store.join("transfers")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(store.join("snapshots")).unwrap().count(), 0);
    let mut before_begin = syncs
        .iter()
        .filter(|sample| ["bootstrap", "transfer", "prepare", "arm"].contains(&sample.phase))
        .map(|sample| sample.nanos)
        .collect::<Vec<_>>();
    before_begin.sort_unstable();
    assert!(!before_begin.is_empty());
    let percentile = |percent: usize| before_begin[(before_begin.len() - 1) * percent / 100];
    json!({"ramUpper": ram, "A": a, "B": b, "C_reusing_A_name": c,
        "durability": {"samples": syncs, "beforeBeginCount": before_begin.len(), "fsyncP50Ns": percentile(50), "fsyncP95Ns": percentile(95)},
        "continuations": [first, second, third], "receiptReleaseAtDeprovision": true,
        "notArmedReturn": {"noSpawn": true, "noClaim": true, "sameInodes": true, "receiptReleased": true, "reconsumed": true},
        "claimObservedOnlyWithBothArms": true, "retiredBeforeFirstStagingEntry": true,
        "startAfterStopSpent": true, "noIcOrProfileErrors": true, "noStrayState": true})
}

#[test]
#[ignore = "boots VMs; run scripts/nvx.py test-microvm --scenario owned-instance-checkpoint"]
fn owned_instance_checkpoint() {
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
