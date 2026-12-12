//! The checks that `nvx sandbox`, `nvx run`, and `nvx snapshot capture` make of their options and
//! inputs before anything changes: each refusal exits with status 1, names what it refuses, leaves
//! the root as it was, with no state directory or snapshot store, and launches no OpenVMM.

use crate::harness::{
    Content, FOREIGN_HYPERVISOR, FOREIGN_HYPERVISOR_REFUSAL, Hosts, LAYER, Outcome, Root, SCRATCH,
    UNRESOLVABLE, UNRESOLVABLE_QUOTED, UUID, in_parallel,
};
use crate::lifecycle::{provision, sandbox};

/// An environment file of one entry.
const ENVIRONMENT: Content = Content::Text(r#"["A=1"]"#);
/// An egress policy file with an allowed range, an exclusion, a port, and a denied protocol.
const POLICY: Content = Content::Text(
    r#"{"allow": [{"cidr": "192.0.2.0/24", "except": ["192.0.2.128/25"]}, {"cidr": "2001:db8::/32", "protocol": "tcp", "port": 443}], "deny": [{"cidr": "198.51.100.0/24", "protocol": "udp"}]}"#,
);
/// An egress policy file whose rule names a port without a protocol.
const INVALID_POLICY: Content = Content::Text(r#"{"allow": [{"cidr": "10.0.0.0/8", "port": 0}]}"#);
/// The distro manifest of the distro layer of a root, beside it.
const MANIFEST: &str = "distro.erofs.manifest.json";
/// A manifest of the distro layer of a root that lists systemd.
const SYSTEMD_MANIFEST: Content = Content::Text(
    r#"{"format": 1, "artifact": "distro.erofs", "artifact_sha256": "8a475efd5fd711d481a9a19de6d12b88dff0cd81cb8135ffcd5b65b062c7bf04", "packages": [{"name": "busybox", "version": "1"}, {"name": "systemd", "version": "1"}]}"#,
);
/// A manifest that names another layer than the distro layer of a root.
const MISMATCHED_MANIFEST: Content = Content::Text(
    r#"{"format": 1, "artifact": "other.erofs", "artifact_sha256": "8a475efd5fd711d481a9a19de6d12b88dff0cd81cb8135ffcd5b65b062c7bf04", "packages": []}"#,
);
/// A manifest of the distro layer of a root without its packages.
const PACKAGELESS_MANIFEST: Content = Content::Text(
    r#"{"format": 1, "artifact": "distro.erofs", "artifact_sha256": "8a475efd5fd711d481a9a19de6d12b88dff0cd81cb8135ffcd5b65b062c7bf04"}"#,
);
/// The refusal of the root's distro layer as its own scratch image.
const SAME_FILE: &str = "ext4 scratch image {root/distro.erofs} is the same file as the distro \
                         EROFS layer {root/distro.erofs}; a sandbox needs a scratch image of its \
                         own";

/// A command line that fails a check before it changes anything.
struct Refusal {
    /// The name of the case.
    name: &'static str,
    /// The hosts that refuse it.
    hosts: Hosts,
    /// The files that the case writes below the root first, with their contents.
    files: Vec<(&'static str, Content)>,
    /// The files that the case removes from the root first.
    removed: Vec<&'static str>,
    /// The environment variables that the case sets, with placeholders.
    environment: Vec<(&'static str, &'static str)>,
    /// The arguments after `--root ROOT`, with placeholders.
    arguments: Vec<String>,
    /// The code of the error.
    code: &'static str,
    /// What the error names, with placeholders.
    fragments: Vec<&'static str>,
}

/// Returns the refusal `name` of `arguments`, whose error has the code `code` and names each of
/// `fragments`.
fn refusal<S: ToString>(
    name: &'static str,
    code: &'static str,
    arguments: impl IntoIterator<Item = S>,
    fragments: &[&'static str],
) -> Refusal {
    Refusal {
        name,
        code,
        hosts: Hosts::Every,
        files: Vec::new(),
        removed: Vec::new(),
        environment: Vec::new(),
        arguments: arguments
            .into_iter()
            .map(|argument| argument.to_string())
            .collect(),
        fragments: fragments.to_vec(),
    }
}

impl Refusal {
    /// Returns the case with the file `relative` written first, with `content`.
    fn with_file(mut self, relative: &'static str, content: Content) -> Self {
        self.files.push((relative, content));
        self
    }

    /// Returns the case with the file `relative` removed first.
    fn without(mut self, relative: &'static str) -> Self {
        self.removed.push(relative);
        self
    }

    /// Returns the case with the variable `name` set to `value`.
    fn with_variable(mut self, name: &'static str, value: &'static str) -> Self {
        self.environment.push((name, value));
        self
    }

    /// Returns the case for `hosts` alone.
    fn on(mut self, hosts: Hosts) -> Self {
        self.hosts = hosts;
        self
    }
}

/// Returns `nvx sandbox run` of the distro layer and scratch image of the root with `options`.
fn sandbox_run(options: &[&str]) -> Vec<String> {
    ["sandbox", "run", "--layer", LAYER, "--scratch", SCRATCH]
        .iter()
        .chain(options)
        .map(|argument| (*argument).to_owned())
        .collect()
}

/// Returns `nvx run OPTIONS --dry-run`.
fn run_dry(options: &[&str]) -> Vec<String> {
    ["run"]
        .iter()
        .chain(options)
        .chain(&["--dry-run"])
        .map(|argument| (*argument).to_owned())
        .collect()
}

/// Returns the `--mount` options of `count` shares of the root's `share` directory at
/// `/share/00` onwards.
fn shares(count: usize) -> Vec<String> {
    (0..count)
        .flat_map(|index| {
            [
                "--mount".to_owned(),
                format!("/share/{index:02},{{root/share}}"),
            ]
        })
        .collect()
}

/// Returns the refusals of `nvx sandbox`.
fn sandbox_refusals() -> Vec<Refusal> {
    let network_outside =
        &["network policy options are only valid for sandbox run or provision"][..];
    let exec_options = &["managed execution options", "sandbox run or exec"][..];
    // A user part that alone overflows the 1024 bytes of the sandbox's kernel command line.
    let over_budget = format!("k={}", "v".repeat(1100));
    // A distro layer whose extension makes OpenVMM open it with its VMDK backend, not raw.
    let vmdk_layer = format!("distro,{{root/distro.vmdk}},{UUID}");
    vec![
        refusal(
            "dry run outside run",
            "unsupported",
            ["sandbox", "provision", "--dry-run"],
            &["--dry-run", "sandbox run"],
        ),
        // A supervisor supervises the workload of a run, which a dry run never runs, on Linux
        // alone, before the run opens anything that could take the number of its descriptors.
        refusal(
            "status descriptor outside run",
            "unsupported",
            ["sandbox", "exec", "--json-status-fd", "3"],
            &["--json-status-fd is only valid for sandbox run"],
        ),
        refusal(
            "block descriptor of a dry run",
            "unsupported",
            sandbox_run(&["--dry-run", "--block-fd", "3"]),
            &["--block-fd is not valid for a dry run"],
        ),
        refusal(
            "supervision on Windows",
            "unsupported",
            sandbox_run(&["--block-fd", "3"]),
            &["--block-fd requires a Linux host"],
        )
        .on(Hosts::Windows),
        refusal(
            "one descriptor for status and block",
            "unsupported",
            sandbox_run(&["--json-status-fd", "5", "--block-fd", "5"]),
            &["--json-status-fd and --block-fd must name different descriptors"],
        )
        .on(Hosts::Posix),
        refusal(
            "status descriptor not open",
            "unsupported",
            sandbox_run(&["--json-status-fd", "2147483647"]),
            &["--json-status-fd 2147483647 is not a descriptor open for writing"],
        )
        .on(Hosts::Posix),
        refusal(
            "block descriptor not open",
            "unsupported",
            sandbox_run(&["--block-fd", "2147483647"]),
            &["--block-fd 2147483647 is not a descriptor open for reading"],
        )
        .on(Hosts::Posix),
        refusal(
            "environment and environment file",
            "unsupported",
            [
                "sandbox",
                "exec",
                "--environment",
                "A=1",
                "--environment-file",
                "{root/env.json}",
            ],
            &["--environment", "--environment-file"],
        )
        .with_file("env.json", ENVIRONMENT),
        refusal(
            "cwd outside run or exec",
            "unsupported",
            ["sandbox", "deprovision", "--cwd", "/"],
            exec_options,
        ),
        refusal(
            "environment outside run or exec",
            "unsupported",
            ["sandbox", "start", "--environment", "A=1"],
            exec_options,
        ),
        refusal(
            "environment file outside run or exec",
            "unsupported",
            [
                "sandbox",
                "provision",
                "--environment-file",
                "{root/env.json}",
            ],
            exec_options,
        )
        .with_file("env.json", ENVIRONMENT),
        refusal(
            "inherited environment outside run or exec",
            "unsupported",
            ["sandbox", "stop", "--inherit-default-environment"],
            exec_options,
        ),
        // A run checks the execution of its workload, as exec does, before it launches anything.
        refusal(
            "isolation outside run or exec",
            "unsupported",
            ["sandbox", "provision", "--isolate"],
            exec_options,
        ),
        refusal(
            "resource limits outside run or exec",
            "unsupported",
            [
                "sandbox",
                "provision",
                "--memory-max",
                "33554432",
                "--pids-max",
                "8",
            ],
            exec_options,
        ),
        refusal(
            "relative working directory of run",
            "unsupported",
            sandbox_run(&["--cwd", "tmp"]),
            &["working directory", "absolute"],
        ),
        refusal(
            "environment entry without name of run",
            "unsupported",
            sandbox_run(&["--environment", "=x"]),
            &["KEY=VALUE"],
        ),
        refusal(
            "environment file too large",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["environment file", "1048576"],
        )
        .with_file("env.json", Content::Padded("", 1_048_577)),
        // A file at the limit is read, and the exec then fails for its missing state directory.
        refusal(
            "environment file at the limit",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["--state-dir"],
        )
        .with_file("env.json", Content::Padded(r#"["A=1"]"#, 1_048_576)),
        refusal(
            "environment file missing",
            "unsupported",
            [
                "sandbox",
                "exec",
                "--environment-file",
                "{root/missing.json}",
            ],
            &["environment", "{root/missing.json:?}"],
        ),
        refusal(
            "environment file directory",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/share}"],
            &["environment", "{root/share:?}"],
        ),
        refusal(
            "environment file not UTF-8",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["environment", "{root/env.json:?}"],
        )
        .with_file("env.json", Content::Bytes(b"[\"\xff\"]")),
        refusal(
            "environment file not JSON",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["environment", "{root/env.json:?}"],
        )
        .with_file("env.json", Content::Text(r#"["A=1""#)),
        refusal(
            "environment file object",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["environment", "{root/env.json:?}", "expected a sequence"],
        )
        .with_file("env.json", Content::Text(r#"{"A": "1"}"#)),
        refusal(
            "environment file non-string",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["environment", "{root/env.json:?}", "expected a string"],
        )
        .with_file("env.json", Content::Text(r#"["A=1", 2]"#)),
        refusal(
            "environment file entry without equals",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["KEY=VALUE"],
        )
        .with_file("env.json", Content::Text(r#"["A"]"#)),
        refusal(
            "environment file entry with NUL",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["KEY=VALUE"],
        )
        .with_file("env.json", Content::Text(r#"["A=\u0000"]"#)),
        refusal(
            "environment file duplicate entry",
            "unsupported",
            ["sandbox", "exec", "--environment-file", "{root/env.json}"],
            &["duplicate key: A"],
        )
        .with_file("env.json", Content::Text(r#"["A=1", "A=2"]"#)),
        refusal(
            "environment entry without name",
            "unsupported",
            ["sandbox", "exec", "--environment", "=x"],
            &["KEY=VALUE"],
        ),
        // A name with a space is an entry all the same.
        refusal(
            "environment entry with space",
            "unsupported",
            ["sandbox", "exec", "--environment", "A B=x"],
            &["--state-dir"],
        ),
        refusal(
            "network outside run",
            "unsupported",
            ["sandbox", "start", "--net", "10.0.0.2/24"],
            network_outside,
        ),
        refusal(
            "egress rule outside run",
            "unsupported",
            ["sandbox", "exec", "--network-egress-allow", "10.0.0.0/8"],
            network_outside,
        ),
        refusal(
            "forward outside run",
            "unsupported",
            ["sandbox", "stop", "--host-loopback-forward", "80"],
            network_outside,
        ),
        refusal(
            "policy file outside run",
            "unsupported",
            [
                "sandbox",
                "deprovision",
                "--network-egress-policy-file",
                "{root/policy.json}",
            ],
            network_outside,
        ),
        refusal(
            "systemd entrypoint of run",
            "unsupported",
            sandbox_run(&["--entrypoint", "/usr/lib/systemd/systemd"]),
            &["systemd entrypoints"],
        ),
        refusal(
            "systemd entrypoint of exec",
            "unsupported",
            ["sandbox", "exec", "--entrypoint", "/lib/systemd/systemd"],
            &["systemd entrypoints"],
        ),
        refusal(
            "outcome report outside run",
            "unsupported",
            [
                "sandbox",
                "provision",
                "--outcome-report",
                "{root/reports/exec.json}",
            ],
            &["--outcome-report", "run", "exec"],
        ),
        refusal(
            "deny without mount",
            "unsupported",
            ["sandbox", "run", "--mount-deny", "{root/share/hidden}"],
            &["--mount-deny requires --mount"],
        ),
        refusal(
            "allow without mount",
            "unsupported",
            ["sandbox", "run", "--mount-allow", "{root/share/hidden}"],
            &["--mount-allow requires --mount"],
        ),
        refusal(
            "write without mount",
            "unsupported",
            ["sandbox", "run", "--mount-write", "{root/share/writable}"],
            &["--mount-write requires --mount"],
        ),
        refusal(
            "owner without mount",
            "unsupported",
            ["sandbox", "run", "--mount-owner", "vmm"],
            &["--mount-owner requires --mount"],
        ),
        refusal(
            "mount outside run",
            "unsupported",
            ["sandbox", "start", "--mount", "/data,{root/share}"],
            &["--mount", "run or provision"],
        ),
        refusal(
            "net without profile",
            "unsupported",
            sandbox_run(&["--net", "10.0.0.2/24"]),
            &["--net", "--network-profile"],
        ),
        refusal(
            "profile without net",
            "unsupported",
            sandbox_run(&["--network-profile", "portable"]),
            &["--net", "--network-profile"],
        ),
        refusal(
            "run without layers",
            "unsupported",
            ["sandbox", "run"],
            &["sandbox run", "--layer", "--scratch"],
        ),
        refusal(
            "provision without scratch",
            "unsupported",
            ["sandbox", "provision", "--layer", LAYER],
            &["sandbox provision", "--layer", "--scratch"],
        ),
        refusal(
            "run without layer",
            "unsupported",
            ["sandbox", "run", "--scratch", SCRATCH],
            &["sandbox run", "--layer", "--scratch"],
        ),
        refusal(
            "explicit scratch upper without scratch",
            "unsupported",
            ["sandbox", "run", "--layer", LAYER, "--upper", "scratch"],
            &["sandbox run", "--layer", "--scratch"],
        ),
        // An upper in RAM has no scratch image, and needs the distro layer alone.
        refusal(
            "RAM upper with scratch",
            "unsupported",
            sandbox_run(&["--upper", "ram"]),
            &["--upper ram", "--scratch", "mutually exclusive"],
        ),
        refusal(
            "RAM upper without layer",
            "unsupported",
            ["sandbox", "provision", "--upper", "ram"],
            &["sandbox provision requires --layer"],
        ),
        refusal(
            "upper outside run",
            "unsupported",
            ["sandbox", "start", "--upper", "ram"],
            &["--upper", "run or provision"],
        ),
        // A provisioned sandbox starts on the CPU profile that its provision recorded.
        refusal(
            "CPU profile outside run",
            "unsupported",
            [
                "sandbox",
                "start",
                "--state-dir",
                "{root/state}",
                "--cpu-profile",
                "host",
            ],
            &["--cpu-profile", "run or provision"],
        ),
        // A provisioned sandbox starts with the processors that its provision recorded.
        refusal(
            "processors outside run",
            "unsupported",
            [
                "sandbox",
                "start",
                "--state-dir",
                "{root/state}",
                "--processors",
                "4",
            ],
            &["--processors", "run or provision"],
        ),
        refusal(
            "policy file with rules",
            "unsupported",
            sandbox_run(&[
                "--network-egress",
                "allow",
                "--network-egress-policy-file",
                "{root/policy.json}",
                "--network-egress-deny",
                "10.0.0.0/8",
            ]),
            &["--network-egress-policy-file", "--network-egress-deny"],
        ),
        refusal(
            "policy file without egress",
            "unsupported",
            sandbox_run(&["--network-egress-policy-file", "{root/policy.json}"]),
            &[
                "--network-egress is required",
                "--network-egress-policy-file",
            ],
        ),
        refusal(
            "policy file missing",
            "io",
            sandbox_run(&[
                "--network-egress",
                "deny",
                "--network-egress-policy-file",
                "{root/missing.json}",
            ]),
            &["egress policy file", "{root/missing.json}"],
        ),
        refusal(
            "policy file invalid",
            "unsupported",
            sandbox_run(&[
                "--network-egress",
                "deny",
                "--network-egress-policy-file",
                "{root/policy.json}",
            ]),
            &["allow[0].port"],
        )
        .with_file("policy.json", INVALID_POLICY),
        refusal(
            "provision without state directory",
            "unsupported",
            [
                "sandbox",
                "provision",
                "--layer",
                LAYER,
                "--scratch",
                SCRATCH,
            ],
            &["sandbox provision requires --state-dir"],
        ),
        refusal(
            "start without state directory",
            "unsupported",
            ["sandbox", "start"],
            &["sandbox start requires --state-dir"],
        ),
        refusal(
            "exec without state directory",
            "unsupported",
            ["sandbox", "exec"],
            &["sandbox exec requires --state-dir"],
        ),
        refusal(
            "stop without state directory",
            "unsupported",
            ["sandbox", "stop"],
            &["sandbox stop requires --state-dir"],
        ),
        refusal(
            "deprovision without state directory",
            "unsupported",
            ["sandbox", "deprovision"],
            &["sandbox deprovision requires --state-dir"],
        ),
        refusal(
            "run with state directory",
            "unsupported",
            sandbox_run(&["--state-dir", "{root/state}"]),
            &["--state-dir"],
        ),
        refusal(
            "missing layer",
            "unavailable",
            [
                "sandbox",
                "run",
                "--layer",
                "distro,{root/missing.erofs},11111111-1111-1111-1111-111111111111",
                "--scratch",
                SCRATCH,
            ],
            &["distro", "{root/missing.erofs}"],
        ),
        refusal(
            "duplicate layer",
            "unsupported",
            [
                "sandbox",
                "run",
                "--layer",
                LAYER,
                "--layer",
                LAYER,
                "--scratch",
                SCRATCH,
            ],
            &["duplicate", "distro"],
        ),
        refusal(
            "missing scratch",
            "unavailable",
            [
                "sandbox",
                "run",
                "--layer",
                LAYER,
                "--scratch",
                "{root/missing.ext4}",
            ],
            &["scratch", "{root/missing.ext4}"],
        ),
        // OpenVMM would attach the one file as both the read-only layer and the writable scratch.
        refusal(
            "scratch that is the distro layer",
            "unsupported",
            [
                "sandbox",
                "run",
                "--layer",
                LAYER,
                "--scratch",
                "{root/distro.erofs}",
            ],
            &[SAME_FILE],
        ),
        refusal(
            "provision of a scratch that is the distro layer",
            "unsupported",
            [
                "sandbox",
                "provision",
                "--state-dir",
                "{root/state}",
                "--layer",
                LAYER,
                "--scratch",
                "{root/distro.erofs}",
            ],
            &[SAME_FILE],
        ),
        refusal(
            "relative entrypoint",
            "unsupported",
            sandbox_run(&["--entrypoint", "bin/sh"]),
            &["entrypoint", "absolute"],
        ),
        refusal(
            "invalid hostname",
            "unsupported",
            sandbox_run(&["--hostname", "bad host"]),
            &["hostname", "RFC 1123"],
        ),
        // A provision checks the arguments, though a run executes them over NVXC, where they may
        // hold whitespace.
        refusal(
            "argument with space",
            "unsupported",
            provision("{root/state}", &["--arg", "a b"]),
            &["arguments", "whitespace"],
        ),
        refusal(
            "relative mount target",
            "unsupported",
            sandbox_run(&["--mount", "data,{root/share}"]),
            &["mount target", "\"data\""],
        ),
        // A `"` in a target that reached the kernel command line would hide the virtio-mmio
        // devices that OpenVMM appends after it from the guest's kernel.
        refusal(
            "quoted mount target of an aggregate",
            "unsupported",
            sandbox_run(&[
                "--mount",
                "/data\"x,{root/share}",
                "--mount",
                "/logs,{root/share2}",
            ]),
            &["mount target", "\"/data\\\"x\"", "quotes"],
        ),
        refusal(
            "quoted mount target of one share",
            "unsupported",
            sandbox_run(&["--mount", "/data\"x,{root/share}"]),
            &["mount target", "\"/data\\\"x\"", "quotes"],
        ),
        refusal(
            "missing mount host",
            "unsupported",
            sandbox_run(&["--mount", "/data,{root/missing}"]),
            &["mount host path", "{root/missing}"],
        ),
        refusal(
            "invalid mount mode",
            "unsupported",
            sandbox_run(&["--mount", "/data,{root/share},rx"]),
            &["--mount mode", "\"rx\""],
        ),
        refusal(
            "deny outside share",
            "unsupported",
            sandbox_run(&[
                "--mount",
                "/data,{root/share}",
                "--mount-deny",
                "{root/share2}",
            ]),
            &["--mount-deny {root/share2}", "--mount /data"],
        ),
        refusal(
            "allow outside denied path",
            "unsupported",
            sandbox_run(&[
                "--mount",
                "/data,{root/share}",
                "--mount-allow",
                "{root/share/hidden/shown}",
            ]),
            &["--mount-allow", "--mount-deny"],
        ),
        refusal(
            "write in read-only share",
            "unsupported",
            sandbox_run(&[
                "--mount",
                "/data,{root/share},ro",
                "--mount-write",
                "{root/share/writable}",
            ]),
            &["--mount-write", "--mount /data", "read-only"],
        ),
        refusal(
            "reserved command-line token",
            "unsupported",
            sandbox_run(&["--cmdline", "nvx_sandbox=0"]),
            &["nvx_sandbox"],
        ),
        // A provision refuses what every start of the sandbox that it would record refuses, as a
        // run of the same options refuses it, before it creates the state directory.
        refusal(
            "reserved command-line token at provision",
            "unsupported",
            provision("{root/state}", &["--cmdline", "nvx_sandbox=0"]),
            &["nvx_sandbox", "sandbox profile"],
        ),
        refusal(
            "mount command-line token at provision",
            "unsupported",
            provision("{root/state}", &["--cmdline", "virtfs_tag=microvm"]),
            &["virtfs_tag"],
        ),
        refusal(
            "standalone -- at provision",
            "unsupported",
            provision("{root/state}", &["--cmdline", "quiet -- debug"]),
            &["hides the tokens that OpenVMM appends"],
        ),
        refusal(
            "unclosed quote at provision",
            "unsupported",
            provision("{root/state}", &["--cmdline", "quiet \"debug"]),
            &["hides the tokens that OpenVMM appends"],
        ),
        refusal(
            "double quotes at provision",
            "unsupported",
            provision("{root/state}", &["--cmdline", "a=\"b c\""]),
            &["double quotes"],
        ),
        refusal(
            "command line over budget at provision",
            "unsupported",
            provision("{root/state}", &["--cmdline", &over_budget]),
            &["kernel command line", "1024-byte"],
        ),
        refusal(
            "VMDK distro layer at provision",
            "unsupported",
            sandbox(
                "provision",
                "{root/state}",
                &["--layer", vmdk_layer.as_str(), "--scratch", SCRATCH],
            ),
            &[".vmdk", "raw images", "{root/distro.vmdk}"],
        )
        .with_file("distro.vmdk", Content::Text("distro\n")),
        refusal(
            "VMDK scratch image at provision",
            "unsupported",
            sandbox(
                "provision",
                "{root/state}",
                &["--layer", LAYER, "--scratch", "{root/scratch.vmdk}"],
            ),
            &[".vmdk", "raw images", "{root/scratch.vmdk}"],
        )
        .with_file("scratch.vmdk", Content::Text("scratch\n")),
        refusal(
            "systemd distro image",
            "unsupported",
            sandbox_run(&[]),
            &["systemd images"],
        )
        .with_file(MANIFEST, SYSTEMD_MANIFEST),
        refusal(
            "mismatched distro manifest",
            "unsupported",
            sandbox_run(&[]),
            &["distro manifest", "artifact"],
        )
        .with_file(MANIFEST, MISMATCHED_MANIFEST),
        refusal(
            "invalid distro manifest",
            "unsupported",
            sandbox_run(&[]),
            &["distro manifest"],
        )
        .with_file(MANIFEST, Content::Text("{")),
        refusal(
            "distro manifest without packages",
            "unsupported",
            sandbox_run(&[]),
            &["distro manifest", "package"],
        )
        .with_file(MANIFEST, PACKAGELESS_MANIFEST),
        refusal(
            "caller-owned share on Windows",
            "unsupported",
            sandbox_run(&["--mount", "/data,{root/share}", "--mount-owner", "caller"]),
            &["--mount-owner caller", "Linux"],
        )
        .on(Hosts::Windows),
        // Caller ownership squashes guest root to the owner of a share, so it refuses one that
        // root owns, as `/` is whoever runs the tests.
        refusal(
            "caller owner of a root-owned share",
            "unsupported",
            sandbox_run(&["--mount", "/data,/", "--mount-owner", "caller"]),
            &["--mount-owner caller", "UID 0 or GID 0"],
        )
        .on(Hosts::Posix),
        refusal(
            "caller owner of a root-owned share at provision",
            "unsupported",
            provision(
                "{root/state}",
                &["--mount", "/data,/", "--mount-owner", "caller"],
            ),
            &["--mount-owner caller", "UID 0 or GID 0"],
        )
        .on(Hosts::Posix),
        refusal(
            "network options without --net",
            "unsupported",
            sandbox_run(&["--host-loopback-forward", "8080"]),
            &["network policy options require --net"],
        ),
        // OpenVMM exits at once on a hypervisor that this host's operating system cannot run, so
        // every start of a sandbox of one would fail, and a run would launch OpenVMM for nothing.
        refusal(
            "hypervisor that this host cannot run, at provision",
            "unsupported",
            provision("{root/state}", &["--hypervisor", FOREIGN_HYPERVISOR]),
            &[FOREIGN_HYPERVISOR_REFUSAL],
        ),
        refusal(
            "MSHV at provision on Windows",
            "unsupported",
            provision("{root/state}", &["--hypervisor", "mshv"]),
            &["hypervisor mshv is not supported on windows"],
        )
        .on(Hosts::Windows),
        refusal(
            "hypervisor that this host cannot run",
            "unsupported",
            sandbox_run(&["--hypervisor", FOREIGN_HYPERVISOR]),
            &[FOREIGN_HYPERVISOR_REFUSAL],
        ),
        refusal(
            "hypervisor that this host cannot run, at a dry run",
            "unsupported",
            sandbox_run(&["--hypervisor", FOREIGN_HYPERVISOR, "--dry-run"]),
            &[FOREIGN_HYPERVISOR_REFUSAL],
        ),
        refusal(
            "missing OpenVMM",
            "artifact-missing",
            sandbox_run(&[]),
            &["OpenVMM", "{root/openvmm/target/release/openvmm{exe}}"],
        )
        .without(crate::harness::OPENVMM),
        refusal(
            "missing kernel",
            "artifact-missing",
            sandbox_run(&[]),
            &["kernel", "{root/build/vmlinux}"],
        )
        .without("build/vmlinux"),
        refusal(
            "missing initramfs",
            "artifact-missing",
            sandbox_run(&[]),
            &["initramfs", "{root/build/initramfs.cpio.gz}"],
        )
        .without("build/initramfs.cpio.gz"),
    ]
}

/// Returns the refusals of `nvx run`.
fn run_refusals() -> Vec<Refusal> {
    let targets = "each target must be an absolute non-root path";
    let budget = &["--mount", "--cmdline", "1024"][..];
    let no_share_budget = &["--cmdline exceeds the 1024-byte budget"][..];
    let overflow = crate::openvmm::two_share_command_line_room() + 1;
    let two_shares = |cmdline: &str| {
        run_dry(&[
            "--mount",
            "/a,{root/share}",
            "--mount",
            "/b,{root/share2},rw",
            "--cmdline",
            cmdline,
        ])
    };
    let mut many = vec!["run".to_owned()];
    many.extend(shares(42));
    many.push("--dry-run".to_owned());
    vec![
        refusal(
            "run: net without profile",
            "unsupported",
            run_dry(&["--net", "10.0.0.2/24"]),
            &["--net", "--network-profile"],
        ),
        refusal(
            "run: profile without net",
            "unsupported",
            run_dry(&["--network-profile", "portable"]),
            &["--net", "--network-profile"],
        ),
        // A restored NIC keeps the addressing that its snapshot saved.
        refusal(
            "run: net of a restore",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--net",
                "10.0.0.2/24",
                "--network-profile",
                "portable",
            ],
            &["--net is not accepted for restore"],
        ),
        refusal(
            "run: net without profile of a restore",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--net",
                "10.0.0.2/24",
            ],
            &["--net is not accepted for restore"],
        ),
        // A cold boot takes none of the options of a restore.
        refusal(
            "run: store without snapshot",
            "unsupported",
            run_dry(&["--store-dir", "{root/store}"]),
            &["--store-dir requires --restore-snapshot"],
        ),
        refusal(
            "run: restore inputs without snapshot",
            "unsupported",
            run_dry(&["--layer", LAYER, "--upper", "ram"]),
            &["--layer requires --restore-snapshot"],
        ),
        refusal(
            "run: state directory without snapshot",
            "unsupported",
            run_dry(&["--state-dir", "{root/state}"]),
            &["--state-dir requires --restore-snapshot"],
        ),
        refusal(
            "run: Ubuntu guest of a restore",
            "unsupported",
            run_dry(&["--guest", "ubuntu", "--restore-snapshot", "{root/snapshot}"]),
            &["--guest", "restore"],
        ),
        refusal(
            "run: Azure Linux guest of a restore",
            "unsupported",
            run_dry(&[
                "--restore-snapshot",
                "{root/snapshot}",
                "--guest",
                "azurelinux",
            ]),
            &["--guest", "restore"],
        ),
        // A restore names a snapshot of a store, and no longer a raw OpenVMM snapshot, which it
        // refuses before it reads anything.
        refusal(
            "run: raw snapshot without a store",
            "unsupported",
            ["run", "--restore-snapshot", "{root/snapshot}"],
            &[
                "--restore-snapshot requires --store-dir",
                "no longer a raw OpenVMM snapshot",
            ],
        )
        .with_file("snapshot/manifest.bin", Content::Bytes(&[1 << 3])),
        refusal(
            "run: raw snapshot in place of a name",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "{root/snapshot}",
                "--store-dir",
                "{root}",
            ],
            &["is not a snapshot name", "no longer a raw OpenVMM snapshot"],
        )
        .with_file("snapshot/manifest.bin", Content::Bytes(&[1 << 3])),
        refusal(
            "run: restore from a missing store",
            "not-found",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/missing}",
                "--state-dir",
                "{root/state}",
            ],
            &["{root/missing}"],
        ),
        // A store or state directory that the host cannot resolve fails with the I/O error of its
        // resolution, which names it.
        refusal(
            "run: restore from a store that cannot be resolved",
            "io",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                UNRESOLVABLE,
                "--state-dir",
                "{root/state}",
            ],
            &[UNRESOLVABLE_QUOTED],
        ),
        refusal(
            "run: restore into a state directory that cannot be resolved",
            "io",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--state-dir",
                UNRESOLVABLE,
            ],
            &[UNRESOLVABLE_QUOTED],
        ),
        // The restore's sandbox needs a directory that the run creates, outside the store, and
        // removes once it ends.
        refusal(
            "run: restore without a state directory",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
            ],
            &["--restore-snapshot requires --state-dir"],
        ),
        // An empty path names the working directory, which the run would provision and remove.
        refusal(
            "run: restore into an empty state directory path",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--state-dir=",
            ],
            &["--restore-snapshot requires --state-dir"],
        ),
        refusal(
            "run: restore into an existing state directory",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--state-dir",
                "{root}",
            ],
            &["--state-dir {root} exists"],
        ),
        refusal(
            "run: restore into the store",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--state-dir",
                "{root/store/run}",
            ],
            &["state directory must be outside the snapshot store"],
        ),
        // The restore's workload is an exec request, which the run checks as `snapshot restore`
        // does, before it opens the store or provisions anything.
        refusal(
            "run: restore of a relative entrypoint",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/missing}",
                "--state-dir",
                "{root/state}",
                "--entrypoint",
                "echo",
            ],
            &["managed exec entrypoint must be absolute"],
        ),
        // The snapshot and the restore's own sandbox fix what a cold boot sets, and a restore
        // provisions a sandbox, which no dry run shows.
        refusal(
            "run: dry run of a restore",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--dry-run",
            ],
            &["--dry-run is not accepted for restore"],
        ),
        refusal(
            "run: share of a restore",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--mount",
                "/data,{root/share}",
            ],
            &["--mount is not accepted for restore"],
        ),
        refusal(
            "run: command line of a restore",
            "unsupported",
            [
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
                "--cmdline",
                "quiet",
            ],
            &["--cmdline is not accepted for restore"],
        ),
        refusal(
            "run: processors of a restore",
            "unsupported",
            [
                "run",
                "--processors",
                "2",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "{root/store}",
            ],
            &["--processors is not accepted for restore"],
        ),
        refusal(
            "run: policy file with allow rules",
            "unsupported",
            run_dry(&[
                "--network-egress",
                "deny",
                "--network-egress-policy-file",
                "{root/policy.json}",
                "--network-egress-allow",
                "10.0.0.0/8",
            ]),
            &["--network-egress-policy-file", "--network-egress-allow"],
        )
        .with_file("policy.json", POLICY),
        refusal(
            "run: policy file with deny rules",
            "unsupported",
            run_dry(&[
                "--network-egress-deny",
                "10.0.0.0/8",
                "--network-egress-policy-file",
                "{root/policy.json}",
            ]),
            &["--network-egress-policy-file", "--network-egress-deny"],
        )
        .with_file("policy.json", POLICY),
        refusal(
            "run: policy file without egress",
            "unsupported",
            run_dry(&["--network-egress-policy-file", "{root/policy.json}"]),
            &[
                "--network-egress is required",
                "--network-egress-policy-file",
            ],
        )
        .with_file("policy.json", POLICY),
        // The refusal names the file as it was given, without normalizing its path.
        refusal(
            "run: policy file missing",
            "io",
            run_dry(&[
                "--network-egress",
                "deny",
                "--network-egress-policy-file",
                "{root/./missing.json}",
            ]),
            &["egress policy file", "{root/./missing.json}"],
        ),
        refusal(
            "run: policy file directory",
            "io",
            run_dry(&[
                "--network-egress",
                "deny",
                "--network-egress-policy-file",
                "{root/share}",
            ]),
            &["egress policy file", "{root/share}"],
        ),
        refusal(
            "run: policy file invalid",
            "unsupported",
            run_dry(&[
                "--network-egress",
                "allow",
                "--network-egress-policy-file",
                "policy.json",
            ]),
            &["allow[0].port"],
        )
        .with_file("policy.json", INVALID_POLICY),
        refusal(
            "run: policy file not JSON",
            "unsupported",
            run_dry(&[
                "--network-egress",
                "allow",
                "--network-egress-policy-file",
                "policy.json",
            ]),
            &["egress policy file", "policy.json"],
        )
        .with_file("policy.json", Content::Text("{")),
        refusal(
            "run: policy errors before missing artifacts",
            "unsupported",
            run_dry(&["--network-egress-policy-file", "{root/policy.json}"]),
            &[
                "--network-egress is required",
                "--network-egress-policy-file",
            ],
        )
        .with_file("policy.json", POLICY)
        .without(crate::harness::OPENVMM)
        .without("build/vmlinux"),
        refusal(
            "run: missing OpenVMM",
            "artifact-missing",
            run_dry(&[]),
            &["OpenVMM", "{root/openvmm/target/release/openvmm{exe}}"],
        )
        .without(crate::harness::OPENVMM),
        refusal(
            "run: missing kernel",
            "artifact-missing",
            run_dry(&[]),
            &["kernel", "{root/build/vmlinux}"],
        )
        .without("build/vmlinux"),
        refusal(
            "run: missing Alpine initramfs",
            "artifact-missing",
            run_dry(&[]),
            &["Alpine Linux initramfs", "{root/build/initramfs.cpio.gz}"],
        )
        .without("build/initramfs.cpio.gz"),
        refusal(
            "run: missing Ubuntu initramfs",
            "artifact-missing",
            run_dry(&["--guest", "ubuntu"]),
            &[
                "Ubuntu Base initramfs",
                "{root/build/initramfs-ubuntu.cpio.gz}",
            ],
        ),
        refusal(
            "run: missing Azure Linux initramfs",
            "artifact-missing",
            run_dry(&["--guest", "azurelinux"]),
            &[
                "Azure Linux initramfs",
                "{root/build/initramfs-azurelinux.cpio.gz}",
            ],
        ),
        refusal(
            "run: missing artifacts before invalid shares",
            "artifact-missing",
            run_dry(&["--mount", "/data"]),
            &["OpenVMM", "{root/openvmm/target/release/openvmm{exe}}"],
        )
        .without(crate::harness::OPENVMM),
        refusal(
            "run: mount without host path",
            "unsupported",
            run_dry(&["--mount", "/data"]),
            &["--mount", "GUEST_TARGET,HOST_PATH"],
        ),
        refusal(
            "run: mount with empty host path",
            "unsupported",
            run_dry(&["--mount", "/data,"]),
            &["--mount host path", "empty"],
        ),
        refusal(
            "run: mount with empty host path and mode",
            "unsupported",
            run_dry(&["--mount", "/data,,rw"]),
            &["--mount host path", "empty"],
        ),
        refusal(
            "run: mount with invalid mode",
            "unsupported",
            run_dry(&["--mount", "/data,{root/share},rx"]),
            &["--mount mode", "\"rx\""],
        ),
        refusal(
            "run: mount with commas but no mode",
            "unsupported",
            run_dry(&["--mount", "/data,{root/alpha,beta}"]),
            &["--mount mode", "\"beta\""],
        )
        .with_file("alpha,beta/data.txt", Content::Text("data\n")),
        refusal(
            "run: invalid second mount",
            "unsupported",
            run_dry(&["--mount", "/a,{root/share}", "--mount", "relative"]),
            &["--mount", "GUEST_TARGET,HOST_PATH"],
        ),
        refusal(
            "run: invalid mount before invalid targets",
            "unsupported",
            run_dry(&["--mount", "a,{root/share}", "--mount", "/b"]),
            &["--mount", "GUEST_TARGET,HOST_PATH"],
        ),
        refusal(
            "run: owner without mount",
            "unsupported",
            run_dry(&["--mount-owner", "vmm"]),
            &["--mount-owner requires --mount"],
        ),
        refusal(
            "run: relative deny path with several shares",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a,{root/share}",
                "--mount",
                "/b,{root/share2}",
                "--mount-deny",
                "secrets",
            ]),
            &["--mount-deny secrets", "absolute host path"],
        ),
        refusal(
            "run: relative allow path with a shared file",
            "unsupported",
            run_dry(&[
                "--mount",
                "/etc/single.txt,{root/single.txt}",
                "--mount-allow",
                "secrets",
            ]),
            &["--mount-allow secrets", "absolute host path"],
        ),
        refusal(
            "run: relative write path with several shares",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a,{root/share}",
                "--mount",
                "/b,{root/share2}",
                "--mount-write",
                "./out/",
            ]),
            &[
                if cfg!(windows) {
                    r"--mount-write .\out"
                } else {
                    "--mount-write ./out"
                },
                "absolute host path",
            ],
        ),
        // Deny paths are checked before write paths, whatever their order.
        refusal(
            "run: relative paths in kind order",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a,{root/share}",
                "--mount",
                "/b,{root/share2}",
                "--mount-write",
                "out",
                "--mount-deny",
                "secrets",
            ]),
            &["--mount-deny secrets", "absolute host path"],
        ),
        refusal(
            "run: relative target with several shares",
            "unsupported",
            run_dry(&["--mount", "a,{root/share}", "--mount", "/b,{root/share2}"]),
            &["--mount target", "\"a\"", targets],
        ),
        refusal(
            "run: relative target of a shared file",
            "unsupported",
            run_dry(&["--mount", "single.txt,{root/single.txt}"]),
            &["--mount target", "\"single.txt\"", targets],
        ),
        refusal(
            "run: relative target of one share",
            "unsupported",
            run_dry(&["--mount", "a,{root/share}"]),
            &["--mount target", "\"a\"", targets],
        ),
        refusal(
            "run: target of one share with a trailing slash",
            "unsupported",
            run_dry(&["--mount", "/data/,{root/share}"]),
            &["--mount target", "\"/data/\"", targets],
        ),
        refusal(
            "run: root target with several shares",
            "unsupported",
            run_dry(&["--mount", "/,{root/share}", "--mount", "/b,{root/share2}"]),
            &["--mount target", "\"/\"", targets],
        ),
        refusal(
            "run: target with a space",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a b,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["--mount target", "\"/a b\""],
        ),
        refusal(
            "run: target with an equals sign",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a=b,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["--mount target", "\"/a=b\""],
        ),
        refusal(
            "run: target with a backslash",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a\\b,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["--mount target", "\"/a\\\\b\""],
        ),
        refusal(
            "run: target with a quote",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a\"b,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["--mount target", "\"/a\\\"b\""],
        ),
        // U+00E0 is C3 A0 in UTF-8, and Linux reads 0xa0 as whitespace, so it would split the
        // target's nvx_share= token.
        refusal(
            "run: target with a byte that Linux reads as whitespace",
            "unsupported",
            run_dry(&[
                "--mount",
                "/voil\u{e0},{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["--mount target", "\"/voil\u{e0}\"", targets],
        ),
        // A single directory is now checked for the same planned nvx_share= row as an aggregate.
        refusal(
            "run: quoted target of one share",
            "unsupported",
            run_dry(&["--mount", "/a\"b,{root/share}"]),
            &["--mount target", "\"/a\\\"b\"", "quotes"],
        ),
        refusal(
            "run: target with a dot component",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a/./b,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["--mount target", "\"/a/./b\""],
        ),
        refusal(
            "run: target with a parent component",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a/../b,{root/share}",
                "--mount",
                "/c,{root/share2}",
            ]),
            &["--mount target", "\"/a/../b\""],
        ),
        refusal(
            "run: target with an empty component",
            "unsupported",
            run_dry(&[
                "--mount",
                "/a//b,{root/share}",
                "--mount",
                "/c,{root/share2}",
            ]),
            &["--mount target", "\"/a//b\""],
        ),
        refusal(
            "run: equal targets",
            "unsupported",
            run_dry(&["--mount", "/a,{root/share}", "--mount", "/a,{root/share2}"]),
            &["--mount targets /a and /a overlap"],
        ),
        refusal(
            "run: nested targets",
            "unsupported",
            run_dry(&[
                "--mount",
                "/workspace,{root/share}",
                "--mount",
                "/workspace/cache,{root/share2}",
            ]),
            &["--mount targets /workspace and /workspace/cache overlap"],
        ),
        refusal(
            "run: target containing another",
            "unsupported",
            run_dry(&[
                "--mount",
                "/workspace/cache,{root/share}",
                "--mount",
                "/workspace,{root/share2}",
            ]),
            &["--mount targets /workspace/cache and /workspace overlap"],
        ),
        // The export takes no guest target of its own, and the guest keeps /run.
        refusal(
            "run: target containing the guest's /run/nvx",
            "unsupported",
            run_dry(&[
                "--mount",
                "/run/nvx,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["has the guest target /run/nvx, which would cover the guest's /run"],
        ),
        refusal(
            "run: target in the former aggregate",
            "unsupported",
            run_dry(&[
                "--mount",
                "/run/nvx/shares/x,{root/share}",
                "--mount",
                "/b,{root/share2}",
            ]),
            &["has the guest target /run/nvx/shares/x, which would cover the guest's /run"],
        ),
        refusal(
            "run: one share at the guest's /run",
            "unsupported",
            run_dry(&["--mount", "/run,{root/share}"]),
            &["has the guest target /run, which would cover the guest's /run"],
        ),
        refusal(
            "run: too many shares for the budget",
            "unsupported",
            many,
            budget,
        ),
        refusal(
            "run: budget exceeded by a byte",
            "unsupported",
            two_shares(&"x".repeat(overflow)),
            budget,
        ),
        // The budget is of bytes: each of these characters takes two.
        refusal(
            "run: budget in UTF-8 bytes",
            "unsupported",
            two_shares(&("\u{e9}".repeat(overflow / 2) + &"x".repeat(overflow % 2))),
            budget,
        ),
        // A single directory also has a planned boot bind now; keep the former unbounded
        // positive case as a checked refusal rather than dropping its input.
        refusal(
            "run: long command line of one directory share",
            "unsupported",
            run_dry(&[
                "--mount",
                "/data,{root/share}",
                "--cmdline",
                &"x".repeat(1100),
            ]),
            budget,
        ),
        // Without shares, the budget holds all the same, before a dry run and a launch alike.
        refusal(
            "run: long command line without shares",
            "unsupported",
            run_dry(&["--cmdline", &"x".repeat(1100)]),
            no_share_budget,
        ),
        refusal(
            "run: launch of a long command line without shares",
            "unsupported",
            ["run".to_owned(), "--cmdline".to_owned(), "x".repeat(1100)],
            no_share_budget,
        ),
        refusal(
            "run: missing OpenVMM override",
            "artifact-missing",
            run_dry(&[]),
            &["OpenVMM", "{root/alt/openvmm{exe}}"],
        )
        .with_variable("NVX_OPENVMM", "{root/alt/openvmm{exe}}"),
        refusal(
            "run: caller owner on Windows",
            "unsupported",
            run_dry(&["--mount", "/data,{root/share}", "--mount-owner", "caller"]),
            &["caller owner", "Linux"],
        )
        .on(Hosts::Windows),
        refusal(
            "run: hypervisor that this host cannot run",
            "unsupported",
            run_dry(&["--hypervisor", FOREIGN_HYPERVISOR]),
            &[FOREIGN_HYPERVISOR_REFUSAL],
        ),
        refusal(
            "run: hypervisor that this host cannot run, at launch",
            "unsupported",
            ["run", "--hypervisor", FOREIGN_HYPERVISOR],
            &[FOREIGN_HYPERVISOR_REFUSAL],
        ),
        refusal(
            "run: missing OpenVMM at launch",
            "artifact-missing",
            ["run"],
            &["OpenVMM", "{root/openvmm/target/release/openvmm{exe}}"],
        )
        .without(crate::harness::OPENVMM),
        refusal(
            "run: missing kernel at launch",
            "artifact-missing",
            ["run"],
            &["kernel", "{root/build/vmlinux}"],
        )
        .without("build/vmlinux"),
        refusal(
            "run: missing initramfs at launch",
            "artifact-missing",
            ["run"],
            &["Alpine Linux initramfs", "{root/build/initramfs.cpio.gz}"],
        )
        .without("build/initramfs.cpio.gz"),
        refusal(
            "run: missing Ubuntu initramfs at launch",
            "artifact-missing",
            ["run", "--guest", "ubuntu"],
            &[
                "Ubuntu Base initramfs",
                "{root/build/initramfs-ubuntu.cpio.gz}",
            ],
        ),
    ]
}

