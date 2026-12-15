//! Test double for the `openvmm` executable.
//!
//! It emulates the part of OpenVMM that NVX hosts rely on, without running a VM: it validates the
//! managed microVM command line, reads the launch capability from standard input, serves the
//! authenticated control console on the requested Unix socket or named pipe, and runs scripted
//! workloads. Tests point the OpenVMM path of their launches at an executable whose `main` calls
//! [`main`], such as `nvx-fake-openvmm`. It speaks the [`protocol`](crate::protocol) of the host
//! and decodes requests with the guest agent's decoders, whose conformance vectors pin the wire
//! format independently.
//!
//! On Unix, as OpenVMM does, the fake refuses a control console unless its socket's directory is a
//! directory, not a link, that belongs to the current user, with exactly the mode 0700, and, if
//! the command line names a snapshot, the canonical directory that holds it: the one that
//! `--restore-snapshot` restores and the destination of `--snapshot-destination`, independently.
//!
//! Workloads are `/bin/sh -c SCRIPT`, `/bin/echo ARGS...`, `/bin/pwd`, or a program named `env`
//! or `printenv` in any directory, which prints its environment. A script is a `;`-separated
//! list of commands: `echo TEXT`, `echoerr TEXT`, `printerr TEXT`, which writes `TEXT` to
//! standard error without a line end, `sleep MS`, `exit CODE`, `signal NUMBER`, `flood BYTES`,
//! `cat`, which copies the workload's standard input to its standard output until the input ends
//! or the workload times out, `write KEY VALUE`, `read KEY`, `mkdir DIRECTORY`, `touch PATH`, which
//! creates the host file `PATH`, as a workload that writes a read-write share does, `env`,
//! `printenv NAME`, `pwd`, `timeout`, `fail`, and `launchfail`. Like `sh`, a script exits with the
//! status of its last command; `printenv NAME` prints nothing and fails with status 1 when `NAME`
//! is unset.
//! Values written with `write` and directories made with `mkdir` live in memory until the VM
//! stops, like files in the guest's RAM root file system. A `CANCEL` request ends a sleeping
//! workload with the cancelled outcome, and a client that disconnects during an exec abandons it,
//! as the real guest agent does. `pwd` prints the working directory of the exec request, and
//! `timeout` its timeout in milliseconds. Like the guest agent, the fake refuses a working
//! directory that does not exist (any but `/`, `/tmp`, `/work`, a mapped directory, or a directory
//! made with `mkdir`), or that is a mapped regular file, with a diagnostic and the `cwd-failed`
//! category.
//!
//! Like the guest agent, the fake serves NVXC version 2 alone: a frame of another version, such
//! as version 1, ends the session, as any malformed record does. A workload runs alone, and another
//! `EXEC` gets `BUSY`, as other requests do while it runs; its output has no cap; its
//! standard input is what the host's `STDIN` frames sent, which the fake acknowledges as the
//! workload reads it, until `STDIN_END`, and of which more than the window unacknowledged, or
//! more after its end, ends the session; and a `STOP` while it sleeps or reads its input ends it
//! with the cancelled outcome before the fake acknowledges the `STOP`, unless `fake_ignore_stop=1`
//! ignores it, as between workloads; with `fake_drop_stop=1`, the fake closes the connection after
//! that `EXIT`, without acknowledging the `STOP`.
//!
//! Host paths are mapped as OpenVMM and the guest agent map them: the command line exports
//! numbered `--mount-child` directories, and files with the `file` flag, through
//! `--mount-aggregate`, the kernel command line announces the number of mappings with
//! `nvx_maps=`, and `MAPS` requests deliver the mapping table in order. The fake checks each
//! entry against the exported children, refuses workloads until the table is complete, and
//! records it in `fake-openvmm-<token>-maps.json` next to the kernel, where `<token>` is the name
//! of the directory that holds the outcome report.
//!
//! Each workload gets the environment that its exec request selects, in the order in which the
//! guest agent builds it. The default environment is the documented guest bootstrap environment:
//! `PATH`, `TERM`, and the `HOME`, `USER`, and `LOGNAME` of the workload account. The guest's
//! boot leaves a few more variables behind, and the guest agent points `PWD` at the working
//! directory; the fake omits both. Like BusyBox's `sh`, a script exports `SHLVL`, one higher
//! than the value that it received as an unsigned 32-bit integer that wraps around, and its
//! working directory as `PWD`, replacing entries with these names.
//!
//! Kernel command-line tokens adjust the emulation: `fake_exit_on_start=CODE` fails the launch,
//! `fake_vmm_failure=1` fails it as OpenVMM does once its VM worker cannot set up the io-uring of
//! a disk, with a `vmm-failure` report, status 1, and OpenVMM's fatal error at the end of its log,
//! `fake_boot_delay_ms=MS` delays the control endpoint, `fake_crash_after_ms=MS` makes the VM
//! die, `fake_ignore_stop=1` ignores stop requests, `fake_drop_stop=1` closes the control
//! connection on a stop request without acknowledging it, and then exits as after an
//! acknowledged stop, `fake_exit_delay_ms=MS` delays the exit after
//! an acknowledged stop, `fake_ignore_cancel=1` ignores cancellation,
//! `fake_console_bytes=N` emits up to 16 MiB of `x` bytes on a run's console, and
//! `fake_report_before_console=1` writes a run's report before console output or its boot delay.
//! `fake_boot_diagnostics=1` emits console output and a binary log before control attachment.
//! `fake_refuse_attach=1` refuses attachment after the endpoint has accepted its client.
//! `fake_foreground_gate=boot|console|connect|handshake|keys` synchronizes foreground regressions.
//! The `boot` gate holds the control endpoint until its private directory has a `release` file.
//! `fake_refuse_maps=1` fails every `MAPS` request like a guest that cannot mount a mapped path.
//! The command line is recorded in `fake-openvmm-<token>.json` next to the
//! kernel, and each connection to the control endpoint that the fake accepts adds a line to
//! `fake-openvmm-<token>-sessions.log` there, so that a test can tell whether a host connected.
//!
//! The fake also serves the sandbox profile of `nvx sandbox`, which a
//! `--microvm-sandbox-block` option selects: a read-only `distro` layer and a `scratch` disk,
//! each an existing file, with `nvx_sandbox=1`, `nvx_entrypoint=`, and
//! `nvx_hostname=` on the kernel command line, or, for a RAM-backed overlay, which one
//! `nvx_overlay_upper=ramfs` there requests, as OpenVMM reads it, the `distro` layer alone. Like
//! OpenVMM, it refuses every other role, the retired `runtime` and `custom` layers included,
//! and opens each block device at the
//! path that its option names, the layer read-only and the scratch disk for reading and writing,
//! and holds them until it exits; it reads them whole, and records what each held, with its role
//! and path, in `fake-openvmm-<token>-blocks.json` next to the kernel. The
//! `fake_block_delay_ms=MS` token delays the opens. With `--microvm-lifecycle managed`, it serves
//! the control console as above, and maps the sandbox's shares as above too: from the children of
//! the aggregate export at `/run/nvx/hostfs/root`, as many as `nvx_maps=` announces, which `MAPS`
//! requests deliver; it refuses a `--mount` share and `nvx_share=` tokens. With
//! `--microvm-lifecycle one-shot` and `--virtio-console console`, it takes the shares through one
//! `--mount` or the children of an aggregate at `/run/nvx/shares`, which `nvx_share=` tokens
//! place, and whose guest targets of directory shares are directories that a workload can enter;
//! it reads no capability and serves no control console: it runs the entrypoint and arguments of
//! the kernel command line with its own standard streams, `/bin/echo` printing its arguments,
//! `/bin/sleep` sleeping for its argument in seconds, `/bin/true` and `/bin/false` exiting with 0
//! and 1, and any other program not found with 127, then writes an outcome report
//! of operation `run` if `--microvm-report` asks for one, and exits with the workload's status,
//! or with `STATUS` if the kernel command line has `fake_exit_status=STATUS`.
//!
//! The fake also runs the microVMs of `nvx run`, whose command lines have
//! neither a `--microvm-lifecycle` nor a sandbox block device, on the terminal or a boot-console
//! listener. A cold library launch also supplies the authenticated control endpoint and
//! `--guest-shutdown-action exit`, without selecting a lifecycle through an OpenVMM flag. Such a command
//! line takes `--processors` and at most one `--cpu-profile`, shares through one `--mount` or the
//! children of an aggregate at `/run/nvx/shares`, whose relative policy paths name paths in the
//! only share, as OpenVMM resolves them, and either boots a guest, with `--memory`, an existing
//! `--kernel` and `--initrd`, and `--virtio-console console`, but no `--memory-capacity`, which
//! OpenVMM takes only for a capture, or restores a snapshot, with `--restore-snapshot`, optional
//! `--restore-processors`, `--restore-memory`, and `--restore-ready-path`, and at most one
//! `--virtio-console`, `console` or `none`. It runs no guest: after `fake_boot_delay_ms=MS`,
//! it prints that it booted or restored the microVM on standard output, writes an outcome report of
//! operation `run` if `--microvm-report` asks for one, and exits with 0, or with `STATUS` if the
//! kernel command line, which such a command line may omit, has `fake_exit_status=STATUS`. A
//! restore whose snapshot directory does not exist fails with status 1 and writes no report. A
//! restore records its command line next to its snapshot, since it has no kernel. The outcome
//! reports of sandboxes and of these runs take the form of OpenVMM's. As OpenVMM does, a managed
//! VM's report names the operation `managed` only if `--microvm-lifecycle` selects its lifecycle,
//! and `run` if the CLI's tokens do.
//!
//! As OpenVMM does, a restore checks its `--virtio-console` against the attachment of the boot
//! console, `console:microvm-virtio0`, that the machine contract of the snapshot's manifest holds,
//! which the fake decodes on its own: it requires `--virtio-console console` of a snapshot whose
//! boot console was on the terminal, whose attachment has the reconnect policy
//! `require-inherited-attachment`, and refuses it of any other, takes `--virtio-console none` of a
//! snapshot whose boot console was disconnected, with the policy `discard-while-disconnected`, and
//! refuses any `--virtio-console` of a snapshot without a boot console. A restore that fails the
//! check, or whose manifest it cannot decode, fails with status 1, with OpenVMM's message, and
//! writes no report. Since it restores no saved state, the fake takes a snapshot directory without
//! a manifest for one without a boot console.
//!
//! A run's kernel command line may also give the guest the CLI's own tokens of a blockless launch,
//! which the shell `/init` reads in place of the tokens that OpenVMM adds for its
//! `--microvm-lifecycle` and `--microvm-workload-identity`: the mode, `nvx_mode=one-shot` or
//! `nvx_mode=managed`, and the workload identity, `nvx_identity=UID:GID` of decimal IDs, which
//! both modes require of a workload, beside `nvx_workload_account=create` and the `nvx_share=`
//! tokens of its shares.
//! In the one-shot mode, the default, a run whose command line names one absolute
//! `nvx_entrypoint=` runs it with its `nvx_arg=` arguments, as a one-shot sandbox does, and one
//! that names none boots on the terminal, as above. In the managed mode, a run takes the options of
//! a managed launch, with `--virtio-console none` in place of the boot console, serves the control
//! console as a managed launch does, and the guest targets of its directory shares are
//! directories that a workload can enter. A restore resumes the guest that its snapshot saved,
//! whatever CLI tokens its command line has.
//! The fake keeps literals of its own of the NVX tokens that it emulates.
//!
//! The fake also runs the VMs of templates' captures, whose command lines have no
//! `--microvm-lifecycle`, a `distro` layer and a `scratch` disk on sandbox block devices and no
//! share, `--snapshot-destination`, `--snapshot-tier platform`, a nonzero
//! `--snapshot-generation-id` of 32 hexadecimal digits, the options of a cold boot of a run with
//! a `--memory-capacity` that is a multiple of 128 MiB, `nvx_sandbox=1` on the kernel command
//! line, alone or followed by a canonical `maxcpus=` of 1, 2, 4, or 8 of its `--processors`, then
//! by kernel tuning parameters that OpenVMM admits on a capture's command line, each at most once,
//! `--virtio-console none`, the control console with its capability on standard input, and an
//! outcome report. On Unix, the
//! control console's socket must be in the directory of the snapshot's destination, as above. The
//! fake serves no control session of a capture, which the host opens none of. Like OpenVMM, it
//! opens each block device itself, at its path, without following a link, and on Windows sharing
//! only reads and deletion, so that its open fails while another handle may write the file; on
//! Linux, a read lease, which no process may take of a file that a handle holds open for writing,
//! finds such a handle. It records each device's role, path, and length, and whether it found a
//! writer, in the blocks dump. It then backs the RAM with a sparse file beside the destination, and
//! does what `fake-openvmm-capture.json` next to the kernel asks, a JSON object of these fields,
//! each optional but `manifest`:
//!
//! - `manifest`: the manifest to publish, which the fake copies, since it reads none;
//! - `stateLen`: the length of the saved state to publish, 0 by default;
//! - `outcome`: `publish`, the default, which stages the snapshot beside the destination, with the
//!   RAM as a hard link to the file that backed it, renames it to the destination, and reports
//!   the capture's success; `fail`, a guest that fails with `status` before it captures;
//!   `publish-then-fail`, a VMM that publishes the snapshot and then fails to tear the VM down,
//!   which reports `teardown-failure` and exits with 1; `hang` and `publish-then-hang`, a VM that
//!   never ends; and `crash`, a VMM that exits with 3, without a report;
//! - `status`: the guest's status of `fail`, 1 by default;
//! - `active`: a file that the fake creates as it starts, failing if it exists, which holds its
//!   process ID, and which it removes as it ends, unless it is killed, so that a test sees whether
//!   two captures overlapped, and which VMM a capture left;
//! - `delayMs`: how long the guest boots before it captures, 0 by default;
//! - `keepMemory`: whether the fake leaves the file that backed the RAM, as OpenVMM leaves it when
//!   it ends abruptly.
//!
//! On Unix, the snapshot's directory and files are private to the current user, as OpenVMM's are;
//! on Windows, they take the access of the destination's directory, while OpenVMM gives them its
//! own, which the store's unit tests apply.
//!
//! Like OpenVMM, the fake takes `--net` only with `--network-profile portable`, and only to boot a
//! guest: a restore takes the addressing of its NIC from its snapshot, so it refuses `--net`, and
//! takes `--network-profile` alone, which a boot refuses.
//!
//! Every `--mount-deny`, `--mount-allow`, and `--mount-write` path of a launch must exist in a
//! shared directory. Like OpenVMM, the fake attributes each one to the share whose root contains
//! it once it has resolved both, so a root that is relative to the working directory, as
//! `nvx run` passes it, contains the absolute paths below it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::nvxs::ErrorCode;
use crate::protocol::{
    APP_CANCEL, APP_ERROR, APP_EXEC, APP_HEADER_LEN, APP_MAPS, APP_PING, APP_READY, APP_STDERR,
    APP_STDOUT, APP_STOP, APP_STOPPED, BUSY, CAPABILITY_LEN, CWD_FAILED, INVALID_REQUEST,
    LAUNCH_FAILED, MAPPING_FAILED, MAPPINGS_INCOMPLETE, MAPS_TOKEN, MAX_HOST_MAPPINGS, MapsPayload,
    OUTER_DATA, OUTER_ERROR, OUTER_HEADER_LEN, OUTER_HOST_ATTACH, OUTER_READY, OUTER_WAIT,
    OuterHeader, UNSUPPORTED_OPERATION, decode_exec_payload, decode_maps_payload,
    decode_outer_header, encode_outer, v2,
};

/// Largest workload-output frame emitted by the fake guest.
const OUTPUT_CHUNK_BYTES: usize = 32 * 1024;
/// The token with which a launch asks the guest for a workload account.
const WORKLOAD_ACCOUNT_TOKEN: &str = "nvx_workload_account=create";
/// The CLI's token of the mode of a blockless launch, `one-shot` or `managed`, which the guest
/// reads in place of the lifecycle of OpenVMM's `--microvm-lifecycle`.
const MODE_TOKEN: &str = "nvx_mode=";
/// The CLI's token of the workload identity of a blockless launch, `UID:GID`, which the guest
/// reads in place of the identity of OpenVMM's `--microvm-workload-identity`.
const IDENTITY_TOKEN: &str = "nvx_identity=";
/// The UID of the workloads of a launch that names no identity: the guest's `nobody`.
const DEFAULT_WORKLOAD_UID: u32 = 65534;

/// The guest directory at which the host mounts the aggregate export.
const GUEST_EXPORT: &str = "/run/nvx/hostfs/root";

/// What OpenVMM writes to its log once its VM worker cannot set up the io-uring of a disk, as
/// when `io_uring_setup` fails with `ENOMEM`: a line of its trace, then its fatal error.
const IO_URING_SETUP_FAILURE: &str = "   0.005104861s  INFO worker_new{ name=\"VmWorker\" \
                                      action=\"new\"}: time ABI rates declared
fatal error: failed to launch vm worker

Caused by:
    0: failed to launch worker
    1: failed to resolve resource of type virtio:virtio-blk
    2: failed to resolve resource of type disk_handle:block
    3: failed to create new device
    4: failed to set up io-uring
    5: Cannot allocate memory (os error 12)
";

/// Bytes in a MiB.
const MIB: u64 = 1024 * 1024;

