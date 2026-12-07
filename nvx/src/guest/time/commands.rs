//! `nvx-time`'s commands, which run the time ABI's typed calls or the program's own steps.

use std::ffi::OsStr;
use std::fmt::{Display, Write as _};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use super::api::{
    self, CaptureOutcome, CaptureRequest, CpuSet, PreCaptureError, RestoreFinish, ScratchPolicy,
    TimeAbi, TimeError,
};
use super::checks::{self, Checks};
use super::cpu_mask::CpuMask;
use super::decoders::{self, GENERATION_ID_SIZE};
use super::events::CheckId;
use super::system::{self, PORTB_TIME_WINDOW, PreparationToken, Runtime, clock_ns, cpu_time_ns};
use super::{NSEC_PER_USEC, Phase, USAGE};
use crate::guest::GenerationId;
use crate::guest::parse::parse_decimal;
use crate::guest::status::CommandError;
use crate::guest::sys::{self, Port, PortError};
use crate::hex::parse_hex;

/// The capture requests that `capture` accepts, and writes to the snapshot port: 0 or 1.
const CAPTURE_REQUESTS: std::ops::RangeInclusive<u64> = 0..=1;

/// Writes one command diagnostic assembled from raw byte slices.
fn report(err: &mut dyn Write, parts: &[&[u8]]) {
    sys::report(err, parts);
}

/// Prints one usage line and fails with the usage status.
fn usage(err: &mut dyn Write, line: &[u8]) -> Result<(), CommandError> {
    report(err, &[line]);
    Err(CommandError::Usage)
}

/// Reports why the thread could not take, or give up, its permission for the time ABI's ports,
/// such as `nvx-time: ioperm: Operation not permitted`, and fails.
fn port_failure(err: &mut dyn Write, error: PortError) -> CommandError {
    report(err, &[format!("nvx-time: {error}\n").as_bytes()]);
    CommandError::Operation
}

/// Reports why a call of the time ABI failed, such as `nvx-time: ioperm: Operation not
/// permitted`, and fails. A violation's event is its only report, and `run` reports a permission
/// that the thread may still hold once, when the command ends.
fn time_failure(err: &mut dyn Write, error: TimeError) -> CommandError {
    match error {
        TimeError::Violation(_) | TimeError::PortRelease(_) => {}
        TimeError::EntropyFile { path, source } => report(
            err,
            &[
                b"nvx-time: open ",
                path.as_os_str().as_bytes(),
                b": ",
                sys::describe(&source).as_bytes(),
                b"\n",
            ],
        ),
        error => report(err, &[format!("nvx-time: {error}\n").as_bytes()]),
    }
    CommandError::Operation
}

/// Runs the cold-boot time step, and starts the time daemon, whose deferred boot checks run in
/// the background.
fn cmd_boot(abi: TimeAbi, runtime: &Runtime<'_>, err: &mut dyn Write) -> Result<(), CommandError> {
    match abi.cold_boot().and_then(|boot| abi.start_daemon(boot)) {
        Ok(_) => Ok(()),
        Err(TimeError::Spawn(error)) => Err(boot_checks_unstarted(runtime, sys::describe(&error))),
        // The step ran, but the thread may still hold port permission, which the daemon would
        // inherit.
        Err(error @ TimeError::PortRelease(_)) => Err(boot_checks_unstarted(runtime, error)),
        Err(error) => Err(time_failure(err, error)),
    }
}

/// Reports that the boot checks could not start for `reason`, a failure of check C10, and fails.
fn boot_checks_unstarted(runtime: &Runtime<'_>, reason: impl Display) -> CommandError {
    let mut checks = Checks::empty(Phase::Boot);
    checks.fail(
        runtime,
        CheckId::C10,
        format!("cannot start the boot checks: {reason}"),
    );
    CommandError::Operation
}

