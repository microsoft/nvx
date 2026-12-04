//! A workload that runs in a cold VM, through the public API alone: it boots the Ubuntu layer over
//! a scratch upper, runs a shell command with the `agent` client, receives its two output streams
//! and its exit status, and stops the VM through its guest.
//!
//! Run the compiled example with a backend, OpenVMM, kernel, initramfs, new VM directory, the
//! three artifact SHA-256 digests from their installation metadata, the Ubuntu EROFS layer, the
//! UUID of its filesystem, a new copy of the sandbox scratch template, and the longest wait for
//! each step in seconds, in that order. It fails unless the workload,
//! `/bin/sh -c 'echo out; echo err >&2; exit 3'`, writes `out` to its standard output and `err`
//! to its standard error and exits with status 3, and the guest stops the VM on its own, with a
//! report of success. `scripts/nvx.py test-microvm --scenario agent-workload` runs it with the
//! artifacts of a run, which CI does on every backend.
//!
//! The guest is nvx-init, NVX's reference init, which [`boot_command_line`] hands the boot, as
//! `nvx sandbox start` does, and the runtime names the contracts through which the example drives
//! it with the bundled guests' [`compatibility`]. [`vm::spawn`] starts the VM, and an [`Agent`]
//! drives its guest over the connection that [`Launched::connect`](vm::Launched::connect) opens:
//! a ping, the workload, and the request to stop the VM, which [`vm::stop`] makes through its
//! callback and follows with a forced termination only if the VM has not exited by its grace
//! deadline. The VM stops even when the workload fails.

use std::error::Error;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use nvx::host::agent::{Agent, ExecEvent, Outcome, Workload, boot_command_line, compatibility};
use nvx::host::config::{Boot, ConsoleAttachment, LayeredRoot, RootConfig, UpperConfig, VmConfig};
use nvx::host::report::Report;
use nvx::host::runtime::{
    ArtifactIdentity, Hypervisor, LaunchOptions, Runtime, RuntimeIdentity, probe_hypervisor,
};
use nvx::host::vm::{self, Launched, VmDir};
use nvx::protocol::root::{Journal, OverlayMode, RootImage};
use nvx::protocol::view::{MachineIdMode, View};
use nvx::uuid::Uuid;

/// The identity, as both its UID and its GID, as which nvx-init runs workloads, the one that
/// `nvx sandbox start` gives it too.
const IDENTITY: u32 = 65534;

/// The shell command that the workload runs.
const COMMAND: &str = "echo out; echo err >&2; exit 3";