/// The granularity of the RAM capacity of a capture's VM, which OpenVMM requires.
const MEMORY_CAPACITY_ALIGNMENT: u64 = 128 * MIB;

/// The size of a logical block of a sandbox block device, of which a capture's devices' lengths
/// are multiples.
const LOGICAL_BLOCK_SIZE: u64 = 512;

/// Name of the scenario of a template's capture, next to the kernel.
const CAPTURE_SCENARIO_NAME: &str = "fake-openvmm-capture.json";

/// The refusal of a capture whose kernel command line is not a template's.
const CAPTURE_COMMAND_LINE: &str = "a capture's kernel command line is nvx_sandbox=1, alone or \
                                    with a canonical maxcpus= of 1, 2, 4, or 8 of its processors, \
                                    then kernel tuning parameters that OpenVMM admits, each at \
                                    most once";

/// The kernel tuning parameters that OpenVMM admits on the command line of a capture of its
/// platform tier, each parameter at most once.
const KERNEL_TUNING_PARAMETERS: [&str; 13] = [
    "mitigations=off",
    "mitigations=auto",
    "mitigations=auto,nosmt",
    "no_timer_check",
    "quiet",
    "loglevel=0",
    "loglevel=1",
    "loglevel=2",
    "loglevel=3",
    "loglevel=4",
    "loglevel=5",
    "loglevel=6",
    "loglevel=7",
];

/// Prefix of the name of the file that backs the RAM of a capture's VM, beside the snapshot's
/// destination, which the process ID of the VMM follows.
const MEMORY_FILE_PREFIX: &str = ".openvmm-microvm-memory-";

/// Name of the manifest of a snapshot.
const SNAPSHOT_MANIFEST: &str = "manifest.bin";
/// Name of the RAM of a snapshot.
const SNAPSHOT_MEMORY: &str = "memory.bin";
/// Name of the saved state of a snapshot.
const SNAPSHOT_STATE: &str = "state.bin";

mod recapture_network;

/// The stable ID of the attachment of the boot console in a snapshot's machine contract.
const BOOT_CONSOLE: &str = "console:microvm-virtio0";
/// The reconnect policy of a boot console that a capture attached to the terminal, with
/// `--virtio-console console`.
const INHERITED_ATTACHMENT: &str = "require-inherited-attachment";
/// The reconnect policy of a boot console that a capture left disconnected, with
/// `--virtio-console none`.
const DISCONNECTED_ATTACHMENT: &str = "discard-while-disconnected";

/// `NAME=VALUE` variables in the order in which a workload's `environ` lists them.
type Environment = Vec<(String, String)>;

/// Sets `name` like `putenv`: in place when it exists, and at the end otherwise.
fn set_variable(environment: &mut Environment, name: &str, value: &str) {
    match environment
        .iter_mut()
        .find(|(existing, _)| existing == name)
    {
        Some(entry) => value.clone_into(&mut entry.1),
        None => environment.push((name.to_owned(), value.to_owned())),
    }
}

/// What BusyBox's `sh` does to the environment of everything that it starts: it raises `SHLVL`
/// and exports its working directory as `PWD`, replacing the values of the same names that it
/// received. It keeps every other variable.
fn start_shell(environment: &mut Environment, cwd: &str) {
    let level = environment
        .iter()
        .find(|(name, _)| name == "SHLVL")
        .map_or(0, |(_, value)| atoi(value));
    // BusyBox exports `atoi(SHLVL) + 1` as an unsigned integer, so `4294967295` and `-1`
    // become `0`, and `-3` becomes `4294967294`.
    set_variable(
        environment,
        "SHLVL",
        &level.wrapping_add(1).cast_unsigned().to_string(),
    );
    set_variable(environment, "PWD", cwd);
}

/// musl's `atoi`, which the guest's BusyBox uses: it skips leading whitespace, takes an
/// optional sign and the digits that follow, wraps around on overflow, and stops at the first
/// other character, so `7x` is 7 and a value without digits is 0.
fn atoi(value: &str) -> i32 {
    let value = value.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let magnitude = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0i32, |n, digit| {
            n.wrapping_mul(10).wrapping_add(i32::from(digit - b'0'))
        });
    if negative {
        magnitude.wrapping_neg()
    } else {
        magnitude
    }
}

/// The lifecycle that the command line selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// `--microvm-lifecycle managed`, or `nvx_mode=managed` of a run: the guest serves the control
    /// console until a stop.
    Managed,
    /// `--microvm-lifecycle one-shot` of a sandbox, or a run that names a workload in the CLI's
    /// one-shot mode: the guest runs its entrypoint once, and OpenVMM exits with its status.
    OneShot,
    /// Neither a lifecycle, a sandbox block device, nor a workload of the CLI's tokens: the
    /// microVM that `nvx run` boots, or restores from a snapshot, on the terminal, which
    /// OpenVMM runs until the guest shuts down.
    Run,
    /// No lifecycle, sandbox block devices, and a snapshot destination: the VM of a template's
    /// capture, which its guest captures, after which OpenVMM exits.
    Capture,
}

/// The options of a template's capture.
#[derive(Debug, Clone)]
struct CaptureOptions {
    /// The snapshot's destination, which must not exist.
    destination: PathBuf,
    /// The RAM, in bytes.
    memory: u64,
    /// The scenario of the capture, `fake-openvmm-capture.json` next to the kernel.
    scenario: PathBuf,
}

/// Parsed OpenVMM-compatible command line and fake-specific test controls.
struct Options {
    /// Name of the executable, which prefixes the fake's diagnostics.
    program: String,
    /// The lifecycle.
    lifecycle: Lifecycle,
    /// Whether `--microvm-lifecycle` selected the lifecycle, rather than the CLI's tokens.
    lifecycle_option: bool,
    /// Whether the command line launches the sandbox profile of `nvx sandbox`: a container
    /// over EROFS layers and an ext4 scratch disk.
    sandbox: bool,
    /// Whether the command line is a run of `nvx run`, with neither a `--microvm-lifecycle`
    /// nor a sandbox block device, whatever the mode that the CLI's tokens name.
    run: bool,
    /// The snapshot directory that a run restores, or `None` for a cold boot.
    restore: Option<PathBuf>,
    /// The `--virtio-console` of a run's restore, which the restore checks against its snapshot.
    restore_console: Option<String>,
    /// The listener attachment of a cold library launch's boot console.
    boot_console: Option<String>,
    /// Control endpoint at which the fake accepts host sessions; empty for a one-shot run.
    endpoint: String,
    /// Path to the synthetic OpenVMM outcome report, which a one-shot run may omit.
    report: Option<PathBuf>,
    /// Backend name recorded in the synthetic report.
    hypervisor: String,
    /// Path that receives the parsed command-line dump.
    args_dump: PathBuf,
    /// Path that receives the mounted-host-path dump.
    maps_dump: PathBuf,
    /// Path that receives what the sandbox block devices held.
    blocks_dump: PathBuf,
    /// The sandbox block devices: their roles and paths, and whether each is read-only.
    blocks: Vec<SandboxBlock>,
    /// Artificial delay before the fake opens the sandbox block devices.
    block_delay: Duration,
    /// Path that receives a line for each control connection that the fake accepts.
    sessions_log: PathBuf,
    /// Status with which to stop immediately after launch, when requested.
    exit_on_start: Option<u8>,
    /// Whether the launch fails as OpenVMM's does once its VM worker cannot set up the io-uring
    /// of a disk.
    vmm_failure: bool,
    /// Status published after closing a waiting attachment, when requested.
    exit_during_attach: Option<u8>,
    /// Status with which a one-shot workload ends instead of its own, when requested.
    exit_status: Option<i32>,
    /// Artificial delay before the fake guest becomes ready.
    boot_delay: Duration,
    /// Artificial delay with the host attached but no guest yet.
    guest_delay: Duration,
    /// Whether the boot console emits the binary-output regression fixture.
    binary_console: bool,
    /// Number of bytes in the sustained-console regression fixture.
    console_bytes: usize,
    /// Whether a run publishes its regression report before console output or boot delay.
    report_before_console: bool,
    /// Whether boot emits the early-console and binary-log regression fixtures.
    boot_diagnostics: bool,
    /// Whether the control handshake refuses even the correct credential.
    refuse_attach: bool,
    /// The wait phase and private directory of a synchronized foreground-failure fixture.
    foreground_gate: Option<(String, PathBuf)>,
    /// Artificial delay before the fake OpenVMM crashes, when requested.
    crash_after: Option<Duration>,
    /// Whether stop requests are deliberately left unanswered.
    ignore_stop: bool,
    /// Whether a stop request closes the control connection without its acknowledgement.
    drop_stop: bool,
    /// Artificial delay between the acknowledgement of a stop and the exit.
    exit_delay: Duration,
    /// Whether cancellation requests are deliberately ignored.
    ignore_cancel: bool,
    /// Whether host-mapping requests are deliberately refused.
    refuse_maps: bool,
    /// UID whose account and environment the fake guest models.
    workload_uid: u32,
    /// Host directories of the aggregate export, in child order.
    children: Vec<PathBuf>,
    /// Number of host mappings that the kernel command line announces.
    maps: usize,
    /// The guest directories at which the directory shares of a sandbox, or of a run in a mode of
    /// the CLI's tokens, appear.
    share_targets: Vec<String>,
    /// The entrypoint and arguments of a sandbox, or of a run's one-shot workload, from its kernel
    /// command line.
    workload: Vec<String>,
    /// The network policy of the command line, as OpenVMM summarizes it in its report.
    network: NetworkSummary,
    /// The options of a template's capture, for [`Lifecycle::Capture`].
    capture: Option<CaptureOptions>,
}

impl Options {
    /// A configured destination takes precedence even when the VM exits without capturing.
    fn managed_operation(&self) -> &'static str {
        if self.capture.is_some() {
            "capture"
        } else if self.lifecycle_option {
            "managed"
        } else {
            "run"
        }
    }
}

/// The network policy of a command line, as the `network_policy` section of OpenVMM's outcome
/// report summarizes it.
#[derive(Debug, Clone, Default)]
struct NetworkSummary {
    /// Whether any network option was given.
    requested: bool,
    /// `rules`, `deny-all`, `allow-all`, or `none`.
    mode: &'static str,
    /// The number of `--network-egress-allow` rules.
    allow: usize,
    /// The number of `--network-egress-deny` rules.
    deny: usize,
    /// `allow`, `deny`, or `none`.
    host_loopback: &'static str,
}

/// A host path mapped into the guest.
#[derive(serde::Serialize)]
struct Mapped {
    /// Path relative to the guest's mount of the export.
    source: String,
    /// Guest path at which the host path appears.
    target: String,
    /// Whether the guest mounts it read-only.
    read_only: bool,
    /// Whether the host path is a directory rather than a regular file.
    directory: bool,
}

/// A sandbox block device of the command line.
#[derive(Debug, Clone)]
struct SandboxBlock {
    /// Its role: `distro` or `scratch`.
    role: String,
    /// The path of its file, as the option names it.
    path: PathBuf,
    /// Whether the guest sees it read-only, as a layer.
    read_only: bool,
}

/// What a sandbox block device held when the fake opened it.
#[derive(serde::Serialize)]
struct OpenedBlock {
    /// Its role.
    role: String,
    /// The path at which the fake opened it.
    path: String,
    /// Its content, with invalid UTF-8 replaced.
    content: String,
}