/// Runs explicit capture or restore conformance checks.
fn cmd_check(
    runtime: &Runtime<'_>,
    arguments: &[&[u8]],
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    const LINE: &[u8] = b"usage: nvx-time check --phase capture|restore [--new-cpus LIST]\n";
    let start = clock_ns(sys::Clock::Monotonic);
    let cpu_start = cpu_time_ns();
    let mut phase = None;
    let mut new_cpus = CpuMask::EMPTY;
    let mut arguments = arguments.iter().copied();
    while let Some(argument) = arguments.next() {
        match (argument, arguments.next()) {
            (b"--phase", Some(b"capture")) => phase = Some(Phase::Capture),
            (b"--phase", Some(b"restore")) => phase = Some(Phase::Restore),
            (b"--new-cpus", Some(list)) => match CpuMask::parse_new(list) {
                Some(cpus) => new_cpus = cpus,
                None => return usage(err, LINE),
            },
            _ => return usage(err, LINE),
        }
    }
    let Some(phase) = phase else {
        return usage(err, LINE);
    };
    api::load_generation(runtime);
    let mut checks = match Checks::load(phase) {
        Ok(checks) => checks,
        Err(_) => {
            let mut checks = Checks::empty(phase);
            checks.fail(runtime, CheckId::C6, "cannot read the CPU sets");
            return Err(CommandError::Operation);
        }
    };
    if phase == Phase::Capture {
        checks::run_capture_checks(runtime, &mut checks);
    } else {
        checks::run_restore_checks(runtime, &mut checks, new_cpus);
    }
    let _ = checks::record_check(
        runtime,
        &checks,
        clock_ns(sys::Clock::Monotonic).wrapping_sub(start) / NSEC_PER_USEC,
        cpu_time_ns().wrapping_sub(cpu_start) / NSEC_PER_USEC,
        0,
        0,
    );
    if checks.failures == 0 {
        Ok(())
    } else {
        Err(CommandError::Operation)
    }
}

/// Keeps the silent/owner interfaces and makes folded generation output explicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparationOutput {
    /// Caller always proceeds to capture and needs no printed ownership token.
    Silent,
    /// Prints the original opaque token.
    Owner,
    /// Prints the generation first, then the owned preparation for the shell helper.
    OwnerAndGeneration,
}

/// Rejects generation-only output so a folded caller still receives its rollback owner.
fn preparation_output(arguments: &[&[u8]]) -> Option<PreparationOutput> {
    match arguments {
        [] => Some(PreparationOutput::Silent),
        [b"--owner-output"] => Some(PreparationOutput::Owner),
        [b"--owner-output", b"--generation-output"]
        | [b"--generation-output", b"--owner-output"] => {
            Some(PreparationOutput::OwnerAndGeneration)
        }
        _ => None,
    }
}

/// Reads optional generation output before saving/adopting suppression and running checks.
///
/// Nonfatal failed preparation cancels its owner before returning; a certain fatal status
/// precedes rollback, as on the original owner-output command.
fn cmd_pre_capture(
    abi: TimeAbi,
    arguments: &[&[u8]],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    cmd_pre_capture_with(
        abi,
        arguments,
        out,
        err,
        || abi.generation_id(),
        || abi.pre_capture(),
    )
}

/// Keeps generation publication observable before an injected preparation outcome.
fn cmd_pre_capture_with(
    abi: TimeAbi,
    arguments: &[&[u8]],
    out: &mut dyn Write,
    err: &mut dyn Write,
    generation: impl FnOnce() -> Result<GenerationId, TimeError>,
    prepare: impl FnOnce() -> api::PreparationResult,
) -> Result<(), CommandError> {
    let Some(output) = preparation_output(arguments) else {
        return usage(
            err,
            b"usage: nvx-time pre-capture [--owner-output [--generation-output]]\n",
        );
    };
    if output == PreparationOutput::OwnerAndGeneration {
        let id = generation().map_err(|error| time_failure(err, error))?;
        if writeln!(out, "generation={id}").is_err() {
            return Err(CommandError::Operation);
        }
    }
    match prepare() {
        Ok(token) => {
            let written = match output {
                PreparationOutput::Silent => Ok(()),
                PreparationOutput::Owner => writeln!(out, "{token}"),
                PreparationOutput::OwnerAndGeneration => writeln!(out, "owner={token}"),
            };
            if written.is_err() {
                cancel_preparation(abi, token, err)?;
                return Err(CommandError::Operation);
            }
            Ok(())
        }
        Err((error, token)) => {
            if let Some(status) = fatal_preparation_status(&error, abi.is_report_only()) {
                sys::power_off(status);
            }
            if let Some(token) = token {
                cancel_preparation(abi, token, err)?;
            }
            Err(pre_capture_failure(err, error))
        }
    }
}

