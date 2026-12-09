//! The lifecycles of managed sandboxes: what `provision`, `start`, `exec`, `stop`, and
//! `deprovision` leave in the state directory of a sandbox of every configuration, and what
//! OpenVMM and its guest receive; the workloads that `exec` runs; and the refusals of the
//! lifecycle operations, which leave what they refuse as it was.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use nvx::host::process::{Opened, Process, ProcessRef};
use serde_json::{Value, json};

#[cfg(unix)]
use crate::harness::mode;
use crate::harness::{
    Content, FOREIGN_HYPERVISOR, FOREIGN_HYPERVISOR_REFUSAL, HYPERVISOR, Hosts, LAYER, OPENVMM,
    Outcome, PROVENANCE, Root, SCRATCH, UNRESOLVABLE, UNRESOLVABLE_QUOTED, UUID, canonical,
    entries, in_parallel, is_hex, json,
};
use crate::openvmm::{
    NO_NETWORK, NetworkPolicy, Options, WORKLOAD, assert_endpoint, assert_opened_distro,
    assert_opened_images, assert_outcome_report, assert_stable_blocks, managed,
};

/// The entries of the state directory of a sandbox that never started: its configuration and
/// the store's lock.
pub(crate) const PROVISIONED: [&str; 2] = ["config.json", "sandbox.lock"];
/// The entries of the state directory of a sandbox that stopped: OpenVMM's log and outcome report
/// stay.
const STOPPED: [&str; 4] = ["config.json", "openvmm.log", "outcome.json", "sandbox.lock"];

/// Returns the entries of the state directory of a running sandbox: its configuration, the store's
/// runtime record, lock, and control capability, the control endpoint on POSIX hosts, and
/// OpenVMM's log.
fn running() -> Vec<&'static str> {
    let mut names = vec!["config.json", "control.capability"];
    if cfg!(unix) {
        names.push("control.sock");
    }
    names.extend(["openvmm.log", "runtime.json", "sandbox.lock"]);
    names
}

fn with_exec(mut names: Vec<&'static str>) -> Vec<&'static str> {
    names.push("exec.lock");
    names.sort_unstable();
    names
}

/// Returns the arguments of the lifecycle operation `operation` of the sandbox whose state
/// directory is `state`, with `options`.
pub(crate) fn sandbox<S: AsRef<str>>(operation: &str, state: &str, options: &[S]) -> Vec<String> {
    ["sandbox", operation, "--state-dir", state]
        .iter()
        .map(|argument| (*argument).to_owned())
        .chain(options.iter().map(|option| option.as_ref().to_owned()))
        .collect()
}

/// Returns the arguments that provision the sandbox of the distro layer and scratch image of the
/// root in the state directory `state`, with `options`.
pub(crate) fn provision(state: &str, options: &[&str]) -> Vec<String> {
    let mut all = vec!["--layer", LAYER, "--scratch", SCRATCH];
    all.extend(options);
    sandbox("provision", state, &all)
}

/// Returns the configuration that provision records for the minimal sandbox, in format 10, with
/// placeholders, and without the bindings of its images, which [`assert_bindings`] checks.
pub(crate) fn minimal_config() -> Value {
    json!({
        "cmdline": "",
        "export": null,
        "export_pins": null,
        "format": 10,
        "hostname": "nvx-sandbox",
        "hypervisor": HYPERVISOR,
        "image": {"path": "{root/distro.erofs}", "format": "erofs", "identity": UUID},
        "memory_mib": 256,
        "network": null,
        "upper": {"kind": "scratch", "path": "{root/scratch.ext4}"},
        "workload_gid": 65534,
        "workload_uid": 65534,
    })
}

/// Returns the configuration of a sandbox with shares, whose export plan is `export`, and whose
/// pins pin nothing, as for shares that each bind their child's root, which no workload can move,
/// and that deny no path inside a part that the guest may write.
pub(crate) fn shared_config(export: Value) -> Value {
    let mut config = minimal_config();
    config["export_pins"] = unpinned(&export);
    config["export"] = export;
    config
}

/// Returns the pins of `export` that pin nothing: a `null` for each denied path of each child, and
/// for each bind.
pub(crate) fn unpinned(export: &Value) -> Value {
    let nulls = |items: &Value| vec![Value::Null; items.as_array().unwrap().len()];
    json!({
        "binds": nulls(&export["binds"]),
        "denied": export["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| nulls(&child["denied"]))
            .collect::<Vec<_>>(),
    })
}

/// Returns the bind of an export plan that binds its child `child` at `target`.
pub(crate) fn bind(child: usize, target: &str, read_only: bool) -> Value {
    json!({"child": child, "readOnly": read_only, "source": "", "target": target})
}

/// Returns the child of an export plan that exports the host directory `root`, read-only unless
/// `writable`, with no policy paths.
pub(crate) fn child(root: &str, writable: bool) -> Value {
    json!({
        "allowed": [],
        "denied": [],
        "root": root,
        "writable": writable,
        "write": [],
    })
}

/// The platform scheme of the seals that bindings hold on this host.
const SEAL_SCHEME: &str = if cfg!(windows) { "windows" } else { "linux" };

/// Asserts that `seal`, the seal of a file in a binding that provision recorded, seals the file at
/// `path` as it is: a regular file of its length, sealed on this host.
fn assert_seal(seal: &Value, path: &Path) {
    assert_eq!(seal["version"], 1, "{seal}");
    assert_eq!(seal["scheme"], SEAL_SCHEME, "{seal}");
    assert_eq!(seal["kind"], "regular", "{seal}");
    assert_eq!(seal["length"], fs::metadata(path).unwrap().len(), "{seal}");
}

/// Asserts that `binding`, the distro binding that provision recorded, binds the distro layer of
/// the root as it is, as explicit verification of the layer, which has no manifest, binds it.
fn assert_distro_binding(root: &Root, binding: &Value) {
    assert_eq!(binding["version"], 1, "{binding}");
    assert_eq!(binding["format"], "erofs", "{binding}");
    assert_eq!(binding["identity"], UUID, "{binding}");
    assert_seal(&binding["image"], &root.below("distro.erofs"));
    assert_eq!(binding["manifest"], Value::Null, "{binding}");
    assert_eq!(
        binding["policy"],
        json!({"revision": 1, "result": "accepted"}),
        "{binding}"
    );
}

/// Asserts that `config`, a configuration that provision recorded, holds the bindings of the
/// distro layer and the scratch image of the root as they are, and returns it without them.
///
/// The test reads what it can tell of the images from outside: their formats, identities, kinds
/// and lengths, the distro policy's verdict and the manifest's absence. Each start checks the
/// rest of the seals, the files' identities and times, against the images, and the unit tests of
/// `nvx sandbox` check that provision records the very bindings that explicit verification of
/// the layer and the binding of the image make.
pub(crate) fn assert_bindings(root: &Root, mut config: Value) -> Value {
    let members = config.as_object_mut().unwrap();
    let distro = members.remove("distro_binding").expect("a distro binding");
    let scratch = members
        .remove("scratch_binding")
        .expect("a scratch binding");
    assert_distro_binding(root, &distro);
    let mut fields: Vec<&String> = scratch.as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(
        fields,
        ["device", "fileId", "kind", "length", "scheme", "version"],
        "{scratch}"
    );
    assert_seal(&scratch, &root.below("scratch.ext4"));
    config
}

/// Checks the CLI's exact saved VM, its verified process and its installed runtime identity.
fn assert_runtime_record(root: &Root, state: &str, record: &Value) -> (String, Process) {
    let mut names: Vec<&String> = record.as_object().unwrap().keys().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "capability",
            "endpoint",
            "process",
            "runtime",
            "transaction",
            "vmDir"
        ],
        "{record}"
    );
    assert_eq!(record["transaction"], Value::Null, "{record}");
    assert_eq!(
        Path::new(record["vmDir"].as_str().unwrap()),
        root.below(state)
    );
    assert_eq!(
        serde_json::from_value::<Vec<u8>>(record["capability"].clone()).unwrap(),
        fs::read(root.below(state).join("control.capability")).unwrap()
    );
    let reference: ProcessRef = serde_json::from_value(record["process"].clone()).unwrap();
    let Opened::Running(process) = Process::open(&reference).unwrap() else {
        panic!("the OpenVMM of the record does not run: {record}");
    };
    let endpoint = record["endpoint"].as_str().unwrap().to_owned();
    assert_endpoint(root, state, &endpoint);
    let digest = |index: usize| format!("sha256:{}", PROVENANCE[index].2);
    assert_eq!(
        record["runtime"],
        json!({
            "openvmm": digest(0),
            "kernel": digest(1),
            "initramfs": digest(2),
            "compatibility": "nvx-boot-v5+nvxs-v1+nvx-microvm-v2-control-v2",
        }),
        "{record}"
    );
    (endpoint, process)
}

/// Asserts that the state directory at `state` holds the 32-byte control capability of a running
/// OpenVMM, which, like the runtime record, only its owner may read on POSIX hosts.
fn assert_capability(state: &Path) {
    let capability = fs::read(state.join("control.capability")).unwrap();
    assert_eq!(capability.len(), 32);
    assert_ne!(capability, [0; 32]);
    #[cfg(unix)]
    for name in ["control.capability", "runtime.json"] {
        assert_eq!(mode(&state.join(name)), 0o600, "{name}");
    }
}