/// Runs the fake OpenVMM with the process's arguments and standard input, as an executable's
/// `main` does, and returns its exit status.
pub fn main() -> ExitCode {
    let program = program_name();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse(&program, &arguments) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{program}: {message}");
            return ExitCode::from(2);
        }
    };
    let _ = fs::write(
        &options.args_dump,
        serde_json::to_vec(&arguments).unwrap_or_default(),
    );
    if let Some(code) = options.exit_on_start {
        eprintln!("{program}: failing the launch as requested");
        return ExitCode::from(code);
    }
    if options.vmm_failure {
        write_report(&options, options.managed_operation(), "vmm-failure", 1);
        eprint!("{IO_URING_SETUP_FAILURE}");
        return ExitCode::from(1);
    }
    thread::sleep(options.block_delay);
    // OpenVMM opens its disks as it builds the VM, and holds them until it exits.
    let opened = if options.lifecycle == Lifecycle::Capture {
        open_capture_blocks(&options)
    } else {
        open_blocks(&options)
    };
    let _blocks = match opened {
        Ok(blocks) => blocks,
        Err(message) => {
            eprintln!("{program}: {message}");
            return ExitCode::from(2);
        }
    };
    let launch_capability = if options.boot_console.is_some() {
        match read_capability() {
            Ok(capability) => Some(capability),
            Err(message) => {
                eprintln!("{program}: {message}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    if let Err(error) = foreground_gate(&options, "console") {
        eprintln!("{program}: {error}");
        return ExitCode::from(1);
    }
    let mut console = match boot_console(&options) {
        Ok(console) => console,
        Err(error) => {
            eprintln!("{program}: {error}");
            return ExitCode::from(1);
        }
    };
    if let Err(error) = foreground_gate(&options, "keys") {
        eprintln!("{program}: {error}");
        return ExitCode::from(1);
    }
    if options.boot_diagnostics {
        let written = console
            .write_all(b"boot-console before control\n")
            .and_then(|()| console.flush())
            .and_then(|()| io::stderr().write_all(b"boot-log:\xff\x80\xc3"))
            .and_then(|()| io::stderr().flush());
        if let Err(error) = written {
            eprintln!("{program}: {error}");
            return ExitCode::from(1);
        }
    }
    if options.report_before_console
        && matches!(options.lifecycle, Lifecycle::OneShot | Lifecycle::Run)
    {
        let status = options.exit_status.unwrap_or(0);
        write_report(
            &options,
            "run",
            if status == 0 { "success" } else { "guest-exit" },
            status,
        );
    }
    let ended = match options.lifecycle {
        Lifecycle::OneShot => Some(run_one_shot(&options, &mut console)),
        Lifecycle::Run => Some(run_microvm(&options, &mut console)),
        Lifecycle::Capture => Some(run_capture(&options)),
        Lifecycle::Managed => None,
    };
    if let Some(status) = ended {
        if let Err(error) = console.flush() {
            eprintln!("{program}: {error}");
            return ExitCode::from(1);
        }
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return exit_code(status);
    }
    let capability = match launch_capability {
        Some(capability) => capability,
        None => match read_capability() {
            Ok(capability) => capability,
            Err(message) => {
                eprintln!("{program}: {message}");
                return ExitCode::from(2);
            }
        },
    };
    if let Some((phase, directory)) = options.foreground_gate.clone()
        && phase != "boot"
    {
        thread::spawn(move || {
            while !directory.join("release").is_file() {
                thread::sleep(Duration::from_millis(5));
            }
            if let Err(error) = console
                .write_all(b"gated foreground output\n")
                .and_then(|()| console.flush())
            {
                eprintln!("gated console output failed: {error}");
            }
        });
    }
    if let Err(error) = foreground_gate(&options, "connect") {
        eprintln!("{program}: {error}");
        return ExitCode::from(1);
    }
    if let Err(error) = foreground_gate(&options, "boot") {
        eprintln!("{program}: {error}");
        return ExitCode::from(1);
    }
    thread::sleep(options.boot_delay);
    if let Some(after) = options.crash_after {
        thread::spawn(move || {
            thread::sleep(after);
            std::process::exit(3);
        });
    }
    match serve(&options, &capability) {
        Ok(()) => {
            if let Some(code) = options.exit_during_attach {
                thread::sleep(options.exit_delay);
                write_report(
                    &options,
                    options.managed_operation(),
                    "guest-exit",
                    i32::from(code),
                );
                ExitCode::from(code)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("{program}: {error}");
            ExitCode::from(1)
        }
    }
}

/// Holds the boot phase until its release file, or another phase until the CLI's verified stop.
fn foreground_gate(options: &Options, phase: &str) -> io::Result<()> {
    if let Some((requested, directory)) = &options.foreground_gate
        && requested == phase
    {
        let record = serde_json::json!({"pid": std::process::id(), "phase": phase});
        fs::write(directory.join("phase.tmp"), serde_json::to_vec(&record)?)?;
        fs::rename(directory.join("phase.tmp"), directory.join("phase.json"))?;
        if phase == "boot" {
            let release = directory.join("release");
            loop {
                match fs::metadata(&release) {
                    Ok(metadata) if metadata.is_file() => return Ok(()),
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "foreground gate release is not a file: {}",
                                release.display()
                            ),
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        loop {
            thread::park();
        }
    }
    Ok(())
}

/// Returns `status` for [`main`] to return, or exits with it if `ExitCode` cannot hold it.
///
/// Returning from `main`, rather than calling `std::process::exit`, lets the C runtime run its exit
/// handlers, which `std::process::exit` skips on Windows: among them is the one with which a
/// coverage build writes its profile.
fn exit_code(status: i32) -> ExitCode {
    match u8::try_from(status) {
        Ok(status) => ExitCode::from(status),
        Err(_) => std::process::exit(status),
    }
}

/// Opens the sandbox block devices of `options` as OpenVMM opens them, a layer read-only and the
/// scratch disk for reading and writing, reads each whole, and records what each held in the
/// blocks dump. Returns the open files, which the caller holds until it exits, as OpenVMM holds
/// its disks.
fn open_blocks(options: &Options) -> Result<Vec<fs::File>, String> {
    let mut files = Vec::new();
    let mut opened = Vec::new();
    for block in &options.blocks {
        let failed = |error: io::Error| {
            format!(
                "cannot open the {} block device {}: {error}",
                block.role,
                block.path.display()
            )
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(!block.read_only)
            .open(&block.path)
            .map_err(failed)?;
        let mut content = Vec::new();
        file.read_to_end(&mut content).map_err(failed)?;
        opened.push(OpenedBlock {
            role: block.role.clone(),
            path: block.path.display().to_string(),
            content: String::from_utf8_lossy(&content).into_owned(),
        });
        files.push(file);
    }
    if !opened.is_empty() {
        let _ = fs::write(
            &options.blocks_dump,
            serde_json::to_vec(&opened).unwrap_or_default(),
        );
    }
    Ok(files)
}

/// What the fake found of a block device of a template's capture as it opened it.
#[derive(serde::Serialize)]
struct CheckedBlock {
    /// Its role: `distro` or `scratch`.
    role: String,
    /// The path at which the fake opened it.
    path: String,
    /// Its length, in bytes.
    length: u64,
    /// Whether a handle through which a process could write the file was open as the fake opened
    /// it, or `null` if the fake could not tell.
    writers: Option<bool>,
}

/// Opens the block devices of a template's capture as OpenVMM opens them, at their paths: the
/// `distro` layer read-only and the scratch disk for reading and writing, each without following
/// a link, and on Windows sharing only reads and deletion. Checks that each is a regular file
/// whose length is a nonzero multiple of 512 bytes, without reading it, and records in the blocks
/// dump each one's role, path, and length, and whether a handle through which a process could
/// write it was open. Returns the open files, which the caller holds until it exits.
fn open_capture_blocks(options: &Options) -> Result<Vec<fs::File>, String> {
    let mut files = Vec::new();
    let mut checked = Vec::new();
    for block in &options.blocks {
        let failed = |error: io::Error| {
            format!(
                "cannot open the {} block device {}: {error}",
                block.role,
                block.path.display()
            )
        };
        let (file, writers) = open_unshared(&block.path, !block.read_only).map_err(failed)?;
        let metadata = file.metadata().map_err(failed)?;
        let length = metadata.len();
        if !metadata.is_file() || length == 0 || !length.is_multiple_of(LOGICAL_BLOCK_SIZE) {
            return Err(format!(
                "the {} block device {} is not a regular file whose length is a nonzero multiple \
                 of {LOGICAL_BLOCK_SIZE} bytes",
                block.role,
                block.path.display()
            ));
        }
        checked.push(CheckedBlock {
            role: block.role.clone(),
            path: block.path.display().to_string(),
            length,
            writers,
        });
        files.push(file);
    }
    let _ = fs::write(
        &options.blocks_dump,
        serde_json::to_vec(&checked).unwrap_or_default(),
    );
    Ok(files)
}

/// Opens the file `path` without following a link, for writing too if `write` is set, and returns
/// it, with whether a handle through which a process could write it was open, as
/// [`writers_of`] finds it.
#[cfg(unix)]
fn open_unshared(path: &Path, write: bool) -> io::Result<(fs::File, Option<bool>)> {
    use std::os::unix::fs::OpenOptionsExt;

    let open = |write: bool| {
        OpenOptions::new()
            .read(true)
            .write(write)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
    };
    let reader = open(false)?;
    let writers = writers_of(&reader);
    let file = if write { open(true)? } else { reader };
    Ok((file, writers))
}

/// Opens the file `path` as OpenVMM opens a snapshot-capable block device on Windows: the file
/// itself rather than the target of a reparse point, for writing too if `write` is set, sharing
/// only reads and deletion. The open fails while another handle may write the file, so none was
/// open once it succeeds, and none can be opened while the fake holds the file.
#[cfg(windows)]
fn open_unshared(path: &Path, write: bool) -> io::Result<(fs::File, Option<bool>)> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };

    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    Ok((file, Some(false)))
}

/// Returns whether a handle, of any process, holds the file that `reader` holds open for reading
/// only open for writing: `Some(false)` once the fake has taken a read lease of the file, which
/// Linux grants no process while a handle may write the file, and has given it up; and `None` if
/// the file's file system grants no lease. A process that another started holds copies of the
/// other's handles until it runs its program, so the fake tries again for a second.
#[cfg(target_os = "linux")]
fn writers_of(reader: &fs::File) -> Option<bool> {
    use std::os::fd::AsRawFd;

    use nix::libc::{EAGAIN, F_RDLCK, F_SETLEASE, F_UNLCK, fcntl};

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        // SAFETY: the descriptor is open for as long as `reader` is borrowed, and F_SETLEASE
        // takes an integer.
        if unsafe { fcntl(reader.as_raw_fd(), F_SETLEASE, F_RDLCK) } == 0 {
            // SAFETY: as above.
            unsafe { fcntl(reader.as_raw_fd(), F_SETLEASE, F_UNLCK) };
            return Some(false);
        }
        if io::Error::last_os_error().raw_os_error() != Some(EAGAIN) {
            return None;
        }
        if Instant::now() >= deadline {
            return Some(true);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Returns `None`: the fake cannot tell whether a handle of another process may write a file on
/// Unix hosts other than Linux.
#[cfg(all(unix, not(target_os = "linux")))]
fn writers_of(_reader: &fs::File) -> Option<bool> {
    None
}

/// Runs the entrypoint of a one-shot sandbox, or of a run's one-shot workload, with its output on
/// the fake's own, as OpenVMM runs the guest on its console, writes the outcome report, and returns
/// the status with which OpenVMM exits: the workload's.
///
/// The entrypoint is `/bin/echo`, which prints its arguments, `/bin/sleep`, which sleeps for its
/// argument in seconds, `/bin/true` or `/bin/false`, or any other program, which is not found;
/// the `fake_exit_status=STATUS` token replaces the status.
fn run_one_shot(options: &Options, console: &mut dyn Write) -> i32 {
    let (program, arguments) = options
        .workload
        .split_first()
        .map_or(("", &[][..]), |(program, arguments)| {
            (program.as_str(), arguments)
        });
    let status = match program {
        "/bin/echo" => {
            if let Err(error) = writeln!(console, "{}", arguments.join(" ")) {
                eprintln!("{}: {error}", options.program);
                return 1;
            }
            0
        }
        "/bin/sleep" => {
            let seconds = arguments
                .first()
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|seconds| seconds.is_finite())
                .unwrap_or(0.0);
            thread::sleep(Duration::from_secs_f64(seconds.clamp(0.0, 3600.0)));
            0
        }
        "/bin/true" => 0,
        "/bin/false" => 1,
        _ => {
            eprintln!("{}: {program}: not found", options.program);
            127
        }
    };
    let status = options.exit_status.unwrap_or(status);
    let (category, status_code) = if status == 0 {
        ("success", 0)
    } else {
        ("guest-exit", status)
    };
    write_report(options, "run", category, status_code);
    status
}

/// Boots or restores the microVM of a run of `nvx run`, as OpenVMM runs it on
/// the terminal, and returns the status with which OpenVMM exits.
///
/// No guest runs. After the `fake_boot_delay_ms` delay, a cold boot prints `PROGRAM: booted the
/// microVM`, and the restore of an existing snapshot directory `PROGRAM: restored the microVM`,
/// on standard output; then the run writes its outcome report and ends with 0, or with the status
/// of the `fake_exit_status=STATUS` token. A restore without its snapshot directory fails with 1,
/// as OpenVMM fails a restore that it cannot read, and so does one whose console
/// [`check_restored_console`] refuses; neither writes a report.
fn run_microvm(options: &Options, console: &mut dyn Write) -> i32 {
    thread::sleep(options.boot_delay);
    let message = match &options.restore {
        Some(snapshot) if !snapshot.is_dir() => {
            eprintln!(
                "{}: cannot restore {}: no such snapshot directory",
                options.program,
                snapshot.display()
            );
            return 1;
        }
        Some(snapshot) => {
            if let Err(message) =
                check_restored_console(snapshot, options.restore_console.as_deref())
            {
                eprintln!("{}: {message}", options.program);
                return 1;
            }
            format!("{}: restored the microVM", options.program)
        }
        None => format!("{}: booted the microVM", options.program),
    };
    let written = if options.binary_console {
        console.write_all(&[b'A', 0xff, 0x80, b'\n'])
    } else if options.console_bytes != 0 {
        let buffer = [b'x'; 8192];
        (0..options.console_bytes)
            .step_by(buffer.len())
            .try_for_each(|offset| {
                console.write_all(&buffer[..buffer.len().min(options.console_bytes - offset)])
            })
    } else {
        writeln!(console, "{message}")
    };
    if let Err(error) = written {
        eprintln!("{}: {error}", options.program);
        return 1;
    }
    let status = options.exit_status.unwrap_or(0);
    let (category, status_code) = if status == 0 {
        ("success", 0)
    } else {
        ("guest-exit", status)
    };
    write_report(options, "run", category, status_code);
    status
}

/// Checks `requested`, the `--virtio-console` of the restore of the snapshot in the directory
/// `snapshot`, against the attachment of the snapshot's boot console, as OpenVMM checks it, and
/// fails with OpenVMM's message.
fn check_restored_console(snapshot: &Path, requested: Option<&str>) -> Result<(), String> {
    let refused = |message: &str| Err(message.to_owned());
    match (boot_console_policy(snapshot)?.as_deref(), requested) {
        (None, None) => Ok(()),
        (None, Some(_)) => {
            refused("a restore-time virtio-console cannot be added to a snapshot without one")
        }
        (Some(INHERITED_ATTACHMENT), Some("console")) => Ok(()),
        (Some(INHERITED_ATTACHMENT), None) => {
            refused("snapshot requires --virtio-console console as a replacement attachment")
        }
        (Some(INHERITED_ATTACHMENT), Some(_)) => {
            refused("snapshot microVM console identity is not canonical")
        }
        // The fake takes the attachments that it does not model, such as a listener's, as OpenVMM
        // takes a listener's: without a replacement.
        (Some(DISCONNECTED_ATTACHMENT), Some("none")) | (Some(_), None) => Ok(()),
        (Some(_), Some(_)) => {
            refused("restore-time virtio-console does not match the snapshot attachment")
        }
    }
}

/// Returns the reconnect policy of the boot console of the snapshot in the directory `snapshot`,
/// from the first attachment of the boot console that the machine contract of the snapshot's
/// manifest holds, or `None` for a snapshot without one, or without a manifest.
///
/// It decodes no more of the manifest than that, with a reader of its own: the manifest's field 9
/// is its machine contract, whose fields 10 are its attachments, each with the stable ID of its
/// device in field 1, and its reconnect policy in field 4.
fn boot_console_policy(snapshot: &Path) -> Result<Option<String>, String> {
    let path = snapshot.join(SNAPSHOT_MANIFEST);
    let manifest = match fs::read(&path) {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let malformed = |problem: String| format!("{} is malformed: {problem}", path.display());
    let text = |message: &[u8], number| {
        let value = length_delimited(message, number)
            .map_err(malformed)?
            .last()
            .copied()
            .unwrap_or_default();
        String::from_utf8(value.to_vec())
            .map_err(|_| malformed("it holds a text that is not UTF-8".to_owned()))
    };
    for contract in length_delimited(&manifest, 9).map_err(malformed)? {
        for attachment in length_delimited(contract, 10).map_err(malformed)? {
            if text(attachment, 1)? == BOOT_CONSOLE {
                return text(attachment, 4).map(Some);
            }
        }
    }
    Ok(None)
}

/// Returns the values of the length-delimited fields numbered `number` of the protobuf message
/// `message`, in their order, and skips its other fields.
fn length_delimited(message: &[u8], number: u64) -> Result<Vec<&[u8]>, String> {
    let mut values = Vec::new();
    let mut rest = message;
    while !rest.is_empty() {
        let key = read_varint(&mut rest)?;
        let length = match key & 7 {
            0 => {
                read_varint(&mut rest)?;
                continue;
            }
            1 => 8,
            2 => usize::try_from(read_varint(&mut rest)?)
                .map_err(|_| "it holds a field longer than memory".to_owned())?,
            5 => 4,
            wire_type => return Err(format!("it holds a field of wire type {wire_type}")),
        };
        if length > rest.len() {
            return Err("it is truncated".to_owned());
        }
        let (value, tail) = rest.split_at(length);
        if key & 7 == 2 && key >> 3 == number {
            values.push(value);
        }
        rest = tail;
    }
    Ok(values)
}

/// Reads a varint at the start of `bytes`, and moves `bytes` past it.
fn read_varint(bytes: &mut &[u8]) -> Result<u64, String> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes
            .split_first()
            .ok_or_else(|| "it is truncated".to_owned())?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("it holds an integer longer than 64 bits".to_owned())
}

/// The scenario of a template's capture, `fake-openvmm-capture.json` next to the kernel, as the
/// module's documentation describes it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scenario {
    /// The manifest that the snapshot publishes.
    manifest: PathBuf,
    /// The length of the saved state that the snapshot publishes.
    #[serde(default)]
    state_len: u64,
    /// What the capture does.
    #[serde(default)]
    outcome: CaptureOutcome,
    /// The guest's status of [`CaptureOutcome::Fail`].
    #[serde(default = "Scenario::default_status")]
    status: i32,
    /// The file that marks the capture active while it runs.
    #[serde(default)]
    active: Option<PathBuf>,
    /// How long the guest boots before it captures, in milliseconds.
    #[serde(default)]
    delay_ms: u64,
    /// Whether the fake leaves the file that backed the RAM.
    #[serde(default)]
    keep_memory: bool,
}

impl Scenario {
    /// Returns the guest's status of a failure that the scenario does not set.
    fn default_status() -> i32 {
        1
    }

    /// Reads the scenario at `path`.
    fn read(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path)
            .map_err(|error| format!("cannot read the scenario {}: {error}", path.display()))?;
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("the scenario {} is malformed: {error}", path.display()))
    }
}

/// What the VM of a template's capture does, as its scenario's `outcome` asks.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum CaptureOutcome {
    /// It publishes the snapshot, and reports the capture's success.
    #[default]
    Publish,
    /// Its guest fails before it captures.
    Fail,
    /// It publishes the snapshot, and then fails to tear the VM down.
    PublishThenFail,
    /// It never ends.
    Hang,
    /// It publishes the snapshot, and then never ends.
    PublishThenHang,
    /// It crashes, without a report.
    Crash,
}

/// The marker of a capture that runs, which its scenario's `active` names: created as the capture
/// starts, which fails if the marker exists, and removed as the capture ends.
struct Active(PathBuf);

impl Active {
    /// Marks the capture active at `path`, with the fake's process ID.
    fn begin(path: &Path) -> Result<Self, String> {
        fs::File::create_new(path)
            .and_then(|mut marker| write!(marker, "{}", std::process::id()))
            .map_err(|error| {
                format!(
                    "cannot mark the capture active at {}: {error}",
                    path.display()
                )
            })?;
        Ok(Self(path.to_owned()))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Runs the VM of a template's capture as OpenVMM runs it, and returns the status with which
/// OpenVMM exits.
///
/// The fake reads the capability, backs the RAM with a sparse file beside the snapshot's
/// destination, and, once the guest has booted for the scenario's delay, does what the scenario
/// asks: it publishes the snapshot as [`publish_snapshot`] does, removes the file that backed the
/// RAM, unless the scenario keeps it, and writes the outcome report of the capture. A capture whose
/// guest fails reports `guest-exit` and exits with its status; a VMM that cannot publish the
/// snapshot reports `vmm-failure`, and one that fails once it has published it,
/// `teardown-failure`, both with 1; and a crash exits with 3, without a report, leaving the file
/// that backed the RAM.
fn run_capture(options: &Options) -> i32 {
    let fail = |message: String| {
        eprintln!("{}: {message}", options.program);
        2
    };
    let Some(capture) = &options.capture else {
        return fail("a capture has no capture options".to_owned());
    };
    if let Err(message) = read_capability() {
        return fail(message);
    }
    let scenario = match Scenario::read(&capture.scenario) {
        Ok(scenario) => scenario,
        Err(message) => return fail(message),
    };
    let _active = match scenario.active.as_deref().map(Active::begin).transpose() {
        Ok(active) => active,
        Err(message) => return fail(message),
    };
    let directory = capture.destination.parent().unwrap_or(Path::new("."));
    let memory = directory.join(format!("{MEMORY_FILE_PREFIX}{}", std::process::id()));
    if let Err(error) = create_sparse(&memory, capture.memory) {
        return fail(format!(
            "cannot back the RAM with {}: {error}",
            memory.display()
        ));
    }
    thread::sleep(Duration::from_millis(scenario.delay_ms));
    let (category, status) = match scenario.outcome {
        CaptureOutcome::Crash => return 3,
        CaptureOutcome::Hang => hang(),
        CaptureOutcome::Fail => ("guest-exit", scenario.status),
        publishing => {
            if let Err(error) = publish_snapshot(capture, &scenario, &memory) {
                eprintln!(
                    "{}: cannot publish the snapshot {}: {error}",
                    options.program,
                    capture.destination.display()
                );
                ("vmm-failure", 1)
            } else if publishing == CaptureOutcome::PublishThenHang {
                hang()
            } else if publishing == CaptureOutcome::PublishThenFail {
                ("teardown-failure", 1)
            } else {
                ("success", 0)
            }
        }
    };
    if !scenario.keep_memory {
        let _ = fs::remove_file(&memory);
    }
    write_report(options, "capture", category, status);
    status
}

/// Never returns, as a VM that never ends.
fn hang() -> ! {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// Publishes the snapshot of a capture as OpenVMM publishes it: stages a copy of the scenario's
/// manifest, a sparse saved state of the scenario's length, and the RAM, a hard link to the file
/// `memory` that backed it, in a directory private to the current user beside the destination, and
/// renames it to the destination, which must not exist.
fn publish_snapshot(
    capture: &CaptureOptions,
    scenario: &Scenario,
    memory: &Path,
) -> io::Result<()> {
    let destination = &capture.destination;
    let name = destination
        .file_name()
        .ok_or_else(|| io::Error::other("the destination has no name"))?;
    let staging = destination.with_file_name(format!(
        ".{}.staging-{}-0-0",
        name.to_string_lossy(),
        std::process::id()
    ));
    create_private_dir(&staging)?;
    let manifest = fs::read(&scenario.manifest)?;
    create_private_file(&staging.join(SNAPSHOT_MANIFEST))?.write_all(&manifest)?;
    create_sparse(&staging.join(SNAPSHOT_STATE), scenario.state_len)?;
    fs::hard_link(memory, staging.join(SNAPSHOT_MEMORY))?;
    if fs::symlink_metadata(destination).is_ok() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    fs::rename(&staging, destination)
}

/// Creates the directory `path`, private to the current user on Unix; on Windows, it takes the
/// access of its parent.
fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

/// Creates the file `path`, which must not exist, for writing, private to the current user on
/// Unix; on Windows, it takes the access of its directory.
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Creates the file `path`, which must not exist, as [`create_private_file`] does, as a sparse
/// file of `length` bytes.
fn create_sparse(path: &Path, length: u64) -> io::Result<()> {
    let file = create_private_file(path)?;
    #[cfg(windows)]
    set_sparse(&file)?;
    file.set_len(length)
}

/// Marks the file that `file` holds open for writing sparse, which NTFS otherwise allocates whole
/// as the file is extended.
#[cfg(windows)]
fn set_sparse(file: &fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    /// `FSCTL_SET_SPARSE`, in `winioctl.h`, which marks a file sparse without a buffer.
    const FSCTL_SET_SPARSE: u32 = 0x0009_00c4;
    let mut returned = 0;
    // SAFETY: the handle is open for as long as `file` is borrowed, the control takes no input or
    // output buffer, and the count's pointer is valid.
    let set = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as HANDLE,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Returns the name of the running executable, such as `nvx-fake-openvmm`.
fn program_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|path| {
            Path::new(&path)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "nvx-fake-openvmm".to_owned())
}

/// Checks the inherited TAP number without owning or modifying its descriptor.
fn check_tap_descriptor(descriptor: i32) -> Result<(), String> {
    if descriptor <= 2 {
        return Err("--net-tap-fd must be greater than two".to_owned());
    }
    #[cfg(target_os = "linux")]
    {
        // F_GETFD only inspects the number and reports EBADF for a closed descriptor.
        let flags = unsafe { nix::libc::fcntl(descriptor, nix::libc::F_GETFD) };
        if flags < 0 || flags & nix::libc::FD_CLOEXEC != 0 {
            return Err(
                "the inherited TAP descriptor must be open and not close-on-exec".to_owned(),
            );
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    Err("TAP networking requires Linux".to_owned())
}

/// Parses the OpenVMM command line plus fake controls, rejecting unsupported combinations.
fn parse(program: &str, arguments: &[String]) -> Result<Options, String> {
    const VALUED: [&str; 31] = [
        "--mount-aggregate",
        "--mount-child",
        "--mount-deny",
        "--mount-allow",
        "--mount-write",
        "--mount",
        "--mount-owner",
        "--mount-limits",
        "--network-egress-allow",
        "--network-egress-deny",
        "--machine",
        "--microvm-workload-identity",
        "--microvm-lifecycle",
        "--microvm-sandbox-block",
        "--hypervisor",
        "--memory",
        "--kernel",
        "--initrd",
        "--cmdline",
        "--virtio-console",
        "--microvm-control-console",
        "--microvm-report",
        "--net",
        "--net-tap-fd",
        "--net-mac",
        "--network-profile",
        "--network-egress",
        "--network-ingress",
        "--network-proxy",
        "--host-loopback",
        "--host-loopback-forward",
    ];
    // The options that only the microVMs of `nvx run` and of captures take.
    const RUN_VALUED: [&str; 10] = [
        "--processors",
        "--cpu-profile",
        "--memory-capacity",
        "--restore-snapshot",
        "--restore-processors",
        "--restore-memory",
        "--restore-ready-path",
        "--restore-generation-id",
        "--restore-activation-record",
        "--guest-shutdown-action",
    ];
    // The options that only the VMs of templates' captures take.
    const CAPTURE_VALUED: [&str; 4] = [
        "--snapshot-destination",
        "--snapshot-tier",
        "--snapshot-generation-id",
        "--snapshot-scratch-restore-mode",
    ];
    // `nvx run` boots or restores its microVM without a lifecycle, and is no sandbox; a
    // capture boots its VM without a lifecycle, with sandbox block devices.
    let mut option_arguments = arguments.iter();
    let mut run = true;
    let mut capture = false;
    let mut lifecycle_option = false;
    while let Some(argument) = option_arguments.next() {
        let name = argument.as_str();
        if name == "--microvm-lifecycle" || name == "--microvm-sandbox-block" {
            run = false;
        }
        capture |= name == "--snapshot-destination";
        lifecycle_option |= name == "--microvm-lifecycle";
        if VALUED.contains(&name) || RUN_VALUED.contains(&name) || CAPTURE_VALUED.contains(&name) {
            let _ = option_arguments.next();
        }
    }
    let cold_sandbox = !run && !capture && !lifecycle_option;
    let mut values: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut flags = BTreeSet::new();
    let mut iterator = arguments.iter();
    while let Some(argument) = iterator.next() {
        let name = argument.as_str();
        if name == "--single-process"
            || name == "--microvm-control-auth-stdin"
            || name == "--restore-absent-scratch"
            || ((run || capture) && name == "--restore-network-policy")
        {
            flags.insert(name);
        } else if VALUED.contains(&name)
            || ((run || capture || cold_sandbox) && RUN_VALUED.contains(&name))
            || (capture && CAPTURE_VALUED.contains(&name))
        {
            let value = iterator
                .next()
                .ok_or_else(|| format!("{name} requires a value"))?;
            values.entry(name).or_default().push(value);
        } else {
            return Err(format!("unsupported argument {name}"));
        }
    }
    let single = |name: &str| exactly_once(&values, name);
    let recapture = capture && values.contains_key("--restore-snapshot");
    if flags.contains("--restore-absent-scratch") && !values.contains_key("--restore-snapshot") {
        return Err("--restore-absent-scratch requires --restore-snapshot".to_owned());
    }
    let live_capture = capture
        && !recapture
        && values.get("--snapshot-tier").map(Vec::as_slice) == Some(&["workload-start"][..]);
    let cold_sandbox = cold_sandbox || live_capture;
    let expect = |name: &str, expected: &str| -> Result<(), String> {
        let value = single(name)?;
        if value == expected {
            Ok(())
        } else {
            Err(format!("{name} must be {expected}, not {value}"))
        }
    };
    expect("--machine", "microvm")?;
    // The sandbox profile of `nvx sandbox` puts its layers and scratch disk on sandbox block
    // devices, and may run one-shot.
    let sandbox = values.contains_key("--microvm-sandbox-block");
    // A run takes its mode and its workload's UID from the CLI's tokens, if its kernel command
    // line, which it may omit, has any. A restore resumes the guest that its snapshot saved,
    // whatever tokens its command line has.
    let run_mode = if run && values.contains_key("--restore-snapshot") {
        Some((Lifecycle::Run, DEFAULT_WORKLOAD_UID))
    } else if run || cold_sandbox {
        let command_line = values.get("--cmdline").and_then(|given| given.first());
        Some(run_lifecycle(command_line.copied().unwrap_or_default())?)
    } else {
        None
    };
    let lifecycle = if capture && !live_capture {
        if values.contains_key("--microvm-lifecycle") {
            return Err("a capture takes no --microvm-lifecycle".to_owned());
        }
        Lifecycle::Capture
    } else if let Some((lifecycle, _)) = run_mode {
        lifecycle
    } else {
        match single("--microvm-lifecycle")? {
            "managed" => Lifecycle::Managed,
            "one-shot" if sandbox => Lifecycle::OneShot,
            other => return Err(format!("unsupported lifecycle {other}")),
        }
    };
    if !flags.contains("--single-process") {
        return Err("--single-process is required".to_owned());
    }
    if cold_sandbox {
        if !matches!(lifecycle, Lifecycle::Managed) {
            return Err("a cold persistent sandbox selects nvx_mode=managed".to_owned());
        }
        expect("--guest-shutdown-action", "exit")?;
    }
    let boot_console = if run && !recapture && values.contains_key("--guest-shutdown-action") {
        if values.contains_key("--restore-snapshot") {
            return Err("--guest-shutdown-action is only for a cold boot".to_owned());
        }
        expect("--guest-shutdown-action", "exit")?;
        let endpoint = single("--virtio-console")?
            .strip_prefix("listen=")
            .filter(|endpoint| !endpoint.is_empty())
            .ok_or("--virtio-console must name a listen= endpoint")?;
        Some(endpoint.to_owned())
    } else if values.contains_key("--restore-snapshot")
        && let Some(endpoint) = at_most_once(&values, "--virtio-console")?
            .and_then(|value| value.strip_prefix("listen="))
    {
        if endpoint.is_empty() {
            return Err("--virtio-console must name a listen= endpoint".to_owned());
        }
        Some(endpoint.to_owned())
    } else {
        None
    };
    let (endpoint, report) =
        if matches!(lifecycle, Lifecycle::Managed | Lifecycle::Capture) || boot_console.is_some() {
            if boot_console.is_none() {
                expect("--virtio-console", "none")?;
            }
            if !flags.contains("--microvm-control-auth-stdin") {
                return Err("--microvm-control-auth-stdin is required".to_owned());
            }
            let endpoint = single("--microvm-control-console")?
                .strip_prefix("listen=")
                .ok_or("--microvm-control-console must use listen=")?
                .to_owned();
            if endpoint.is_empty() {
                return Err(
                    "--microvm-control-console must name its endpoint after listen=".to_owned(),
                );
            }
            (endpoint, Some(PathBuf::from(single("--microvm-report")?)))
        } else {
            let kind = if run {
                "a microVM run"
            } else {
                "a one-shot run"
            };
            // A cold boot gives the guest's boot console the terminal, which a restore attaches
            // again only if its snapshot's boot console was there, as `run_microvm` checks.
            if values.contains_key("--restore-snapshot") {
                match at_most_once(&values, "--virtio-console")? {
                    None | Some("console" | "none") => {}
                    Some(other) => {
                        return Err(format!(
                            "--virtio-console must be console or none, not {other}"
                        ));
                    }
                }
            } else {
                expect("--virtio-console", "console")?;
            }
            if values.contains_key("--microvm-control-console") {
                return Err(format!("{kind} takes no --microvm-control-console"));
            }
            if flags.contains("--microvm-control-auth-stdin") {
                return Err(format!("{kind} takes no --microvm-control-auth-stdin"));
            }
            let report = match values.get("--microvm-report").map(Vec::as_slice) {
                None => None,
                Some([report]) => Some(PathBuf::from(report)),
                Some(_) => return Err("--microvm-report must be given at most once".to_owned()),
            };
            (String::new(), report)
        };
    let hypervisor = single("--hypervisor")?;
    if !["kvm", "mshv", "whp"].contains(&hypervisor) {
        return Err(format!("unsupported hypervisor {hypervisor}"));
    }
    for (option, allowed) in [
        ("--mount-owner", &["vmm", "caller", "passthrough"][..]),
        ("--mount-limits", &["default", "workload"][..]),
    ] {
        if let Some(value) = at_most_once(&values, option)?
            && !recapture
        {
            if !allowed.contains(&value) {
                return Err(format!("invalid {option} {value}"));
            }
            if !values.contains_key("--mount") && !values.contains_key("--mount-aggregate") {
                return Err(format!("{option} requires a filesystem export"));
            }
            if option == "--mount-owner" && value == "passthrough" && hypervisor == "whp" {
                return Err("passthrough requires a Linux hypervisor".to_owned());
            }
        }
    }
    // A run uses the workload identity that the CLI's tokens name, or else, like a capture, the
    // default workload identity of the guest, and records its command line next to the kernel of
    // a cold boot or to the snapshot of a restore.
    let (workload_uid, anchor, restore) = if run || capture || cold_sandbox {
        if values.contains_key("--microvm-workload-identity") {
            return Err(format!(
                "{} takes no --microvm-workload-identity",
                if capture {
                    "a capture"
                } else {
                    "a microVM run"
                }
            ));
        }
        let (anchor, restore) = check_run_boot(&values)?;
        let uid = run_mode.map_or(DEFAULT_WORKLOAD_UID, |(_, uid)| uid);
        (uid, anchor, restore)
    } else {
        let (workload_uid, kernel) = check_boot(&values)?;
        (workload_uid, kernel, None)
    };
    let capture_options = if recapture {
        for option in ["--restore-absent-scratch", "--restore-network-policy"] {
            if flags.contains(option) {
                return Err(format!(
                    "recapturable microVM restore does not support {option}"
                ));
            }
        }
        Some(check_recapture(&values, &anchor)?)
    } else if capture {
        if !sandbox {
            return Err("a capture takes sandbox block devices".to_owned());
        }
        Some(check_capture(&values, &anchor, live_capture)?)
    } else {
        None
    };
    // Both listener namespaces matter when the input and successor are present.
    #[cfg(unix)]
    for endpoint in std::iter::once(endpoint.as_str())
        .filter(|endpoint| !endpoint.is_empty())
        .chain(boot_console.as_deref())
    {
        check_control_console(endpoint, None)?;
        for option in ["--restore-snapshot", "--snapshot-destination"] {
            if let Some(snapshot) = at_most_once(&values, option)? {
                check_control_console(endpoint, Some(Path::new(snapshot)))?;
            }
        }
    }
    if let Some(report) = &report
        && report.exists()
    {
        return Err(format!("report path {} already exists", report.display()));
    }
    // A run passes the kernel command line that its user gives, if any.
    let command_line = match values.get("--cmdline").map(Vec::as_slice) {
        None if run || recapture => "",
        Some([command_line]) if run => command_line,
        _ => single("--cmdline")?,
    };
    let tokens: Vec<&str> = command_line.split_whitespace().collect();
    let token_values = |name: &str| -> Vec<&str> {
        tokens
            .iter()
            .filter_map(|token| token.strip_prefix(name))
            .collect()
    };
    // The entrypoint and the arguments of a sandbox, or of a run's one-shot workload.
    let entrypoint_and_arguments = || -> Result<Vec<String>, String> {
        let mut workload: Vec<String> = match token_values("nvx_entrypoint=").as_slice() {
            [entrypoint] => vec![(*entrypoint).to_owned()],
            _ => return Err("the kernel command line must set one nvx_entrypoint".to_owned()),
        };
        workload.extend(token_values("nvx_arg=").into_iter().map(str::to_owned));
        Ok(workload)
    };
    let (maps, children, share_targets, workload, blocks) = if recapture {
        let blocks = if sandbox {
            check_sandbox_blocks(
                values.get("--microvm-sandbox-block").into_iter().flatten(),
                true,
            )?
        } else {
            Vec::new()
        };
        (0, Vec::new(), Vec::new(), Vec::new(), blocks)
    } else if sandbox {
        if !tokens.contains(&"nvx_sandbox=1") {
            return Err("a sandbox block device requires nvx_sandbox=1".to_owned());
        }
        let blocks = check_sandbox_blocks(
            values.get("--microvm-sandbox-block").into_iter().flatten(),
            ram_overlay_requested(&tokens)?,
        )?;
        if capture && !live_capture {
            // A template's VM boots the invariant configuration alone, without a tenant, with at
            // most the limit of its processors online at boot, which OpenVMM records in the
            // canonical form alone, and then the kernel tuning parameters that OpenVMM admits.
            let processors = values
                .get("--processors")
                .and_then(|given| given.first())
                .and_then(|given| given.parse::<u32>().ok());
            let is_limit = |limit: &str| {
                limit
                    .strip_prefix("maxcpus=")
                    .and_then(|count| {
                        count
                            .parse::<u32>()
                            .ok()
                            .filter(|parsed| parsed.to_string() == count)
                    })
                    .is_some_and(|count| {
                        [1, 2, 4, 8].contains(&count) && processors.is_some_and(|all| count <= all)
                    })
            };
            let invariant = match tokens.as_slice() {
                ["nvx_sandbox=1", limit, tuning @ ..] if limit.starts_with("maxcpus=") => {
                    is_limit(limit) && is_kernel_tuning(tuning)
                }
                ["nvx_sandbox=1", tuning @ ..] => is_kernel_tuning(tuning),
                _ => false,
            };
            if !invariant {
                return Err(CAPTURE_COMMAND_LINE.to_owned());
            }
            let roles: BTreeSet<&str> = blocks.iter().map(|block| block.role.as_str()).collect();
            if roles != BTreeSet::from(["distro", "scratch"]) {
                return Err("a capture takes a distro layer and a scratch disk".to_owned());
            }
            for option in [
                "--mount",
                "--mount-aggregate",
                "--mount-child",
                "--mount-owner",
                "--mount-limits",
            ] {
                if values.contains_key(option) {
                    return Err(format!("a capture takes no {option}"));
                }
            }
            (0, Vec::new(), Vec::new(), Vec::new(), blocks)
        } else {
            let workload = if cold_sandbox {
                Vec::new()
            } else {
                entrypoint_and_arguments()?
            };
            if token_values("nvx_hostname=").len() != 1 {
                return Err("the kernel command line must set one nvx_hostname".to_owned());
            }
            let (maps, children, share_targets) = match lifecycle {
                // A managed sandbox's guest agent maps its shares from the export, as the mapping
                // table of the host's `MAPS` requests orders.
                Lifecycle::Managed => {
                    if values.contains_key("--mount") {
                        return Err("a managed sandbox takes no --mount".to_owned());
                    }
                    if !token_values("nvx_share=").is_empty() {
                        return Err("a managed sandbox takes no nvx_share=".to_owned());
                    }
                    let maps = mapping_count(&token_values(MAPS_TOKEN))?;
                    (maps, mapped_children(&values, maps)?, Vec::new())
                }
                // A one-shot sandbox's shell binds them at boot, as their tokens place them.
                Lifecycle::OneShot => {
                    if !token_values(MAPS_TOKEN).is_empty() {
                        return Err(format!("a one-shot sandbox takes no {MAPS_TOKEN}"));
                    }
                    let (children, mut share_targets) = sandbox_shares(&values)?;
                    share_targets.extend(bound_targets(&token_values("nvx_share="))?);
                    (0, children, share_targets)
                }
                // A sandbox block device makes a command line no run, and a capture was handled above.
                Lifecycle::Run | Lifecycle::Capture => {
                    return Err("a microVM run takes no sandbox block device".to_owned());
                }
            };
            (maps, children, share_targets, workload, blocks)
        }
    } else if run {
        // A run shares as a sandbox does, and its kernel command line is its user's, in which the
        // CLI's tokens may name a one-shot workload and place the children of an aggregate. The
        // guest of a workload of either mode has the targets of its directory shares, as a
        // one-shot sandbox's has: a direct share's, and those that the tokens place.
        let (children, mut share_targets) = if boot_console.is_some() {
            let maps = mapping_count(&token_values(MAPS_TOKEN))?;
            (mapped_children(&values, maps)?, Vec::new())
        } else {
            sandbox_shares(&values)?
        };
        match lifecycle {
            Lifecycle::Run => share_targets.clear(),
            _ => share_targets.extend(bound_targets(&token_values("nvx_share="))?),
        }
        let workload = match lifecycle {
            Lifecycle::OneShot => {
                let workload = entrypoint_and_arguments()?;
                // The shell `/init` runs only an absolute entrypoint.
                if run && !workload[0].starts_with('/') {
                    return Err("nvx_entrypoint must be an absolute path".to_owned());
                }
                workload
            }
            _ => Vec::new(),
        };
        (0, children, share_targets, workload, Vec::new())
    } else {
        for option in ["--mount", "--mount-owner", "--mount-limits"] {
            if values.contains_key(option)
                && (option == "--mount" || !values.contains_key("--mount-aggregate"))
            {
                return Err(format!("unsupported argument {option}"));
            }
        }
        if tokens.iter().any(|token| {
            token.starts_with("nvx_")
                && !token.starts_with(MAPS_TOKEN)
                && *token != WORKLOAD_ACCOUNT_TOKEN
        }) {
            return Err("the kernel command line must not select a sandbox".to_owned());
        }
        if !tokens.iter().any(|token| token.starts_with("hostname=")) {
            return Err("the kernel command line must set the hostname".to_owned());
        }
        let maps = mapping_count(&token_values(MAPS_TOKEN))?;
        let children = mapped_children(&values, maps)?;
        (maps, children, Vec::new(), Vec::new(), Vec::new())
    };
    // OpenVMM resolves a run's relative policy path in its only share.
    let only_share = match children.as_slice() {
        [only] if run && values.contains_key("--mount") => Some(only),
        _ => None,
    };
    // OpenVMM attributes each policy path to the share whose root contains it once it has
    // resolved both, so a root that is relative to the working directory contains the absolute
    // paths below it. No policy path names a file child, which contains nothing.
    let roots: Vec<PathBuf> = children
        .iter()
        .filter(|root| root.is_dir())
        .filter_map(|root| fs::canonicalize(root).ok())
        .collect();
    for option in ["--mount-deny", "--mount-allow", "--mount-write"] {
        for given in values.get(option).into_iter().flatten() {
            let path = match only_share {
                Some(share) if Path::new(given).is_relative() => share.join(given),
                _ => PathBuf::from(given),
            };
            let shared = fs::canonicalize(&path)
                .is_ok_and(|path| roots.iter().any(|root| path.starts_with(root)));
            if !shared {
                return Err(format!("invalid {option} {}", Path::new(given).display()));
            }
        }
    }
    if (values.contains_key("--network-egress-allow")
        || values.contains_key("--network-egress-deny"))
        && !values.contains_key("--network-egress")
    {
        return Err("--network-egress is required with egress rules".to_owned());
    }
    if values.contains_key("--host-loopback-forward")
        && values.get("--host-loopback").map(Vec::as_slice) != Some(&["allow"][..])
    {
        return Err("--host-loopback-forward requires explicit --host-loopback allow".to_owned());
    }
    let net = values.contains_key("--net");
    let tap = values.get("--network-profile").map(Vec::as_slice) == Some(&["tap"][..]);
    if tap {
        if net || restore.is_some() || lifecycle == Lifecycle::Capture {
            return Err("a TAP supports only a cold launch without --net or capture".to_owned());
        }
        for option in [
            "--network-egress",
            "--network-ingress",
            "--network-egress-allow",
            "--network-egress-deny",
            "--network-proxy",
            "--host-loopback",
            "--host-loopback-forward",
        ] {
            if values.contains_key(option) {
                return Err(format!("TAP networking does not support {option}"));
            }
        }
        if flags.contains("--restore-network-policy") {
            return Err("TAP networking does not support --restore-network-policy".to_owned());
        }
        let one = |option| {
            values
                .get(option)
                .and_then(|given| given.first())
                .copied()
                .ok_or_else(|| format!("--network-profile tap requires {option}"))
        };
        let descriptor = one("--net-tap-fd")?
            .parse::<i32>()
            .map_err(|_| "invalid --net-tap-fd".to_owned())?;
        crate::net::MacAddress::parse(one("--net-mac")?)?;
        check_tap_descriptor(descriptor)?;
    } else {
        if values.contains_key("--net-tap-fd") || values.contains_key("--net-mac") {
            return Err("--net-tap-fd and --net-mac require --network-profile tap".to_owned());
        }
        if net || values.contains_key("--network-profile") {
            expect("--network-profile", "portable")?;
        }
        if net && restore.is_some() {
            return Err("restore takes microVM network addressing from saved state".to_owned());
        }
        if !net && restore.is_none() && values.contains_key("--network-profile") {
            return Err(
                "--network-profile portable requires --net or --restore-snapshot".to_owned(),
            );
        }
    }
    // A restore installs a policy of its own, which may publish the guest's listeners and forward
    // host ports, only with `--restore-network-policy`, which OpenVMM admits for a NIC template;
    // every other restore keeps the snapshot's policy, which never has them. A forward requires
    // explicit host loopback, which such a restore refuses first, as OpenVMM does.
    let replaces_policy = flags.contains("--restore-network-policy");
    if replaces_policy && restore.is_none() {
        return Err("--restore-network-policy requires --restore-snapshot".to_owned());
    }
    if restore.is_some() && !replaces_policy {
        let allow = |name: &str| values.get(name).map(Vec::as_slice) == Some(&["allow"][..]);
        for (refused, option) in [
            (allow("--host-loopback"), "--host-loopback allow"),
            (allow("--network-ingress"), "--network-ingress allow"),
        ] {
            if refused {
                return Err(format!(
                    "microVM snapshots do not support {option}, whose published guest listeners \
                     are live host attachments, except at a restore with --restore-network-policy"
                ));
            }
        }
    }
    let knob = |name: &str| {
        tokens
            .iter()
            .find_map(|token| token.strip_prefix(name)?.strip_prefix('='))
    };
    let millis = |name: &str| {
        knob(name)
            .and_then(|value| value.parse().ok())
            .map(Duration::from_millis)
    };
    let token = report
        .as_ref()
        .and_then(|report| report.parent())
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let restore_console = restore
        .as_ref()
        .and_then(|_| values.get("--virtio-console"))
        .and_then(|given| given.first())
        .map(|given| (*given).to_owned());
    Ok(Options {
        program: program.to_owned(),
        lifecycle,
        lifecycle_option,
        sandbox,
        run,
        restore,
        restore_console,
        boot_console,
        endpoint,
        args_dump: anchor.with_file_name(format!("fake-openvmm-{token}.json")),
        maps_dump: anchor.with_file_name(format!("fake-openvmm-{token}-maps.json")),
        blocks_dump: anchor.with_file_name(format!("fake-openvmm-{token}-blocks.json")),
        blocks,
        block_delay: millis("fake_block_delay_ms").unwrap_or_default(),
        sessions_log: anchor.with_file_name(format!("fake-openvmm-{token}-sessions.log")),
        report,
        hypervisor: hypervisor.to_owned(),
        exit_on_start: knob("fake_exit_on_start").and_then(|value| value.parse().ok()),
        vmm_failure: knob("fake_vmm_failure") == Some("1"),
        exit_during_attach: knob("fake_exit_during_attach").and_then(|value| value.parse().ok()),
        exit_status: knob("fake_exit_status").and_then(|value| value.parse().ok()),
        boot_delay: millis("fake_boot_delay_ms").unwrap_or_default(),
        guest_delay: millis("fake_guest_delay_ms").unwrap_or_default(),
        binary_console: knob("fake_binary_console") == Some("1"),
        console_bytes: match knob("fake_console_bytes") {
            None => 0,
            Some(value) => value
                .parse::<usize>()
                .ok()
                .filter(|&count| count <= 16 * 1024 * 1024)
                .ok_or_else(|| {
                    "fake_console_bytes must be an integer from 0 through 16777216".to_owned()
                })?,
        },
        report_before_console: knob("fake_report_before_console") == Some("1"),
        boot_diagnostics: knob("fake_boot_diagnostics") == Some("1"),
        refuse_attach: knob("fake_refuse_attach") == Some("1"),
        foreground_gate: knob("fake_foreground_gate")
            .map(|phase| {
                if !matches!(phase, "boot" | "console" | "connect" | "handshake" | "keys") {
                    return Err(
                        "fake_foreground_gate must be boot, console, connect, handshake or keys"
                            .to_owned(),
                    );
                }
                std::env::var_os("NVX_TEST_FOREGROUND_GATE_DIR")
                    .map(|directory| (phase.to_owned(), PathBuf::from(directory)))
                    .ok_or_else(|| "the foreground gate needs its private directory".to_owned())
            })
            .transpose()?,
        crash_after: millis("fake_crash_after_ms"),
        ignore_stop: knob("fake_ignore_stop") == Some("1"),
        drop_stop: knob("fake_drop_stop") == Some("1"),
        exit_delay: millis("fake_exit_delay_ms").unwrap_or_default(),
        ignore_cancel: knob("fake_ignore_cancel") == Some("1"),
        refuse_maps: knob("fake_refuse_maps") == Some("1"),
        workload_uid,
        children,
        maps,
        share_targets,
        workload,
        network: network_summary(&values),
        capture: capture_options,
    })
}

/// Returns the one value of `name`, or fails unless it was given exactly once.
fn exactly_once<'a>(values: &BTreeMap<&str, Vec<&'a str>>, name: &str) -> Result<&'a str, String> {
    match values.get(name).map(Vec::as_slice) {
        Some([value]) => Ok(value),
        _ => Err(format!("{name} must be given exactly once")),
    }
}

/// Returns the value of `name` if it was given, or fails if it was given more than once.
fn at_most_once<'a>(
    values: &BTreeMap<&str, Vec<&'a str>>,
    name: &str,
) -> Result<Option<&'a str>, String> {
    match values.get(name).map(Vec::as_slice) {
        None => Ok(None),
        Some([value]) => Ok(Some(value)),
        Some(_) => Err(format!("{name} must be given at most once")),
    }
}

/// Checks the boot of a managed or one-shot launch, `--memory` in MiB, a non-root
/// `--microvm-workload-identity UID:GID`, and an existing `--kernel` and `--initrd`, and returns
/// the workload's UID and the kernel.
fn check_boot(values: &BTreeMap<&str, Vec<&str>>) -> Result<(u32, PathBuf), String> {
    if !exactly_once(values, "--memory")?.ends_with('M') {
        return Err("--memory must be given in MiB".to_owned());
    }
    let workload_uid = workload_uid(exactly_once(values, "--microvm-workload-identity")?)?;
    let kernel = PathBuf::from(exactly_once(values, "--kernel")?);
    for path in [&kernel, &PathBuf::from(exactly_once(values, "--initrd")?)] {
        if !path.is_file() {
            return Err(format!("{} does not exist", path.display()));
        }
    }
    Ok((workload_uid, kernel))
}

/// Returns the UID of the non-root workload identity `identity`, `UID:GID`, as OpenVMM's
/// `--microvm-workload-identity` and the CLI's `nvx_identity=` give it.
fn workload_uid(identity: &str) -> Result<u32, String> {
    identity
        .split_once(':')
        .and_then(|(uid, gid)| Some((uid.parse::<u32>().ok()?, gid.parse::<u32>().ok()?)))
        .filter(|&(uid, gid)| uid != 0 && gid != 0)
        .map(|(uid, _)| uid)
        .ok_or_else(|| format!("invalid workload identity {identity}"))
}

/// Returns the lifecycle of a run of `nvx run` whose kernel command line is `command_line`,
/// and the UID of its workloads, as the shell `/init` reads them from the CLI's tokens: the mode
/// of `nvx_mode=`, one-shot by default, in which a run that names an `nvx_entrypoint=` runs that
/// workload, and one that names none boots on the terminal, or managed, in which it serves the
/// control console. A workload of either mode runs as the non-root identity of `nvx_identity=`.
fn run_lifecycle(command_line: &str) -> Result<(Lifecycle, u32), String> {
    let tokens: Vec<&str> = command_line.split_whitespace().collect();
    let token_values = |name: &str| -> Vec<&str> {
        tokens
            .iter()
            .filter_map(|token| token.strip_prefix(name))
            .collect()
    };
    let workload = !token_values("nvx_entrypoint=").is_empty();
    let lifecycle = match token_values(MODE_TOKEN).as_slice() {
        [] | ["one-shot"] if workload => Lifecycle::OneShot,
        [] | ["one-shot"] => return Ok((Lifecycle::Run, DEFAULT_WORKLOAD_UID)),
        ["managed"] => Lifecycle::Managed,
        [mode] => return Err(format!("unsupported mode {mode}")),
        _ => return Err(format!("{MODE_TOKEN} must be given at most once")),
    };
    match token_values(IDENTITY_TOKEN).as_slice() {
        // The shell `/init` reads IDs of decimal digits only, without the sign that Rust's parser
        // takes.
        [identity]
            if identity
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b':') =>
        {
            Ok((lifecycle, workload_uid(identity)?))
        }
        [identity] => Err(format!("invalid workload identity {identity}")),
        _ => Err(format!(
            "the kernel command line must set one {IDENTITY_TOKEN}"
        )),
    }
}

/// Checks how a run of `nvx run` starts its microVM, and returns the path next to which the
/// fake records the command line, and the snapshot directory of a restore.
///
/// A run takes `--processors`, a positive count, and at most one `--cpu-profile`. A cold boot
/// takes `--memory` in MiB, a `--memory-capacity` in MiB only with `--snapshot-destination`, as
/// OpenVMM takes it, and an existing `--kernel` and `--initrd`, and records its command line next
/// to the kernel. A restore takes
/// `--restore-snapshot`, next to which it records its command line, at most one each of
/// `--restore-processors`, which cannot exceed `--processors`, `--restore-memory` in MiB, and
/// `--restore-ready-path`, and none of the options of a cold boot.
fn check_run_boot(
    values: &BTreeMap<&str, Vec<&str>>,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let count = |name: &str, value: &str| {
        value
            .parse::<u32>()
            .ok()
            .filter(|count| *count > 0)
            .ok_or_else(|| format!("invalid {name} {value}"))
    };
    let mib = |name: &str| match at_most_once(values, name)? {
        Some(value) if !value.ends_with('M') => Err(format!("{name} must be given in MiB")),
        _ => Ok(()),
    };
    let processors = count("--processors", exactly_once(values, "--processors")?)?;
    at_most_once(values, "--cpu-profile")?;
    if let Some(snapshot) = at_most_once(values, "--restore-snapshot")? {
        for option in ["--memory", "--memory-capacity", "--kernel", "--initrd"] {
            if values.contains_key(option) {
                return Err(format!("a restore takes no {option}"));
            }
        }
        if let Some(restored) = at_most_once(values, "--restore-processors")?
            && count("--restore-processors", restored)? > processors
        {
            return Err("--restore-processors cannot exceed --processors".to_owned());
        }
        mib("--restore-memory")?;
        at_most_once(values, "--restore-ready-path")?;
        let snapshot = PathBuf::from(snapshot);
        return Ok((snapshot.clone(), Some(snapshot)));
    }
    for option in [
        "--restore-processors",
        "--restore-memory",
        "--restore-ready-path",
        "--restore-generation-id",
        "--restore-activation-record",
    ] {
        if values.contains_key(option) {
            return Err(format!("{option} requires --restore-snapshot"));
        }
    }
    exactly_once(values, "--memory")?;
    mib("--memory")?;
    mib("--memory-capacity")?;
    if values.contains_key("--memory-capacity") && !values.contains_key("--snapshot-destination") {
        return Err("--memory-capacity requires --snapshot-destination".to_owned());
    }
    let kernel = PathBuf::from(exactly_once(values, "--kernel")?);
    for path in [&kernel, &PathBuf::from(exactly_once(values, "--initrd")?)] {
        if !path.is_file() {
            return Err(format!("{} does not exist", path.display()));
        }
    }
    Ok((kernel, None))
}

/// Checks the options of a template's capture, besides those of its boot, and returns them: RAM
/// and a RAM capacity in MiB, the capacity a multiple of 128 MiB no smaller than the RAM, a
/// `--snapshot-destination` that does not exist, in an existing directory, `--snapshot-tier
/// platform`, and a `--snapshot-generation-id` of 32 hexadecimal digits that are not all zero. The
/// scenario of the capture is next to `kernel`.
fn check_capture(
    values: &BTreeMap<&str, Vec<&str>>,
    kernel: &Path,
    live: bool,
) -> Result<CaptureOptions, String> {
    let bytes = |name: &str| {
        let value = exactly_once(values, name)?;
        value
            .strip_suffix('M')
            .and_then(|mebibytes| mebibytes.parse::<u64>().ok())
            .and_then(|mebibytes| mebibytes.checked_mul(MIB))
            .filter(|bytes| *bytes != 0)
            .ok_or_else(|| format!("invalid {name} {value}"))
    };
    let memory = bytes("--memory")?;
    let capacity = bytes("--memory-capacity")?;
    if !capacity.is_multiple_of(MEMORY_CAPACITY_ALIGNMENT) || capacity < memory {
        return Err(
            "--memory-capacity must be a multiple of 128 MiB no smaller than --memory".to_owned(),
        );
    }
    let tier = exactly_once(values, "--snapshot-tier")?;
    let expected = if live { "workload-start" } else { "platform" };
    if tier != expected {
        return Err(format!("--snapshot-tier must be {expected}, not {tier}"));
    }
    let generation = exactly_once(values, "--snapshot-generation-id")?;
    if generation.len() != 32
        || !generation.bytes().all(|digit| digit.is_ascii_hexdigit())
        || generation.bytes().all(|digit| digit == b'0')
    {
        return Err(format!("invalid --snapshot-generation-id {generation}"));
    }
    let destination = capture_destination(values, None)?;
    Ok(CaptureOptions {
        destination,
        memory,
        scenario: kernel.with_file_name(CAPTURE_SCENARIO_NAME),
    })
}

fn capture_destination(
    values: &BTreeMap<&str, Vec<&str>>,
    source: Option<&Path>,
) -> Result<PathBuf, String> {
    let destination = PathBuf::from(exactly_once(values, "--snapshot-destination")?);
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!(
            "the directory of the snapshot destination {} does not exist",
            destination.display()
        ));
    }
    if !fs::symlink_metadata(&destination)
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    {
        return Err(format!(
            "the snapshot destination {} exists",
            destination.display()
        ));
    }
    if let Some(source) = source {
        let parent = fs::canonicalize(parent).map_err(|error| error.to_string())?;
        if parent.starts_with(source) {
            return Err("recapture destination must be outside its source snapshot".to_owned());
        }
    }
    Ok(destination)
}