/// Completes the shell's freeze by waiting on its already-open events descriptor.
fn cmd_wait_frozen(
    runtime: &Runtime<'_>,
    arguments: &[&[u8]],
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    let [b"--events-fd", descriptor] = arguments else {
        return usage(err, b"usage: nvx-time wait-frozen --events-fd FD\n");
    };
    if parse_decimal(descriptor).is_none_or(|number| number < 3 || number > i32::MAX as u64) {
        return usage(err, b"usage: nvx-time wait-frozen --events-fd FD\n");
    }
    let descriptor = sys::c_string(descriptor)
        .and_then(|text| sys::take_inherited_descriptor(&text))
        .map_err(|error| {
            report(
                err,
                &[
                    format!("nvx-time: cannot borrow freezer events: {}\n", error.desc())
                        .as_bytes(),
                ],
            );
            CommandError::Operation
        })?;
    if runtime.capture_trace.enabled {
        api::load_generation(runtime);
    }
    super::freezer::wait(&descriptor, |phase| runtime.trace(phase)).map_err(|error| {
        if error == sys::Errno::ETIMEDOUT {
            report(
                err,
                &[b"nvx-time: timed out freezing the workload cgroup\n"],
            );
        } else {
            report(
                err,
                &[format!(
                    "nvx-time: cannot observe frozen workload cgroup: {}\n",
                    error.desc()
                )
                .as_bytes()],
            );
        }
        CommandError::Operation
    })
}

/// A certain fatal exit precedes rollback, preserving its original status without a grace wait.
fn fatal_preparation_status(error: &PreCaptureError, report_only: bool) -> Option<u8> {
    if report_only {
        return None;
    }
    match error {
        PreCaptureError::BootChecks(TimeError::Violation(violation))
        | PreCaptureError::CaptureChecks(TimeError::Violation(violation)) => {
            Some(violation.status())
        }
        PreCaptureError::PortRelease(_) => Some(crate::protocol::status::TIME_REPAIR),
        _ => None,
    }
}

/// Completes failed command preparation before returning; failed rollback never resumes the VM.
fn cancel_preparation(
    abi: TimeAbi,
    token: PreparationToken,
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    finish_cancellation(abi.cancel_capture(token), err, true, |status| {
        sys::power_off(status)
    })
}

/// Uses a rollback violation's own status on both CLI paths. Automatic preparation cleanup
/// terminates on operational failure too; explicit cancellation returns that failure normally.
fn finish_cancellation(
    result: Result<(), api::CancellationError>,
    err: &mut dyn Write,
    terminate_on_operation: bool,
    end: impl FnOnce(u8) -> CommandError,
) -> Result<(), CommandError> {
    match result {
        Ok(()) => Ok(()),
        Err(api::CancellationError::Violation(violation)) => Err(end(violation.status())),
        Err(api::CancellationError::Operation(detail)) => {
            report(err, &[b"nvx-time: ", &detail, b"\n"]);
            Err(if terminate_on_operation {
                end(crate::protocol::status::TIME_REPAIR)
            } else {
                CommandError::Operation
            })
        }
    }
}

/// Reports why the preparation of a capture failed, such as `nvx-time: cannot suppress the stall
/// detectors: a capture is already pending`, and fails. A violation's event is its only report,
/// and `run` reports a permission that the thread may still hold once, when the command ends.
fn pre_capture_failure(err: &mut dyn Write, error: PreCaptureError) -> CommandError {
    let reason = match error {
        PreCaptureError::BootChecks(_)
        | PreCaptureError::CaptureChecks(_)
        | PreCaptureError::PortRelease(_) => {
            return CommandError::Operation;
        }
        PreCaptureError::Pending => "a capture is already pending",
        PreCaptureError::Suppression(error) | PreCaptureError::Unrestored(error) => error.desc(),
    };
    report(
        err,
        &[
            b"nvx-time: cannot suppress the stall detectors: ",
            reason.as_bytes(),
            b"\n",
        ],
    );
    CommandError::Operation
}

/// Cancels capture by restoring saved stall-detector settings.
fn cmd_cancel_capture(
    abi: TimeAbi,
    arguments: &[&[u8]],
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    let [b"--owner", token] = arguments else {
        return usage(err, b"usage: nvx-time cancel-capture --owner TOKEN\n");
    };
    let Some(token) = PreparationToken::parse(token) else {
        return usage(err, b"usage: nvx-time cancel-capture --owner TOKEN\n");
    };
    finish_cancellation(abi.cancel_capture(token), err, false, |status| {
        sys::exit_immediately(status)
    })
}

/// Parses a capture request, 0 or 1, as plain decimal.
fn parse_capture_request(text: &[u8]) -> Option<u8> {
    parse_decimal(text)
        .filter(|request| CAPTURE_REQUESTS.contains(request))
        .map(|request| request as u8)
}