/// Returns `nvx snapshot capture` of the snapshot `baseline` into the root's `store` with
/// `options`.
fn capture(options: &[&str]) -> Vec<String> {
    [
        "snapshot",
        "capture",
        "baseline",
        "--store-dir",
        "{root/store}",
    ]
    .iter()
    .chain(options)
    .map(|argument| (*argument).to_owned())
    .collect()
}

/// Returns the refusals of `nvx snapshot capture`, which it makes before it creates its store.
fn capture_refusals() -> Vec<Refusal> {
    vec![
        refusal(
            "snapshot capture: processor capacity below the boot processors",
            "unsupported",
            capture(&["--processors", "4", "--processor-capacity", "2"]),
            &["--processor-capacity 2", "--processors 4"],
        ),
        refusal(
            "snapshot capture: memory capacity below the boot memory",
            "unsupported",
            capture(&["--memory-mib", "512", "--memory-capacity-mib", "256"]),
            &["--memory-capacity-mib 256", "--memory-mib 512"],
        ),
        refusal(
            "snapshot capture: memory capacity off 128 MiB",
            "unsupported",
            capture(&["--memory-capacity-mib", "300"]),
            &["--memory-capacity-mib 300", "128 MiB"],
        ),
        // The memory capacity defaults to the boot memory, which a capture refuses as itself.
        refusal(
            "snapshot capture: boot memory off 128 MiB, as its default capacity",
            "unsupported",
            capture(&["--memory-mib", "200"]),
            &["--memory-mib 200", "128 MiB"],
        ),
        refusal(
            "snapshot capture: boot memory off 128 MiB below a capacity",
            "unsupported",
            capture(&["--memory-mib", "200", "--memory-capacity-mib", "256"]),
            &["--memory-mib 200", "128 MiB"],
        ),
    ]
}

