//! A fake of the privileged operations, and checks of the runtime over it.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::*;
use crate::guest::sys::tests::PortBackend;
use crate::guest::sys::x86::msr;
use crate::guest::time::NSEC_PER_MSEC;
use crate::guest::time::events::CheckId;
use crate::guest::time::state::HostClockStatus;

/// Runs timekeeping assertions alone, with real locks and state on a private `/run`.
pub(crate) fn isolated_time_test(test: &str, check: fn()) {
    use std::io::Write;

    if std::env::var_os("NVX_TIME_POLL_TEST_CHILD").is_some() {
        let _run = sys::tests::TmpfsMount::mount(c"nvx-test", c"/run", c"mode=0755").unwrap();
        make_runtime_directories();
        check();
        writeln!(std::io::stderr(), "NVX_TIME_POLL_ASSERTIONS_EXERCISED").unwrap();
        return;
    }
    let mut diagnostics = String::new();
    for privileged in [false, true] {
        let route = if privileged { "sudo" } else { "userns" };
        let mut command = std::process::Command::new(if privileged { "sudo" } else { "unshare" });
        if privileged {
            // sudo resets the environment; keep the child marker and coverage output path.
            command.args([
                "-n",
                "--preserve-env=NVX_TIME_POLL_TEST_CHILD,TMPDIR,TEMP,TMP,LLVM_PROFILE_FILE",
                "/usr/bin/unshare",
            ]);
        } else {
            command.args(["--user", "--map-root-user"]);
        }
        let output = command
            .args(["--mount", "--propagation", "private"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("NVX_TIME_POLL_TEST_CHILD", "1")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("{diagnostics}\n{route} helper: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        diagnostics.push_str(&format!("{route}: {}\n{stdout}\n{stderr}\n", output.status));
        if output.status.success() {
            assert!(
                stdout.contains("test result: ok. 1 passed")
                    && stderr.contains("NVX_TIME_POLL_ASSERTIONS_EXERCISED"),
                "{diagnostics}"
            );
            std::io::stderr().write_all(diagnostics.as_bytes()).unwrap();
            return;
        }
        assert!(
            !privileged
                && output.status.code() == Some(1)
                && stderr.contains("unshare:")
                && (stderr.contains("Operation not permitted")
                    || stderr.contains("Permission denied")),
            "{diagnostics}"
        );
    }
    unreachable!("both namespace setup failures must fail the test");
}

impl Runtime<'_> {
    /// Reads the strict violation without consuming the production finalizer's input.
    pub(crate) fn peek_violation(&self) -> Option<Violation> {
        self.violation.lock().unwrap().clone()
    }
}

/// One scripted register write: its register, value, and result.
type MsrWriteResult = (u32, u64, Result<(), Errno>);

/// A fake power-off's intentional unwind, distinct from a failed assertion.
#[derive(Debug)]
pub(crate) struct FakePowerOff {
    pub(crate) monotonic_ns: i64,
}

/// Privileged operations that record their requests and replay canned port input.
pub(crate) struct FakeOps {
    /// Processor-information results by leaf and subleaf; unconfigured reads fail the test.
    pub(crate) cpuid: BTreeMap<(u32, u32), x86::CpuidResult>,
    /// Kernel-file contents or read errors; unconfigured reads fail the test.
    pub(crate) files: BTreeMap<CString, Result<Vec<u8>, Errno>>,
    /// Successive reads used when a kernel file changes during a check.
    pub(crate) file_sequence: Mutex<VecDeque<Result<Vec<u8>, Errno>>>,
    /// Parsed kernel integers and errors, keyed by path.
    pub(crate) numbers: BTreeMap<CString, Result<i64, Errno>>,
    /// Explicit existence results for kernel paths.
    pub(crate) paths: BTreeMap<CString, bool>,
    /// Per-register results; any other register's read faults.
    pub(crate) msrs: BTreeMap<u32, Result<u64, Errno>>,
    /// Error returned when opening a processor's MSR device.
    pub(crate) msr_open_error: Option<Errno>,
    /// Processor indices whose MSR devices were opened, in order.
    pub(crate) msr_cpus: Mutex<Vec<usize>>,
    /// MSR reads, in order.
    pub(crate) msr_reads: Mutex<Vec<u32>>,
    /// Scripted register reads, checked in order before the per-register responses.
    pub(crate) msr_read_sequence: Mutex<VecDeque<(u32, Result<u64, Errno>)>>,
    /// Scripted register writes and their results.
    pub(crate) msr_write_sequence: Mutex<VecDeque<MsrWriteResult>>,
    /// Register writes, in order.
    pub(crate) msr_writes: Mutex<Vec<(u32, u64)>>,
    /// The error with which the kernel refuses to grant the port permission, if any.
    pub(crate) grant_error: Option<Errno>,
    /// Per-range grant results used before falling back to `grant_error`.
    pub(crate) grant_errors: Mutex<VecDeque<Option<Errno>>>,
    /// The error with which the kernel refuses to revoke the port permission, if any.
    pub(crate) revoke_error: Option<Errno>,
    /// Per-range revocation results used before falling back to `revoke_error`.
    pub(crate) revoke_errors: Mutex<VecDeque<Option<Errno>>>,
    /// Changes of the port permission, as `(first, count, enable)`, in order.
    pub(crate) permissions: Mutex<Vec<(u16, u16, bool)>>,
    /// Values that successive port reads return.
    pub(crate) input: Mutex<VecDeque<u32>>,
    /// Port writes, in order.
    pub(crate) output: Mutex<Vec<(Port, u8)>>,
    /// Clock adjustments, in order.
    pub(crate) adjustments: Mutex<Vec<ClockAdjustment>>,
    /// The discipline that every adjustment reports, as the kernel reports it after one.
    pub(crate) discipline: Mutex<ClockDiscipline>,
    /// The error with which the kernel refuses every adjustment but a query, if any.
    pub(crate) adjust_error: Option<Errno>,
    /// The last power-off status, or zero.
    pub(crate) power: AtomicUsize,
    /// Whether a power-off ends a nonreturning caller through an intentional unwind.
    pub(crate) power_off_panics: bool,
    /// Kernel log records, in order.
    pub(crate) kernel_log: Mutex<Vec<u8>>,
    /// Console output, in order.
    pub(crate) console: Mutex<Vec<u8>>,
    /// A test-owned console path that exercises the production output instead.
    console_device: Option<CString>,
    /// Caller deadlines passed to kernel-log and console output, respectively.
    diagnostic_deadlines: Mutex<Vec<(bool, Option<Instant>)>>,
    /// The next read of reference time, which each read advances by
    /// [`FakeOps::REFERENCE_STEP`].
    pub(crate) reference: AtomicU64,
    /// Why every read of reference time fails, if it does.
    pub(crate) reference_error: Option<ReferenceError>,
    /// What every read of the realtime clock returns.
    pub(crate) realtime_ns: i64,
    /// The downtimes that the fake's sleep injection took, with their generation IDs, in order.
    pub(crate) injections: Mutex<Vec<(GenerationId, u64)>>,
    /// The error with which the sleep injection refuses every injection, if any.
    pub(crate) injection_error: Option<Errno>,
}

impl FakeOps {
    /// The fake's first read of reference time, in 100 ns ticks.
    pub(crate) const REFERENCE_START: u64 = 10_000;
    /// The ticks by which each read of reference time advances the next: 200 ns.
    pub(crate) const REFERENCE_STEP: u64 = 2;
    /// The fake's realtime clock.
    pub(crate) const REALTIME_NS: i64 = 1_790_841_600_000_000_000;

    /// Returns a fake whose port reads return `input`.
    pub(crate) fn new(input: impl IntoIterator<Item = u32>) -> Self {
        Self {
            cpuid: BTreeMap::new(),
            files: BTreeMap::new(),
            file_sequence: Mutex::new(VecDeque::new()),
            numbers: BTreeMap::new(),
            paths: BTreeMap::new(),
            msrs: BTreeMap::new(),
            msr_open_error: None,
            msr_cpus: Mutex::new(Vec::new()),
            msr_reads: Mutex::new(Vec::new()),
            msr_read_sequence: Mutex::new(VecDeque::new()),
            msr_write_sequence: Mutex::new(VecDeque::new()),
            msr_writes: Mutex::new(Vec::new()),
            grant_error: None,
            grant_errors: Mutex::new(VecDeque::new()),
            revoke_error: None,
            revoke_errors: Mutex::new(VecDeque::new()),
            permissions: Mutex::new(Vec::new()),
            input: Mutex::new(input.into_iter().collect()),
            output: Mutex::new(Vec::new()),
            adjustments: Mutex::new(Vec::new()),
            discipline: Mutex::new(ClockDiscipline::default()),
            adjust_error: None,
            power: AtomicUsize::new(0),
            power_off_panics: false,
            kernel_log: Mutex::new(Vec::new()),
            console: Mutex::new(Vec::new()),
            console_device: None,
            diagnostic_deadlines: Mutex::new(Vec::new()),
            reference: AtomicU64::new(Self::REFERENCE_START),
            reference_error: None,
            realtime_ns: Self::REALTIME_NS,
            injections: Mutex::new(Vec::new()),
            injection_error: None,
        }
    }

    /// Returns the number of transactions that took the port permission, each of which
    /// grants two ranges.
    pub(crate) fn transactions(&self) -> usize {
        let permissions = self.permissions.lock().unwrap();
        permissions.iter().filter(|(.., enable)| *enable).count() / 2
    }
}

/// Returns the port input of a time sample of `generation` whose reference time is
/// `reference_time` and whose host UTC is `utc_ns`, paired within `pairing_ns`, and which
/// publishes `host`: the window's four-byte reads.
pub(crate) fn sample_input(
    generation: u32,
    utc_ns: u64,
    reference_time: u64,
    pairing_ns: u32,
    host: HostClock,
) -> Vec<u32> {
    let unknown = |bound: Option<u32>| bound.unwrap_or(u32::MAX);
    let mut sample = [0_u8; SAMPLE_SIZE];
    sample[..4].copy_from_slice(&[1, 0, host_status_byte(host.status), 0]);
    sample[4..8].copy_from_slice(&generation.to_le_bytes());
    sample[8..16].copy_from_slice(&utc_ns.to_le_bytes());
    sample[16..24].copy_from_slice(&reference_time.to_le_bytes());
    sample[24..28].copy_from_slice(&pairing_ns.to_le_bytes());
    sample[28..32].copy_from_slice(&host.disruption.to_le_bytes());
    sample[32..40].copy_from_slice(&host.correction.to_le_bytes());
    sample[40..44].copy_from_slice(&unknown(host.correction_bound).to_le_bytes());
    sample[44..48].copy_from_slice(&unknown(host.max_error_us).to_le_bytes());
    sample
        .chunks(size_of::<u32>())
        .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
        .collect()
}

/// Returns the byte that encodes `status` in a time sample.
fn host_status_byte(status: HostClockStatus) -> u8 {
    match status {
        HostClockStatus::Unknown => 0,
        HostClockStatus::Synchronized => 1,
        HostClockStatus::FreeRunning => 2,
        HostClockStatus::Unreliable => 3,
    }
}

/// Returns reference time midway between the fake's reads around the selector write of the
/// `index`th time sample that it latches, counting from zero: each sample reads reference time
/// three times.
pub(crate) fn sample_reference(index: u64) -> u64 {
    FakeOps::REFERENCE_START + 3 * index * FakeOps::REFERENCE_STEP + FakeOps::REFERENCE_STEP / 2
}

impl PortBackend for FakeOps {
    fn set_permission(&self, first: u16, count: u16, enable: bool) -> Result<(), Errno> {
        self.permissions
            .lock()
            .unwrap()
            .push((first, count, enable));
        let error = if enable {
            self.grant_errors
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(self.grant_error)
        } else {
            self.revoke_errors
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(self.revoke_error)
        };
        error.map_or(Ok(()), Err)
    }

    fn read_u8(&self, _: Port) -> u8 {
        self.input.lock().unwrap().pop_front().unwrap_or_default() as u8
    }

    fn read_u32(&self, _: Port) -> u32 {
        self.input.lock().unwrap().pop_front().unwrap_or_default()
    }

    fn write_u8(&self, port: Port, value: u8) {
        self.output.lock().unwrap().push((port, value));
    }
}

impl PrivilegedOps for FakeOps {
    fn read_file(&self, path: &CStr) -> Result<Vec<u8>, Errno> {
        if let Some(result) = self.file_sequence.lock().unwrap().pop_front() {
            assert_eq!(path, kernel::TIMER_LIST);
            return result;
        }
        self.files
            .get(path)
            .unwrap_or_else(|| panic!("unexpected kernel-file read: {path:?}"))
            .clone()
    }

    fn read_number(&self, path: &CStr) -> Result<i64, Errno> {
        *self
            .numbers
            .get(path)
            .unwrap_or_else(|| panic!("unexpected kernel-number read: {path:?}"))
    }

    fn path_exists(&self, path: &CStr) -> bool {
        *self
            .paths
            .get(path)
            .unwrap_or_else(|| panic!("unexpected kernel-path lookup: {path:?}"))
    }

    fn cpuid(&self, leaf: u32, subleaf: u32) -> x86::CpuidResult {
        *self
            .cpuid
            .get(&(leaf, subleaf))
            .unwrap_or_else(|| panic!("unexpected CPUID read: leaf {leaf:#x}, subleaf {subleaf}"))
    }

    fn read_reference(&self) -> Result<u64, ReferenceError> {
        match self.reference_error {
            Some(error) => Err(error),
            None => Ok(self
                .reference
                .fetch_add(Self::REFERENCE_STEP, Ordering::Relaxed)),
        }
    }

    fn realtime_ns(&self) -> i64 {
        self.realtime_ns
    }

    fn open_ports(&self) -> Result<PortAccess<'_>, PortError> {
        PortAccess::with_backend(self)
    }

    fn open_msr(&self, cpu: usize, _: MsrAccess) -> Result<MsrDescriptor, Errno> {
        self.msr_cpus.lock().unwrap().push(cpu);
        match self.msr_open_error {
            Some(error) => Err(error),
            None => Ok(MsrDescriptor::Fake),
        }
    }

    fn read_msr(&self, _: &MsrDescriptor, register: u32) -> Result<u64, Errno> {
        self.msr_reads.lock().unwrap().push(register);
        if let Some((expected, result)) = self.msr_read_sequence.lock().unwrap().pop_front() {
            assert_eq!(register, expected);
            return result;
        }
        self.msrs.get(&register).copied().unwrap_or(Err(Errno::EIO))
    }

    fn write_msr(&self, _: &MsrDescriptor, register: u32, value: u64) -> Result<(), Errno> {
        self.msr_writes.lock().unwrap().push((register, value));
        match self.msr_write_sequence.lock().unwrap().pop_front() {
            Some((expected, written, result)) => {
                assert_eq!((register, value), (expected, written));
                result
            }
            None => Err(Errno::EIO),
        }
    }

    fn adjust_clock(&self, adjustment: ClockAdjustment) -> Result<ClockDiscipline, Errno> {
        self.adjustments.lock().unwrap().push(adjustment);
        match self.adjust_error {
            Some(error) if adjustment != ClockAdjustment::Query => Err(error),
            _ => Ok(*self.discipline.lock().unwrap()),
        }
    }

    fn inject_downtime(&self, generation_id: GenerationId, downtime_ns: u64) -> Result<(), Errno> {
        if let Some(error) = self.injection_error {
            return Err(error);
        }
        self.injections
            .lock()
            .unwrap()
            .push((generation_id, downtime_ns));
        Ok(())
    }

    fn power_off(&self, status: PowerOffStatus) {
        self.power
            .store(usize::from(status.code()), Ordering::Relaxed);
        if self.power_off_panics {
            std::panic::panic_any(FakePowerOff {
                monotonic_ns: clock_ns(sys::Clock::Monotonic),
            });
        }
    }

    fn write_kernel_log(&self, record: &[u8], deadline: Option<Instant>) {
        self.diagnostic_deadlines
            .lock()
            .unwrap()
            .push((true, deadline));
        self.kernel_log.lock().unwrap().extend_from_slice(record);
    }

    fn write_console(&self, separator: &[u8], line: &[u8], deadline: Option<Instant>) {
        self.diagnostic_deadlines
            .lock()
            .unwrap()
            .push((false, deadline));
        if let Some(path) = &self.console_device {
            write_console_at(path, separator, line, deadline);
            return;
        }
        let mut console = self.console.lock().unwrap();
        console.extend_from_slice(separator);
        console.extend_from_slice(line);
    }
}

#[test]
fn port_reader_uses_one_four_byte_read_per_chunk() {
    let ops = FakeOps::new([0x0403_0201, 0x0807_0605]);
    let ports = ops.open_ports().unwrap();
    let mut bytes = [0; 7];
    portb_read(&ports, Port::PortbData, &mut bytes);
    ports.release().unwrap();
    assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7]);
    assert!(ops.input.lock().unwrap().is_empty());
}