/// Reads the request of `capture 0|1 GENERATION_ID ENTROPY_FILE [--finish]`, in the file mode,
/// in which the restore's entropy goes to `ENTROPY_FILE`, or returns `None` for an invalid
/// command line.
fn capture_request(arguments: &[&[u8]]) -> Option<CaptureRequest> {
    let (request, previous_id, entropy_path, options) = match arguments {
        [request, id, path, options @ ..] => (request, id, path, options),
        _ => return None,
    };
    let mut finish = false;
    let mut owner = None;
    let mut options = options.iter().copied();
    while let Some(option) = options.next() {
        match option {
            b"--finish" if !finish => finish = true,
            b"--owner" if owner.is_none() => {
                owner = Some(PreparationToken::parse(options.next()?)?)
            }
            _ => return None,
        }
    }
    let scratch = match parse_capture_request(request)? {
        0 => ScratchPolicy::Fresh,
        _ => ScratchPolicy::Paired,
    };
    let previous_id = parse_hex::<GENERATION_ID_SIZE>(previous_id)?;
    if entropy_path.contains(&0) {
        return None;
    }
    let request = CaptureRequest::new(
        scratch,
        GenerationId::from_bytes(previous_id),
        PathBuf::from(OsStr::from_bytes(entropy_path)),
    );
    let request = if finish { request.finish() } else { request };
    Some(match owner {
        Some(owner) => request.prepared(owner),
        None => request,
    })
}

/// Requests a capture, and repairs a restore, which it prints: `0` when the VM continued, or
/// `1` or `2`, for a restore that it left unfinished or finished, then the restore packet's
/// flags, online VP count, range count, and new generation ID, the DNS server of its network
/// settings, or `-` for none, `1` if they ask the guest to announce its listeners, or else `0`,
/// and each range's start and length.
fn cmd_capture(
    abi: TimeAbi,
    arguments: &[&[u8]],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    const LINE: &[u8] =
        b"usage: nvx-time capture 0|1 GENERATION_ID ENTROPY_FILE [--finish] [--owner TOKEN]\n";
    let Some(request) = capture_request(arguments) else {
        return usage(err, LINE);
    };
    let restore = match abi.capture(request) {
        Ok(CaptureOutcome::Continued) => {
            let _ = out.write_all(b"0\n");
            return Ok(());
        }
        Ok(CaptureOutcome::Restored(restore)) => restore,
        Err(error) => return Err(time_failure(err, error)),
    };
    let network = restore.network();
    let dns_server = network
        .and_then(|network| network.dns_server())
        .map_or_else(|| "-".to_owned(), |server| server.to_string());
    let mut line = format!(
        "{} {} {} {} {} {} {}",
        if restore.finished() { 2 } else { 1 },
        restore.flags(),
        restore.online_vp_count(),
        restore.memory_ranges().len(),
        restore.generation_id(),
        dns_server,
        u8::from(network.is_some_and(|network| network.announces_listeners())),
    );
    for range in restore.memory_ranges() {
        let _ = write!(line, " {} {}", range.start(), range.length());
    }
    line.push('\n');
    let _ = out.write_all(line.as_bytes());
    Ok(())
}

/// Records new CPUs, acknowledges the restore when asked, and hands repair step 7 to the daemon
/// or runs it.
fn cmd_restore_finish(
    abi: TimeAbi,
    arguments: &[&[u8]],
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    const LINE: &[u8] = b"usage: nvx-time restore-finish [--ack] [--new-cpus LIST]\n";
    let mut request = RestoreFinish::new();
    let mut arguments = arguments.iter().copied();
    while let Some(argument) = arguments.next() {
        match argument {
            b"--ack" => request = request.acknowledge(),
            b"--new-cpus" => match arguments.next().and_then(CpuMask::parse_new) {
                Some(cpus) => request = request.new_cpus(CpuSet::from(cpus)),
                None => return usage(err, LINE),
            },
            _ => return usage(err, LINE),
        }
    }
    abi.restore_finish(request)
        .map_err(|error| time_failure(err, error))
}

/// Prints persisted status after waiting for pending checks.
fn cmd_status(runtime: &Runtime<'_>, out: &mut dyn Write) -> Result<(), CommandError> {
    let (state, completed) = checks::wait_for_checks(false);
    let _ = out.write_all(state.status_markers(runtime.report_only()).as_bytes());
    if completed && state.checks_ok() {
        Ok(())
    } else {
        Err(CommandError::Operation)
    }
}

