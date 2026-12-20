//! Explicit caller-owned blockless launches; ordinary cold and clone paths stay unchanged.

use super::*;
use crate::host::snapshot::{BlocklessCaptureContext, BlocklessSnapshot};

/// Prepares an explicitly eligible blockless capture with its launch-bound finishing context.
///
/// The creator attests the TAP's single queue, VNET_HDR and NO_PI, as for [`Prepared::attach_tap`].
/// The optional descriptor is owned and inherited once. An attached read-only aggregate gets
/// the reviewed `--microvm-mount-retire-on-capture` opt-in; plain cold launches never do.
/// Capture still refuses a share in use: the guest's existing Workload/Ram ResumeMachine
/// operation reports rollback-safe refusal, not committed output. No capture or guest mutation
/// occurs during preparation. The caller drains its console and freezes its workload before capture.
pub fn create_blockless_capture(
    runtime: &Runtime,
    config: &VmConfig,
    dir: &VmDir,
    tap: Option<(network::TapConfig, InheritedHandle)>,
) -> Result<(Prepared, BlocklessCaptureContext)> {
    crate::host::snapshot::blockless::check_runtime(&runtime.identity)?;
    let context =
        BlocklessCaptureContext::at_launch(config, runtime, tap.as_ref().map(|tap| tap.0))?;
    let destination = dir.path().join(WORKLOAD_CAPTURE_DIR);
    unused_output(&destination)?;
    unused_output(&dir.path().join(WORKLOAD_OUTPUT_DIR))?;
    let mut prepared = create(runtime, config, None, dir)?;
    let checked = (|| {
        if let Some((config, descriptor)) = tap {
            prepared.attach_tap(config, descriptor)?;
        }
        prepared.arguments.extend([
            "--snapshot-destination".into(),
            destination.into_os_string(),
        ]);
        if context.retires_carrier() {
            prepared
                .arguments
                .push("--microvm-mount-retire-on-capture".into());
        }
        check_argument_nuls(&prepared.arguments)?;
        fit_process_command_line(prepared.program.as_os_str(), &prepared.arguments, 0)?;
        Ok(())
    })();
    if let Err(error) = checked {
        let log = prepared.outputs.log.clone();
        drop(prepared);
        return Err(remove_created_file(error, "the created VM log", &log));
    }
    Ok((prepared, context))
}

/// Prepares the same flat continuation with fresh caller-owned endpoints, capability and TAP.
///
/// Requires no Boot, managed network or filesystem of any kind; a retired slot is never rebound.
/// The runtime must match the finish identity and the single reviewed executable publication.
/// The TAP presence/MAC and time window are checked before taking any descriptor or creating
/// output. No kernel/initramfs, host share, activation record or cold fallback is supplied.
///
/// OpenVMM runs trusted repair/control guest code; the caller's guest freezer keeps the workload
/// held. The returned preparation sends no Start or THAW. After spawn the caller observes its
/// restore-ready event and opens a fresh [`Launched::connect`] session, letting the existing guest
/// ResumeMachine API repair time/entropy and discard stale streams before the caller releases it.
/// This is not a reusable clone authorization: the caller owns its exclusive continuation claim.
pub fn create_blockless_restore(
    runtime: &Runtime,
    config: &VmConfig,
    snapshot: &BlocklessSnapshot,
    dir: &VmDir,
    tap: Option<(network::TapConfig, InheritedHandle)>,
) -> Result<Prepared> {
    crate::host::snapshot::blockless::check_runtime(&runtime.identity)?;
    if &runtime.identity != snapshot.identity().runtime() {
        return Err(Error::unsupported(
            "blockless restore runtime identity differs",
        ));
    }
    snapshot.manifest().accepts(config, runtime)?;
    if tap.as_ref().map(|tap| tap.0) != snapshot.manifest().tap() {
        return Err(Error::unsupported(
            "blockless restore requires its captured TAP presence and MAC",
        ));
    }
    let eligibility = snapshot.manifest().time().eligibility(&HostTime::now()?);
    if !eligibility.is_eligible() {
        return Err(Error::unsupported(format!(
            "blockless restore: {eligibility}"
        )));
    }
    VmDir::open(dir.path())?;
    check_sockets(dir.path(), true, true)?;
    let canonical = filesystem::canonicalize(dir.path())
        .map_err(|error| io_error("resolve", dir.path(), error))?;
    check_sockets(&canonical, true, true)?;
    let program =
        absolute(&runtime.openvmm).map_err(|error| io_error("resolve", &runtime.openvmm, error))?;
    let outputs = dir.outputs(true)?;
    for path in [
        &outputs.log,
        &outputs.outcome,
        Path::new(&outputs.endpoint),
        Path::new(
            outputs
                .console
                .as_deref()
                .ok_or_else(|| Error::unsupported("restore requires a console"))?,
        ),
    ] {
        unused_output(path)?;
    }
    let endpoint = dir.restore_ready_endpoint()?;
    unused_output(Path::new(&endpoint))?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, platform::PRIVATE_FILE_MODE);
    let log = options
        .open(&outputs.log)
        .map_err(|error| io_error("create", &outputs.log, error))?;
    let checked = (|| {
        secure_new_file(&log, "the new VM log")?;
        let ready = ReadyListener::bind(dir)?;
        let console =
            config.console_backend(runtime, &outputs.endpoint, outputs.console.as_deref())?;
        let mut arguments = config.workload_restore_device_arguments(None)?;
        arguments.extend([
            "--single-process".into(),
            "--hypervisor".into(),
            runtime.hypervisor.as_str().into(),
            "--restore-snapshot".into(),
            snapshot.dir.clone().into_os_string(),
            "--restore-ready-path".into(),
            ready.endpoint().into(),
        ]);
        arguments.extend(console_arguments(
            &console,
            &outputs.endpoint,
            &outputs.outcome,
        ));
        arguments.extend(runtime_arguments(runtime)?);
        let mut inherit = Vec::new();
        if let Some((config, handle)) = tap {
            let descriptor = Prepared::checked_tap_descriptor(&handle)?;
            arguments.extend(network::tap_arguments(descriptor, config).map(OsString::from));
            inherit.push(handle);
        }
        check_argument_nuls(&arguments)?;
        fit_process_command_line(program.as_os_str(), &arguments, 0)?;
        Ok((
            ready,
            arguments,
            inherit,
            Capability(generate_capability()?),
        ))
    })();
    match checked {
        Ok((ready, arguments, inherit, capability)) => Ok(Prepared {
            program,
            dir: dir.clone(),
            working_dir: vmm_working_dir(dir.path())?,
            windows_breakaway: false,
            foreground: false,
            capability,
            outputs,
            log,
            arguments,
            configuration: config.clone(),
            nic: None,
            tap: snapshot.manifest().tap(),
            inherit,
            capture_context: None,
            ready: Some(ready),
            restored_tier: None,
            #[cfg(feature = "cli")]
            instance_transaction: None,
        }),
        Err(error) => {
            drop(log);
            let error = remove_created_file(error, "the created VM log", &outputs.log);
            Err(remove_created_file(
                error,
                "the created restore-ready listener",
                Path::new(&endpoint),
            ))
        }
    }
}

#[cfg(test)]
mod tests;