#[test]
fn unbalanced_disk_paths_fail_before_launch_or_provision() {
    let root = Root::new();
    for directory in ["images[1", "images]1", "images][1"] {
        let relative = format!("{directory}/image.img");
        root.write(&relative, b"image\n");
        let before = root.snapshot();
        let resolved = root.below(&relative).to_str().unwrap().to_owned();
        for distro in [true, false] {
            for path in [resolved.as_str(), "image.img"] {
                let layer = if distro {
                    format!("distro,{path},{UUID}")
                } else {
                    root.expand(LAYER)
                };
                let scratch = if distro {
                    root.expand(SCRATCH)
                } else {
                    path.to_owned()
                };
                for (operation, dry_run) in [("run", false), ("run", true), ("provision", false)] {
                    let mut arguments = vec![
                        "sandbox".to_owned(),
                        operation.to_owned(),
                        "--layer".to_owned(),
                        layer.clone(),
                        "--scratch".to_owned(),
                        scratch.clone(),
                    ];
                    if dry_run {
                        arguments.push("--dry-run".to_owned());
                    }
                    if operation == "provision" {
                        arguments.extend(["--state-dir".to_owned(), root.expand("{root/state}")]);
                    }
                    let output = root
                        .command(&arguments)
                        .current_dir(root.below(directory))
                        .output()
                        .unwrap();
                    let outcome = Outcome::new(arguments, output);
                    let message =
                        outcome.assert_error("unsupported", &["unbalanced brackets", &resolved]);
                    if path == "image.img" {
                        assert!(message.contains("resolves to"), "{message}");
                    }
                    assert_eq!(root.snapshot(), before, "{}", outcome.describe());
                }
            }
        }
    }
}

#[test]
fn validation_errors_exit_1_before_any_side_effect() {
    let cases: Vec<Refusal> = sandbox_refusals()
        .into_iter()
        .chain(run_refusals())
        .chain(capture_refusals())
        .filter(|case| case.hosts.include_this_host())
        .collect();
    in_parallel(&cases, |case| {
        let root = Root::new();
        for (relative, content) in &case.files {
            root.write_content(relative, *content);
        }
        for relative in &case.removed {
            root.remove(relative);
        }
        let before = root.snapshot();
        let arguments: Vec<&str> = case.arguments.iter().map(String::as_str).collect();
        let outcome = root.nvx_with(&arguments, &case.environment);
        let fragments: Vec<String> = case
            .fragments
            .iter()
            .map(|fragment| root.expand(fragment))
            .collect();
        let fragments: Vec<&str> = fragments.iter().map(String::as_str).collect();
        eprintln!("case: {}", case.name);
        outcome.assert_error(case.code, &fragments);
        // Nothing changed: no state directory, no outcome report, and no record of an OpenVMM,
        // which records its command line once it has accepted it.
        assert_eq!(root.snapshot(), before, "{}", case.name);
    });
}