/// What the workload wrote and how it ended.
#[derive(Debug)]
struct Output {
    /// The workload's standard output.
    stdout: Vec<u8>,
    /// The workload's standard error.
    stderr: Vec<u8>,
    /// How the workload ended.
    outcome: Outcome,
    /// The workload's exit status.
    status: i32,
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 13 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: agent-workload BACKEND OPENVMM KERNEL INITRAMFS VM-DIR \
             OPENVMM-SHA256 KERNEL-SHA256 INITRAMFS-SHA256 IMAGE.erofs IMAGE-UUID SCRATCH.ext4 \
             TIMEOUT-SECONDS",
        )
        .into());
    }
    let hypervisor = match args[1].to_str() {
        Some("kvm") => Hypervisor::Kvm,
        Some("mshv") => Hypervisor::Mshv,
        Some("whp") => Hypervisor::Whp,
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid backend").into()),
    };
    probe_hypervisor(hypervisor)?;
    let text = |index: usize| {
        args[index].to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "an argument is not Unicode")
        })
    };
    let identity = |index: usize| -> Result<ArtifactIdentity, Box<dyn Error>> {
        Ok(ArtifactIdentity::sha256(text(index)?)?)
    };
    let runtime = Runtime {
        openvmm: std::path::absolute(Path::new(&args[2]))?,
        kernel: std::path::absolute(Path::new(&args[3]))?,
        initramfs: std::path::absolute(Path::new(&args[4]))?,
        identity: RuntimeIdentity::new(identity(6)?, identity(7)?, identity(8)?, compatibility()?),
        hypervisor,
        cpu_profile: None,
        windows_breakaway: false,
        options: LaunchOptions::default(),
    };
    let image_uuid = Uuid::parse(text(10)?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid image UUID"))?;
    // The stop's last deadline lies two waits ahead, so a timeout that overflows is invalid.
    let timeout = text(12)?
        .parse::<f64>()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|timeout| {
            !timeout.is_zero()
                && Instant::now()
                    .checked_add(timeout.saturating_mul(2))
                    .is_some()
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid timeout"))?;
    let config = VmConfig {
        processors: 1,
        memory_mib: 256,
        root: RootConfig::Layered(LayeredRoot {
            image: std::path::absolute(Path::new(&args[9]))?,
            format: RootImage::erofs(Some(image_uuid)),
            gpt_first_partition_bound: None,
            upper: UpperConfig::Scratch {
                path: std::path::absolute(Path::new(&args[11]))?,
                journal: Journal::Allowed,
            },
            overlay: OverlayMode::TrustedLowers,
        }),
        view: View {
            hostname: b"agent-workload".to_vec(),
            machine_id: MachineIdMode::Generated,
        },
        network: None,
        filesystem: None,
        console: ConsoleAttachment::Disconnected,
        boot: Some(Boot {
            command_line: boot_command_line(IDENTITY, IDENTITY, false)?,
            memory_capacity_mib: None,
            capture: None,
        }),
    };

    vm::create_private_dir(Path::new(&args[5]))?;
    let dir = VmDir::open(Path::new(&args[5]))?;
    let launched = vm::spawn(vm::create(&runtime, &config, None, &dir)?)?;
    let mut agent = None;
    let output = run(&launched, &mut agent, timeout);

    // The VM stops through its guest even when the workload failed, and a failure to connect
    // leaves the forced termination to end it.
    let grace = Instant::now() + timeout;
    let stopped = vm::stop(
        &launched.process,
        &launched.outputs,
        |deadline| match agent.as_mut().map(|agent| agent.stop(deadline)) {
            Some(Ok(())) => true,
            Some(Err(error)) => {
                eprintln!("the guest agent did not stop the VM: {error}");
                false
            }
            None => false,
        },
        grace,
        grace + timeout,
    )?;
    let output = output?;
    println!(
        "the workload exited with status {}, after it wrote {:?} to its standard output and {:?} \
         to its standard error",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    if output.outcome != Outcome::Exit
        || output.status != 3
        || output.stdout != b"out\n"
        || output.stderr != b"err\n"
    {
        return Err(
            io::Error::other(format!("the workload ended unexpectedly: {output:?}")).into(),
        );
    }
    if !stopped.self_exited || stopped.forced {
        return Err(io::Error::other(format!(
            "the guest did not stop the VM on its own: {stopped:?}"
        ))
        .into());
    }
    let expected = Report {
        category: Some("success".to_owned()),
        status_code: Some(0),
        teardown_complete: Some(true),
    };
    match stopped.report? {
        Some(report) if report == expected => {}
        report => {
            return Err(
                io::Error::other(format!("the VM did not shut down cleanly: {report:?}")).into(),
            );
        }
    }
    println!("the guest stopped the VM");
    Ok(())
}

/// Runs the workload in the guest of `launched`, whose [`Agent`] it leaves in `slot` for the stop
/// that follows, and returns what the workload wrote and how it ended. Each step waits no longer
/// than `timeout`.
fn run(
    launched: &Launched,
    slot: &mut Option<Agent>,
    timeout: Duration,
) -> Result<Output, Box<dyn Error>> {
    let connection = launched.connect(Instant::now() + timeout)?;
    let agent = slot.insert(Agent::new(connection));
    agent.ping(Instant::now() + timeout)?;

    let deadline = Instant::now() + timeout;
    let mut execution = agent.exec(&Workload::new(["/bin/sh", "-c", COMMAND]), deadline)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        match execution.next_event(Some(deadline))? {
            ExecEvent::Stdout(chunk) => stdout.extend(chunk),
            ExecEvent::Stderr(chunk) => stderr.extend(chunk),
            ExecEvent::Exit { outcome, status } => {
                return Ok(Output {
                    stdout,
                    stderr,
                    outcome,
                    status,
                });
            }
            ExecEvent::Rejected { status, category } => {
                return Err(io::Error::other(format!(
                    "the guest agent refused the workload: {category} ({status})"
                ))
                .into());
            }
            // The standard input stays untouched, and an event that a later release adds does
            // not concern a workload that only reads its output.
            _ => {}
        }
    }
}