/// A configuration of a managed sandbox, and what its lifecycle shows of it.
struct Configuration {
    /// The name of the case.
    name: &'static str,
    /// The hosts on which it runs.
    hosts: Hosts,
    /// The `--state-dir` of the sandbox, with placeholders.
    argument: &'static str,
    /// Its state directory below the root.
    state: &'static str,
    /// The options of its provision besides `--state-dir`, `--layer`, and `--scratch`.
    options: Vec<&'static str>,
    /// The files that the case writes below the root first, with their contents.
    files: Vec<(&'static str, Content)>,
    /// The configuration that provision records, with placeholders, without its bindings.
    config: Value,
    /// How the options of the start's OpenVMM differ from those of the minimal sandbox.
    openvmm: fn(Options) -> Options,
    /// The mapping table of its shares that the guest receives, if it has shares.
    maps: Option<Value>,
    /// The options of a workload that `exec` runs while it runs, and the workload's output.
    exec: (Vec<&'static str>, &'static str),
    /// The network policy of the outcome report of its OpenVMM.
    network: NetworkPolicy,
}

/// Returns a configuration of a sandbox in the state directory `state` below the root, which
/// provision records with `options` as `config`.
fn configuration(
    name: &'static str,
    options: Vec<&'static str>,
    config: Value,
    openvmm: fn(Options) -> Options,
) -> Configuration {
    Configuration {
        name,
        hosts: Hosts::Every,
        argument: "{root/state}",
        state: "state",
        options,
        files: Vec::new(),
        config,
        openvmm,
        maps: None,
        exec: (
            vec!["--entrypoint", "/bin/echo", "--arg", "hello"],
            "hello\n",
        ),
        network: NO_NETWORK,
    }
}

/// Returns the mapping table entry that maps the export's child `source` at `target`.
pub(crate) fn mapped(source: &str, target: &str, read_only: bool, directory: bool) -> Value {
    json!({"source": source, "target": target, "read_only": read_only, "directory": directory})
}

/// Returns the options of a start of a sandbox whose aggregate exports `children`, as
/// `--mount-child` values, which the guest maps from `/run/nvx/hostfs/root`.
pub(crate) fn exported(options: Options, children: &[&str]) -> Options {
    let mut tokens: Vec<String> = WORKLOAD.iter().map(|token| (*token).to_owned()).collect();
    tokens.push(format!("nvx_maps={}", children.len()));
    options
        .with("--mount-aggregate", ["/run/nvx/hostfs/root"])
        .with("--mount-child", children.iter().copied())
        .sandbox_kernel("", &tokens)
}

/// Returns the configurations of every kind of sandbox.
fn configurations() -> Vec<Configuration> {
    let workdir = |directory: &'static str| -> (Vec<&'static str>, &'static str) {
        (
            vec!["--entrypoint", "/bin/pwd", "--cwd", directory],
            match directory {
                "/data" => "/data\n",
                _ => "/other\n",
            },
        )
    };
    let mut one_share = configuration(
        "one share",
        vec!["--mount", "/data,{root/share}"],
        shared_config(json!({
            "binds": [bind(0, "/data", true)],
            "children": [child("{root/share}", false)],
        })),
        |options| exported(options, &["0,{root/share},ro"]),
    );
    one_share.maps = Some(json!([mapped("0", "/data", true, true)]));
    one_share.exec = workdir("/data");

    let mut caller = configuration(
        "caller-owned share",
        vec![
            "--mount",
            "/data,{root/share},rw",
            "--mount-owner",
            "caller",
        ],
        shared_config(json!({
            "binds": [bind(0, "/data", false)],
            "children": [child("{root/share}", true)],
            "owner": "caller",
        })),
        |options| exported(options, &["0,{root/share},rw"]).with("--mount-owner", ["caller"]),
    );
    caller.hosts = Hosts::Posix;
    caller.maps = Some(json!([mapped("0", "/data", false, true)]));
    caller.exec = workdir("/data");

    let mut several = configuration(
        "several shares",
        vec![
            "--mount",
            "/data,{root/share}",
            "--mount",
            "/other,{root/share2},rw",
        ],
        shared_config(json!({
            "binds": [bind(0, "/data", true), bind(1, "/other", false)],
            "children": [child("{root/share}", false), child("{root/share2}", true)],
        })),
        |options| exported(options, &["0,{root/share},ro", "1,{root/share2},rw"]),
    );
    several.maps = Some(json!([
        mapped("0", "/data", true, true),
        mapped("1", "/other", false, true),
    ]));
    several.exec = workdir("/other");

    let mut policies = configuration(
        "share policies",
        vec![
            "--mount",
            "/data,{root/share},rw",
            "--mount-deny",
            "{root/share/hidden}",
            "--mount-allow",
            "{root/share/hidden/shown}",
            "--mount-write",
            "{root/share/writable}",
        ],
        shared_config(json!({
            "binds": [bind(0, "/data", false)],
            "children": [{
                "allowed": ["{root/share/hidden/shown}"],
                "denied": ["{root/share/hidden}"],
                "root": "{root/share}",
                "writable": true,
                "write": ["{root/share/writable}"],
            }],
        })),
        |options| {
            exported(options, &["0,{root/share},rw"])
                .with("--mount-deny", ["{root/share/hidden}"])
                .with("--mount-allow", ["{root/share/hidden/shown}"])
                .with("--mount-write", ["{root/share/writable}"])
        },
    );
    policies.maps = Some(json!([mapped("0", "/data", false, true)]));
    policies.exec = workdir("/data");

    let mut file = configuration(
        "file share",
        vec!["--mount", "/etc/single.txt,{root/single.txt},ro"],
        shared_config(json!({
            "binds": [bind(0, "/etc/single.txt", true)],
            "children": [{
                "allowed": [],
                "denied": [],
                "file": true,
                "root": "{root/single.txt}",
                "writable": false,
                "write": [],
            }],
        })),
        |options| exported(options, &["0,{root/single.txt},ro,file"]),
    );
    file.maps = Some(json!([mapped("0", "/etc/single.txt", true, false)]));

    // A managed sandbox runs the guest agent, whatever entrypoint and arguments provision gets,
    // and records its network options, with the policy file's rules in OpenVMM's form, from which
    // each start builds the policy again.
    let mut network = configuration(
        "network and launch options",
        vec![
            "--entrypoint",
            "/bin/server",
            "--arg=--serve",
            "--hostname",
            "worker",
            "--workload-user",
            "1000:1000",
            "--memory-mib",
            "384",
            "--hypervisor",
            "auto",
            "--cmdline",
            "quiet",
            "--net",
            "10.0.0.2/24",
            "--network-profile",
            "portable",
            "--network-egress",
            "allow",
            "--network-ingress",
            "deny",
            "--network-egress-policy-file",
            "{root/policy.json}",
            "--host-loopback",
            "allow",
            "--host-loopback-forward",
            "tcp:18080:8080",
            "--host-loopback-forward",
            "udp:19090:9090",
        ],
        {
            let mut config = minimal_config();
            for (name, value) in [
                ("cmdline", json!("quiet")),
                ("hostname", json!("worker")),
                ("memory_mib", json!(384)),
                ("workload_gid", json!(1000)),
                ("workload_uid", json!(1000)),
                (
                    "network",
                    json!({
                        "egress": "allow",
                        "egress_allow": ["192.0.2.0/24:tcp:443"],
                        "egress_deny": ["192.0.2.128/25"],
                        "host_loopback": "allow",
                        "host_loopback_forwards": ["tcp:18080:8080", "udp:19090:9090"],
                        "ingress": "deny",
                        "net": "10.0.0.2/24",
                        "proxy": null,
                    }),
                ),
            ] {
                config[name] = value;
            }
            config
        },
        |options| {
            options
                .with("--microvm-workload-identity", ["1000:1000"])
                .with("--net", ["10.0.0.2/24"])
                .with("--network-profile", ["portable"])
                .with("--network-egress", ["allow"])
                .with("--network-ingress", ["deny"])
                .with("--host-loopback", ["allow"])
                .with("--network-egress-allow", ["192.0.2.0/24:tcp:443"])
                .with("--network-egress-deny", ["192.0.2.128/25"])
                .with(
                    "--host-loopback-forward",
                    ["tcp:18080:8080", "udp:19090:9090"],
                )
                .with("--memory", ["384M"])
                .sandbox_kernel("quiet", &[WORKLOAD[0], "nvx_hostname=worker"])
        },
    );
    network.files = vec![(
        "policy.json",
        Content::Text(
            r#"{"allow": [{"cidr": "192.0.2.0/24", "protocol": "tcp", "port": 443}], "deny": [{"cidr": "192.0.2.128/25"}]}"#,
        ),
    )];
    network.network = ("applied", "rules", 1, 1, "allow");

    let mut proxy = configuration(
        "proxy-only network",
        vec![
            "--net",
            "10.0.0.2/24",
            "--network-profile",
            "portable",
            "--network-egress",
            "deny",
            "--host-loopback",
            "deny",
            "--network-proxy",
            "10.0.0.1:3128",
        ],
        {
            let mut config = minimal_config();
            config["network"] = json!({
                "egress": "deny",
                "egress_allow": [],
                "egress_deny": [],
                "host_loopback": "deny",
                "host_loopback_forwards": [],
                "ingress": null,
                "net": "10.0.0.2/24",
                "proxy": "10.0.0.1:3128",
            });
            config
        },
        |options| {
            options
                .with("--net", ["10.0.0.2/24"])
                .with("--network-profile", ["portable"])
                .with("--network-egress", ["deny"])
                .with("--network-ingress", ["deny"])
                .with("--host-loopback", ["deny"])
                .with("--network-proxy", ["10.0.0.1:3128"])
        },
    );
    proxy.network = ("applied", "deny-all", 0, 0, "deny");

    // A relative state directory is relative to the working directory, and its missing parents
    // are created.
    let mut nested = configuration(
        "relative and nested state directory",
        vec![],
        minimal_config(),
        |options| options,
    );
    nested.argument = "nested/state";
    nested.state = "nested/state";

    vec![
        configuration("minimal", vec![], minimal_config(), |options| options),
        // The most MiB whose count of bytes fits in 64 bits, as OpenVMM reads a size of RAM.
        configuration(
            "most memory",
            vec!["--memory-mib", "17592186044415"],
            {
                let mut config = minimal_config();
                config["memory_mib"] = json!(17_592_186_044_415_u64);
                config
            },
            |options| options.with("--memory", ["17592186044415M"]),
        ),
        // Each start requests of OpenVMM the CPU profile that the provision recorded, such as the
        // development profile of a host whose hypervisor does not support its CPU's built-in one.
        configuration(
            "CPU profile",
            vec!["--cpu-profile", "host"],
            {
                let mut config = minimal_config();
                config["cpu_profile"] = json!("host");
                config
            },
            |options| options.with("--cpu-profile", ["host"]),
        ),
        // Each start boots the processors that the provision recorded.
        configuration(
            "processors",
            vec!["--processors", "4"],
            {
                let mut config = minimal_config();
                config["processors"] = json!(4);
                config
            },
            |options| options.with("--processors", ["4"]),
        ),
        one_share,
        caller,
        several,
        policies,
        file,
        network,
        proxy,
        nested,
    ]
}