/// Reads only the inherited policy metadata, independently of the host's snapshot decoder.
fn check_recapture(
    values: &BTreeMap<&str, Vec<&str>>,
    snapshot: &Path,
) -> Result<CaptureOptions, String> {
    if values.contains_key("--cmdline") {
        return Err("restore-time command-line overrides are not allowed".to_owned());
    }
    for option in [
        "--mount",
        "--mount-aggregate",
        "--mount-child",
        "--mount-owner",
        "--mount-limits",
        "--mount-deny",
        "--mount-allow",
        "--mount-write",
    ] {
        if values.contains_key(option) {
            return Err("recapturable microVM restore does not support host shares".to_owned());
        }
    }
    for option in [
        "--restore-memory",
        "--restore-processors",
        "--restore-activation-record",
        "--memory-capacity",
    ] {
        if values.contains_key(option) {
            return Err(format!(
                "recapturable microVM restore does not support {option}"
            ));
        }
    }
    let manifest = fs::read(snapshot.join(SNAPSHOT_MANIFEST))
        .map_err(|error| format!("cannot read recapture source manifest: {error}"))?;
    let field = |message, number| -> Result<Vec<u8>, String> {
        Ok(length_delimited(message, number)?
            .last()
            .copied()
            .unwrap_or_default()
            .to_vec())
    };
    let tier = field(&manifest, 13)?;
    if ![b"".as_slice(), b"workload-start", b"instance-checkpoint"].contains(&tier.as_slice()) {
        return Err("recapturable microVM restore does not support the snapshot tier".to_owned());
    }
    if let Some(requested) = at_most_once(values, "--snapshot-tier")?
        && (tier.is_empty() || requested.as_bytes() != tier)
    {
        return Err("recapturable microVM restore must keep the snapshot tier".to_owned());
    }
    let contract = length_delimited(&manifest, 9)?
        .last()
        .copied()
        .ok_or("recapturable microVM restore requires a machine contract")?;
    if !length_delimited(contract, 15)?.is_empty() {
        return Err("recapturable microVM restore does not support host shares".to_owned());
    }
    recapture_network::check(values, contract)?;
    let blocks = length_delimited(contract, 16)?;
    let supplied_blocks = values.get("--microvm-sandbox-block").map_or(0, Vec::len);
    if supplied_blocks != usize::from(!tier.is_empty()) {
        return Err("recapturable restore must keep its bound distro".to_owned());
    }
    let requested = at_most_once(values, "--snapshot-generation-id")?
        .map(parse_generation)
        .transpose()?;
    if tier.is_empty() {
        if !blocks.is_empty() || requested.is_some() {
            return Err(
                "recapturable untiered restore requires no sandbox blocks or generation".to_owned(),
            );
        }
    } else {
        let command_line = field(contract, 4)?;
        let command_line = std::str::from_utf8(&command_line).map_err(|error| error.to_string())?;
        let ram = ram_overlay_requested(&command_line.split_whitespace().collect::<Vec<_>>())?;
        let shape = if ram { 1 } else { 2 };
        if blocks.len() != shape || field(blocks[0], 1)? != b"distro" {
            return Err("recapturable workload restore has an invalid block shape".to_owned());
        }
        let generation = field(blocks[0], 5)?;
        if generation.len() != 16 || generation.iter().all(|byte| *byte == 0) {
            return Err("recapturable workload restore requires a storage generation".to_owned());
        }
        if !ram && (field(blocks[1], 1)? != b"scratch" || field(blocks[1], 5)? != generation) {
            return Err("recapturable workload restore has mismatched scratch".to_owned());
        }
        let restored = parse_generation(exactly_once(values, "--restore-generation-id")?)?;
        if restored.as_slice() != generation {
            return Err("--restore-generation-id must name the source generation".to_owned());
        }
        if ram {
            if requested.is_some_and(|requested| requested.as_slice() != generation) {
                return Err(
                    "RAM-upper recapture must keep the snapshot's storage generation".to_owned(),
                );
            }
        } else if requested.is_none_or(|requested| requested.as_slice() == generation) {
            return Err(
                "paired-scratch recapture requires a new nonzero storage generation".to_owned(),
            );
        }
    }
    if let Some(mode) = at_most_once(values, "--snapshot-scratch-restore-mode")? {
        if blocks.len() != 2 {
            return Err(
                "--snapshot-scratch-restore-mode does not apply without scratch".to_owned(),
            );
        }
        let supported = match mode {
            "private-copy" => true,
            "copy-on-write" => cfg!(target_os = "linux") && tier == b"workload-start",
            "direct-claimed" => tier == b"instance-checkpoint",
            _ => false,
        };
        if !supported {
            return Err("the successor scratch restore mode is invalid for its tier".to_owned());
        }
    }
    let source = fs::canonicalize(snapshot).map_err(|error| error.to_string())?;
    let destination = capture_destination(values, Some(&source))?;
    let memory =
        fs::symlink_metadata(snapshot.join(SNAPSHOT_MEMORY)).map_err(|error| error.to_string())?;
    if !memory.is_file() || memory.len() == 0 {
        return Err("the recapture source needs a regular nonempty RAM artifact".to_owned());
    }
    Ok(CaptureOptions {
        destination,
        memory: memory.len(),
        scenario: snapshot.with_file_name(CAPTURE_SCENARIO_NAME),
    })
}