#[test]
fn packet_without_ranges_costs_exactly_twenty_five_data_reads() {
    let ops = FakeOps::new(0..25);
    let ports = ops.open_ports().unwrap();
    let mut header = [0; decoders::PACKET_HEADER_SIZE];
    let mut entropy = [0; decoders::PACKET_ENTROPY_SIZE];
    let mut dns_server = [0; decoders::PACKET_DNS_SIZE];
    portb_read(&ports, Port::PortbData, &mut header);
    portb_read(&ports, Port::PortbData, &mut entropy);
    portb_read(&ports, Port::PortbData, &mut dns_server);
    ports.release().unwrap();
    assert!(ops.input.lock().unwrap().is_empty());
    // A time sample costs twelve.
    let ops = FakeOps::new(0..12);
    let ports = ops.open_ports().unwrap();
    let mut sample = [0; SAMPLE_SIZE];
    portb_read(&ports, Port::PortbWindow, &mut sample);
    ports.release().unwrap();
    assert!(ops.input.lock().unwrap().is_empty());
}

#[test]
fn msr_errors_print_as_negative_errno_values() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false);
    let descriptor = MsrDescriptor::Fake;
    let read = runtime.ops.read_msr(&descriptor, msr::HV_GUEST_OS_ID);
    assert_eq!(msr_error(&read), -(Errno::EIO as i32));
    let written = runtime.ops.write_msr(&descriptor, msr::HV_GUEST_OS_ID, 0);
    assert_eq!(msr_error(&written), -(Errno::EIO as i32));
    assert_eq!(msr_error(&Ok::<u64, Errno>(1)), 0);
}