/// Prints one raw host time sample, its pairing with the guest's clocks, and the frequency
/// correction that its host clock correction asks for.
fn cmd_sample(
    runtime: &Runtime<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    let rates = system::clock_rates(runtime).map_err(|error| {
        report(err, &[format!("nvx-time: {error}\n").as_bytes()]);
        CommandError::Operation
    })?;
    let taken = {
        let ports = runtime
            .open_ports()
            .map_err(|error| port_failure(err, error))?;
        let status = ports.read_u8(Port::PortbStatus);
        if status & PORTB_TIME_WINDOW == 0 {
            report(
                err,
                &[
                    format!("nvx-time: portb status 0x{status:02x} has no time window\n")
                        .as_bytes(),
                ],
            );
            return Err(CommandError::Operation);
        }
        let _lock = system::lock_portb().map_err(|error| {
            report(
                err,
                &[b"nvx-time: ", &system::portb_lock_failure(error), b"\n"],
            );
            CommandError::Operation
        })?;
        system::take_sample(&ports, runtime.ops)
    };
    let (sample, reads) = taken.map_err(|error| {
        report(err, &[format!("nvx-time: {error}\n").as_bytes()]);
        CommandError::Operation
    })?;
    let host = &sample.host;
    let bound = |bound: Option<u32>| bound.map_or_else(|| "unknown".to_owned(), |b| b.to_string());
    let mut line = format!(
        "flags=0x{:02x} generation={} status={} utc_ns={} tsc={} pairing_ns={} disruption={} \
         correction={} correction_bound={} max_error_us={} before={} after={} realtime_ns={}",
        sample.flags,
        sample.generation,
        host.status,
        sample.utc_ns,
        sample.tsc,
        sample.pairing_ns,
        host.disruption,
        host.correction,
        bound(host.correction_bound),
        bound(host.max_error_us),
        reads.before,
        reads.after,
        reads.realtime_ns
    );
    let pairing = decoders::pair_sample(&sample, &reads, rates);
    if let Ok((theta, epsilon)) = pairing {
        let (frequency, limited) = decoders::guest_frequency(host.correction, rates.tsc_hz);
        let _ = write!(
            line,
            " theta_ns={theta} epsilon_ns={epsilon} frequency={frequency} frequency_limited={}",
            u8::from(limited)
        );
    }
    line.push('\n');
    let _ = out.write_all(line.as_bytes());
    pairing.map(drop).map_err(|error| {
        report(err, &[format!("nvx-time: {error}\n").as_bytes()]);
        CommandError::Operation
    })
}

/// Reads and prints the VM generation ID.
fn cmd_generation_id(
    abi: TimeAbi,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    let id = abi
        .generation_id()
        .map_err(|error| time_failure(err, error))?;
    let _ = out.write_all(format!("{id}\n").as_bytes());
    Ok(())
}

/// Dispatches a production `nvx-time` command.
///
/// A command takes the port permission only for each of its port transactions. When the kernel
/// refused to revoke it, the thread starts nothing more, and the command fails once its work
/// ended, because the thread may still hold some of the permission.
pub(super) fn run(
    arguments: &[&[u8]],
    report_only: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CommandError> {
    let abi = if report_only {
        TimeAbi::report_only()
    } else {
        TimeAbi::new()
    };
    let runtime = abi.runtime();
    sys::reset_child_signal();
    let Some((&command, rest)) = arguments.split_first() else {
        return usage(err, USAGE);
    };
    super::capture_trace::command("runtime", command);
    let result = match (command, rest) {
        (b"boot", []) => cmd_boot(abi, &runtime, err),
        (b"check", arguments) => cmd_check(&runtime, arguments, err),
        (b"pre-capture", arguments) => cmd_pre_capture(abi, arguments, out, err),
        (b"wait-frozen", arguments) => cmd_wait_frozen(&runtime, arguments, err),
        (b"capture", arguments) => cmd_capture(abi, arguments, out, err),
        (b"cancel-capture", arguments) => cmd_cancel_capture(abi, arguments, err),
        (b"restore-finish", arguments) => cmd_restore_finish(abi, arguments, err),
        (b"status", []) => cmd_status(&runtime, out),
        (b"sample", []) => cmd_sample(&runtime, out, err),
        (b"generation-id", []) => cmd_generation_id(abi, out, err),
        (b"exhaustive", []) => checks::exhaustive(&runtime, out),
        _ => usage(err, USAGE),
    };
    let outcome = match sys::check_released() {
        Ok(()) => {
            super::capture_trace::command("exit", command);
            result
        }
        Err(error) => Err(port_failure(err, error)),
    };
    super::capture_trace::finish(err);
    outcome
}

#[cfg(test)]
mod tests;