fn parse_generation(value: &str) -> Result<[u8; 16], String> {
    let mut generation = [0; 16];
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("a storage generation requires 32 hexadecimal digits".to_owned());
    }
    for (index, byte) in generation.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|error| error.to_string())?;
    }
    if generation == [0; 16] {
        return Err("a storage generation must be nonzero".to_owned());
    }
    Ok(generation)
}

/// Checks the socket `endpoint` of a control console as OpenVMM checks it on Unix before it
/// starts the VM: its directory, once its path is absolute, must be a directory, not a link, that
/// belongs to the effective user, with exactly the mode 0700, and, if the VM restores or captures
/// the snapshot directory `snapshot`, the canonical directory that holds it, in which a restore of
/// the snapshot listens again.
#[cfg(unix)]
fn check_control_console(endpoint: &str, snapshot: Option<&Path>) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let endpoint = Path::new(endpoint);
    let absolute = if endpoint.is_absolute() {
        endpoint.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                format!("failed to resolve current directory for control endpoint: {error}")
            })?
            .join(endpoint)
    };
    let directory = absolute
        .parent()
        .ok_or("microVM control endpoint has no parent directory")?;
    let metadata = fs::symlink_metadata(directory).map_err(|error| {
        format!(
            "failed to inspect microVM control endpoint parent {}: {error}",
            directory.display()
        )
    })?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.permissions().mode() & 0o7777 != 0o700
    {
        return Err(
            "microVM control endpoint parent must be a non-symlink directory owned by \
                    OpenVMM with mode 0700"
                .to_owned(),
        );
    }
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    // OpenVMM finds the socket's identity in the canonical directory of its path.
    let directory = fs::canonicalize(directory).map_err(|error| {
        format!(
            "failed to canonicalize microVM console endpoint parent {}: {error}",
            directory.display()
        )
    })?;
    let parent = snapshot
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let namespace = fs::canonicalize(parent).map_err(|error| {
        format!(
            "failed to canonicalize snapshot parent {}: {error}",
            parent.display()
        )
    })?;
    if directory != namespace {
        return Err(format!(
            "microVM console socket must be inside the snapshot parent namespace {}",
            namespace.display()
        ));
    }
    Ok(())
}