#[test]
fn a_refused_port_permission_reaches_the_sample_diagnostic() {
    let mut ops = FakeOps::new([]);
    ops.grant_error = Some(Errno::EPERM);
    let runtime = Runtime::new(&ops, false);
    let error = best_sample(&runtime, 3, NSEC_PER_MSEC, 0).unwrap_err();
    assert_eq!(error, SampleError::Ports(PortError::Grant(Errno::EPERM)));
    assert_eq!(
        error.to_string(),
        format!("ioperm: {}", Errno::EPERM.desc())
    );
    assert!(ops.output.lock().unwrap().is_empty());
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn a_sample_is_one_transaction_that_ends_before_it_returns() {
    let ops = FakeOps::new([0]);
    let runtime = Runtime::new(&ops, false);
    let error = best_sample(&runtime, 3, NSEC_PER_MSEC, 0).unwrap_err();
    assert_eq!(error, SampleError::NoTimeWindow(0));
    assert_eq!(
        *ops.permissions.lock().unwrap(),
        [
            (0xe9, 6, true),
            (0x604, 2, true),
            (0xe9, 6, false),
            (0x604, 2, false)
        ]
    );
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn a_failed_revocation_keeps_the_time_tools_from_starting_a_process() {
    let mut ops = FakeOps::new([u32::from(PORTB_TIME_WINDOW)]);
    ops.revoke_error = Some(Errno::ENOMEM);
    let runtime = Runtime::new(&ops, false);
    let error = best_sample(&runtime, 0, NSEC_PER_MSEC, 0).unwrap_err();
    assert_eq!(error, SampleError::Ports(PortError::Revoke(Errno::ENOMEM)));
    assert_eq!(
        error.to_string(),
        format!("ioperm revoke: {}", Errno::ENOMEM.desc())
    );
    // `fork_process` refuses before it forks: `fork` itself refuses with `EBUSY` in a
    // process with more than one thread, such as the test harness.
    let refused = fork_process().unwrap_err();
    assert_eq!(refused, SpawnError::Ports(PortError::Revoke(Errno::ENOMEM)));
    assert_eq!(refused.to_string(), error.to_string());
}

#[test]
fn each_event_writes_the_debug_console_in_a_transaction_of_its_own() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, true);
    runtime.repair_failure(ViolationCode::RepairChecks, b"one");
    runtime.repair_failure(ViolationCode::RepairChecks, b"two");
    assert_eq!(ops.transactions(), 2);
    assert_eq!(sys::check_released(), Ok(()));
    let console = ops.console.lock().unwrap().clone();
    let port: Vec<_> = console
        .iter()
        .map(|&byte| (Port::PortbData, byte))
        .collect();
    assert_eq!(*ops.output.lock().unwrap(), port);
}