/// Provisions, starts, runs a workload in, stops, starts again, and deprovisions the sandbox of
/// `case`, and checks the state that each transition leaves.
fn check_lifecycle(case: &Configuration) {
    let root = Root::new();
    for (relative, content) in &case.files {
        root.write_content(relative, *content);
    }
    let state = root.below(case.state);
    let token = case.state.rsplit('/').next().unwrap();
    root.nvx(&provision(case.argument, &case.options))
        .assert_silent_success();
    assert_eq!(entries(&state), PROVISIONED, "{}", case.name);
    #[cfg(unix)]
    {
        assert_eq!(mode(&state), 0o700, "{}", case.name);
        assert_eq!(mode(&state.join("config.json")), 0o600, "{}", case.name);
    }
    let config = assert_bindings(&root, json(&state.join("config.json")));
    assert_eq!(config, root.expand_json(&case.config), "{}", case.name);
    // The VM is the limit of the sandbox's workload: the record holds no limit of its own.
    for limit in ["memory_max", "pids_max"] {
        assert!(config.get(limit).is_none(), "{}: {limit}", case.name);
    }
    assert!(
        root.openvmm_records().is_empty(),
        "{}: provision launched OpenVMM",
        case.name
    );
    // A sandbox that stopped starts again.
    for round in 1..=2 {
        let context = format!("{}, start {round}", case.name);
        root.nvx(&sandbox::<&str>("start", case.argument, &[]))
            .assert_silent_success();
        let expected = if round == 1 {
            running()
        } else {
            with_exec(running())
        };
        assert_eq!(entries(&state), expected, "{context}");
        let (endpoint, process) =
            assert_runtime_record(&root, case.state, &json(&state.join("runtime.json")));
        assert_capability(&state);
        let mut options =
            Options::parse(&root.openvmm_arguments(&format!("build/fake-openvmm-{token}.json")));
        assert_stable_blocks(&root, &options.take("--microvm-sandbox-block"), true);
        assert_opened_images(&root, token);
        let mut expected = (case.openvmm)(managed(case.state, &endpoint)).persistent_expected();
        expected.take("--microvm-sandbox-block");
        expected.assert_matches(&root, &options, &context);
        let maps = root.below(&format!("build/fake-openvmm-{token}-maps.json"));
        match &case.maps {
            Some(table) => assert_eq!(json(&maps), *table, "{context}"),
            None => assert!(!maps.exists(), "{context}"),
        }
        let (options, stdout) = &case.exec;
        let outcome = root.nvx(&sandbox("exec", case.argument, options));
        outcome.assert_success();
        assert_eq!(outcome.stdout(), *stdout, "{context}");
        assert_eq!(entries(&state), with_exec(running()), "{context}");
        root.nvx(&sandbox::<&str>("stop", case.argument, &[]))
            .assert_silent_success();
        assert!(
            process
                .wait(Instant::now() + Duration::from_secs(10))
                .unwrap()
                .is_some(),
            "{context}: OpenVMM runs on"
        );
        assert_eq!(entries(&state), with_exec(STOPPED.to_vec()), "{context}");
        assert_outcome_report(
            &json(&state.join("outcome.json")),
            HYPERVISOR,
            ("run", "success", 0),
            case.network,
        );
    }
    root.nvx(&sandbox::<&str>("deprovision", case.argument, &[]))
        .assert_silent_success();
    assert!(!state.exists(), "{}", case.name);
}

#[test]
fn lifecycles_of_every_configuration() {
    let cases: Vec<Configuration> = configurations()
        .into_iter()
        .filter(|case| case.hosts.include_this_host())
        .collect();
    in_parallel(&cases, check_lifecycle);
}

/// A RAM upper records its default cap and no scratch image, and each start uses that cap.
#[test]
fn lifecycle_of_a_sandbox_whose_upper_is_in_ram() {
    let root = Root::new();
    root.remove("scratch.ext4");
    let state = root.below("state");
    operate(
        &root,
        "provision",
        "state",
        &["--layer", LAYER, "--upper", "ram"],
    )
    .assert_silent_success();
    assert_eq!(entries(&state), PROVISIONED);
    let mut config = json(&state.join("config.json"));
    let distro = config
        .as_object_mut()
        .unwrap()
        .remove("distro_binding")
        .expect("a distro binding");
    assert_distro_binding(&root, &distro);
    let mut expected = minimal_config();
    for (name, value) in [
        ("upper", json!({"kind": "ram", "max_memory_percent": 50})),
        ("scratch_binding", Value::Null),
    ] {
        expected[name] = value;
    }
    assert_eq!(config, root.expand_json(&expected));
    // The upper of each start is a new one.
    for round in 1..=2 {
        let context = format!("start {round}");
        operate(&root, "start", "state", &[]).assert_silent_success();
        let expected = if round == 1 {
            running()
        } else {
            with_exec(running())
        };
        assert_eq!(entries(&state), expected, "{context}");
        let (endpoint, process) =
            assert_runtime_record(&root, "state", &json(&state.join("runtime.json")));
        let mut options = Options::parse(&root.openvmm_arguments("build/fake-openvmm-state.json"));
        assert_stable_blocks(&root, &options.take("--microvm-sandbox-block"), false);
        assert_opened_distro(&root, "state");
        let mut expected = managed("state", &endpoint).in_ram().persistent_expected();
        expected.take("--microvm-sandbox-block");
        expected.assert_matches(&root, &options, &context);
        let outcome = operate(
            &root,
            "exec",
            "state",
            &["--entrypoint", "/bin/echo", "--arg", "hello"],
        );
        outcome.assert_success();
        assert_eq!(outcome.stdout(), "hello\n", "{context}");
        operate(&root, "stop", "state", &[]).assert_silent_success();
        assert!(
            process
                .wait(Instant::now() + Duration::from_secs(10))
                .unwrap()
                .is_some(),
            "{context}: OpenVMM runs on"
        );
        assert_eq!(entries(&state), with_exec(STOPPED.to_vec()), "{context}");
        assert_outcome_report(
            &json(&state.join("outcome.json")),
            HYPERVISOR,
            ("run", "success", 0),
            NO_NETWORK,
        );
    }
    operate(&root, "deprovision", "state", &[]).assert_silent_success();
    assert!(!state.exists());
}