/// Checks the sandbox block devices of a sandbox: the `distro` layer, `distro:file:PATH,ro`, and
/// one scratch disk, `scratch:file:PATH`, each an existing regular file, and returns them in
/// order. Like OpenVMM, it refuses every other role, the retired `runtime` and `custom` layers
/// included. A RAM-backed overlay, `ram_overlay`, takes the `distro` layer alone instead, as
/// OpenVMM admits it.
fn check_sandbox_blocks<'a>(
    blocks: impl Iterator<Item = &'a &'a str>,
    ram_overlay: bool,
) -> Result<Vec<SandboxBlock>, String> {
    let mut roles = BTreeSet::new();
    let mut checked = Vec::new();
    for block in blocks {
        let invalid = || format!("invalid --microvm-sandbox-block {block}");
        let (role, rest) = block.split_once(':').ok_or_else(invalid)?;
        let path = rest.strip_prefix("file:").ok_or_else(invalid)?;
        let (path, read_only) = match role {
            "distro" => (path.strip_suffix(",ro").ok_or_else(invalid)?, true),
            "scratch" => (path, false),
            _ => return Err(invalid()),
        };
        if !roles.insert(role) || !Path::new(path).is_file() {
            return Err(invalid());
        }
        checked.push(SandboxBlock {
            role: role.to_owned(),
            path: PathBuf::from(path),
            read_only,
        });
    }
    if ram_overlay {
        if roles != BTreeSet::from(["distro"]) {
            return Err(
                "microVM RAM-backed overlay requires exactly one read-only distro block".to_owned(),
            );
        }
    } else if roles != BTreeSet::from(["distro", "scratch"]) {
        return Err("a sandbox needs a distro layer and a scratch disk".to_owned());
    }
    Ok(checked)
}

/// Returns whether the kernel command line of `tokens` requests a RAM-backed overlay upper, with
/// one `nvx_overlay_upper=ramfs`, as OpenVMM reads it: a token of that name with another value,
/// none, or a second one fails.
fn ram_overlay_requested(tokens: &[&str]) -> Result<bool, String> {
    let values: Vec<&str> = tokens
        .iter()
        .filter_map(|token| {
            let (name, value) = token.split_once('=').unwrap_or((token, ""));
            (name == "nvx_overlay_upper").then_some(value)
        })
        .collect();
    match values[..] {
        [] => Ok(false),
        ["ramfs"] => Ok(true),
        _ => Err("microVM nvx_overlay_upper must appear once and equal ramfs".to_owned()),
    }
}

/// Returns whether `tokens` are kernel tuning parameters that OpenVMM admits on the command line of
/// a capture: each one of [`KERNEL_TUNING_PARAMETERS`], and each parameter, by its name, at most
/// once.
fn is_kernel_tuning(tokens: &[&str]) -> bool {
    /// Returns the name of the kernel parameter `token`.
    fn name(token: &str) -> &str {
        token.split_once('=').map_or(token, |(name, _)| name)
    }
    tokens.iter().enumerate().all(|(index, token)| {
        KERNEL_TUNING_PARAMETERS.contains(token)
            && !tokens[..index]
                .iter()
                .any(|earlier| name(earlier) == name(token))
    })
}

/// Returns the number of host mappings that the `nvx_maps=` tokens of a kernel command line,
/// whose values are `counts`, announce: none without a token, and otherwise from 1 through
/// [`MAX_HOST_MAPPINGS`], given once.
fn mapping_count(counts: &[&str]) -> Result<usize, String> {
    match counts {
        [] => Ok(0),
        [count] => count
            .parse::<usize>()
            .ok()
            .filter(|count| (1..=MAX_HOST_MAPPINGS).contains(count))
            .ok_or_else(|| format!("invalid {MAPS_TOKEN}{count}")),
        _ => Err(format!("{MAPS_TOKEN} must be given at most once")),
    }
}

/// Returns the host directories of the shares of a one-shot sandbox or a run, for the checks of
/// their policy paths, and the guest targets of their directory shares: one
/// `--mount TARGET,HOST,MODE` of a directory, or the `--mount-child NAME,HOST,MODE[,file]`
/// children of an aggregate at `/run/nvx/shares`.
fn sandbox_shares(
    values: &BTreeMap<&str, Vec<&str>>,
) -> Result<(Vec<PathBuf>, Vec<String>), String> {
    let mut roots = Vec::new();
    let mut targets = Vec::new();
    for share in values.get("--mount").into_iter().flatten() {
        let invalid = || format!("invalid --mount {share}");
        let (target, rest) = share.split_once(',').ok_or_else(invalid)?;
        let (host, mode) = rest.rsplit_once(',').ok_or_else(invalid)?;
        if !Path::new(host).is_dir() || !["ro", "rw"].contains(&mode) {
            return Err(invalid());
        }
        roots.push(PathBuf::from(host));
        targets.push(target.to_owned());
    }
    match values.get("--mount-aggregate").map(Vec::as_slice) {
        None => {}
        Some(["/run/nvx/shares"]) if roots.is_empty() => {
            for child in values.get("--mount-child").into_iter().flatten() {
                roots.push(mount_child_host(child, None)?);
            }
        }
        Some(_) => return Err("invalid --mount-aggregate".to_owned()),
    }
    if values.contains_key("--mount-child") && !values.contains_key("--mount-aggregate") {
        return Err("--mount-child requires --mount-aggregate".to_owned());
    }
    Ok((roots, targets))
}

/// Returns the guest targets of the directory shares that the
/// `nvx_share=NAME,TARGET,ACCESS[,file]` tokens of a kernel command line, whose values are
/// `shares`, place: the guest binds each directory child of an aggregate at the target of its
/// token.
fn bound_targets(shares: &[&str]) -> Result<Vec<String>, String> {
    let mut targets = Vec::new();
    for share in shares {
        match share.split(',').collect::<Vec<_>>().as_slice() {
            [_, target, _] => targets.push((*target).to_owned()),
            [_, _, _, "file"] => {}
            _ => return Err(format!("invalid nvx_share={share}")),
        }
    }
    Ok(targets)
}