#[test]
fn an_event_skips_the_debug_console_without_the_port_permission() {
    let mut ops = FakeOps::new([]);
    ops.grant_error = Some(Errno::EPERM);
    let runtime = Runtime::new(&ops, true);
    runtime.repair_failure(ViolationCode::RepairChecks, b"cannot restore");
    assert!(!ops.console.lock().unwrap().is_empty());
    assert!(!ops.kernel_log.lock().unwrap().is_empty());
    assert!(ops.output.lock().unwrap().is_empty());
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn an_event_logs_a_failed_revocation_after_its_debug_console_write() {
    let mut ops = FakeOps::new([]);
    ops.revoke_error = Some(Errno::ENOMEM);
    let runtime = Runtime::new(&ops, true);
    runtime.repair_failure(ViolationCode::RepairChecks, b"cannot restore");
    let line = ops.console.lock().unwrap().clone();
    let port: Vec<_> = line.iter().map(|&byte| (Port::PortbData, byte)).collect();
    assert_eq!(*ops.output.lock().unwrap(), port);
    let diagnostic = format!("nvx-time: ioperm revoke: {}\n", Errno::ENOMEM.desc());
    assert_eq!(
        *ops.kernel_log.lock().unwrap(),
        [
            KERNEL_LOG_PRIORITY,
            &line,
            DIAGNOSTIC_PRIORITY,
            diagnostic.as_bytes()
        ]
        .concat()
    );
    assert_eq!(sys::check_released(), Err(PortError::Revoke(Errno::ENOMEM)));
}

/// The host clock of the fake's samples: synchronized, 100 ppm fast, to 1 ppb, within 2 ms.
const HOST: HostClock = HostClock {
    status: HostClockStatus::Synchronized,
    disruption: 1,
    correction: 6_553_600,
    correction_bound: Some(66),
    max_error_us: Some(2_000),
};

/// Returns the port input of port B's status, with the time window, then of `samples`.
fn window_input(samples: impl IntoIterator<Item = Vec<u32>>) -> Vec<u32> {
    std::iter::once(u32::from(PORTB_TIME_WINDOW))
        .chain(samples.into_iter().flatten())
        .collect()
}

#[test]
fn a_sample_from_another_generation_is_a_generation_error() {
    let ops = FakeOps::new(window_input([sample_input(
        7,
        1,
        sample_reference(0),
        0,
        HOST,
    )]));
    let runtime = Runtime::new(&ops, false);
    let error = best_sample(&runtime, 1, NSEC_PER_MSEC, 6).unwrap_err();
    assert_eq!(
        error,
        SampleError::Generation {
            sample: 7,
            expected: 6
        }
    );
    assert_eq!(error.to_string(), "time sample generation 7, expected 6");
    assert_eq!(
        ops.output.lock().unwrap().as_slice(),
        [(Port::PortbStatus, SELECT_TIME_SAMPLE)]
    );
}

#[test]
fn a_sample_pairs_its_reference_time_with_the_realtime_clock() {
    // The sample's reference time is midway between the reads around the selector write, two
    // ticks, 200 ns, before the realtime read, between reads two ticks apart.
    let utc_ns = FakeOps::REALTIME_NS as u64 + 1_000;
    let ops = FakeOps::new(window_input([sample_input(
        0,
        utc_ns,
        sample_reference(0),
        400,
        HOST,
    )]));
    let runtime = Runtime::new(&ops, false);
    let (result, sample) = best_sample(&runtime, 3, SAMPLE_BOUND_NS, 0).unwrap();
    assert_eq!(result, SampleResult::Accepted);
    // The uncertainty adds the skew bound, a tick each for the half of the reads around the
    // realtime read and for their rounding down, and 1 ns of a slew over the 200 ns.
    assert_eq!(
        sample,
        BestSample {
            theta: 1_200,
            epsilon: 400 + 1_000 + 200 + 1,
            host: HOST,
            frequency: 6_553_600,
            limited: false,
            test_hooks: false,
        }
    );
    // One transaction latched one sample, after a query of the frequency.
    assert_eq!(ops.transactions(), 1);
    assert_eq!(
        ops.output.lock().unwrap().as_slice(),
        [(Port::PortbStatus, SELECT_TIME_SAMPLE)]
    );
    assert_eq!(
        ops.adjustments.lock().unwrap().as_slice(),
        [ClockAdjustment::Query]
    );
}

#[test]
fn a_sample_reports_whether_host_test_hooks_altered_it() {
    let utc_ns = FakeOps::REALTIME_NS as u64 + 1_000;
    let mut hooked = sample_input(0, utc_ns, sample_reference(0), 400, HOST);
    // The sample's first word holds its version, flags, status, and reserved bytes.
    hooked[0] |= u32::from_ne_bytes([0, 0x08, 0, 0]);
    let ops = FakeOps::new(window_input([hooked]));
    let runtime = Runtime::new(&ops, false);
    let (result, sample) = best_sample(&runtime, 3, SAMPLE_BOUND_NS, 0).unwrap();
    assert_eq!((result, sample.test_hooks), (SampleResult::Accepted, true));
}

#[test]
fn a_sample_outside_the_guest_reads_of_reference_time_is_rejected() {
    // The tolerance is the pairing and the skew bound, 1.4 µs: 14 ticks.
    let reference_time = FakeOps::REFERENCE_START - 15;
    let ops = FakeOps::new(window_input([sample_input(
        0,
        1,
        reference_time,
        400,
        HOST,
    )]));
    let runtime = Runtime::new(&ops, false);
    let error = best_sample(&runtime, 1, SAMPLE_BOUND_NS, 0).unwrap_err();
    assert_eq!(
        error,
        SampleError::Invalid(Some(TimeSampleError::Reference {
            reference_time,
            before: FakeOps::REFERENCE_START,
            after: FakeOps::REFERENCE_START + FakeOps::REFERENCE_STEP,
        }))
    );
    assert_eq!(error.rejection(), SampleRejection::Reference);
    assert_eq!(
        SampleError::Invalid(Some(TimeSampleError::Version(1))).rejection(),
        SampleRejection::Invalid
    );
    assert_eq!(
        SampleError::NoTimeWindow(0).rejection(),
        SampleRejection::Invalid
    );
}

#[test]
fn a_wide_sample_gives_way_to_a_narrow_one() {
    let utc_ns = FakeOps::REALTIME_NS as u64;
    let wide = sample_input(0, utc_ns, sample_reference(0), 150_000, HOST);
    let ops = FakeOps::new(window_input([wide.clone()]));
    let runtime = Runtime::new(&ops, false);
    let (result, sample) = best_sample(&runtime, 1, SAMPLE_BOUND_NS, 0).unwrap();
    assert_eq!((result, sample.epsilon), (SampleResult::Wide, 151_201));
    let narrow = sample_input(0, utc_ns, sample_reference(1), 600, HOST);
    let ops = FakeOps::new(window_input([wide, narrow]));
    let runtime = Runtime::new(&ops, false);
    let (result, sample) = best_sample(&runtime, 3, SAMPLE_BOUND_NS, 0).unwrap();
    assert_eq!((result, sample.epsilon), (SampleResult::Accepted, 1_801));
    assert_eq!(ops.output.lock().unwrap().len(), 2);
}

#[test]
fn a_sample_needs_the_reference_tsc_page() {
    for (error, message) in [
        (
            ReferenceError::Unavailable(Errno::ENODEV),
            "the clocksource is not hyperv_clocksource_tsc_page".to_owned(),
        ),
        (
            ReferenceError::Unavailable(Errno::ENOENT),
            format!(
                "the reference TSC page is unavailable: {}",
                Errno::ENOENT.desc()
            ),
        ),
        (
            ReferenceError::Invalid,
            "the reference TSC page is invalid".to_owned(),
        ),
    ] {
        let mut ops = FakeOps::new(window_input([sample_input(
            0,
            1,
            sample_reference(0),
            400,
            HOST,
        )]));
        ops.reference_error = Some(error);
        let runtime = Runtime::new(&ops, false);
        let failure = best_sample(&runtime, 3, SAMPLE_BOUND_NS, 0).unwrap_err();
        assert_eq!(failure, SampleError::Reference(error));
        assert_eq!(failure.to_string(), message);
        assert_eq!(failure.rejection(), SampleRejection::Invalid);
        // The failure ends the attempts before a selector write, in a transaction that ended.
        assert!(ops.output.lock().unwrap().is_empty());
        assert_eq!(ops.transactions(), 1);
        assert_eq!(sys::check_released(), Ok(()));
    }
}

#[test]
fn privileged_adjustment_and_power_paths_are_injectable() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false);
    step_clock(&runtime, -1_128_000_000).unwrap();
    let hold = FrequencyHold {
        scaled_ppm: 65_536,
        maximum_error_us: 3,
        estimated_error_us: 1,
    };
    hold_frequency(&runtime, hold).unwrap();
    assert_eq!(current_frequency(&runtime), 0);
    assert_eq!(
        ops.adjustments.lock().unwrap().as_slice(),
        [
            ClockAdjustment::Step {
                seconds: -2,
                nanoseconds: 872_000_000,
            },
            ClockAdjustment::Frequency(hold),
            ClockAdjustment::Query,
        ]
    );
    runtime.ops.power_off(PowerOffStatus::Repair);
    assert_eq!(ops.power.load(Ordering::Relaxed), 195);
}

