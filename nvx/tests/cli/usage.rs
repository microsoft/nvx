//! The usage errors of the parsers of `nvx sandbox`, `nvx run`, and `nvx download`, and
//! their help.

use crate::harness::{LAYER, LINE_END, Root, SCRATCH};

/// A command line that a parser of `nvx` refuses.
struct UsageError {
    /// The name of the case.
    name: &'static str,
    /// The arguments after `--root ROOT`, with placeholders.
    arguments: &'static [&'static str],
    /// The code of the error: `argument-unrecognized`, `argument-missing`, or `argument-invalid`.
    code: &'static str,
    /// What the message names: the option or argument that the parser refused and, if any, the
    /// value that it refused.
    fragments: &'static [&'static str],
}

/// The command lines that the parsers refuse before they check anything else.
const USAGE_ERRORS: &[UsageError] = &[
    UsageError {
        name: "timeout not a number",
        arguments: &["sandbox", "--timeout", "x"],
        code: "argument-invalid",
        fragments: &["--timeout", "\"x\""],
    },
    UsageError {
        name: "zero timeout",
        arguments: &["sandbox", "--timeout", "0"],
        code: "argument-invalid",
        fragments: &["--timeout", "greater than 0"],
    },
    UsageError {
        name: "negative timeout",
        arguments: &["sandbox", "--timeout", "-1"],
        code: "argument-invalid",
        fragments: &["--timeout", "greater than 0"],
    },
    UsageError {
        name: "infinite timeout",
        arguments: &["sandbox", "--timeout", "inf"],
        code: "argument-invalid",
        fragments: &["--timeout", "finite"],
    },
    UsageError {
        name: "timeout not finite",
        arguments: &["sandbox", "--timeout=1e400"],
        code: "argument-invalid",
        fragments: &["--timeout", "finite"],
    },
    UsageError {
        name: "timeout not a number either",
        arguments: &["sandbox", "--timeout", "nan"],
        code: "argument-invalid",
        fragments: &["--timeout", "finite"],
    },
    UsageError {
        name: "exec timeout not an integer",
        arguments: &["sandbox", "--exec-timeout-ms", "1.5"],
        code: "argument-invalid",
        fragments: &["--exec-timeout-ms", "\"1.5\""],
    },
    UsageError {
        name: "negative exec timeout",
        arguments: &["sandbox", "--exec-timeout-ms", "-1"],
        code: "argument-invalid",
        fragments: &["--exec-timeout-ms", "between 0 and 4294967295", "\"-1\""],
    },
    UsageError {
        name: "exec timeout beyond 32 bits",
        arguments: &["sandbox", "--exec-timeout-ms", "4294967296"],
        code: "argument-invalid",
        fragments: &["--exec-timeout-ms", "between 0 and 4294967295"],
    },
    UsageError {
        name: "status descriptor of a standard stream",
        arguments: &["sandbox", "--json-status-fd", "2"],
        code: "argument-invalid",
        fragments: &["--json-status-fd", "between 3 and 2147483647", "\"2\""],
    },
    UsageError {
        name: "block descriptor not a number",
        arguments: &["sandbox", "--block-fd", "x"],
        code: "argument-invalid",
        fragments: &["--block-fd", "\"x\""],
    },
    UsageError {
        name: "block descriptor beyond 31 bits",
        arguments: &["sandbox", "--block-fd", "2147483648"],
        code: "argument-invalid",
        fragments: &["--block-fd", "between 3 and 2147483647"],
    },
    UsageError {
        name: "memory not an integer",
        arguments: &["sandbox", "--memory-mib", "x"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"x\""],
    },
    UsageError {
        name: "zero memory",
        arguments: &["sandbox", "--memory-mib", "0"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "between 1 and 17592186044415", "\"0\""],
    },
    UsageError {
        name: "dry run: negative memory",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--memory-mib",
            "-1",
            "--dry-run",
        ],
        code: "argument-invalid",
        fragments: &["--memory-mib", "between 1 and 17592186044415", "\"-1\""],
    },
    UsageError {
        name: "dry run: memory beyond 64 bits of bytes",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--memory-mib",
            "17592186044416",
            "--dry-run",
        ],
        code: "argument-invalid",
        fragments: &[
            "--memory-mib",
            "between 1 and 17592186044415",
            "\"17592186044416\"",
        ],
    },
    // Provision records nothing, so the state directory that it would create stays absent.
    UsageError {
        name: "provision: zero memory",
        arguments: &[
            "sandbox",
            "provision",
            "--state-dir",
            "{root/state}",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--memory-mib",
            "0",
        ],
        code: "argument-invalid",
        fragments: &["--memory-mib", "between 1 and 17592186044415", "\"0\""],
    },
    UsageError {
        name: "provision: negative memory",
        arguments: &[
            "sandbox",
            "provision",
            "--state-dir",
            "{root/state}",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--memory-mib",
            "-1",
        ],
        code: "argument-invalid",
        fragments: &["--memory-mib", "between 1 and 17592186044415", "\"-1\""],
    },
    UsageError {
        name: "provision: memory beyond 64 bits of bytes",
        arguments: &[
            "sandbox",
            "provision",
            "--state-dir",
            "{root/state}",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--memory-mib",
            "17592186044416",
        ],
        code: "argument-invalid",
        fragments: &[
            "--memory-mib",
            "between 1 and 17592186044415",
            "\"17592186044416\"",
        ],
    },
    UsageError {
        name: "invalid hypervisor",
        arguments: &["sandbox", "--hypervisor", "hyperv"],
        code: "argument-invalid",
        fragments: &["--hypervisor", "\"hyperv\""],
    },
    // `--cpu-profile` takes what OpenVMM's `--cpu-profile` takes, so that provision records no
    // profile that every start would fail on.
    UsageError {
        name: "invalid CPU profile",
        arguments: &["sandbox", "--cpu-profile", "Intel.AlderLake.v1"],
        code: "argument-invalid",
        fragments: &[
            "--cpu-profile",
            "\"Intel.AlderLake.v1\"",
            "\"auto\"",
            "\"host\"",
            "VENDOR.GENERATION.vREVISION",
        ],
    },
    UsageError {
        name: "provision: invalid CPU profile",
        arguments: &[
            "sandbox",
            "provision",
            "--state-dir",
            "{root/state}",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--cpu-profile",
            "alderlake",
        ],
        code: "argument-invalid",
        fragments: &["--cpu-profile", "\"alderlake\""],
    },
    // `--processors` takes the counts of `nvx run --processors`, as written, so that provision
    // records none that every start would refuse.
    UsageError {
        name: "processors not a choice",
        arguments: &["sandbox", "--processors", "3"],
        code: "argument-invalid",
        fragments: &["--processors", "\"3\"", "\"8\""],
    },
    UsageError {
        name: "provision: processors with a leading zero",
        arguments: &[
            "sandbox",
            "provision",
            "--state-dir",
            "{root/state}",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--processors",
            "04",
        ],
        code: "argument-invalid",
        fragments: &["--processors", "\"04\""],
    },
    // A restore boots the processors that its snapshot had online, so `snapshot restore` takes no
    // `--processors`.
    UsageError {
        name: "snapshot restore: processors",
        arguments: &[
            "snapshot",
            "restore",
            "--store-dir",
            "{root/store}",
            "--state-dir",
            "{root/state}",
            "--processors",
            "4",
            "base",
        ],
        code: "argument-unrecognized",
        fragments: &["--processors"],
    },
    // The RAM upper's option names it `ram`, whatever the guest mounts for it.
    UsageError {
        name: "invalid upper",
        arguments: &["sandbox", "--upper", "tmpfs"],
        code: "argument-invalid",
        fragments: &["--upper", "\"tmpfs\"", "\"scratch\"", "\"ram\""],
    },
    UsageError {
        name: "invalid operation",
        arguments: &["sandbox", "restart"],
        code: "argument-invalid",
        fragments: &["\"restart\"", "\"deprovision\""],
    },
    UsageError {
        name: "second operation",
        arguments: &["sandbox", "run", "start"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: start"],
    },
    UsageError {
        name: "invalid mount owner",
        arguments: &["sandbox", "--mount-owner", "root"],
        code: "argument-invalid",
        fragments: &["--mount-owner", "\"root\""],
    },
    UsageError {
        name: "invalid network profile",
        arguments: &["sandbox", "--network-profile", "open"],
        code: "argument-invalid",
        fragments: &["--network-profile", "\"open\""],
    },
    UsageError {
        name: "invalid egress default",
        arguments: &["sandbox", "--network-egress", "block"],
        code: "argument-invalid",
        fragments: &["--network-egress", "\"block\""],
    },
    UsageError {
        name: "invalid host loopback",
        arguments: &["sandbox", "--host-loopback", "yes"],
        code: "argument-invalid",
        fragments: &["--host-loopback", "\"yes\""],
    },
    UsageError {
        name: "missing value",
        arguments: &["sandbox", "--layer"],
        code: "argument-missing",
        fragments: &["--layer", "one argument"],
    },
    UsageError {
        name: "option as value",
        arguments: &["sandbox", "--layer", "--scratch"],
        code: "argument-missing",
        fragments: &["--layer", "one argument"],
    },
    UsageError {
        name: "dash value",
        arguments: &["sandbox", "--arg", "-x"],
        code: "argument-missing",
        fragments: &["--arg", "one argument"],
    },
    UsageError {
        name: "flag with value",
        arguments: &["sandbox", "--dry-run=1"],
        code: "argument-invalid",
        fragments: &["--dry-run", "\"1\""],
    },
    UsageError {
        name: "unrecognized option",
        arguments: &["sandbox", "--bogus"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: --bogus"],
    },
    UsageError {
        name: "unrecognized short option",
        arguments: &["sandbox", "-x"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: -x"],
    },
    UsageError {
        name: "unrecognized after separator",
        arguments: &["sandbox", "run", "--", "extra"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: extra"],
    },
    UsageError {
        name: "invalid layer UUID",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            "distro,{root/distro.erofs},nope",
            "--scratch",
            SCRATCH,
        ],
        code: "argument-invalid",
        fragments: &["--layer", "UUID", "\"nope\""],
    },
    UsageError {
        name: "invalid layer role",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            "base,{root/distro.erofs},11111111-1111-1111-1111-111111111111",
        ],
        code: "argument-invalid",
        fragments: &["--layer", "\"base\""],
    },
    UsageError {
        name: "retired layer role",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            "runtime,{root/runtime.erofs},22222222-2222-2222-2222-222222222222",
        ],
        code: "argument-invalid",
        fragments: &["--layer", "\"runtime\""],
    },
    UsageError {
        name: "root workload",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--workload-user",
            "0:0",
        ],
        code: "argument-invalid",
        fragments: &["--workload-user", "UID"],
    },
    UsageError {
        name: "invalid workload user",
        arguments: &[
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--workload-user",
            "x",
        ],
        code: "argument-invalid",
        fragments: &["--workload-user", "UID:GID"],
    },
    UsageError {
        name: "zero memory limit",
        arguments: &["sandbox", "run", "--memory-max", "0"],
        code: "argument-invalid",
        fragments: &["--memory-max", "\"0\""],
    },
    UsageError {
        name: "process limit out of range",
        arguments: &["sandbox", "exec", "--pids-max", "4294967296"],
        code: "argument-invalid",
        fragments: &["--pids-max", "\"4294967296\""],
    },
    UsageError {
        name: "run: invalid value before help",
        arguments: &["run", "--memory-mib", "x", "--help"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"x\""],
    },
    UsageError {
        name: "run: invalid guest",
        arguments: &["run", "--guest", "debian"],
        code: "argument-invalid",
        fragments: &["--guest", "\"debian\"", "\"azurelinux\""],
    },
    UsageError {
        name: "run: invalid second guest",
        arguments: &["run", "--guest", "alpine", "--guest", "debian"],
        code: "argument-invalid",
        fragments: &["--guest", "\"debian\""],
    },
    UsageError {
        name: "run: invalid hypervisor",
        arguments: &["run", "--hypervisor", "hyperv"],
        code: "argument-invalid",
        fragments: &["--hypervisor", "\"hyperv\""],
    },
    UsageError {
        name: "run: invalid machine",
        arguments: &["run", "--machine", "microvm-v2"],
        code: "argument-invalid",
        fragments: &["--machine", "\"microvm-v2\""],
    },
    UsageError {
        name: "run: memory not an integer",
        arguments: &["run", "--memory-mib", "x"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"x\""],
    },
    UsageError {
        name: "run: memory not a whole number",
        arguments: &["run", "--memory-mib", "1.5"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"1.5\""],
    },
    UsageError {
        name: "run: memory with a space",
        arguments: &["run", "--memory-mib", "1 2"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"1 2\""],
    },
    UsageError {
        name: "run: memory with other digits",
        arguments: &["run", "--memory-mib", "\u{661}\u{662}\u{668}x"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"\u{661}\u{662}\u{668}x\""],
    },
    // OpenVMM reserves a memory capacity only for a capture, which `snapshot capture` makes.
    UsageError {
        name: "run: memory capacity option removed",
        arguments: &["run", "--memory-mib", "256", "--memory-capacity-mib", "512"],
        code: "argument-unrecognized",
        fragments: &["--memory-capacity-mib", "512"],
    },
    UsageError {
        name: "run: restore memory option removed",
        arguments: &[
            "run",
            "--restore-snapshot",
            "base",
            "--restore-memory-mib",
            "512",
        ],
        code: "argument-unrecognized",
        fragments: &["--restore-memory-mib", "512"],
    },
    UsageError {
        name: "run: memory in other digits",
        arguments: &["run", "--memory-mib", "\u{665}\u{661}\u{662}"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"\u{665}\u{661}\u{662}\""],
    },
    UsageError {
        name: "run: signed memory",
        arguments: &["run", "--memory-mib", "+128"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"+128\""],
    },
    UsageError {
        name: "run: memory with an underscore",
        arguments: &["run", "--memory-mib", "12_8"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"12_8\""],
    },
    UsageError {
        name: "run: memory with whitespace",
        arguments: &["run", "--memory-mib", " 128 "],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\" 128 \""],
    },
    UsageError {
        name: "run: negative memory",
        arguments: &["run", "--memory-mib", "-5"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"-5\""],
    },
    UsageError {
        name: "run: attached negative memory",
        arguments: &["run", "--memory-mib=-128"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "\"-128\""],
    },
    UsageError {
        name: "run: memory beyond 64 bits of bytes",
        arguments: &["run", "--memory-mib", "17592186044416"],
        code: "argument-invalid",
        fragments: &["--memory-mib", "between 1 and 17592186044415"],
    },
    UsageError {
        name: "run: processors not an integer",
        arguments: &["run", "--processors", "two"],
        code: "argument-invalid",
        fragments: &["--processors", "\"two\""],
    },
    UsageError {
        name: "run: processors not a choice",
        arguments: &["run", "--processors", "3"],
        code: "argument-invalid",
        fragments: &["--processors", "\"3\"", "\"8\""],
    },
    UsageError {
        name: "run: processors with an underscore",
        arguments: &["run", "--processors", "1_6"],
        code: "argument-invalid",
        fragments: &["--processors", "\"1_6\""],
    },
    UsageError {
        name: "run: processors with a leading zero",
        arguments: &["run", "--processors", "04"],
        code: "argument-invalid",
        fragments: &["--processors", "\"04\""],
    },
    UsageError {
        name: "run: processors in other digits",
        arguments: &["run", "--processors", "\u{664}"],
        code: "argument-invalid",
        fragments: &["--processors", "\"\u{664}\""],
    },
    UsageError {
        name: "run: negative processors",
        arguments: &["run", "--processors", "-5"],
        code: "argument-invalid",
        fragments: &["--processors", "\"-5\""],
    },
    // A restore takes the processors that its snapshot had online, its own readiness endpoint,
    // and always installs the network policy of its options, so these options are gone.
    UsageError {
        name: "run: restore processors option removed",
        arguments: &[
            "run",
            "--restore-snapshot",
            "base",
            "--restore-processors",
            "2",
        ],
        code: "argument-unrecognized",
        fragments: &["--restore-processors", "2"],
    },
    UsageError {
        name: "run: restore ready path option removed",
        arguments: &[
            "run",
            "--restore-snapshot",
            "base",
            "--restore-ready-path",
            "ready.sock",
        ],
        code: "argument-unrecognized",
        fragments: &["--restore-ready-path", "ready.sock"],
    },
    UsageError {
        name: "run: restore network policy option removed",
        arguments: &[
            "run",
            "--restore-snapshot",
            "base",
            "--restore-network-policy",
        ],
        code: "argument-unrecognized",
        fragments: &["--restore-network-policy"],
    },
    // A restore takes no option that `snapshot restore` refuses, such as the exec-only `--wait`.
    UsageError {
        name: "run: restore wait option",
        arguments: &["run", "--restore-snapshot", "base", "--wait", "5"],
        code: "argument-unrecognized",
        fragments: &["--wait", "5"],
    },
    // The restore options parse as `snapshot restore` parses them.
    UsageError {
        name: "run: restore upper not a choice",
        arguments: &["run", "--restore-snapshot", "base", "--upper", "disk"],
        code: "argument-invalid",
        fragments: &["--upper", "\"disk\""],
    },
    UsageError {
        name: "run: zero restore timeout",
        arguments: &["run", "--restore-snapshot", "base", "--timeout", "0"],
        code: "argument-invalid",
        fragments: &["--timeout", "greater than 0"],
    },
    UsageError {
        name: "run: invalid mount owner",
        arguments: &["run", "--mount-owner", "root"],
        code: "argument-invalid",
        fragments: &["--mount-owner", "\"root\""],
    },
    UsageError {
        name: "run: invalid network profile",
        arguments: &["run", "--network-profile", "open"],
        code: "argument-invalid",
        fragments: &["--network-profile", "\"open\""],
    },
    UsageError {
        name: "run: invalid network egress",
        arguments: &["run", "--network-egress", "block"],
        code: "argument-invalid",
        fragments: &["--network-egress", "\"block\""],
    },
    UsageError {
        name: "run: invalid network ingress",
        arguments: &["run", "--network-ingress", "open"],
        code: "argument-invalid",
        fragments: &["--network-ingress", "\"open\""],
    },
    UsageError {
        name: "run: invalid host loopback",
        arguments: &["run", "--host-loopback", "yes"],
        code: "argument-invalid",
        fragments: &["--host-loopback", "\"yes\""],
    },
    UsageError {
        name: "run: missing value",
        arguments: &["run", "--memory-mib"],
        code: "argument-missing",
        fragments: &["--memory-mib", "one argument"],
    },
    UsageError {
        name: "run: missing snapshot name",
        arguments: &["run", "--restore-snapshot"],
        code: "argument-missing",
        fragments: &["--restore-snapshot", "one argument"],
    },
    UsageError {
        name: "run: option as value",
        arguments: &["run", "--cpu-profile", "--dry-run"],
        code: "argument-missing",
        fragments: &["--cpu-profile", "one argument"],
    },
    UsageError {
        name: "run: dash value",
        arguments: &["run", "--cmdline", "-x"],
        code: "argument-missing",
        fragments: &["--cmdline", "one argument"],
    },
    UsageError {
        name: "run: flag with value",
        arguments: &["run", "--dry-run=1"],
        code: "argument-invalid",
        fragments: &["--dry-run", "\"1\""],
    },
    UsageError {
        name: "run: unrecognized option",
        arguments: &["run", "--bogus"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: --bogus"],
    },
    UsageError {
        name: "run: unrecognized short option",
        arguments: &["run", "-x"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: -x"],
    },
    UsageError {
        name: "run: unrecognized positional",
        arguments: &["run", "extra"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: extra"],
    },
    UsageError {
        name: "run: unrecognized after separator",
        arguments: &["run", "--", "extra"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: extra"],
    },
    UsageError {
        name: "run: unrecognized after options",
        arguments: &["run", "--dry-run", "--guest", "alpine", "extra"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: extra"],
    },
    UsageError {
        name: "download: repository without owner",
        arguments: &["download", "--repository", "nvx"],
        code: "argument-invalid",
        fragments: &["--repository", "OWNER/REPOSITORY", "\"nvx\""],
    },
    UsageError {
        name: "download: repository with a path",
        arguments: &["download", "--repository=microsoft/nvx/dev"],
        code: "argument-invalid",
        fragments: &["--repository", "\"microsoft/nvx/dev\""],
    },
    UsageError {
        name: "download: invalid hypervisor",
        arguments: &["download", "--hypervisor", "hyperv"],
        code: "argument-invalid",
        fragments: &["--hypervisor", "\"hyperv\""],
    },
    UsageError {
        name: "download: missing repository",
        arguments: &["download", "--repository"],
        code: "argument-missing",
        fragments: &["--repository"],
    },
    UsageError {
        name: "download: unrecognized positional",
        arguments: &["download", "v0.1.0"],
        code: "argument-unrecognized",
        fragments: &["unrecognized arguments: v0.1.0"],
    },
];

#[test]
fn usage_errors_exit_2_and_name_the_option() {
    let root = Root::new();
    let before = root.snapshot();
    for case in USAGE_ERRORS {
        let outcome = root.nvx(case.arguments);
        let fragments: Vec<String> = case
            .fragments
            .iter()
            .map(|fragment| root.expand(fragment))
            .collect();
        let fragments: Vec<&str> = fragments.iter().map(String::as_str).collect();
        outcome.assert_usage_error(case.code, &fragments);
        assert_eq!(root.snapshot(), before, "{}", case.name);
    }
}

/// `sandbox run` and `provision` refuse a `--cpu-profile` of a profile ID's form that no built-in
/// profile has, such as another revision of a built-in profile or a host profile's, as a usage
/// error that names it and lists the built-in IDs, before they record or launch anything: every
/// cold boot of OpenVMM refuses one with `E_PROFILE_UNKNOWN`, so a provision that recorded it
/// would make a sandbox that never starts.
#[test]
fn cpu_profiles_that_no_built_in_profile_has_are_usage_errors() {
    let root = Root::new();
    let before = root.snapshot();
    for profile in ["intel.bogus.v1", "amd.milan.v9", "intel.host.v1"] {
        let quoted = format!("{profile:?}");
        for arguments in [
            vec![
                "sandbox",
                "run",
                "--layer",
                LAYER,
                "--scratch",
                SCRATCH,
                "--cpu-profile",
                profile,
            ],
            vec![
                "sandbox",
                "provision",
                "--state-dir",
                "{root/state}",
                "--layer",
                LAYER,
                "--scratch",
                SCRATCH,
                "--cpu-profile",
                profile,
            ],
        ] {
            root.nvx(&arguments).assert_usage_error(
                "argument-invalid",
                &[
                    "--cpu-profile",
                    &quoted,
                    "intel.skylake-sp.v1",
                    "amd.turin.v2",
                ],
            );
            assert_eq!(root.snapshot(), before, "{arguments:?}");
        }
    }
}

/// `run` and `snapshot capture` refuse an empty `--cpu-profile`, which names no CPU profile, as
/// `sandbox` does: as a usage error that names the option and lists the built-in IDs, before they
/// create or launch anything, such as a capture's store. They leave a nonempty ID that no
/// built-in profile has to OpenVMM, which refuses it at their one cold boot.
#[test]
fn empty_cpu_profiles_are_usage_errors_of_run_and_snapshot_capture() {
    let root = Root::new();
    let before = root.snapshot();
    for arguments in [
        &["run", "--cpu-profile", "", "--dry-run"][..],
        &["run", "--cpu-profile=", "--dry-run"],
        &[
            "snapshot",
            "capture",
            "--store-dir",
            "{root/store}",
            "--cpu-profile",
            "",
            "baseline",
        ],
    ] {
        root.nvx(arguments).assert_usage_error(
            "argument-invalid",
            &[
                "--cpu-profile",
                "CPU profile \"\"",
                "\"auto\"",
                "\"host\"",
                "intel.skylake-sp.v1",
            ],
        );
        assert_eq!(root.snapshot(), before, "{arguments:?}");
    }
}

/// A command line that asks a parser for its help, and options that the help describes.
struct Help {
    /// The name of the case.
    name: &'static str,
    /// The arguments after `--root ROOT`.
    arguments: &'static [&'static str],
    /// Its usage, the first line of the help.
    usage: &'static str,
    /// Options that it describes.
    options: &'static [&'static str],
}

/// The command lines that print help, which comes before any value that the parser would refuse
/// after it.
const HELP: [Help; 6] = [
    Help {
        name: "sandbox",
        arguments: &["sandbox", "-h"],
        usage: "usage: nvx sandbox [{run,provision,start,exec,stop,deprovision}] [OPTIONS]",
        options: &[
            "--layer ROLE,PATH,IMAGE_UUID",
            "--layer-format {erofs,gpt}",
            "--upper {scratch,ram}",
            "--ram-upper-percent PERCENT",
            "--state-dir STATE_DIR",
            "--dry-run",
        ],
    },
    Help {
        name: "sandbox after an operation",
        arguments: &["sandbox", "exec", "--help"],
        usage: "usage: nvx sandbox [{run,provision,start,exec,stop,deprovision}] [OPTIONS]",
        options: &[
            "--environment KEY=VALUE",
            "--outcome-report OUTCOME_REPORT",
            "--wait WAIT",
        ],
    },
    Help {
        name: "run",
        arguments: &["run", "-h"],
        usage: "usage: nvx run [OPTIONS]",
        options: &[
            "--guest {alpine,ubuntu,azurelinux}",
            "--restore-snapshot NAME",
            "--store-dir PATH",
            "--state-dir STATE_DIR",
            "--layer ROLE,PATH,IMAGE_UUID",
            "--dry-run",
        ],
    },
    Help {
        name: "run after options",
        arguments: &["run", "--guest", "ubuntu", "--help"],
        usage: "usage: nvx run [OPTIONS]",
        options: &["--memory-mib", "--processors"],
    },
    Help {
        name: "run before an invalid value",
        arguments: &["run", "--help", "--memory-mib", "x"],
        usage: "usage: nvx run [OPTIONS]",
        options: &["--memory-mib"],
    },
    Help {
        name: "download",
        arguments: &["download", "-h"],
        usage: "usage: nvx download [-h] [--repository OWNER/REPOSITORY] [--hypervisor \
                {auto,whp,kvm,mshv}]",
        options: &[
            "--repository OWNER/REPOSITORY",
            "--hypervisor {auto,whp,kvm,mshv}",
        ],
    },
];

#[test]
fn help_prints_the_usage_and_the_options_and_exits_0() {
    let root = Root::new();
    for case in &HELP {
        let outcome = root.nvx(case.arguments);
        outcome.assert_success();
        let help = outcome.stdout();
        assert!(
            help.starts_with(&format!("{}{LINE_END}{LINE_END}", case.usage)),
            "{}: {help}",
            case.name
        );
        assert!(
            help.contains("\n  -h, --help ") && help.ends_with(LINE_END),
            "{}: {help}",
            case.name
        );
        for option in case.options {
            assert!(
                help.contains(&format!("  {option}")),
                "{}: {option} is missing: {help}",
                case.name
            );
        }
    }
}