/// Returns the host directories that the aggregate export of the host mapping table shares, in
/// child order, which `--mount-aggregate` and the `nvx_maps=` count of the kernel command line
/// must agree on.
fn mapped_children(
    values: &BTreeMap<&str, Vec<&str>>,
    maps: usize,
) -> Result<Vec<PathBuf>, String> {
    let children = match values.get("--mount-aggregate").map(Vec::as_slice) {
        None if maps == 0 => Vec::new(),
        Some([target])
            if (maps > 0 && *target == GUEST_EXPORT) || (maps == 0 && *target != GUEST_EXPORT) =>
        {
            let mut children = Vec::new();
            let mut previous = None;
            for (index, child) in values
                .get("--mount-child")
                .into_iter()
                .flatten()
                .enumerate()
            {
                if maps == 0 {
                    let name = child
                        .split_once(',')
                        .map(|(name, _)| name)
                        .unwrap_or_default();
                    if name.is_empty()
                        || name.len() > 64
                        || matches!(name, "." | "..")
                        || name.starts_with('-')
                        || !name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                        || previous.is_some_and(|earlier| earlier >= name)
                    {
                        return Err("invalid named aggregate child order or name".to_owned());
                    }
                    previous = Some(name);
                }
                children.push(mount_child_host(child, (maps > 0).then_some(index))?);
            }
            if children.is_empty() {
                return Err("--mount-aggregate requires --mount-child".to_owned());
            }
            children
        }
        _ => {
            return Err(format!("--mount-aggregate and {MAPS_TOKEN} must agree"));
        }
    };
    if children.is_empty() && values.contains_key("--mount-child") {
        return Err("--mount-child requires --mount-aggregate".to_owned());
    }
    Ok(children)
}

/// Returns the host path of a `--mount-child NAME,HOST,MODE[,file]` value, or fails with
/// `invalid --mount-child VALUE` unless its mode is `ro` or `rw` and, if `index` is given, its
/// name is that index.
///
/// Like OpenVMM, a child exposes a directory or, with the `file` flag, a regular file, and refuses
/// a host path of the other kind.
fn mount_child_host(child: &str, index: Option<usize>) -> Result<PathBuf, String> {
    let invalid = || format!("invalid --mount-child {child}");
    let (name, rest) = child.split_once(',').ok_or_else(invalid)?;
    let (rest, file) = match rest.strip_suffix(",file") {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let (host, mode) = rest.rsplit_once(',').ok_or_else(invalid)?;
    let kind_matches = if file {
        Path::new(host).is_file()
    } else {
        Path::new(host).is_dir()
    };
    if index.is_some_and(|index| name != index.to_string())
        || !kind_matches
        || !["ro", "rw"].contains(&mode)
    {
        return Err(invalid());
    }
    Ok(PathBuf::from(host))
}

/// Summarizes the network policy of a command line as OpenVMM's outcome report does.
fn network_summary(values: &BTreeMap<&str, Vec<&str>>) -> NetworkSummary {
    let count = |name: &str| values.get(name).map_or(0, Vec::len);
    let requested = [
        "--net",
        "--network-profile",
        "--network-egress",
        "--network-ingress",
        "--network-egress-allow",
        "--network-egress-deny",
        "--host-loopback",
        "--network-proxy",
        "--host-loopback-forward",
    ]
    .iter()
    .any(|name| values.contains_key(name));
    let egress = values
        .get("--network-egress")
        .and_then(|values| values.last());
    let mode = if count("--network-egress-allow") + count("--network-egress-deny") > 0 {
        "rules"
    } else if egress == Some(&"deny") {
        "deny-all"
    } else if requested {
        "allow-all"
    } else {
        "none"
    };
    let host_loopback = if !requested {
        "none"
    } else if values
        .get("--host-loopback")
        .and_then(|values| values.last())
        == Some(&"deny")
    {
        "deny"
    } else {
        "allow"
    };
    NetworkSummary {
        requested,
        mode,
        allow: count("--network-egress-allow"),
        deny: count("--network-egress-deny"),
        host_loopback,
    }
}

/// Reads exactly one nonzero control capability from standard input.
fn read_capability() -> Result<[u8; CAPABILITY_LEN], String> {
    let mut stdin = io::stdin().lock();
    let mut capability = [0u8; CAPABILITY_LEN];
    stdin
        .read_exact(&mut capability)
        .map_err(|error| format!("cannot read the capability from stdin: {error}"))?;
    let mut extra = [0u8; 1];
    if stdin.read(&mut extra).map_err(|error| error.to_string())? != 0 {
        return Err("standard input carried more than the capability".to_owned());
    }
    if capability == [0; CAPABILITY_LEN] {
        return Err("the capability is all zero".to_owned());
    }
    Ok(capability)
}

/// Guest state that lives in memory until the VM stops.
struct Guest {
    /// Values exposed by the fake's scripted `get` and `set` commands.
    values: BTreeMap<String, String>,
    /// Environment that workloads inherit unless they replace it.
    default_environment: Environment,
    /// Directories a workload can enter.
    directories: BTreeSet<String>,
    /// Mapped regular files, which a workload cannot enter either.
    files: BTreeSet<String>,
    /// Entries of the host mapping table mounted so far.
    mapped: Vec<Mapped>,
}

impl Guest {
    /// Constructs the initial guest environment and filesystem model from `options`.
    fn new(options: &Options) -> Self {
        // The Alpine image resolves the default identity to `nobody`; for any other host-selected
        // identity, the managed init creates the `nvx` account homed in /tmp.
        let (user, home) = if options.workload_uid == 65534 {
            ("nobody", "/")
        } else {
            ("nvx", "/tmp")
        };
        let default_environment = [
            ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"),
            ("TERM", "linux"),
            ("HOME", home),
            ("USER", user),
            ("LOGNAME", user),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        Self {
            values: BTreeMap::new(),
            default_environment,
            directories: ["/", "/tmp", "/work"]
                .into_iter()
                .map(str::to_owned)
                .chain(options.share_targets.iter().cloned())
                .collect(),
            files: BTreeSet::new(),
            mapped: Vec::new(),
        }
    }

    /// Mounts the entries of a `MAPS` request, like the guest agent: in order, and only as many
    /// as the kernel command line announced. Returns the error number and category of a refusal.
    fn map(&mut self, options: &Options, payload: &[u8]) -> Result<(), (i32, &'static str)> {
        const INVALID: (i32, &str) = (22, INVALID_REQUEST);
        let Ok(MapsPayload { first, maps }) = decode_maps_payload(payload) else {
            return Err(INVALID);
        };
        let (first, count) = (first as usize, maps.len());
        if options.maps == 0
            || first != self.mapped.len()
            || count == 0
            || count > options.maps - first
        {
            return Err(INVALID);
        }
        if options.refuse_maps {
            return Err((13, MAPPING_FAILED));
        }
        for map in maps {
            let (child, relative) = map.source.split_once('/').unwrap_or((&map.source, ""));
            let Some(root) = child
                .parse::<usize>()
                .ok()
                .and_then(|child| options.children.get(child))
            else {
                return Err(INVALID);
            };
            let host = if relative.is_empty() {
                root.clone()
            } else {
                root.join(relative)
            };
            let directory = if host.is_dir() {
                self.directories.insert(map.target.clone());
                true
            } else if host.is_file() {
                self.files.insert(map.target.clone());
                false
            } else {
                return Err((2, MAPPING_FAILED));
            };
            self.mapped.push(Mapped {
                source: map.source,
                target: map.target,
                read_only: map.read_only,
                directory,
            });
        }
        let _ = fs::write(
            &options.maps_dump,
            serde_json::to_vec(&self.mapped).unwrap_or_default(),
        );
        Ok(())
    }
}

/// Whether the fake should accept another control session or terminate.
enum Flow {
    /// Keep the fake VM running after the current session.
    Continue,
    /// Stop the fake VM after a successful stop request.
    Exit,
    /// Stop the fake VM once the current session's connection has closed, as a guest that powers
    /// off before its acknowledgement of a stop request leaves.
    Drop,
}

/// Outcome of control traffic observed while a workload runs.
enum Interrupt {
    /// No control request is waiting.
    None,
    /// The workload's matching cancellation request, or a `STOP`, arrived.
    Cancel,
    /// The host disconnected and abandoned the workload.
    Disconnected,
}

/// A host request that a DATA record carries.
enum Request {
    /// A request: its kind, whose code version 2 shares with version 1, its ID, and its payload.
    App(u8, u64, Vec<u8>),
    /// Version 2's standard input of the workload with this ID: a `STDIN` frame's bytes, or
    /// `None` for its `STDIN_END`.
    Stdin(u64, Option<Vec<u8>>),
}

/// A control stream that can report whether input is waiting without consuming it.
trait Pending {
    /// Returns whether a read would make progress, including at end of stream.
    fn pending(&mut self) -> io::Result<bool>;
}

#[cfg(unix)]
impl Pending for std::os::unix::net::UnixStream {
    fn pending(&mut self) -> io::Result<bool> {
        use std::os::fd::AsFd;

        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

        let mut descriptors = [PollFd::new(self.as_fd(), PollFlags::POLLIN)];
        Ok(poll(&mut descriptors, PollTimeout::ZERO)? > 0)
    }
}

#[cfg(windows)]
impl Pending for fs::File {
    fn pending(&mut self) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;

        let mut available = 0u32;
        // SAFETY: the handle is a connected pipe, and only the byte count is requested.
        let peeked = unsafe {
            PeekNamedPipe(
                self.as_raw_handle() as HANDLE,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        // A failed peek means the client is gone; the next read reports end of stream.
        Ok(peeked == 0 || available > 0)
    }
}

/// Encodes the broker's answer to an attachment, its first record to the host: READY, which
/// carries the session's identity, or ERROR, whose payload is the refusal's code.
fn control_record(record_type: u8, instance: &[u8; 16], epoch: u64, payload: &[u8]) -> Vec<u8> {
    encode_outer(record_type, instance, epoch, 0, payload).expect("an answer fits a record")
}

/// Decoded outer header paired with its owned payload.
type Record = (OuterHeader, Vec<u8>);

/// Reads one outer record, returning `None` at end of stream.
fn read_record<S: Read>(stream: &mut S) -> io::Result<Option<Record>> {
    let mut header = [0u8; OUTER_HEADER_LEN];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let header = decode_outer_header(&header).map_err(io::Error::other)?;
    let mut payload = vec![0u8; header.length];
    stream.read_exact(&mut payload)?;
    Ok(Some((header, payload)))
}

/// One authenticated host session over a connected stream.
struct Session<'a, S> {
    /// Connected transport to the host.
    stream: &'a mut S,
    /// Executable name used to prefix diagnostics.
    program: &'a str,
    /// Random identity assigned to this attachment.
    instance: [u8; 16],
    /// Monotonic attachment epoch.
    epoch: u64,
    /// Sequence number of the next guest record.
    guest_sequence: u64,
    /// Sequence number expected from the next host record.
    host_sequence: u64,
    /// Whether matching cancellation requests are ignored for fault injection.
    ignore_cancel: bool,
    /// Whether stop requests are ignored for fault injection, also while a workload runs.
    ignore_stop: bool,
    /// What the host sent of the running workload's standard input in version 2 and the workload
    /// has not read, which the fake acknowledges as the workload reads it.
    stdin: Vec<u8>,
    /// Whether the running workload's standard input ended.
    stdin_ended: bool,
    /// The request ID of a `STOP` of version 2 that ended the running workload.
    stop: Option<u64>,
}

impl<S: Read + Write + Pending> Session<'_, S> {
    /// Encodes and sends one sequenced guest application frame, of version 2.
    fn send(&mut self, kind: u8, request_id: u64, status: i32, payload: &[u8]) -> io::Result<()> {
        let frame = match kind {
            APP_READY => v2::Frame::Ready {
                version: v2::VERSION,
                activation: payload,
            },
            // Version 2 carries no empty chunk of output.
            APP_STDOUT | APP_STDERR if payload.is_empty() => return Ok(()),
            APP_STDOUT => v2::Frame::Stdout(payload),
            APP_STDERR => v2::Frame::Stderr(payload),
            APP_STOPPED => v2::Frame::Stopped,
            APP_ERROR if payload == BUSY.as_bytes() => v2::Frame::Busy,
            _ => v2::Frame::Error {
                status,
                category: payload,
            },
        };
        self.send_v2(request_id, frame)
    }

    /// Encodes and sends one frame of version 2.
    fn send_v2(&mut self, request_id: u64, frame: v2::Frame<'_>) -> io::Result<()> {
        let frame = frame.encode(request_id).map_err(io::Error::other)?;
        self.send_frame(&frame)
    }

    /// Sends one sequenced DATA record that carries `frame`.
    fn send_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        let record = encode_outer(
            OUTER_DATA,
            &self.instance,
            self.epoch,
            self.guest_sequence,
            frame,
        )
        .map_err(io::Error::other)?;
        self.guest_sequence += 1;
        self.stream.write_all(&record)
    }

    /// Reads the next host request, of version 2, returning `None` at end of stream. A frame of
    /// another version is invalid.
    fn request(&mut self) -> io::Result<Option<Request>> {
        let Some((header, frame)) = read_record(self.stream)? else {
            return Ok(None);
        };
        let valid = header.record_type == OUTER_DATA
            && header.instance_id == self.instance
            && header.epoch == self.epoch
            && header.sequence == self.host_sequence;
        let request = v2::Frame::decode(&frame)
            .ok()
            .map(|(request_id, decoded)| match decoded {
                v2::Frame::Stdin(bytes) => Request::Stdin(request_id, Some(bytes.to_vec())),
                v2::Frame::StdinEnd => Request::Stdin(request_id, None),
                // Version 2 keeps version 1's header and the codes of the kinds that both
                // have.
                _ => Request::App(frame[5], request_id, frame[APP_HEADER_LEN..].to_vec()),
            });
        let request = request
            .filter(|_| valid)
            .ok_or_else(|| io::Error::other("invalid data record"))?;
        self.host_sequence += 1;
        Ok(Some(request))
    }

    /// Serves requests until the host disconnects or asks the VM to stop.
    fn run(&mut self, options: &Options, guest: &mut Guest) -> io::Result<Flow> {
        loop {
            let Some(request) = self.request()? else {
                return Ok(Flow::Continue);
            };
            // The standard input of a workload that ended takes no more bytes.
            let Request::App(kind, request_id, payload) = request else {
                continue;
            };
            match kind {
                APP_PING => self.send(APP_READY, request_id, 0, &[])?,
                APP_EXEC if guest.mapped.len() < options.maps => {
                    self.send(APP_ERROR, request_id, 11, MAPPINGS_INCOMPLETE.as_bytes())?;
                }
                APP_EXEC => {
                    if !self.exec(request_id, &payload, guest)? {
                        return Ok(Flow::Continue);
                    }
                    if let Some(stop) = self.stop.take() {
                        if options.drop_stop {
                            return Ok(Flow::Drop);
                        }
                        let _ = self.send(APP_STOPPED, stop, 0, &[]);
                        return Ok(Flow::Exit);
                    }
                }
                APP_MAPS => match guest.map(options, &payload) {
                    Ok(()) => self.send(APP_READY, request_id, 0, &[])?,
                    Err((status, category)) => {
                        self.send(APP_ERROR, request_id, status, category.as_bytes())?;
                    }
                },
                // The targeted workload already finished.
                APP_CANCEL => {}
                APP_STOP if options.ignore_stop => {}
                APP_STOP if options.drop_stop => return Ok(Flow::Drop),
                APP_STOP => {
                    let _ = self.send(APP_STOPPED, request_id, 0, &[]);
                    return Ok(Flow::Exit);
                }
                _ => self.send(APP_ERROR, request_id, 95, UNSUPPORTED_OPERATION)?,
            }
        }
    }

    /// Handles control traffic that arrives while workload `request_id` runs. The workload's
    /// standard input of version 2 queues for it, under the window; bytes beyond it, or after its
    /// end, fail the session.
    fn interrupt(&mut self, request_id: u64) -> io::Result<Interrupt> {
        while self.stream.pending()? {
            match self.request()? {
                None => return Ok(Interrupt::Disconnected),
                Some(Request::Stdin(id, _)) if id != request_id => {}
                Some(Request::Stdin(_, _)) if self.stdin_ended => {
                    return Err(io::Error::other("standard input after its end"));
                }
                Some(Request::Stdin(_, None)) => self.stdin_ended = true,
                Some(Request::Stdin(_, Some(bytes))) => {
                    if self.stdin.len() + bytes.len() > v2::STDIN_WINDOW as usize {
                        return Err(io::Error::other("standard input beyond the window"));
                    }
                    self.stdin.extend(bytes);
                }
                Some(Request::App(APP_STOP, _, _)) if self.ignore_stop => {}
                Some(Request::App(APP_STOP, id, _)) => {
                    self.stop = Some(id);
                    return Ok(Interrupt::Cancel);
                }
                Some(Request::App(APP_CANCEL, id, _))
                    if id == request_id && !self.ignore_cancel =>
                {
                    return Ok(Interrupt::Cancel);
                }
                Some(Request::App(APP_CANCEL, _, _)) => {}
                Some(Request::App(_, id, _)) => self.send(APP_ERROR, id, 16, BUSY.as_bytes())?,
            }
        }
        Ok(Interrupt::None)
    }

    /// Runs one workload. Returns `false` if the client disconnected and abandoned it.
    fn exec(&mut self, request_id: u64, payload: &[u8], guest: &mut Guest) -> io::Result<bool> {
        self.exec_script(request_id, payload, guest)
            .map(|outcome| outcome.is_some())
    }

    /// Interprets one fake-workload script and emits the same records a guest agent would.
    fn exec_script(
        &mut self,
        request_id: u64,
        payload: &[u8],
        guest: &mut Guest,
    ) -> io::Result<Option<()>> {
        let Ok(exec) = decode_exec_payload(payload) else {
            return self.send_some(APP_ERROR, request_id, 22, INVALID_REQUEST.as_bytes());
        };
        self.stdin.clear();
        self.stdin_ended = false;
        let mut environment = if exec.inherit_default_env {
            guest.default_environment.clone()
        } else {
            Environment::new()
        };
        for entry in exec.environment.iter().flatten() {
            let (name, value) = entry.split_once('=').unwrap();
            set_variable(&mut environment, name, value);
        }
        let cwd = exec.cwd.as_deref().unwrap_or("/");
        if !guest.directories.contains(cwd) {
            // The guest agent's refusal: a diagnostic, then the error number, before anything
            // runs.
            let (error, reason) = if guest.files.contains(cwd) {
                (20, "Not a directory") // ENOTDIR
            } else {
                (2, "No such file or directory") // ENOENT
            };
            let message =
                format!("nvx-managed-agent: cannot enter working directory {cwd}: {reason}\n");
            self.send(APP_STDERR, request_id, 0, message.as_bytes())?;
            return self.send_some(APP_ERROR, request_id, error, CWD_FAILED.as_bytes());
        }
        let timeout_ms = exec.timeout_ms;
        let program_name =
            |program: &str| program.rsplit('/').next().unwrap_or_default().to_owned();
        let script = match exec.argv.as_slice() {
            [shell, option, script] if shell == "/bin/sh" && option == "-c" => {
                start_shell(&mut environment, cwd);
                script.clone()
            }
            [program, words @ ..] if program == "/bin/echo" => format!("echo {}", words.join(" ")),
            [program] if program == "/bin/pwd" => "pwd".to_owned(),
            [program] if ["env", "printenv"].contains(&program_name(program).as_str()) => {
                "env".to_owned()
            }
            [program, name] if program_name(program) == "printenv" => format!("printenv {name}"),
            [program, ..] => {
                let message = format!("{}: {program}: not found\n", self.program);
                self.send(APP_STDERR, request_id, 0, message.as_bytes())?;
                return self.exit(request_id, 127, v2::Outcome::Exit);
            }
            [] => return self.send_some(APP_ERROR, request_id, 22, INVALID_REQUEST.as_bytes()),
        };
        let started = Instant::now();
        let limit = (timeout_ms > 0).then(|| started + Duration::from_millis(timeout_ms.into()));
        let mut status = 0;
        for command in script
            .split(';')
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            let (name, argument) = command
                .split_once(' ')
                .map_or((command, ""), |(name, argument)| (name, argument.trim()));
            status = 0;
            match name {
                "echo" | "echoerr" => {
                    let line = format!("{argument}\n");
                    let kind = if name == "echo" {
                        APP_STDOUT
                    } else {
                        APP_STDERR
                    };
                    self.send(kind, request_id, 0, line.as_bytes())?;
                }
                "printerr" => self.send(APP_STDERR, request_id, 0, argument.as_bytes())?,
                "touch" => {
                    // A workload that writes a read-write share creates host files.
                    if let Err(error) = OpenOptions::new().create(true).append(true).open(argument)
                    {
                        let message = format!("{}: touch: {argument}: {error}\n", self.program);
                        self.send(APP_STDERR, request_id, 0, message.as_bytes())?;
                        status = 1;
                    }
                }
                "sleep" => {
                    let wake =
                        Instant::now() + Duration::from_millis(argument.parse().unwrap_or(0));
                    let end = limit.map_or(wake, |limit| wake.min(limit));
                    while Instant::now() < end {
                        match self.interrupt(request_id)? {
                            Interrupt::None => thread::sleep(
                                end.saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(5)),
                            ),
                            Interrupt::Cancel => {
                                return self.exit(request_id, 137, v2::Outcome::Cancelled);
                            }
                            Interrupt::Disconnected => return Ok(None),
                        }
                    }
                    if wake > end {
                        return self.exit(request_id, 124, v2::Outcome::Timeout);
                    }
                }
                "exit" => {
                    let status = argument.parse().unwrap_or(1);
                    return self.exit(request_id, status, v2::Outcome::Exit);
                }
                "signal" => {
                    let signal: i32 = argument.parse().unwrap_or(9);
                    return self.exit(request_id, 128 + signal, v2::Outcome::Signal);
                }
                "flood" => {
                    let mut remaining: usize = argument.parse().unwrap_or(0);
                    while remaining > 0 {
                        let chunk = remaining.min(OUTPUT_CHUNK_BYTES);
                        self.send(APP_STDOUT, request_id, 0, &vec![b'x'; chunk])?;
                        remaining -= chunk;
                    }
                }
                "cat" => loop {
                    let chunk = self.stdin.len().min(OUTPUT_CHUNK_BYTES);
                    if limit.is_some_and(|limit| Instant::now() >= limit) {
                        return self.exit(request_id, 124, v2::Outcome::Timeout);
                    } else if chunk > 0 {
                        // The workload reads these bytes now, so the fake acknowledges them.
                        let bytes: Vec<u8> = self.stdin.drain(..chunk).collect();
                        self.send_v2(request_id, v2::Frame::StdinAck(chunk as u32))?;
                        self.send(APP_STDOUT, request_id, 0, &bytes)?;
                    } else if self.stdin_ended {
                        break;
                    } else {
                        match self.interrupt(request_id)? {
                            Interrupt::None => thread::sleep(Duration::from_millis(5)),
                            Interrupt::Cancel => {
                                return self.exit(request_id, 137, v2::Outcome::Cancelled);
                            }
                            Interrupt::Disconnected => return Ok(None),
                        }
                    }
                },
                "write" => {
                    let (key, value) = argument.split_once(' ').unwrap_or((argument, ""));
                    guest.values.insert(key.to_owned(), value.to_owned());
                }
                "read" => {
                    if let Some(value) = guest.values.get(argument).cloned() {
                        self.send(APP_STDOUT, request_id, 0, value.as_bytes())?;
                    }
                }
                "mkdir" => {
                    guest.directories.insert(argument.to_owned());
                }
                "env" => {
                    for (name, value) in &environment {
                        let line = format!("{name}={value}\n");
                        self.send(APP_STDOUT, request_id, 0, line.as_bytes())?;
                    }
                }
                "printenv" => {
                    let value = environment
                        .iter()
                        .find(|(variable, _)| variable == argument)
                        .map(|(_, value)| format!("{value}\n"));
                    match value {
                        Some(line) => self.send(APP_STDOUT, request_id, 0, line.as_bytes())?,
                        None => status = 1,
                    }
                }
                "pwd" => {
                    let line = format!("{cwd}\n");
                    self.send(APP_STDOUT, request_id, 0, line.as_bytes())?;
                }
                "timeout" => {
                    let line = format!("{timeout_ms}\n");
                    self.send(APP_STDOUT, request_id, 0, line.as_bytes())?;
                }
                "fail" => return self.exit(request_id, 125, v2::Outcome::Failed),
                "launchfail" => {
                    return self.send_some(APP_ERROR, request_id, 125, LAUNCH_FAILED.as_bytes());
                }
                _ => {
                    let message = format!("{}: unknown command {name}\n", self.program);
                    self.send(APP_STDERR, request_id, 0, message.as_bytes())?;
                    return self.exit(request_id, 127, v2::Outcome::Exit);
                }
            }
        }
        self.exit(request_id, status, v2::Outcome::Exit)
    }

    /// Sends one frame and adapts success to the optional value expected by script execution.
    fn send_some(
        &mut self,
        kind: u8,
        request_id: u64,
        status: i32,
        payload: &[u8],
    ) -> io::Result<Option<()>> {
        self.send(kind, request_id, status, payload).map(Some)
    }

    /// Ends workload `request_id` with `status` and `outcome`.
    fn exit(
        &mut self,
        request_id: u64,
        status: i32,
        outcome: v2::Outcome,
    ) -> io::Result<Option<()>> {
        self.send_v2(request_id, v2::Frame::Exit { status, outcome })
            .map(Some)
    }
}