#[test]
fn a_synchronization_steps_then_holds_the_host_frequency() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false);
    let sample = BestSample {
        theta: -1_128_000_000,
        epsilon: 1_500,
        host: HOST,
        frequency: 6_553_600,
        limited: false,
        test_hooks: false,
    };
    synchronize(&runtime, &sample).unwrap();
    assert_eq!(
        ops.adjustments.lock().unwrap().as_slice(),
        [
            ClockAdjustment::Step {
                seconds: -2,
                nanoseconds: 872_000_000,
            },
            // The maximum error adds the synchronized host's 2 ms.
            ClockAdjustment::Frequency(FrequencyHold {
                scaled_ppm: 6_553_600,
                maximum_error_us: 2 + 2_000,
                estimated_error_us: 2,
            }),
        ]
    );
    assert_eq!(
        String::from_utf8(wide_sample(100_001)).unwrap(),
        "time sample uncertainty 100001 ns exceeds 100000 ns"
    );
}

#[test]
fn repair_failures_report_restore_events_and_power_off_only_when_enforcing() {
    for (report_only, strict, prefix, power) in [
        (false, false, "NVX-TIME-ABI", PowerOffStatus::Repair.code()),
        (false, true, "NVX-TIME-ABI", 0),
        (true, false, "NVX-TIME-REPORT", 0),
        (true, true, "NVX-TIME-REPORT", 0),
    ] {
        let ops = FakeOps::new([]);
        let runtime = Runtime::new(&ops, report_only);
        let runtime = if strict { runtime.strict() } else { runtime };
        assert_eq!(runtime.is_strict(), strict && !report_only);
        runtime.set_generation(4);
        runtime.repair_failure(ViolationCode::RepairChecks, b"cannot restore");
        let line = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
        let start = format!(
            "{prefix}-VIOLATION: v=1 code=G_REPAIR_CHECKS source=repair phase=restore \
                 generation=4 boottime_ns="
        );
        assert!(line.starts_with(&start), "{line}");
        assert!(line.ends_with(" detail=\"cannot restore\"\n"), "{line}");
        assert_eq!(
            *ops.kernel_log.lock().unwrap(),
            [KERNEL_LOG_PRIORITY, line.as_bytes()].concat()
        );
        let port: Vec<_> = line.bytes().map(|byte| (Port::PortbData, byte)).collect();
        assert_eq!(*ops.output.lock().unwrap(), port);
        assert_eq!(ops.power.load(Ordering::Relaxed), usize::from(power));
        // A strict runtime keeps the violation instead, with enforcing mode's status.
        let kept = runtime.take_violation();
        if runtime.is_strict() {
            let violation = kept.unwrap();
            assert_eq!(
                (violation.status(), violation.code(), violation.detail()),
                (195, "G_REPAIR_CHECKS", "cannot restore")
            );
        } else {
            assert_eq!(kept, None);
        }
    }
}