/// A stop whose timeout is longer than the clock can bound still asks the guest to stop, and so
/// ends once OpenVMM exits, rather than waiting without end for an exit that it never requested.
#[test]
fn a_stop_with_an_unbounded_timeout_asks_the_guest_to_stop() {
    let root = Root::new();
    let state = root.below("state");
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    operate(&root, "start", "state", &[]).assert_silent_success();
    let (_, process) = assert_runtime_record(&root, "state", &json(&state.join("runtime.json")));
    let arguments: Vec<String> = sandbox("stop", "{root/state}", &["--timeout", "1e20"])
        .iter()
        .map(|argument| root.expand(argument))
        .collect();
    let mut stop = root
        .command(&arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while stop.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if stop.try_wait().unwrap().is_none() {
        stop.kill().unwrap();
        let outcome = Outcome::new(arguments, stop.wait_with_output().unwrap());
        operate(&root, "stop", "state", &[]).assert_silent_success();
        panic!(
            "the stop waited on for an OpenVMM that it never asked to stop: {}",
            outcome.describe()
        );
    }
    Outcome::new(arguments, stop.wait_with_output().unwrap()).assert_silent_success();
    assert!(
        process
            .wait(Instant::now() + Duration::from_secs(10))
            .unwrap()
            .is_some(),
        "OpenVMM runs on"
    );
    assert_eq!(entries(&state), STOPPED);
    operate(&root, "deprovision", "state", &[]).assert_silent_success();
}

/// Whatever the caller's umask, even one that clears the owner's own permissions, the caller stops
/// its sandbox, which reads OpenVMM's outcome report, and can read the report itself, whose group's
/// and others' permissions the umask narrows: OpenVMM starts with the caller's umask without the
/// owner's bits.
#[cfg(target_os = "linux")]
#[test]
fn stops_keep_an_outcome_report_that_the_caller_reads_whatever_its_umask() {
    use crate::openvmm::FAKE_REPORT_MODE;

    for umask in [0o022, 0o400, 0o200, 0o777] {
        let context = format!("umask {umask:03o}");
        let root = Root::new();
        let state = root.below("state");
        let step = |operation: &str, options: &[&str]| {
            root.nvx_with_umask(&sandbox(operation, "{root/state}", options), umask)
        };
        root.nvx_with_umask(&provision("{root/state}", &[]), umask)
            .assert_silent_success();
        step("start", &[]).assert_silent_success();
        let (_, process) =
            assert_runtime_record(&root, "state", &json(&state.join("runtime.json")));
        let outcome = step("exec", &["--entrypoint", "/bin/echo", "--arg", "hello"]);
        outcome.assert_success();
        assert_eq!(outcome.stdout(), "hello\n", "{context}");
        step("stop", &[]).assert_silent_success();
        assert!(
            process
                .wait(Instant::now() + Duration::from_secs(10))
                .unwrap()
                .is_some(),
            "{context}: OpenVMM runs on"
        );
        assert_eq!(entries(&state), with_exec(STOPPED.to_vec()), "{context}");
        let report = state.join("outcome.json");
        let (permissions, expected) = (mode(&report), FAKE_REPORT_MODE & !(umask & 0o077));
        assert_eq!(
            permissions, expected,
            "{context}: the report has mode {permissions:03o}, not {expected:03o}"
        );
        assert_outcome_report(
            &json(&report),
            HYPERVISOR,
            ("run", "success", 0),
            NO_NETWORK,
        );
        step("deprovision", &[]).assert_silent_success();
        assert!(!state.exists(), "{context}");
    }
}

/// A workload that `exec` runs in a running sandbox, and how it ends.
struct Execution {
    /// The name of the case.
    name: &'static str,
    /// The files that the case writes below the root first, with their contents.
    files: Vec<(&'static str, Content)>,
    /// The options of `exec` after `--state-dir`, with placeholders.
    options: Vec<String>,
    /// The status with which `exec` exits.
    status: i32,
    /// What the workload wrote to standard output.
    stdout: String,
    /// What the workload wrote to standard error, or the guest agent before it refused it.
    stderr: &'static str,
    /// The code of the error with which `exec` refuses the workload, if it does, and what the
    /// error names.
    refusal: Option<(&'static str, Vec<&'static str>)>,
    /// The outcome report that `exec` writes: its path below the root, its category, and its
    /// status code.
    report: Option<(&'static str, &'static str, i64)>,
}

/// Returns the execution `name` of the workload of `options`, which exits with `status` and
/// writes `stdout`.
fn execution(name: &'static str, options: &[&str], status: i32, stdout: &str) -> Execution {
    Execution {
        name,
        files: Vec::new(),
        options: options.iter().map(|option| (*option).to_owned()).collect(),
        status,
        stdout: stdout.to_owned(),
        stderr: "",
        refusal: None,
        report: None,
    }
}

/// Returns the executions that `exec` runs, or refuses.
fn executions() -> Vec<Execution> {
    let environment_file = |name, text| {
        let mut case = execution(
            name,
            &[
                "--entrypoint",
                "/usr/bin/env",
                "--environment-file",
                "{root/env.json}",
            ],
            0,
            "",
        );
        case.files.push(("env.json", Content::Text(text)));
        case
    };
    // A refused workload would leave a value in the guest's memory, where the next one would
    // find it.
    let refused = |name, options: &[&str], code, fragments: Vec<&'static str>| {
        let mut all = vec![
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "write ran yes",
        ];
        all.extend(options);
        let mut case = execution(name, &all, 1, "");
        case.refusal = Some((code, fragments));
        case
    };
    let mut output = execution(
        "exit status with output",
        &[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "echo out; echoerr err; exit 3",
            "--outcome-report",
            "{root/reports/exec.json}",
        ],
        3,
        "out\n",
    );
    output.stderr = "err\n";
    output.report = Some(("reports/exec.json", "exit", 3));
    let inherited = execution(
        "inherited environment",
        &[
            "--entrypoint",
            "/usr/bin/printenv",
            "--arg",
            "PATH",
            "--inherit-default-environment",
            "--environment",
            "A=1",
        ],
        0,
        "/usr/sbin:/usr/bin:/sbin:/bin\n",
    );
    let mut words = environment_file("environment file", r#"["X=1", "Y=two words"]"#);
    words.stdout = "X=1\nY=two words\n".to_owned();
    let mut timeout = execution(
        "timeout",
        &[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "sleep 5000",
            "--exec-timeout-ms",
            "50",
            "--outcome-report",
            "{root/reports/exec-timeout.json}",
        ],
        124,
        "",
    );
    timeout.report = Some(("reports/exec-timeout.json", "timeout", 124));
    let mut missing = execution(
        "missing program",
        &["--entrypoint", "/bin/missing"],
        127,
        "",
    );
    missing.stderr = "openvmm: /bin/missing: not found\n";
    // The guest agent's diagnostic streams before its refusal.
    let mut cwd_refused = refused(
        "missing working directory",
        &["--cwd", "/missing"],
        "exec-refused",
        vec!["cwd-failed"],
    );
    cwd_refused.stderr =
        "nvx-managed-agent: cannot enter working directory /missing: No such file or directory\n";
    let mut existing = refused(
        "existing outcome report",
        &["--outcome-report", "{root/reports/existing.json}"],
        "outcome-report-exists",
        vec![
            "outcome report already exists",
            "{root/reports/existing.json}",
        ],
    );
    existing
        .files
        .push(("reports/existing.json", Content::Text("{}\n")));
    // A `..` cancels the missing directory before it, as the CLI resolves every host path.
    let mut through_missing = execution(
        "outcome report through a missing directory",
        &[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "exit 5",
            "--outcome-report",
            "{root/missing/../reports/exec-through-missing.json}",
        ],
        5,
        "",
    );
    through_missing.report = Some(("reports/exec-through-missing.json", "exit", 5));
    vec![
        execution(
            "echo",
            &[
                "--entrypoint",
                "/bin/echo",
                "--arg",
                "hello",
                "--arg",
                "world",
            ],
            0,
            "hello world\n",
        ),
        execution(
            "working directory",
            &["--entrypoint", "/bin/pwd", "--cwd", "/tmp"],
            0,
            "/tmp\n",
        ),
        // A shell in the working directory exports it as `PWD`, whatever `PWD` it inherits.
        execution(
            "working directory of a shell",
            &[
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                "--arg",
                "printenv PWD",
                "--cwd",
                "/tmp",
            ],
            0,
            "/tmp\n",
        ),
        output,
        execution(
            "exact environment",
            &[
                "--entrypoint",
                "/usr/bin/env",
                "--environment",
                "A=1",
                "--environment",
                "B=two",
            ],
            0,
            "A=1\nB=two\n",
        ),
        inherited,
        words,
        environment_file("empty environment file", "[]"),
        timeout,
        // A workload that writes while its timeout passes ends with it, and its output so far
        // follows.
        execution(
            "timeout of a writing workload",
            &[
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                "--arg",
                "flood 65536; sleep 60000",
                "--exec-timeout-ms",
                "500",
            ],
            124,
            &"x".repeat(65536),
        ),
        execution(
            "signal",
            &["--entrypoint", "/bin/sh", "--arg=-c", "--arg", "signal 9"],
            137,
            "",
        ),
        missing,
        cwd_refused,
        refused(
            "relative working directory",
            &["--cwd", "relative"],
            "unsupported",
            vec!["working directory", "absolute"],
        ),
        existing,
        refused(
            "outcome report in a missing directory",
            &["--outcome-report", "{root/missing/exec.json}"],
            "unsupported",
            vec!["outcome report", "{root/missing}"],
        ),
        through_missing,
    ]
}

/// Asserts that the file at `path` is the outcome report of an execution, as `exec` writes it:
/// its category and status code, under a random operation ID, in schema version 1, which only its
/// owner may read on POSIX hosts.
fn assert_exec_report(path: &Path, category: &str, status: i64) {
    let report = json(path);
    let mut names: Vec<&String> = report.as_object().unwrap().keys().collect();
    names.sort();
    assert_eq!(
        names,
        ["operation_id", "outcome", "schema_version"],
        "{report}"
    );
    assert!(
        report["operation_id"]
            .as_str()
            .is_some_and(|id| is_hex(id, 32)),
        "{report}"
    );
    assert_eq!(
        report["outcome"],
        json!({"category": category, "operation": "exec", "status_code": status}),
        "{report}"
    );
    assert_eq!(report["schema_version"], 1, "{report}");
    #[cfg(unix)]
    assert_eq!(mode(path), 0o600);
}

#[test]
fn managed_execs_exit_with_the_workload_status() {
    let root = Root::new();
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("start", "{root/state}", &[]))
        .assert_silent_success();
    let state = root.below("state");
    for case in executions() {
        for (relative, content) in &case.files {
            root.write_content(relative, *content);
        }
        let before = root.snapshot();
        let started = Instant::now();
        let mut outcome = root.nvx(&sandbox("exec", "{root/state}", &case.options));
        eprintln!("case: {}", case.name);
        match &case.refusal {
            Some((code, fragments)) => {
                let fragments: Vec<String> = fragments
                    .iter()
                    .map(|fragment| root.expand(fragment))
                    .collect();
                let fragments: Vec<&str> = fragments.iter().map(String::as_str).collect();
                // What the guest wrote before it refused the workload streams before the error.
                let streamed = case.stderr.as_bytes();
                assert!(
                    outcome.stderr.starts_with(streamed),
                    "{}",
                    outcome.describe()
                );
                outcome.stderr.drain(..streamed.len());
                outcome.assert_error(code, &fragments);
                // A refusal changes nothing, but the fake OpenVMM's log of the connections to its
                // control endpoint, and the workload did not run.
                let log = "build/fake-openvmm-state-sessions.log".to_owned();
                let mut after = root.snapshot();
                after.insert(log.clone(), before[&log].clone());
                assert_eq!(after, before, "{}", case.name);
                let marker = root.nvx(&sandbox(
                    "exec",
                    "{root/state}",
                    &["--entrypoint", "/bin/sh", "--arg=-c", "--arg", "read ran"],
                ));
                marker.assert_success();
                assert_eq!(marker.stdout(), "", "{}: the workload ran", case.name);
            }
            None => {
                assert_eq!(outcome.status, Some(case.status), "{}", outcome.describe());
                assert_eq!(outcome.stdout(), case.stdout, "{}", case.name);
                assert_eq!(outcome.stderr(), case.stderr, "{}", case.name);
            }
        }
        if let Some((path, category, status)) = case.report {
            assert_exec_report(&root.below(path), category, status);
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{}: the workload outlived its timeout",
            case.name
        );
        assert_eq!(entries(&state), with_exec(running()), "{}", case.name);
    }
    root.nvx(&sandbox::<&str>("stop", "{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("deprovision", "{root/state}", &[]))
        .assert_silent_success();
}

/// An `exec` writes its outcome report under the longest file name that a host accepts, which
/// leaves no room for the report's name in that of its staging file, exits with the workload's
/// status, and leaves only the report.
#[test]
fn managed_execs_write_an_outcome_report_of_the_longest_file_name() {
    use crate::harness::longest_file_name;

    let root = Root::new();
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("start", "{root/state}", &[]))
        .assert_silent_success();
    let name = longest_file_name(".json");
    let destination = format!("{{root/reports/{name}}}");
    let outcome = root.nvx(&sandbox(
        "exec",
        "{root/state}",
        &[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "exit 3",
            "--outcome-report",
            destination.as_str(),
        ],
    ));
    assert_eq!(outcome.status, Some(3), "{}", outcome.describe());
    assert_eq!(outcome.stderr(), "", "{}", outcome.describe());
    assert_eq!(entries(&root.below("reports")), [name.as_str()]);
    assert_exec_report(&root.below(&format!("reports/{name}")), "exit", 3);
    root.nvx(&sandbox::<&str>("stop", "{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("deprovision", "{root/state}", &[]))
        .assert_silent_success();
}

#[test]
fn managed_execs_stream_their_standard_input_and_output() {
    let root = Root::new();
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("start", "{root/state}", &[]))
        .assert_silent_success();
    // The workload reads more input than the window of 64 KiB holds, until its end, and echoes
    // it as it reads it.
    let input: Vec<u8> = (0..200 * 1024).map(|index| (index % 251) as u8).collect();
    let cat = [
        "--entrypoint",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        "cat; echoerr ended",
    ];
    let echoed = root.nvx_with_input(&sandbox("exec", "{root/state}", &cat), &input);
    assert_eq!(echoed.status, Some(0), "{}", echoed.describe());
    assert!(echoed.stdout == input, "{}", echoed.describe());
    assert_eq!(echoed.stderr(), "ended\n");
    // Output passes the old cap of 1 MiB whole.
    let flood = root.nvx(&sandbox(
        "exec",
        "{root/state}",
        &[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "flood 2000000",
        ],
    ));
    assert_eq!(flood.status, Some(0), "{}", flood.describe());
    assert!(
        flood.stdout == vec![b'x'; 2_000_000],
        "{}",
        flood.describe()
    );
    root.nvx(&sandbox::<&str>("stop", "{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("deprovision", "{root/state}", &[]))
        .assert_silent_success();
}

/// On Windows, `NAME:STREAM` names a stream of the file `NAME`, to which no report can be linked,
/// so `exec` refuses it before its workload runs, which would have printed `ran`.
#[cfg(windows)]
#[test]
fn managed_execs_refuse_a_colon_in_a_report_name_before_the_workload_runs() {
    let root = Root::new();
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("start", "{root/state}", &[]))
        .assert_silent_success();
    root.write("reports/keep.txt", "keep\n");
    let report = "{root/reports/exec-06:30.json}";
    let outcome = root.nvx(&sandbox(
        "exec",
        "{root/state}",
        &[
            "--entrypoint",
            "/bin/sh",
            "--arg=-c",
            "--arg",
            "echo ran; exit 3",
            "--outcome-report",
            report,
        ],
    ));
    outcome.assert_error(
        "unsupported",
        &[
            "outcome report file name holds a colon",
            &root.expand(report),
        ],
    );
    let names: Vec<String> = std::fs::read_dir(root.below("reports"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["keep.txt"]);
    root.nvx(&sandbox::<&str>("stop", "{root/state}", &[]))
        .assert_silent_success();
    root.nvx(&sandbox::<&str>("deprovision", "{root/state}", &[]))
        .assert_silent_success();
}

/// Runs the lifecycle operation `operation` of the sandbox in `{root/STATE}` with `options`, and
/// returns how it ended.
fn operate(root: &Root, operation: &str, state: &str, options: &[&str]) -> Outcome {
    root.nvx(&sandbox(operation, &format!("{{root/{state}}}"), options))
}

/// Asserts that `outcome` failed with an error with the code `code` that names each of `fragments`,
/// with placeholders.
fn assert_refused(root: &Root, outcome: &Outcome, code: &str, fragments: &[&str]) {
    let fragments: Vec<String> = fragments
        .iter()
        .map(|fragment| root.expand(fragment))
        .collect();
    let fragments: Vec<&str> = fragments.iter().map(String::as_str).collect();
    outcome.assert_error(code, &fragments);
}

/// Every operation but provision fails for a state directory that does not exist, and creates
/// none.
fn operations_without_a_sandbox(root: &Root) {
    let before = root.snapshot();
    for operation in ["start", "exec", "stop", "deprovision"] {
        let outcome = operate(root, operation, "state", &[]);
        assert_refused(
            root,
            &outcome,
            "sandbox-not-provisioned",
            &["not a plain directory", "{root/state}"],
        );
        assert_eq!(root.snapshot(), before, "{operation}");
    }
}

/// Provision refuses a provisioned sandbox, start a running one, deprovision one that runs, and
/// stop and exec one that does not run, and each leaves the sandbox as it was.
fn refusals_of_a_running_sandbox(root: &Root) {
    let state = root.below("state");
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    let outcome = root.nvx(&provision("{root/state}", &[]));
    assert_refused(
        root,
        &outcome,
        "sandbox-provisioned",
        &["already provisioned"],
    );
    assert_eq!(entries(&state), PROVISIONED);
    operate(root, "start", "state", &[]).assert_silent_success();
    let record = json(&state.join("runtime.json"));
    let outcome = operate(root, "start", "state", &[]);
    assert_refused(root, &outcome, "sandbox-running", &["already running"]);
    let outcome = operate(root, "deprovision", "state", &[]);
    assert_refused(
        root,
        &outcome,
        "sandbox-running",
        &["must be stopped before deprovision"],
    );
    assert_eq!(entries(&state), running());
    assert_eq!(json(&state.join("runtime.json")), record);
    operate(root, "stop", "state", &[]).assert_silent_success();
    for operation in ["stop", "exec"] {
        let outcome = operate(root, operation, "state", &[]);
        assert_refused(root, &outcome, "sandbox-not-running", &["not running"]);
        let expected = if operation == "exec" {
            with_exec(STOPPED.to_vec())
        } else {
            STOPPED.to_vec()
        };
        assert_eq!(entries(&state), expected, "{operation}");
    }
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

/// A start whose OpenVMM exits during the start fails with OpenVMM's status as soon as OpenVMM
/// exits, rather than at its timeout, keeps OpenVMM's log, and leaves no runtime state, so that
/// the next start launches it again.
fn failed_start(root: &Root) {
    let state = root.below("state");
    root.nvx(&provision(
        "{root/state}",
        &["--cmdline", "fake_exit_on_start=5"],
    ))
    .assert_silent_success();
    for _ in 0..2 {
        let started = Instant::now();
        let outcome = operate(root, "start", "state", &["--timeout", "60"]);
        let elapsed = started.elapsed();
        assert_refused(
            root,
            &outcome,
            "exited",
            &["OpenVMM exited during startup", "without an outcome report"],
        );
        assert!(
            elapsed < Duration::from_secs(60),
            "the start waited out its timeout: {elapsed:?}"
        );
        assert_eq!(
            entries(&state),
            ["config.json", "openvmm.log", "sandbox.lock"]
        );
    }
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

#[test]
fn first_start_reports_missing_freezer_and_leaves_no_runtime() {
    let root = Root::new();
    root.write("distro.erofs", "d".repeat(4096));
    root.write("scratch.ext4", "s".repeat(4096));
    root.nvx(&provision(
        "{root/state}",
        &[
            "--workload-snapshots",
            "--workload-snapshot-hook=",
            "--cmdline",
            "fake_exit_during_attach=60",
        ],
    ))
    .assert_silent_success();
    let outcome = operate(&root, "start", "state", &["--timeout", "5"]);
    assert_refused(
        &root,
        &outcome,
        "exited",
        &["workload snapshots require an available guest cgroup v2 freezer"],
    );
    assert_eq!(entries(&root.below("state")), STOPPED);
    operate(&root, "deprovision", "state", &[]).assert_silent_success();
}

/// A start without the OpenVMM of the root fails before it changes anything, and deprovision,
/// which needs no OpenVMM, removes the sandbox.
fn start_without_openvmm(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    root.remove(OPENVMM);
    let before = root.snapshot();
    let outcome = operate(root, "start", "state", &[]);
    assert_refused(
        root,
        &outcome,
        "artifact-missing",
        &["OpenVMM", "{root/openvmm/target/release/openvmm{exe}}"],
    );
    assert_eq!(root.snapshot(), before);
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

/// A start refuses a configuration of a format that it does not read, one that is not an object,
/// one that is not strict JSON, one without the fields of its format or with fields of other
/// types or ranges, one whose format is not that of its shares, one whose upper is not as its
/// format records it, and one that holds an export without its pins or pins without an export,
/// before it launches OpenVMM.
fn malformed_configuration(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    // The sole typed record requires the image, the upper's own fields, and the export plan.
    let config = json(&root.below("state/config.json"));
    let mut without_export = config.clone();
    without_export.as_object_mut().unwrap().remove("export");
    // It records the export's pins beside the export, which a configuration that `nvx` wrote
    // before it pinned exported objects there lacks, and an export without its pins, or pins
    // without an export, are malformed.
    let mut without_export_pins = config.clone();
    without_export_pins
        .as_object_mut()
        .unwrap()
        .remove("export_pins");
    let mut export_without_pins = config.clone();
    export_without_pins["export"] =
        json!({"binds": [bind(0, "/data", true)], "children": [child("/share", false)]});
    let mut pins_without_export = config.clone();
    pins_without_export["export_pins"] = json!({"binds": [], "denied": []});
    let mut memory_text = config.clone();
    memory_text["memory_mib"] = json!("256");
    let mut uid_beyond_32_bits = config.clone();
    uid_beyond_32_bits["workload_uid"] = json!(4_294_967_296_u64);
    let mut without_upper = config.clone();
    without_upper.as_object_mut().unwrap().remove("upper");
    let mut format_7_with_upper = config.clone();
    format_7_with_upper["format"] = json!(7);
    let mut other_upper = config.clone();
    other_upper["upper"] = json!({"kind": "tmpfs"});
    let mut scratch_without_image = config.clone();
    scratch_without_image["upper"]["path"] = Value::Null;
    // An upper in RAM has no scratch image, nor its binding.
    let mut ram_with_scratch = config.clone();
    ram_with_scratch["upper"] =
        json!({"kind": "ram", "max_memory_percent": 50, "path": "{root/scratch.ext4}"});
    let mut ram_with_binding = ram_with_scratch.clone();
    ram_with_binding["upper"] = json!({"kind": "ram", "max_memory_percent": 50});
    let mut format_1_with_export = without_upper.clone();
    format_1_with_export["format"] = json!(1);
    // A network record requires each of its fields, and one whose options their parser or the
    // network's own checks refuse is malformed, as the old plan's network was.
    let mut network = config.clone();
    network["network"] = json!({
        "egress": "deny",
        "egress_allow": [],
        "egress_deny": [],
        "host_loopback": null,
        "host_loopback_forwards": [],
        "ingress": null,
        "net": "10.0.0.2/24",
        "proxy": null,
    });
    let mut network_without_egress = network.clone();
    network_without_egress["network"]
        .as_object_mut()
        .unwrap()
        .remove("egress");
    let mut network_of_a_gateway = network.clone();
    network_of_a_gateway["network"]["net"] = json!("10.0.0.1/24");
    let mut network_with_another_egress = network.clone();
    network_with_another_egress["network"]["egress"] = json!("sometimes");
    let mut network_with_a_broken_rule = network.clone();
    network_with_a_broken_rule["network"]["egress_allow"] = json!(["192.0.2.0/33"]);
    let unsupported = &["unsupported format", "{root/state/config.json}"][..];
    let missing_export = &["sandbox configuration has no export plan"][..];
    let missing_export_pins = &[
        "sandbox configuration has no export pins",
        "deprovision the sandbox and provision it again",
    ][..];
    let malformed = &["sandbox configuration is malformed"][..];
    for (text, code, fragments) in [
        (
            r#"{"format": 11}"#.to_owned(),
            "format-unsupported",
            unsupported,
        ),
        ("[]".to_owned(), "format-unsupported", unsupported),
        // Only the integer 10 is a format, and the configuration is strict JSON, in
        // which no object repeats a field.
        (
            r#"{"format": 10.0}"#.to_owned(),
            "format-unsupported",
            unsupported,
        ),
        (r#"{"format": NaN}"#.to_owned(), "io", &["config.json"][..]),
        (
            r#"{"format": 9, "format": 9}"#.to_owned(),
            "io",
            &[
                "failed to read sandbox configuration",
                "{root/state/config.json}",
                "duplicate field \"format\"",
            ][..],
        ),
        (
            r#"{"format": 1}"#.to_owned(),
            "format-unsupported",
            unsupported,
        ),
        (
            r#"{"format": 8}"#.to_owned(),
            "format-unsupported",
            unsupported,
        ),
        (memory_text.to_string(), "io", malformed),
        (uid_beyond_32_bits.to_string(), "io", malformed),
        (without_upper.to_string(), "io", malformed),
        (
            format_7_with_upper.to_string(),
            "format-unsupported",
            unsupported,
        ),
        (other_upper.to_string(), "io", malformed),
        (scratch_without_image.to_string(), "io", malformed),
        (ram_with_scratch.to_string(), "io", malformed),
        (ram_with_binding.to_string(), "io", malformed),
        (
            without_export.to_string(),
            "format-unsupported",
            missing_export,
        ),
        (
            without_export_pins.to_string(),
            "format-unsupported",
            missing_export_pins,
        ),
        (export_without_pins.to_string(), "io", malformed),
        (pins_without_export.to_string(), "io", malformed),
        (
            format_1_with_export.to_string(),
            "format-unsupported",
            unsupported,
        ),
        (network_without_egress.to_string(), "io", malformed),
        (network_of_a_gateway.to_string(), "io", malformed),
        (network_with_another_egress.to_string(), "io", malformed),
        (network_with_a_broken_rule.to_string(), "io", malformed),
    ] {
        root.write("state/config.json", &text);
        let before = root.snapshot();
        let outcome = operate(root, "start", "state", &[]);
        assert_refused(root, &outcome, code, fragments);
        assert_eq!(root.snapshot(), before, "{text}");
    }
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

/// A start refuses a configuration that records guest RAM outside the range of `--memory-mib`,
/// as `nvx.py` and earlier releases recorded for any integer that it gave, and OpenVMM refused at
/// every start. It names the RAM and advises provisioning the sandbox again before it launches
/// OpenVMM, and deprovision then removes the sandbox.
fn unusable_guest_ram(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    let mut config = json(&root.below("state/config.json"));
    config["memory_mib"] = json!("MEMORY");
    let template = config.to_string();
    // The error names each value as the configuration records it, but an integer beyond 64 bits,
    // which `start` reads as a double.
    for (recorded, named) in [
        ("0", true),
        ("-1", true),
        // The least MiB whose count of bytes, 2^64, overflows 64 bits.
        ("17592186044416", true),
        ("99999999999999", true),
        ("18446744073709551616", false),
        ("256.5", true),
    ] {
        root.write(
            "state/config.json",
            template.replace("\"MEMORY\"", recorded),
        );
        let before = root.snapshot();
        let outcome = operate(root, "start", "state", &[]);
        let value = format!("sandbox configuration records {recorded} MiB of guest RAM");
        let mut fragments = vec![
            "MiB of guest RAM",
            "between 1 and 17592186044415",
            "deprovision the sandbox and provision it again",
        ];
        if named {
            fragments.push(&value);
        }
        assert_refused(root, &outcome, "format-unsupported", &fragments);
        assert_eq!(root.snapshot(), before, "{recorded}");
    }
    operate(root, "deprovision", "state", &[]).assert_silent_success();
    assert!(!root.below("state").exists());
}

/// A start refuses a configuration whose kernel command line holds a token of the sandbox profile,
/// `nvx_*`, or of `--mount`, `virtfs_*`, as Linux or the guest's init reads the line, or a `--`,
/// which would hide from Linux the tokens that OpenVMM appends, before it launches OpenVMM.
/// `provision` refuses such a line before it records anything, so these configurations hold it
/// as one that another build recorded would, including a token of the profile that the
/// configuration of the VM leaves to the caller, such as `nvx_entrypoint`.
#[test]
fn starts_refuse_the_kernel_tokens_of_the_sandbox_profile_and_of_its_mounts() {
    let root = Root::new();
    root.nvx(&provision("{root/state}", &["--cmdline", "quiet"]))
        .assert_silent_success();
    let config = json(&root.below("state/config.json"));
    for (cmdline, fragment) in [
        (
            "quiet nvx_entrypoint=/bin/true",
            "nvx_entrypoint is owned by the sandbox profile",
        ),
        // Linux reads dashes in a parameter's name as underscores.
        (
            "nvx-sandbox=0",
            "nvx-sandbox is owned by the sandbox profile",
        ),
        // The guest's init splits the line at whitespace alone, whatever its quotes.
        (
            "\"a nvx_mode=one-shot\"",
            "nvx_mode is owned by the sandbox profile",
        ),
        (
            "virtfs_tag=microvm",
            "virtfs_tag is owned by the sandbox --mount option",
        ),
        (
            "quiet -- debug",
            "sandbox kernel command line hides the tokens that OpenVMM appends to it",
        ),
    ] {
        let mut config = config.clone();
        config["cmdline"] = json!(cmdline);
        root.write("state/config.json", config.to_string());
        let before = root.snapshot();
        let outcome = operate(&root, "start", "state", &[]);
        assert_refused(&root, &outcome, "unsupported", &[fragment]);
        assert_eq!(root.snapshot(), before, "{cmdline:?}");
    }
    operate(&root, "deprovision", "state", &[]).assert_silent_success();
}

/// A state directory must be a directory: a file there fails every operation, and provision
/// leaves it as it is.
fn not_a_directory(root: &Root) {
    let before = root.snapshot();
    let outcome = operate(root, "start", "single.txt", &[]);
    assert_refused(
        root,
        &outcome,
        "sandbox-not-provisioned",
        &["not a plain directory", "{root/single.txt}"],
    );
    let outcome = root.nvx(&provision("{root/single.txt}", &[]));
    assert_refused(root, &outcome, "io", &["single.txt"]);
    let outcome = operate(root, "deprovision", "single.txt", &[]);
    assert_refused(
        root,
        &outcome,
        "sandbox-not-provisioned",
        &["not a plain directory", "{root/single.txt}"],
    );
    assert_eq!(root.snapshot(), before);
}

/// Every operation fails for a state directory that the host cannot resolve with the I/O error of
/// its resolution, which names the directory, and creates nothing.
fn unresolvable_state_directory(root: &Root) {
    let before = root.snapshot();
    let mut outcomes = vec![root.nvx(&provision(UNRESOLVABLE, &[]))];
    for operation in ["start", "exec", "stop", "deprovision"] {
        outcomes.push(root.nvx(&sandbox::<&str>(operation, UNRESOLVABLE, &[])));
    }
    for outcome in &outcomes {
        assert_refused(root, outcome, "io", &[&format!("{UNRESOLVABLE_QUOTED}: ")]);
    }
    assert_eq!(root.snapshot(), before);
}

/// Deprovision removes the files of NVX, but keeps a state directory that holds another, which it
/// names.
fn foreign_file(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    root.write("state/foreign.txt", "x");
    let outcome = operate(root, "deprovision", "state", &[]);
    assert_refused(
        root,
        &outcome,
        "foreign-files",
        &["not owned by NVX", "foreign.txt"],
    );
    assert_eq!(entries(&root.below("state")), ["foreign.txt"]);
}

/// `--dry-run` fails every lifecycle operation, and changes nothing of a running sandbox
/// (microsoft/nvx#373).
fn dry_runs_of_lifecycle_operations(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    operate(root, "start", "state", &[]).assert_silent_success();
    let before = root.snapshot();
    for arguments in [
        provision("{root/state}", &["--dry-run"]),
        sandbox("start", "{root/state}", &["--dry-run"]),
        sandbox(
            "exec",
            "{root/state}",
            &["--entrypoint", "/bin/true", "--dry-run"],
        ),
        sandbox("stop", "{root/state}", &["--dry-run"]),
        sandbox("deprovision", "{root/state}", &["--dry-run"]),
    ] {
        let outcome = root.nvx(&arguments);
        assert_refused(root, &outcome, "unsupported", &["--dry-run", "sandbox run"]);
        assert_eq!(root.snapshot(), before, "{arguments:?}");
    }
    operate(root, "stop", "state", &[]).assert_silent_success();
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

/// A process that no runtime record names, as an OpenVMM whose record a check cleared: it kills
/// the process and waits for it when it drops, also when the check fails, since a [`Root`] ends
/// only the processes that the records below it name.
struct Unrecorded(Process);

impl std::ops::Deref for Unrecorded {
    type Target = Process;

    fn deref(&self) -> &Process {
        &self.0
    }
}

impl Drop for Unrecorded {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait(Instant::now() + Duration::from_secs(10));
    }
}

/// A runtime record that names the ID of its OpenVMM with another start time, as after OpenVMM
/// exited and another process took its ID, names no process that runs: exec and stop report it
/// as stale and clear it, and signal no process (microsoft/nvx#369).
fn recycled_process_id(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    operate(root, "start", "state", &[]).assert_silent_success();
    let path = root.below("state/runtime.json");
    let mut record = json(&path);
    let reference: ProcessRef = serde_json::from_value(record["process"].clone()).unwrap();
    let Opened::Running(process) = Process::open(&reference).unwrap() else {
        panic!("OpenVMM runs");
    };
    let openvmm = Unrecorded(process);
    let start_time = record["process"]["startTime"].as_u64().unwrap();
    record["process"]["startTime"] = json!(start_time + 1);
    fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let outcome = operate(root, "exec", "state", &["--entrypoint", "/bin/true"]);
    assert_refused(root, &outcome, "sandbox-exited", &["stale", "not running"]);
    assert!(!path.exists());
    assert!(
        openvmm
            .wait(Instant::now() + Duration::from_millis(200))
            .unwrap()
            .is_none(),
        "the stale record's process was signaled"
    );
    openvmm.kill().unwrap();
    assert!(
        openvmm
            .wait(Instant::now() + Duration::from_secs(10))
            .unwrap()
            .is_some()
    );
    let outcome = operate(root, "stop", "state", &[]);
    assert_refused(root, &outcome, "sandbox-not-running", &["not running"]);
    operate(root, "start", "state", &[]).assert_silent_success();
    operate(root, "stop", "state", &[]).assert_silent_success();
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

/// Two starts at once launch one OpenVMM: the lifecycle lock serializes them, so that the second
/// finds the sandbox that the first started running (microsoft/nvx#464).
fn concurrent_starts(root: &Root) {
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    let arguments: Vec<String> = sandbox::<&str>("start", "{root/state}", &[])
        .iter()
        .map(|argument| root.expand(argument))
        .collect();
    let starts: Vec<_> = (0..2)
        .map(|_| {
            root.command(&arguments)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut outcomes: Vec<Outcome> = starts
        .into_iter()
        .map(|start| Outcome::new(arguments.clone(), start.wait_with_output().unwrap()))
        .collect();
    outcomes.sort_by_key(|outcome| outcome.status);
    outcomes[0].assert_silent_success();
    assert_refused(root, &outcomes[1], "sandbox-running", &["already running"]);
    let state = root.below("state");
    assert_eq!(entries(&state), running());
    assert_runtime_record(root, "state", &json(&state.join("runtime.json")));
    operate(root, "stop", "state", &[]).assert_silent_success();
    operate(root, "deprovision", "state", &[]).assert_silent_success();
}

/// A refusal of a lifecycle operation: its name, and the steps that lead to it and check it.
type Refusal = (&'static str, fn(&Root));

/// The refusals of the lifecycle operations.
const REFUSALS: [Refusal; 12] = [
    ("operations without a sandbox", operations_without_a_sandbox),
    (
        "refusals of a running sandbox",
        refusals_of_a_running_sandbox,
    ),
    ("failed start", failed_start),
    ("start without OpenVMM", start_without_openvmm),
    ("malformed configuration", malformed_configuration),
    ("unusable guest RAM", unusable_guest_ram),
    ("not a directory", not_a_directory),
    ("unresolvable state directory", unresolvable_state_directory),
    ("foreign file", foreign_file),
    (
        "dry runs of lifecycle operations",
        dry_runs_of_lifecycle_operations,
    ),
    ("recycled process ID", recycled_process_id),
    ("concurrent starts", concurrent_starts),
];

#[test]
fn refusals_of_lifecycle_operations() {
    in_parallel(&REFUSALS, |(name, refusal)| {
        eprintln!("case: {name}");
        refusal(&Root::new());
    });
}

/// A start whose OpenVMM fails on its own during startup, as one whose VM worker cannot set up the
/// io-uring of a disk does, fails with the end of OpenVMM's log, from its fatal error, which says
/// why, and keeps the log and the outcome report.
#[test]
fn a_start_whose_openvmm_fails_quotes_the_end_of_its_log() {
    let root = Root::new();
    root.nvx(&provision(
        "{root/state}",
        &["--cmdline", "fake_vmm_failure=1"],
    ))
    .assert_silent_success();
    let message = operate(&root, "start", "state", &[]).assert_error("exited", &[]);
    assert_eq!(
        message,
        "OpenVMM exited during startup: vmm-failure status 1; OpenVMM's log ends with: fatal \
         error: failed to launch vm worker\\n\\nCaused by:\\n    0: failed to launch worker\\n    \
         1: failed to resolve resource of type virtio:virtio-blk\\n    2: failed to resolve \
         resource of type disk_handle:block\\n    3: failed to create new device\\n    4: failed \
         to set up io-uring\\n    5: Cannot allocate memory (os error 12)"
    );
    assert_eq!(entries(&root.below("state")), STOPPED);
    operate(&root, "deprovision", "state", &[]).assert_silent_success();
}

/// The host paths of shares of a sandbox's own files, which `provision` and `start` refuse, as
/// `sandbox run` does all but those of the state directory, which it has none of, and which of its
/// files each one reaches first: its state directory, image, scratch image, kernel, initramfs, and
/// OpenVMM, a directory that holds one of them, and a directory inside its state directory.
pub(crate) const OWN_FILES: [(&str, &str); 11] = [
    ("{root/control/state}", "state directory"),
    ("{root/control}", "state directory"),
    ("{root/control/state/inside}", "state directory"),
    ("{root/images/distro.erofs}", "image"),
    ("{root/images}", "image"),
    ("{root/upper/scratch.ext4}", "scratch image"),
    ("{root/upper}", "scratch image"),
    ("{root/build/vmlinux}", "kernel"),
    ("{root/build/initramfs.cpio.gz}", "initramfs"),
    ("{root/build}", "kernel"),
    ("{root/openvmm/target/release/openvmm{exe}}", "OpenVMM"),
];

/// Returns a root whose image and scratch image are in directories of their own.
pub(crate) fn own_files_root() -> Root {
    let root = Root::new();
    root.write("images/distro.erofs", "distro\n");
    root.write("upper/scratch.ext4", "scratch\n");
    root
}

/// Returns the arguments that provision the sandbox of the image and scratch image of
/// [`own_files_root`] in `{root/control/state}`, with a share of `host` at `/data`, if given.
fn own_files_provision(host: Option<&str>) -> Vec<String> {
    let mut options = vec![
        "--layer".to_owned(),
        format!("distro,{{root/images/distro.erofs}},{UUID}"),
        "--scratch".to_owned(),
        "{root/upper/scratch.ext4}".to_owned(),
    ];
    if let Some(host) = host {
        options.extend(["--mount".to_owned(), format!("/data,{host}")]);
    }
    sandbox("provision", "{root/control/state}", &options)
}

/// Returns `host`, with its placeholders replaced, and resolved if it is a link, as the root's
/// OpenVMM is on POSIX hosts, since a share's host path must not be one.
pub(crate) fn share_host(root: &Root, host: &str) -> String {
    let host = root.expand(host);
    if Path::new(&host).is_symlink() {
        canonical(Path::new(&host)).to_str().unwrap().to_owned()
    } else {
        host
    }
}

#[test]
fn provision_refuses_shares_of_its_own_files() {
    in_parallel(&OWN_FILES, |(host, name)| {
        let root = own_files_root();
        fs::create_dir_all(root.below("control/state/inside")).unwrap();
        let host = share_host(&root, host);
        let before = root.snapshot();
        root.nvx(&own_files_provision(Some(&host)))
            .assert_error("unsupported", &[&format!("overlaps the sandbox's {name} ")]);
        assert_eq!(root.snapshot(), before, "{host}");
    });
}

#[test]
fn provision_refuses_a_share_that_holds_the_state_directory_that_it_would_create() {
    let root = own_files_root();
    fs::create_dir(root.below("control")).unwrap();
    let before = root.snapshot();
    root.nvx(&own_files_provision(Some("{root/control}")))
        .assert_error("unsupported", &["overlaps the sandbox's state directory "]);
    assert_eq!(root.snapshot(), before);
}

/// A state directory that only a verbatim path names, as one whose name ends in a period, lies
/// inside a share of its parent all the same.
#[cfg(windows)]
#[test]
fn provision_refuses_a_share_that_holds_a_state_directory_that_only_a_verbatim_path_names() {
    let root = Root::new();
    let outside = tempfile::tempdir().unwrap();
    let parent = canonical(outside.path());
    let state = format!(r"\\?\{}\state.", parent.display());
    fs::create_dir(&state).unwrap();
    let share = format!("/data,{}", parent.display());
    root.nvx(&provision(&state, &["--mount", &share]))
        .assert_error("unsupported", &["overlaps the sandbox's state directory "]);
    assert!(fs::read_dir(&state).unwrap().next().is_none());
    fs::remove_dir(&state).unwrap();
}

/// The OpenVMM that `provision` protects is the root's, which `start` runs, and not the one that
/// `NVX_OPENVMM` names.
#[test]
fn provision_refuses_a_share_of_the_roots_openvmm_whatever_the_variable_names() {
    let root = own_files_root();
    let host = share_host(&root, &format!("{{root/{OPENVMM}}}"));
    let before = root.snapshot();
    root.nvx_with(
        &own_files_provision(Some(&host)),
        &[("NVX_OPENVMM", "{root/single.txt}")],
    )
    .assert_error("unsupported", &["overlaps the sandbox's OpenVMM "]);
    assert_eq!(root.snapshot(), before);
}

/// On Linux, each start gives OpenVMM the control socket in the state directory, which it takes
/// only if its path is shorter than 108 bytes and holds no `,` or `=`: `provision` refuses a state
/// directory that would give it another, which every start would refuse, before it creates
/// anything, and provisions a sandbox in the longest one that OpenVMM takes, which starts.
#[cfg(unix)]
#[test]
fn provision_refuses_a_state_directory_whose_control_socket_openvmm_cannot_take() {
    let root = Root::new();
    // The state directory below the root whose `control.sock` is `bytes` long.
    let state = |bytes: usize| {
        let name = bytes
            .checked_sub(root.text().len() + "/".len() + "/control.sock".len())
            .expect("a short temporary directory is needed for the socket boundary");
        format!("{}/{}", root.text(), "s".repeat(name))
    };
    for state in [
        state(108),
        format!("{}/with,comma", root.text()),
        format!("{}/with=equals", root.text()),
    ] {
        let before = root.snapshot();
        let message = root
            .nvx(&provision(&state, &[]))
            .assert_error("unsupported", &[]);
        assert_eq!(
            message,
            format!(
                "the VM socket {state}/control.sock must be shorter than 108 bytes and hold no \
                 ',' or '='"
            )
        );
        assert_eq!(root.snapshot(), before, "{state}");
    }
    let state = state(107);
    root.nvx(&provision(&state, &[])).assert_silent_success();
    for operation in ["start", "stop", "deprovision"] {
        root.nvx(&sandbox::<&str>(operation, &state, &[]))
            .assert_silent_success();
    }
    assert!(!Path::new(&state).exists());
}

#[test]
fn start_refuses_recorded_shares_of_its_own_files() {
    in_parallel(&OWN_FILES, |(host, name)| {
        let root = own_files_root();
        root.nvx(&own_files_provision(None)).assert_silent_success();
        fs::create_dir(root.below("control/state/inside")).unwrap();
        let host = share_host(&root, host);
        let mut shared = child(&host, false);
        shared["file"] = json!(Path::new(&host).is_file());
        let mut config = json(&root.below("control/state/config.json"));
        config["export"] = json!({"binds": [bind(0, "/data", true)], "children": [shared]});
        config["export_pins"] = unpinned(&config["export"]);
        root.write("control/state/config.json", config.to_string());
        let before = root.snapshot();
        root.nvx(&sandbox::<&str>("start", "{root/control/state}", &[]))
            .assert_error("unsupported", &[&format!("overlaps the sandbox's {name} ")]);
        assert_eq!(root.snapshot(), before, "{host}");
        assert!(root.openvmm_records().is_empty(), "{host}");
    });
}

/// `start` resolves the recorded shares again, so a share that came to reach the sandbox's own
/// files through a link since `provision` is refused.
#[test]
fn start_refuses_a_share_that_came_to_reach_its_own_files() {
    let root = Root::new();
    root.write("external/config.json", "{}");
    root.nvx(&provision(
        "{root/state}",
        &["--mount", "/data,{root/external/config.json}"],
    ))
    .assert_silent_success();
    fs::remove_dir_all(root.below("external")).unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(root.below("state"), root.below("external"));
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(root.below("state"), root.below("external"));
    if let Err(error) = linked {
        // Windows creates one only with a privilege, or in Developer Mode.
        assert!(
            cfg!(windows) && error.raw_os_error() == Some(1314),
            "cannot create the link: {error}"
        );
        eprintln!("skipped: this host does not let the test create a symbolic link");
        return;
    }
    let before = root.snapshot();
    operate(&root, "start", "state", &[])
        .assert_error("unsupported", &["overlaps the sandbox's state directory "]);
    assert_eq!(root.snapshot(), before);
    assert!(root.openvmm_records().is_empty());
}

/// A start refuses a configuration that records a hypervisor that this host's operating system
/// cannot run, as a provision that did not check it recorded one, before it downloads or launches
/// anything, and deprovision removes the sandbox.
#[test]
fn start_refuses_a_recorded_hypervisor_that_this_host_cannot_run() {
    let root = Root::new();
    root.nvx(&provision("{root/state}", &[]))
        .assert_silent_success();
    let mut config = json(&root.below("state/config.json"));
    config["hypervisor"] = json!(FOREIGN_HYPERVISOR);
    root.write("state/config.json", config.to_string());
    let before = root.snapshot();
    operate(&root, "start", "state", &[])
        .assert_error("unsupported", &[FOREIGN_HYPERVISOR_REFUSAL]);
    assert_eq!(root.snapshot(), before);
    assert!(root.openvmm_records().is_empty());
    operate(&root, "deprovision", "state", &[]).assert_silent_success();
}

/// Shares beside the sandbox's own files, whose names only start as theirs do, are no shares of
/// them.
#[test]
fn shares_beside_its_own_files_provision_and_start() {
    let root = own_files_root();
    root.write("control/state2/data.txt", "data\n");
    root.write("images/distro.erofs.txt", "notes\n");
    let mut provision = own_files_provision(Some("{root/control/state2}"));
    provision
        .extend(["--mount", "/etc/notes.txt,{root/images/distro.erofs.txt}"].map(str::to_owned));
    root.nvx(&provision).assert_silent_success();
    for operation in ["start", "stop", "deprovision"] {
        root.nvx(&sandbox::<&str>(operation, "{root/control/state}", &[]))
            .assert_silent_success();
    }
}

/// A deprovision whose working directory is the sandbox's state directory removes it, as one from
/// any other directory does, whether `--state-dir` spells the state directory as `.` or in full:
/// on Windows, which keeps open the current directory of each process, it first moves its own out
/// of the state directory (microsoft/nvx#2447).
#[test]
fn deprovision_removes_the_state_directory_in_which_it_runs() {
    let root = Root::new();
    for state in [".", "{root/state}"] {
        root.nvx(&provision("{root/state}", &[]))
            .assert_silent_success();
        let arguments = sandbox("deprovision", &root.expand(state), &["--timeout", "5"]);
        let output = root
            .command(&arguments)
            .current_dir(root.below("state"))
            .output()
            .unwrap();
        Outcome::new(arguments, output).assert_silent_success();
        assert!(!root.below("state").exists(), "{state}");
    }
}

/// The lock files that Windows refuses to open: every lifecycle operation fails at once for one
/// that refuses access for good, and provision waits for a removed one, which a file system
/// without POSIX deletion keeps under its name until its last handle closes (microsoft/nvx#464).
#[cfg(windows)]
pub(crate) mod windows {
    use std::fs::{self, File};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileDispositionInfo, SetFileInformationByHandle,
    };

    use super::{PROVISIONED, assert_refused, operate, provision};
    use crate::harness::{Outcome, Root, entries};

    /// Creates the state directory `STATE` below the root, private to the current user and
    /// without a sandbox, as an interrupted deprovision leaves it, and returns the path of its
    /// lock file.
    fn unprovisioned(root: &Root, state: &str) -> PathBuf {
        let dir = root.below(state);
        nvx::host::vm::create_private_dir(&dir).unwrap();
        dir.join("sandbox.lock")
    }

    /// Sets or clears the read-only attribute of the file `path`.
    fn set_read_only(path: &Path, read_only: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(read_only);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// Deletes the file `path` as a file system without POSIX deletion deletes a file that other
    /// handles hold: its name stays, and opening it fails, until the last handle closes, of which
    /// the returned one is the last unless others hold the file.
    pub(crate) fn delete_pending(path: &Path) -> File {
        let file = fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)
            .unwrap();
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the handle is open, and the information is a FILE_DISPOSITION_INFO of its size.
        let set = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&raw const disposition).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        assert_ne!(set, 0, "{}", std::io::Error::last_os_error());
        file
    }

    #[test]
    fn operations_fail_at_once_for_a_lock_file_that_refuses_access_for_good() {
        let root = Root::new();
        // A read-only lock file, and a directory at its path, refuse an open for writing as a
        // removed lock file does, but for good.
        for (state, read_only) in [("read-only", true), ("directory", false)] {
            let lock = unprovisioned(&root, state);
            if read_only {
                fs::write(&lock, b"").unwrap();
                set_read_only(&lock, true);
            } else {
                fs::create_dir(&lock).unwrap();
            }
            let before = root.snapshot();
            let path = format!("{{root/{state}}}");
            // A provision that waited for the lock file would fail with `sandbox-busy` once its
            // timeout passed.
            let mut outcomes = vec![root.nvx(&provision(&path, &["--timeout", "5"]))];
            for operation in ["start", "exec", "stop", "deprovision"] {
                outcomes.push(operate(&root, operation, state, &[]));
            }
            let named = format!("{{root/{state}/sandbox.lock}}");
            let fragments = ["cannot lock", named.as_str(), "(os error 5)"];
            for outcome in &outcomes {
                assert_refused(&root, outcome, "io", &fragments);
            }
            assert_eq!(root.snapshot(), before, "{state}");
            if read_only {
                set_read_only(&lock, false);
            }
        }
    }

    #[test]
    fn provision_waits_for_a_removed_lock_file_that_a_handle_keeps() {
        let root = Root::new();
        let lock = unprovisioned(&root, "state");
        fs::write(&lock, b"").unwrap();
        let pending = delete_pending(&lock);
        let arguments: Vec<String> = provision("{root/state}", &["--timeout", "30"])
            .iter()
            .map(|argument| root.expand(argument))
            .collect();
        let mut child = root
            .command(&arguments)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(500));
        if child.try_wait().unwrap().is_some() {
            let outcome = Outcome::new(arguments, child.wait_with_output().unwrap());
            panic!(
                "provision did not wait for the removed lock file: {}",
                outcome.describe()
            );
        }
        drop(pending);
        let outcome = Outcome::new(arguments, child.wait_with_output().unwrap());
        outcome.assert_silent_success();
        assert_eq!(entries(&root.below("state")), PROVISIONED);
        operate(&root, "deprovision", "state", &[]).assert_silent_success();
    }
}