/// Authenticates one client and serves it until it disconnects or stops the VM.
fn serve_client<S: Read + Write + Pending>(
    stream: &mut S,
    options: &Options,
    capability: &[u8; CAPABILITY_LEN],
    epoch: u64,
    guest: &mut Guest,
) -> Flow {
    let Ok(Some((header, payload))) = read_record(stream) else {
        return Flow::Continue;
    };
    if options.refuse_attach || header.record_type != OUTER_HOST_ATTACH || payload != capability {
        let code = ErrorCode::Authentication.code().to_le_bytes();
        let _ = stream.write_all(&control_record(OUTER_ERROR, &[0; 16], 0, &code));
        return Flow::Continue;
    }
    if let Err(error) = foreground_gate(options, "handshake") {
        eprintln!("foreground handshake gate failed: {error}");
        return Flow::Continue;
    }
    if options.exit_during_attach.is_some() || !options.guest_delay.is_zero() {
        if stream
            .write_all(&control_record(OUTER_WAIT, &[0; 16], 0, &[]))
            .is_err()
        {
            return Flow::Continue;
        }
        if options.exit_during_attach.is_some() {
            return Flow::Exit;
        }
        thread::sleep(options.guest_delay);
    }
    let mut instance = [0u8; 16];
    while instance == [0; 16] {
        if getrandom::fill(&mut instance).is_err() {
            return Flow::Continue;
        }
    }
    if stream
        .write_all(&control_record(OUTER_READY, &instance, epoch, &[]))
        .is_err()
    {
        return Flow::Continue;
    }
    let mut session = Session {
        stream,
        program: &options.program,
        instance,
        epoch,
        guest_sequence: 1,
        host_sequence: 0,
        ignore_cancel: options.ignore_cancel,
        ignore_stop: options.ignore_stop,
        stdin: Vec::new(),
        stdin_ended: true,
        stop: None,
    };
    match session.run(options, guest) {
        Ok(Flow::Exit) => {
            stop(options);
            Flow::Exit
        }
        Ok(Flow::Drop) => Flow::Drop,
        _ => Flow::Continue,
    }
}

/// Ends the fake VM's guest as a stop does: writes the outcome report of a successful stop, and
/// waits for the exit delay.
fn stop(options: &Options) {
    write_report(options, options.managed_operation(), "success", 0);
    thread::sleep(options.exit_delay);
}

/// Writes the synthetic OpenVMM outcome report of `operation` if a report was requested and its
/// destination is new.
///
/// The report of a sandbox or a run takes the form of OpenVMM's, with the instance, the network
/// policy that the command line requested, and every step of the teardown; a direct launch's
/// keeps a shorter form.
fn write_report(options: &Options, operation: &str, category: &str, status_code: i32) {
    let Some(path) = &options.report else {
        return;
    };
    let report = if options.sandbox || options.run {
        let mut instance = [0u8; 16];
        let _ = getrandom::fill(&mut instance);
        let instance: String = instance.iter().map(|byte| format!("{byte:02x}")).collect();
        let network = &options.network;
        let teardown = serde_json::json!({
            "guest_workload_stopped": true,
            "vm_stopped": true,
            "openvmm_process_terminated": true,
            "virtiofs_released": true,
            "network_released": true,
            "temporary_storage_removed": true,
            "control_channels_closed": true,
        });
        let text = serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": 1,
            "instance_id": instance,
            "backend": options.hypervisor,
            "outcome": { "operation": operation, "category": category, "status_code": status_code },
            "network_policy": {
                "status": if network.requested { "applied" } else { "not-requested" },
                "status_code": 0,
                "mode": network.mode,
                "allow_rule_count": network.allow,
                "deny_rule_count": network.deny,
                "host_loopback": network.host_loopback,
            },
            "teardown": teardown,
        }))
        .unwrap_or_default();
        format!("{text}\n")
    } else {
        serde_json::json!({
            "schema_version": 1,
            "backend": options.hypervisor,
            "outcome": { "operation": operation, "category": category, "status_code": status_code },
            "network_policy": { "status": "not-requested" },
            "teardown": { "workers": true, "memory": true },
        })
        .to_string()
    };
    if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(path) {
        let _ = file.write_all(report.as_bytes());
    }
}

/// Records a connection to the control endpoint that the fake accepted, before it reads anything
/// of it, as a line of the session log.
fn record_session(options: &Options) {
    if let Ok(mut log) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&options.sessions_log)
    {
        let _ = log.write_all(b"connection\n");
    }
}

fn boot_console(options: &Options) -> io::Result<Box<dyn Write + Send>> {
    let Some(endpoint) = &options.boot_console else {
        return Ok(Box::new(io::stdout()));
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(endpoint)?;
        fs::set_permissions(endpoint, fs::Permissions::from_mode(0o600))?;
        let console = listener.accept()?.0;
        #[cfg(target_os = "linux")]
        echo_signal_keys(options, &console)?;
        Ok(Box::new(console))
    }
    #[cfg(windows)]
    {
        let pipe = pipe_listener(endpoint)?;
        accept_pipe(&pipe)?;
        Ok(Box::new(PipeConsole(pipe)))
    }
    #[cfg(not(any(unix, windows)))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no boot-console listener on this host",
    ))
}

#[cfg(target_os = "linux")]
fn echo_signal_keys(options: &Options, console: &std::os::unix::net::UnixStream) -> io::Result<()> {
    if options
        .foreground_gate
        .as_ref()
        .is_some_and(|(phase, _)| phase == "keys")
    {
        let mut console = console.try_clone()?;
        thread::Builder::new()
            .name("fake-console-key-echo".to_owned())
            .spawn(move || {
                let mut keys = [0; 2];
                if let Err(error) = console
                    .read_exact(&mut keys)
                    .and_then(|()| console.write_all(&keys))
                    .and_then(|()| console.flush())
                {
                    eprintln!("gated console key echo failed: {error}");
                }
            })?;
    }
    Ok(())
}

#[cfg(windows)]
struct PipeConsole(fs::File);

#[cfg(windows)]
impl Write for PipeConsole {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.sync_all()
    }
}

#[cfg(unix)]
/// Serves the fake control endpoint as a Unix-domain socket until a stop request.
fn serve(options: &Options, capability: &[u8; CAPABILITY_LEN]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let listener = UnixListener::bind(&options.endpoint)?;
    fs::set_permissions(&options.endpoint, fs::Permissions::from_mode(0o600))?;
    let mut guest = Guest::new(options);
    let mut epoch = 0;
    for stream in listener.incoming() {
        let mut stream = stream?;
        epoch += 1;
        record_session(options);
        match serve_client(&mut stream, options, capability, epoch, &mut guest) {
            Flow::Continue => {}
            flow => {
                if let Flow::Drop = flow {
                    drop(stream);
                    stop(options);
                }
                let _ = fs::remove_file(&options.endpoint);
                return Ok(());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn pipe_listener(endpoint: &str) -> io::Result<fs::File> {
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    let name: Vec<u16> = std::ffi::OsStr::new(&endpoint.replace('/', "\\"))
        .encode_wide()
        .chain([0])
        .collect();
    // Like OpenVMM, serve every client on one pipe instance, so the endpoint exists for as long
    // as the process runs.
    // SAFETY: the name is NUL-terminated and default security is allowed.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65_536,
            65_536,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateNamedPipeW returned a fresh handle that nothing else owns.
    Ok(File::from(unsafe {
        OwnedHandle::from_raw_handle(handle as RawHandle)
    }))
}

#[cfg(windows)]
fn accept_pipe(file: &fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        ERROR_NO_DATA, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
    };
    use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};

    let pipe = file.as_raw_handle() as HANDLE;
    loop {
        // SAFETY: the handle is a pipe server instance; a null OVERLAPPED waits synchronously.
        if unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) } == 0 {
            // SAFETY: GetLastError has no preconditions.
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => return Ok(()),
                // The client left before the connection was accepted.
                ERROR_NO_DATA => {
                    // SAFETY: the handle is a pipe server instance.
                    unsafe { DisconnectNamedPipe(pipe) };
                    continue;
                }
                error => return Err(io::Error::from_raw_os_error(error as i32)),
            }
        }
        return Ok(());
    }
}

#[cfg(windows)]
/// Serves the fake control endpoint as a Windows named pipe until a stop request.
fn serve(options: &Options, capability: &[u8; CAPABILITY_LEN]) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Pipes::DisconnectNamedPipe;

    let mut file = pipe_listener(&options.endpoint)?;
    let pipe = file.as_raw_handle() as HANDLE;
    let mut guest = Guest::new(options);
    let mut epoch = 0;
    loop {
        accept_pipe(&file)?;
        epoch += 1;
        record_session(options);
        let flow = serve_client(&mut file, options, capability, epoch, &mut guest);
        // Wait until the client has read every reply: disconnecting discards unread data.
        let _ = file.sync_all();
        // SAFETY: the handle is a connected pipe server instance.
        unsafe { DisconnectNamedPipe(pipe) };
        match flow {
            Flow::Continue => {}
            Flow::Exit => return Ok(()),
            Flow::Drop => {
                stop(options);
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests;