#[test]
fn a_strict_runtime_keeps_its_first_violation_and_never_powers_off() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false).strict();
    runtime.conformance_failure(
        ViolationCode::Conformance(CheckId::C12),
        Phase::Boot,
        b"first",
    );
    runtime.repair_failure(ViolationCode::RepairChecks, b"second");
    runtime.fail_fatal(
        PowerOffStatus::Violation,
        ViolationCode::RcuStall,
        EventSource::Watcher,
        Phase::Runtime,
        b"third",
    );
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert_eq!(
        console.matches("NVX-TIME-ABI-VIOLATION: ").count(),
        3,
        "{console}"
    );
    let violation = runtime.take_violation().unwrap();
    assert_eq!(
        (violation.status(), violation.code(), violation.detail()),
        (193, "G_CONFORMANCE_C12", "first")
    );
    assert_eq!(runtime.take_violation(), None);
    // The statuses are those that the protocol publishes for the host.
    assert_eq!(
        [
            PowerOffStatus::Conformance,
            PowerOffStatus::Violation,
            PowerOffStatus::Repair
        ]
        .map(PowerOffStatus::code),
        [
            status::TIME_CONFORMANCE,
            status::TIME_VIOLATION,
            status::TIME_REPAIR
        ]
    );
}

#[test]
fn a_full_console_pipe_does_not_delay_or_change_a_strict_capture_failure() {
    use std::os::fd::AsRawFd;

    let (reader, writer) = sys::create_pipe().unwrap();
    let path = CString::new(format!("/proc/self/fd/{}", writer.borrowed().as_raw_fd())).unwrap();
    let flags = OpenFlags::O_WRONLY | OpenFlags::O_CLOEXEC | OpenFlags::O_NONBLOCK;
    let filling = sys::open(&path, flags, Mode::empty()).unwrap();
    let bytes = [0_u8; 4096];
    loop {
        match filling.write(&bytes) {
            Ok(count) => assert_ne!(count, 0),
            Err(Errno::EINTR) => {}
            Err(Errno::EAGAIN) => break,
            Err(error) => panic!("fill pipe: {error}"),
        }
    }
    let status_flags = || {
        nix::fcntl::fcntl(writer.borrowed(), nix::fcntl::FcntlArg::F_GETFL)
            .map(OpenFlags::from_bits_retain)
            .unwrap()
    };
    let original = status_flags();
    assert!(!original.contains(OpenFlags::O_NONBLOCK));
    let (returned, waiting) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    let observer = thread::spawn(move || {
        ready.send(()).unwrap();
        let returned = waiting.recv_timeout(Duration::from_secs(2)).is_ok();
        if !returned {
            reader.read(&mut [0; 4096]).unwrap();
        }
        returned
    });
    started.recv().unwrap();
    let mut ops = FakeOps::new([]);
    ops.console_device = Some(path);
    let mut runtime = Runtime::new(&ops, false).strict();
    let deadline = Instant::now() + Duration::from_secs(1);
    runtime.deadline = Some(deadline);
    runtime.conformance_failure(
        ViolationCode::Conformance(CheckId::C12),
        Phase::Capture,
        b"blocked diagnostics",
    );
    returned.send(()).unwrap();
    assert!(
        observer.join().unwrap(),
        "diagnostic output blocked until the pipe was drained"
    );
    assert_eq!(status_flags(), original);
    assert_eq!(
        *ops.diagnostic_deadlines.lock().unwrap(),
        [(true, Some(deadline)), (false, Some(deadline))]
    );
    let violation = runtime.take_violation().unwrap();
    assert_eq!(
        (violation.status(), violation.code(), violation.detail()),
        (193, "G_CONFORMANCE_C12", "blocked diagnostics")
    );
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
}

#[test]
fn a_busy_report_lock_keeps_the_strict_failure_without_waiting_past_its_deadline() {
    let ops = FakeOps::new([]);
    let mut runtime = Runtime::new(&ops, false).strict();
    runtime.deadline = Some(Instant::now() + Duration::from_millis(20));
    let held = runtime.report_lock.lock().unwrap();
    let (finished, received) = mpsc::channel();
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            runtime.conformance_failure(
                ViolationCode::Conformance(CheckId::C12),
                Phase::Capture,
                b"busy diagnostics",
            );
            finished.send(()).unwrap();
        });
        let returned = received.recv_timeout(Duration::from_secs(1)).is_ok();
        drop(held);
        worker.join().unwrap();
        assert!(returned, "the reporting lock outlived the caller deadline");
    });
    let violation = runtime.take_violation().unwrap();
    assert_eq!(
        (violation.status(), violation.code(), violation.detail()),
        (193, "G_CONFORMANCE_C12", "busy diagnostics")
    );
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
}

#[test]
fn modes_of_the_runtime_files_match_the_c_program() {
    assert_eq!(DIRECTORY_MODE.bits(), 0o755);
    assert_eq!(PUBLIC_FILE_MODE.bits(), 0o644);
    assert_eq!(PRIVATE_FILE_MODE.bits(), 0o600);
}

#[test]
fn the_status_directory_holds_no_lock_or_private_record() {
    let directory = TIME_DIR.to_bytes();
    let within = |path: &CStr| {
        path.to_bytes()
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with(b"/"))
    };
    for path in [
        STATE_PATH,
        STATE_TEMP_PATH,
        DAEMON_PID_PATH,
        DAEMON_PID_TEMP_PATH,
    ] {
        assert!(within(path), "{path:?}");
    }
    for path in [
        STATE_LOCK_PATH,
        RESTORE_PATH,
        RESTORE_TEMP_PATH,
        PORTB_LOCK_PATH,
    ] {
        assert!(!within(path), "{path:?}");
        assert!(path.to_bytes().starts_with(b"/run/nvx/"), "{path:?}");
    }
}
