use super::*;
use crate::guest::time::system::RealOps;
use crate::guest::time::system::tests::FakeOps;

/// Processor information from Tables 3.5 and 3.8 of doc/design/3.2-clock-and-time.md.
fn processor_ops(capacity: u32) -> FakeOps {
    let mut ops = FakeOps::new([]);
    for (leaf, [eax, ebx, ecx, edx]) in [
        (0, [0x16, 0, 0, 0]),
        (1, [0, 0, 1 << 31, 1 << 4]),
        (6, [4, 0, 0, 0]),
        (7, [0, 0, 0, 0]),
        (0xa, [0; 4]),
        (0x15, [0; 4]),
        (0x16, [0; 4]),
        (0x8000_0000, [0x8000_0007, 0, 0, 0]),
        (0x8000_0001, [0, 0, 0, 1 << 27]),
        (0x8000_0007, [0, 0, 0, 0x100]),
        (
            0x4000_0000,
            [0x4000_0005, 0x7263_694d, 0x666f_736f, 0x7648_2074],
        ),
        (0x4000_0001, [0x3123_7648, 0, 0, 0]),
        (0x4000_0002, [0x0058_564e, 0x0001_0000, 0, 0]),
        (0x4000_0003, [0x8860, 0, 0, 0x100]),
        (0x4000_0004, [0, u32::MAX, 0, 0]),
        (0x4000_0005, [capacity, capacity, 0, 0]),
    ] {
        ops.cpuid
            .insert((leaf, 0), CpuidResult { eax, ebx, ecx, edx });
    }
    for leaf in (0x4000_0006..=0x4000_000f).chain(0x4000_0080..=0x4000_0082) {
        ops.cpuid.insert(
            (leaf, 0),
            CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            },
        );
    }
    ops
}

fn register_mut(value: &mut CpuidResult, register: Register) -> &mut u32 {
    match register {
        Register::Eax => &mut value.eax,
        Register::Ebx => &mut value.ebx,
        Register::Ecx => &mut value.ecx,
        Register::Edx => &mut value.edx,
    }
}

fn assert_processor_failure(verdict: Verdict, id: CheckId, cpu: usize, context: &str) {
    let failure = verdict.expect_err("the invalid processor information must fail");
    assert_eq!(failure.id, id);
    let detail = String::from_utf8(failure.detail).unwrap();
    assert!(
        detail.starts_with(&format!("cpu {cpu} ")) || detail.starts_with(&format!("cpu {cpu}: ")),
        "{detail}"
    );
    assert!(detail.contains(context), "{detail}");
}

#[test]
fn identity_accepts_the_time_abi_identity_and_processor_capacity() {
    for capacity in [1, 4, 64] {
        let ops = processor_ops(capacity);
        let runtime = Runtime::new(&ops, true);
        for cpu in [0, capacity as usize - 1] {
            assert_eq!(check_identity(&runtime, capacity as usize, cpu), Ok(()));
        }
    }
}

#[test]
fn identity_rejects_each_incorrect_register_including_reserved_leaves() {
    let leaves = (0x4000_0000..=0x4000_000f).chain(0x4000_0080..=0x4000_0082);
    for leaf in leaves {
        for register in Register::ALL {
            let mut ops = processor_ops(4);
            *register_mut(ops.cpuid.get_mut(&(leaf, 0)).unwrap(), register) ^= 1;
            let runtime = Runtime::new(&ops, true);
            assert_processor_failure(
                check_identity(&runtime, 4, 3),
                CheckId::C1,
                3,
                &format!("leaf 0x{leaf:08x}"),
            );
        }
    }
}

#[test]
fn time_bits_accept_valid_features_without_restricting_unrelated_bits() {
    let mut ops = processor_ops(4);
    ops.cpuid.get_mut(&(1, 0)).unwrap().eax = u32::MAX;
    ops.cpuid.get_mut(&(1, 0)).unwrap().ecx |= 1;
    ops.cpuid.get_mut(&(7, 0)).unwrap().ebx = 1;
    ops.cpuid.get_mut(&(0x8000_0001, 0)).unwrap().edx |= 1;
    assert_eq!(check_time_bits(&Runtime::new(&ops, true), 3), Ok(()));
}

#[test]
fn time_bits_reject_missing_required_and_present_forbidden_features() {
    for (leaf, register, bit, name) in [
        (1, Register::Ecx, 31, "hypervisor"),
        (1, Register::Ecx, 24, "TSC-deadline"),
        (1, Register::Ecx, 15, "PDCM"),
        (1, Register::Edx, 4, "TSC"),
        (7, Register::Ebx, 1, "TSC_ADJUST"),
        (0x8000_0001, Register::Edx, 27, "RDTSCP"),
    ] {
        let mut ops = processor_ops(4);
        *register_mut(ops.cpuid.get_mut(&(leaf, 0)).unwrap(), register) ^= 1 << bit;
        assert_processor_failure(
            check_time_bits(&Runtime::new(&ops, true), 3),
            CheckId::C2,
            3,
            name,
        );
    }
}

#[test]
fn time_bits_reject_incorrect_clock_leaves_and_nonzero_frequency_information() {
    for leaf in [6, 0xa, 0x15, 0x16, 0x8000_0007] {
        for register in Register::ALL {
            let mut ops = processor_ops(4);
            *register_mut(ops.cpuid.get_mut(&(leaf, 0)).unwrap(), register) ^= 1;
            assert_processor_failure(
                check_time_bits(&Runtime::new(&ops, true), 3),
                CheckId::C2,
                3,
                &format!("leaf 0x{leaf:08x}"),
            );
        }
    }
    for (leaf, register, bit) in [(6, Register::Eax, 2), (0x8000_0007, Register::Edx, 8)] {
        let mut ops = processor_ops(4);
        *register_mut(ops.cpuid.get_mut(&(leaf, 0)).unwrap(), register) &= !(1 << bit);
        assert_processor_failure(
            check_time_bits(&Runtime::new(&ops, true), 3),
            CheckId::C2,
            3,
            &format!("leaf 0x{leaf:08x}"),
        );
    }
}

#[test]
fn time_bits_read_optional_leaves_only_within_the_advertised_range() {
    for maximum in [6, 7, 9, 0xa, 0x14, 0x15, 0x16] {
        let mut ops = processor_ops(4);
        ops.cpuid.get_mut(&(0, 0)).unwrap().eax = maximum;
        ops.cpuid
            .retain(|&(leaf, _), _| leaf >= 0x4000_0000 || leaf <= maximum);
        assert_eq!(check_time_bits(&Runtime::new(&ops, true), 3), Ok(()));
    }
}

#[test]
fn time_bits_reject_missing_required_basic_and_extended_ranges() {
    for (range, maximum, missing) in [(0, 5, "0x6"), (0x8000_0000, 0x8000_0006, "0x80000007")] {
        let mut ops = processor_ops(4);
        ops.cpuid.get_mut(&(range, 0)).unwrap().eax = maximum;
        assert_processor_failure(
            check_time_bits(&Runtime::new(&ops, true), 3),
            CheckId::C2,
            3,
            &format!("lacks leaf {missing}"),
        );
    }
}

#[test]
fn the_daemon_is_recognized_by_the_name_that_it_takes() {
    let comm = thread::spawn(|| {
        sys::set_command_name(DAEMON_NAME).expect("set the thread's name");
        std::fs::read("/proc/thread-self/comm").expect("read the thread's name")
    })
    .join()
    .expect("the naming thread panicked");
    assert!(is_daemon_name(&comm));
    assert!(!is_daemon_name(b"nvx-init\n"));
    assert!(!is_daemon_name(b"nvx-time"));
    assert!(!is_daemon_name(b"nvx-time-promot\n"));
}

#[test]
fn kernel_files_are_read_whole_or_fail_their_check_naming_the_file() {
    assert_eq!(
        read_kernel_file(&RealOps, CheckId::C9, kernel::COMMAND_LINE),
        Ok(std::fs::read("/proc/cmdline").expect("read the kernel command line"))
    );
    assert_eq!(
        read_kernel_file(&RealOps, CheckId::C7, c"/proc/nvx-time-missing"),
        Err(Failure::new(
            CheckId::C7,
            "read /proc/nvx-time-missing: No such file or directory"
        ))
    );
}

fn kernel_ops(path: &CStr, contents: Result<Vec<u8>, Errno>) -> FakeOps {
    let mut ops = FakeOps::new([]);
    ops.files.insert(path.to_owned(), contents);
    ops
}

/// Identity-register values from Table 3.6 of doc/design/3.2-clock-and-time.md.
fn register_ops(lapic_hz: u64) -> FakeOps {
    let mut ops = FakeOps::new([]);
    ops.msrs.extend([
        (0x4000_0002, Ok(0)),
        (0x4000_0022, Ok(2_000_000_000)),
        (0x4000_0023, Ok(lapic_hz)),
        (0x4000_0118, Ok(1)),
        (0x4000_0000, Err(Errno::EIO)),
        (0x4000_0001, Err(Errno::EIO)),
        (0x4000_0020, Err(Errno::EIO)),
    ]);
    ops
}

#[test]
fn registers_record_supported_rates_and_accept_them_on_later_checks() {
    for lapic_hz in [200_000_000, 1_000_000_000] {
        let ops = register_ops(lapic_hz);
        let runtime = Runtime::new(&ops, true);
        let mut checks = Checks::empty(Phase::Boot);
        for _ in 0..2 {
            assert_eq!(check_msrs(&runtime, &mut checks, 0, true), Ok(()));
            assert_eq!(checks.tsc_hz, 2_000_000_000);
            assert_eq!(checks.lapic_hz, lapic_hz);
        }
        assert_eq!(*ops.msr_cpus.lock().unwrap(), [0, 0]);
    }
}

#[test]
fn registers_reject_bad_values_and_unexpected_read_results() {
    for (register, results) in [
        (0x4000_0002, vec![Ok(1), Err(Errno::EIO)]),
        (0x4000_0022, vec![Err(Errno::EACCES)]),
        (0x4000_0023, vec![Ok(0), Ok(123), Err(Errno::EIO)]),
        (0x4000_0118, vec![Ok(0), Ok(2), Err(Errno::EIO)]),
        (0x4000_0000, vec![Ok(0), Err(Errno::EACCES)]),
        (0x4000_0001, vec![Ok(0), Err(Errno::EACCES)]),
        (0x4000_0020, vec![Ok(0), Err(Errno::EACCES)]),
    ] {
        for result in results {
            let mut ops = register_ops(200_000_000);
            ops.msrs.insert(register, result);
            assert_processor_failure(
                check_msrs(
                    &Runtime::new(&ops, true),
                    &mut Checks::empty(Phase::Boot),
                    0,
                    true,
                ),
                CheckId::C3,
                0,
                &format!("0x{register:08x}"),
            );
        }
    }
}

#[test]
fn registers_reject_changed_rates_without_overwriting_the_previous_rate() {
    for (tsc_hz, lapic_hz, register) in [
        (3_000_000_000, 0, "0x40000022"),
        (2_000_000_000, 1_000_000_000, "0x40000023"),
    ] {
        let ops = register_ops(200_000_000);
        let mut checks = Checks::empty(Phase::Restore);
        checks.tsc_hz = tsc_hz;
        checks.lapic_hz = lapic_hz;
        assert_processor_failure(
            check_msrs(&Runtime::new(&ops, true), &mut checks, 0, true),
            CheckId::C3,
            0,
            register,
        );
        assert_eq!((checks.tsc_hz, checks.lapic_hz), (tsc_hz, lapic_hz));
    }
}

#[test]
fn registers_report_open_failures_before_reading_any_register() {
    let mut ops = register_ops(200_000_000);
    ops.msr_open_error = Some(Errno::EACCES);
    assert_processor_failure(
        check_msrs(
            &Runtime::new(&ops, true),
            &mut Checks::empty(Phase::Boot),
            3,
            true,
        ),
        CheckId::C3,
        3,
        "/dev/cpu/3/msr",
    );
    assert_eq!(*ops.msr_cpus.lock().unwrap(), [3]);
    assert!(ops.msr_reads.lock().unwrap().is_empty());
}

#[test]
fn registers_limit_reads_by_processor_and_check_mode() {
    for (cpu, full, expected) in [
        (0, false, vec![0x4000_0022]),
        (3, true, vec![0x4000_0002]),
        (3, false, vec![]),
    ] {
        let mut ops = register_ops(200_000_000);
        ops.msrs.insert(0x4000_0002, Ok(cpu as u64));
        let mut checks = Checks::empty(Phase::Restore);
        assert_eq!(
            check_msrs(&Runtime::new(&ops, true), &mut checks, cpu, full),
            Ok(())
        );
        assert_eq!(*ops.msr_cpus.lock().unwrap(), [cpu]);
        assert_eq!(*ops.msr_reads.lock().unwrap(), expected);
        assert_eq!(checks.tsc_hz, if cpu == 0 { 2_000_000_000 } else { 0 });
        assert_eq!(checks.lapic_hz, 0);
    }
}

fn exhaustive_state() -> Exhaustive {
    Exhaustive {
        failures: 0,
        tsc_hz: 0,
        lapic_hz: 0,
        cpuinfo: CpuInfo::default(),
    }
}

#[test]
fn exhaustive_rates_accept_supported_rates_and_matching_processor_evidence() {
    for cpu in [0, 3] {
        for lapic_hz in [200_000_000, 1_000_000_000] {
            let mut ops = register_ops(lapic_hz);
            ops.msrs.insert(0x4000_0002, Ok(cpu as u64));
            ops.msrs.insert(0x4000_0022, Ok(2_000_000_999));
            let runtime = Runtime::new(&ops, true);
            let mut state = exhaustive_state();
            for known in [false, true] {
                if known {
                    state.tsc_hz = 2_000_000_999;
                    state.lapic_hz = lapic_hz;
                    state.cpuinfo.khz[cpu] = Some(2_000_000);
                }
                assert_eq!(
                    exhaustive_rates(&runtime, &state, &MsrDescriptor::Fake, cpu),
                    Ok((2_000_000_999, lapic_hz))
                );
            }
        }
    }
}

#[test]
fn exhaustive_rates_reject_invalid_values_and_read_errors() {
    for (register, results) in [
        (0x4000_0002, vec![Ok(1), Err(Errno::EIO)]),
        (0x4000_0022, vec![Ok(0), Err(Errno::EACCES)]),
        (0x4000_0023, vec![Ok(0), Ok(123), Err(Errno::EIO)]),
        (0x4000_0118, vec![Ok(0), Ok(2), Err(Errno::EIO)]),
        (0x4000_0000, vec![Ok(0), Err(Errno::EACCES)]),
        (0x4000_0001, vec![Ok(0), Err(Errno::EACCES)]),
        (0x4000_0020, vec![Ok(0), Err(Errno::EACCES)]),
    ] {
        for result in results {
            let mut ops = register_ops(200_000_000);
            ops.msrs.insert(register, result);
            let detail = exhaustive_rates(
                &Runtime::new(&ops, true),
                &exhaustive_state(),
                &MsrDescriptor::Fake,
                0,
            )
            .expect_err("invalid exhaustive register value");
            assert!(detail.contains(&format!("0x{register:08x}")), "{detail}");
        }
    }
}

#[test]
fn exhaustive_rates_reject_disagreement_with_other_processors_or_cpuinfo() {
    for (tsc_hz, lapic_hz, khz, context) in [
        (3_000_000_000, 0, None, "0x40000022"),
        (0, 1_000_000_000, None, "0x40000023"),
        (0, 0, Some(1_999_999), "cpu MHz is 1999999 kHz"),
        (0, 0, Some(2_000_001), "cpu MHz is 2000001 kHz"),
    ] {
        let mut ops = register_ops(200_000_000);
        ops.msrs.insert(0x4000_0002, Ok(3));
        let mut state = exhaustive_state();
        state.tsc_hz = tsc_hz;
        state.lapic_hz = lapic_hz;
        state.cpuinfo.khz[3] = khz;
        let detail = exhaustive_rates(&Runtime::new(&ops, true), &state, &MsrDescriptor::Fake, 3)
            .expect_err("inconsistent processor rates");
        assert!(detail.contains(context), "{detail}");
    }
}

fn invariant_control_ops() -> FakeOps {
    let ops = FakeOps::new([]);
    ops.msr_write_sequence.lock().unwrap().extend([
        (0x4000_0118, 0, Ok(())),
        (0x4000_0118, 1, Ok(())),
        (0x4000_0118, 2, Err(Errno::EIO)),
        (0x4000_0118, 1, Ok(())),
    ]);
    ops.msr_read_sequence.lock().unwrap().extend([
        (0x4000_0118, Ok(0)),
        (0x4000_0118, Ok(1)),
        (0x4000_0118, Ok(1)),
    ]);
    ops
}

#[test]
fn exhaustive_control_accepts_valid_writes_rejects_two_and_leaves_one_enabled() {
    let ops = invariant_control_ops();
    assert_eq!(
        exhaustive_invariant_control(&Runtime::new(&ops, true), &MsrDescriptor::Fake),
        Ok("0 and 1 accepted, 2 rejected, left at 1".to_owned())
    );
    assert_eq!(
        *ops.msr_writes.lock().unwrap(),
        [
            (0x4000_0118, 0),
            (0x4000_0118, 1),
            (0x4000_0118, 2),
            (0x4000_0118, 1)
        ]
    );
    assert!(ops.msr_write_sequence.lock().unwrap().is_empty());
    assert!(ops.msr_read_sequence.lock().unwrap().is_empty());
}

#[test]
fn exhaustive_control_attempts_restoration_after_each_failed_probe() {
    for written in [0, 1] {
        for (write, read, error) in [
            (Err(Errno::EACCES), Err(Errno::EIO), -(Errno::EACCES as i32)),
            (Ok(()), Err(Errno::EIO), -(Errno::EIO as i32)),
            (Ok(()), Ok(1 - written), 0),
        ] {
            let ops = FakeOps::new([]);
            let mut expected = Vec::new();
            if written == 1 {
                ops.msr_write_sequence
                    .lock()
                    .unwrap()
                    .push_back((0x4000_0118, 0, Ok(())));
                ops.msr_read_sequence
                    .lock()
                    .unwrap()
                    .push_back((0x4000_0118, Ok(0)));
                expected.push((0x4000_0118, 0));
            }
            ops.msr_write_sequence
                .lock()
                .unwrap()
                .extend([(0x4000_0118, written, write), (0x4000_0118, 1, Ok(()))]);
            ops.msr_read_sequence
                .lock()
                .unwrap()
                .push_back((0x4000_0118, read));
            let detail =
                exhaustive_invariant_control(&Runtime::new(&ops, true), &MsrDescriptor::Fake)
                    .expect_err("failed control probe");
            assert!(
                detail.contains(&format!("after writing {written}")),
                "{detail}"
            );
            assert!(detail.contains(&format!("error {error}")), "{detail}");
            expected.extend([(0x4000_0118, written), (0x4000_0118, 1)]);
            assert_eq!(*ops.msr_writes.lock().unwrap(), expected);
            assert!(ops.msr_write_sequence.lock().unwrap().is_empty());
            assert!(ops.msr_read_sequence.lock().unwrap().is_empty());
        }
    }
}

#[test]
fn exhaustive_control_requires_the_expected_fault_for_two() {
    for result in [Ok(()), Err(Errno::EACCES)] {
        let ops = invariant_control_ops();
        ops.msr_write_sequence.lock().unwrap()[2].2 = result;
        let detail = exhaustive_invariant_control(&Runtime::new(&ops, true), &MsrDescriptor::Fake)
            .expect_err("write of two must fail with EIO");
        assert!(detail.contains("write of 2"), "{detail}");
        assert!(detail.contains("did not fail with EIO"), "{detail}");
        assert_eq!(
            ops.msr_writes.lock().unwrap().last(),
            Some(&(0x4000_0118, 1))
        );
        assert!(ops.msr_write_sequence.lock().unwrap().is_empty());
        assert_eq!(ops.msr_read_sequence.lock().unwrap().len(), 1);
    }
}

#[test]
fn exhaustive_control_checks_the_enabled_value_after_restoration() {
    for (write, read) in [
        (Ok(()), Ok(0)),
        (Ok(()), Err(Errno::EIO)),
        (Err(Errno::EACCES), Ok(0)),
    ] {
        let ops = invariant_control_ops();
        ops.msr_write_sequence.lock().unwrap()[3].2 = write;
        ops.msr_read_sequence.lock().unwrap()[2].1 = read;
        let detail = exhaustive_invariant_control(&Runtime::new(&ops, true), &MsrDescriptor::Fake)
            .expect_err("control was not left enabled");
        assert!(detail.contains("0x40000118"), "{detail}");
        assert!(detail.contains("after the check"), "{detail}");
        assert!(ops.msr_write_sequence.lock().unwrap().is_empty());
        assert!(ops.msr_read_sequence.lock().unwrap().is_empty());
    }
}

#[test]
fn exhaustive_faults_visit_every_forbidden_register_with_the_required_access() {
    for (writes, registers) in [
        (
            true,
            &[
                0x4000_0000,
                0x4000_0001,
                0x4000_0002,
                0x4000_0020,
                0x4000_0022,
                0x4000_0023,
            ][..],
        ),
        (false, &[0x3b, 0x6e0][..]),
    ] {
        let ops = FakeOps::new([]);
        assert_eq!(
            exhaustive_faults(&Runtime::new(&ops, true), &MsrDescriptor::Fake, writes),
            Ok(format!(
                "{} {} fail with EIO",
                registers.len(),
                if writes { "writes" } else { "reads" }
            ))
        );
        if writes {
            let expected: Vec<_> = registers.iter().map(|&register| (register, 0)).collect();
            assert_eq!(*ops.msr_writes.lock().unwrap(), expected);
            assert!(ops.msr_reads.lock().unwrap().is_empty());
        } else {
            assert_eq!(*ops.msr_reads.lock().unwrap(), registers);
            assert!(ops.msr_writes.lock().unwrap().is_empty());
        }
    }
}

#[test]
fn exhaustive_faults_reject_success_and_wrong_errors_at_each_register() {
    for (writes, registers) in [
        (
            true,
            &[
                0x4000_0000,
                0x4000_0001,
                0x4000_0002,
                0x4000_0020,
                0x4000_0022,
                0x4000_0023,
            ][..],
        ),
        (false, &[0x3b, 0x6e0][..]),
    ] {
        for (index, &register) in registers.iter().enumerate() {
            for error in [None, Some(Errno::EACCES)] {
                let ops = FakeOps::new([]);
                if writes {
                    ops.msr_write_sequence.lock().unwrap().extend(
                        registers[..index]
                            .iter()
                            .map(|&register| (register, 0, Err(Errno::EIO))),
                    );
                    ops.msr_write_sequence.lock().unwrap().push_back((
                        register,
                        0,
                        error.map_or(Ok(()), Err),
                    ));
                } else {
                    ops.msr_read_sequence.lock().unwrap().extend(
                        registers[..index]
                            .iter()
                            .map(|&register| (register, Err(Errno::EIO))),
                    );
                    ops.msr_read_sequence
                        .lock()
                        .unwrap()
                        .push_back((register, error.map_or(Ok(0), Err)));
                }
                let detail =
                    exhaustive_faults(&Runtime::new(&ops, true), &MsrDescriptor::Fake, writes)
                        .expect_err("forbidden access must fail with EIO");
                assert!(detail.contains(&format!("0x{register:x}")), "{detail}");
                assert!(detail.contains("did not fail with EIO"), "{detail}");
                if writes {
                    assert_eq!(ops.msr_writes.lock().unwrap().len(), index + 1);
                } else {
                    assert_eq!(ops.msr_reads.lock().unwrap().len(), index + 1);
                }
            }
        }
    }
}

#[test]
fn exhaustive_scans_accept_zero_and_permitted_out_of_range_responses() {
    let fallback = CpuidResult {
        eax: 7,
        ..cpuid::ZERO
    };
    for (first, last, step, unit) in [
        (0x4000_000e, 0x4000_0010, 1, "leaves"),
        (0x4000_0100, 0x4000_0301, 0x100, "bases"),
    ] {
        let mut ops = FakeOps::new([]);
        for (index, leaf) in (first..=last).step_by(step).enumerate() {
            ops.cpuid
                .insert((leaf, 0), if index == 2 { fallback } else { cpuid::ZERO });
        }
        assert_eq!(
            exhaustive_leaves(&Runtime::new(&ops, true), (first, last, step), fallback),
            Ok(format!("3 {unit} read zero or the highest basic leaf"))
        );
    }
}

#[test]
fn exhaustive_scans_report_each_single_failure_and_summarize_multiple_failures() {
    for failing in [vec![0], vec![1], vec![2], vec![0, 2]] {
        let mut ops = FakeOps::new([]);
        for index in 0..3 {
            ops.cpuid.insert(
                (0x4000_0100 + index * 0x100, 0),
                CpuidResult {
                    eax: u32::from(failing.contains(&index)),
                    ..cpuid::ZERO
                },
            );
        }
        let detail = exhaustive_leaves(
            &Runtime::new(&ops, true),
            (0x4000_0100, 0x4000_0300, 0x100),
            cpuid::ZERO,
        )
        .expect_err("invalid processor-information response");
        let first = 0x4000_0100 + failing[0] * 0x100;
        assert!(
            detail.starts_with(&format!("leaf 0x{first:08x} is ")),
            "{detail}"
        );
        if failing.len() == 1 {
            assert!(!detail.contains("of 3 fail"), "{detail}");
        } else {
            assert!(detail.ends_with("; 2 of 3 fail"), "{detail}");
        }
    }
}

#[test]
fn exhaustive_scans_reject_out_of_range_fallback_for_explicit_zero_leaves() {
    let fallback = CpuidResult {
        eax: 7,
        ..cpuid::ZERO
    };
    for leaf in [0x4000_0006, 0x4000_000f, 0x4000_0080, 0x4000_0082] {
        let mut ops = FakeOps::new([]);
        ops.cpuid.insert((leaf, 0), fallback);
        let detail = exhaustive_leaves(&Runtime::new(&ops, true), (leaf, leaf, 1), fallback)
            .expect_err("the ABI requires an explicit zero");
        assert!(detail.contains(&format!("leaf 0x{leaf:08x}")), "{detail}");
        assert!(detail.ends_with("expected zero"), "{detail}");
    }
}

/// NVX identity and configuration values from Tables 3.5 and 3.7 of the time ABI.
fn profile_ops(amd: bool, cpu: u32) -> (FakeOps, CpuidResult) {
    let mut ops = FakeOps::new([]);
    ops.cpuid.insert(
        (0x4000_0002, 0),
        CpuidResult {
            eax: 0x0058_564e,
            ebx: 0x0001_0000,
            ..cpuid::ZERO
        },
    );
    let vendor = if amd {
        *b"AuthenticAMD"
    } else {
        *b"GenuineIntel"
    };
    let basic = CpuidResult {
        eax: 0x16,
        ebx: u32::from_le_bytes(vendor[..4].try_into().unwrap()),
        edx: u32::from_le_bytes(vendor[4..8].try_into().unwrap()),
        ecx: u32::from_le_bytes(vendor[8..].try_into().unwrap()),
    };
    if amd {
        ops.cpuid.insert(
            (0x8000_0000, 0),
            CpuidResult {
                eax: 0x8000_001e,
                ..cpuid::ZERO
            },
        );
        ops.cpuid.insert(
            (0x8000_001e, 0),
            CpuidResult {
                eax: cpu,
                ebx: cpu,
                ..cpuid::ZERO
            },
        );
        for (register, value) in [(0xc001_0015, 0x100_0000), (0xc001_1029, 2)] {
            ops.msrs.insert(register, Ok(value));
            ops.msr_write_sequence
                .lock()
                .unwrap()
                .extend([(register, value, Ok(())), (register, 0, Err(Errno::EIO))]);
        }
    }
    (ops, basic)
}

#[test]
fn exhaustive_profiles_accept_intel_and_amd_configuration_rules() {
    for amd in [false, true] {
        for cpu in [0, 3] {
            let (ops, basic) = profile_ops(amd, cpu);
            let expected = if amd {
                format!("HWCR=0x1000000 DE_CFG=0x2 fixed; APIC and compute unit {cpu}, node 0")
            } else {
                "Intel: HWCR and DE_CFG accesses rejected".to_owned()
            };
            assert_eq!(
                exhaustive_profile(
                    &Runtime::new(&ops, true),
                    &MsrDescriptor::Fake,
                    cpu as usize,
                    basic
                ),
                Ok(expected)
            );
            assert_eq!(
                *ops.msr_writes.lock().unwrap(),
                [
                    (0xc001_0015, 0x100_0000),
                    (0xc001_0015, 0),
                    (0xc001_1029, 2),
                    (0xc001_1029, 0)
                ]
            );
            assert_eq!(
                *ops.msr_reads.lock().unwrap(),
                if amd {
                    vec![0xc001_0015, 0xc001_0015, 0xc001_1029, 0xc001_1029]
                } else {
                    vec![0xc001_0015, 0xc001_1029]
                }
            );
            assert!(ops.msr_write_sequence.lock().unwrap().is_empty());
        }
    }
}

#[test]
fn exhaustive_profiles_refuse_non_nvx_guests_before_accessing_configuration_registers() {
    for register in [Register::Eax, Register::Ebx] {
        let (mut ops, basic) = profile_ops(true, 3);
        *register_mut(ops.cpuid.get_mut(&(0x4000_0002, 0)).unwrap(), register) ^= 1;
        assert_eq!(
            exhaustive_profile(&Runtime::new(&ops, true), &MsrDescriptor::Fake, 3, basic),
            Err("not an NVX time ABI guest".to_owned())
        );
        assert!(ops.msr_reads.lock().unwrap().is_empty());
        assert!(ops.msr_writes.lock().unwrap().is_empty());
    }
}

#[test]
fn exhaustive_profiles_refuse_unknown_vendors_before_accessing_configuration_registers() {
    let (ops, _) = profile_ops(false, 0);
    let basic = CpuidResult {
        ebx: u32::from_le_bytes(*b"Unkn"),
        edx: u32::from_le_bytes(*b"ownV"),
        ecx: u32::from_le_bytes(*b"endr"),
        ..cpuid::ZERO
    };
    assert_eq!(
        exhaustive_profile(&Runtime::new(&ops, true), &MsrDescriptor::Fake, 0, basic),
        Err("unknown profile vendor UnknownVendr".to_owned())
    );
    assert!(ops.msr_reads.lock().unwrap().is_empty());
    assert!(ops.msr_writes.lock().unwrap().is_empty());
}

#[test]
fn exhaustive_profiles_require_advertised_and_valid_amd_topology() {
    for invalid in [
        None,
        Some(Register::Eax),
        Some(Register::Ebx),
        Some(Register::Ecx),
    ] {
        let (mut ops, basic) = profile_ops(true, 3);
        let context = match invalid {
            None => {
                ops.cpuid.get_mut(&(0x8000_0000, 0)).unwrap().eax = 0x8000_001d;
                "does not advertise CPUID 0x8000001e"
            }
            Some(register) => {
                *register_mut(ops.cpuid.get_mut(&(0x8000_001e, 0)).unwrap(), register) ^= 1;
                "CPUID 0x8000001e is"
            }
        };
        let detail = exhaustive_profile(&Runtime::new(&ops, true), &MsrDescriptor::Fake, 3, basic)
            .expect_err("missing or invalid AMD topology");
        assert!(detail.contains(context), "{detail}");
        assert!(ops.msr_reads.lock().unwrap().is_empty());
        assert!(ops.msr_writes.lock().unwrap().is_empty());
    }
}

#[test]
fn exhaustive_profiles_propagate_configuration_read_and_write_failures() {
    for amd in [false, true] {
        for register in [0xc001_0015, 0xc001_1029] {
            let (mut ops, basic) = profile_ops(amd, 3);
            ops.msrs
                .insert(register, if amd { Err(Errno::EACCES) } else { Ok(0) });
            let detail =
                exhaustive_profile(&Runtime::new(&ops, true), &MsrDescriptor::Fake, 3, basic)
                    .expect_err("configuration read violates the profile");
            assert!(detail.contains(&format!("MSR {register:#x}")), "{detail}");
            assert!(
                !ops.msr_writes
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|&(written, _)| written == register)
            );
        }
    }
    for index in [0, 2] {
        let (ops, basic) = profile_ops(true, 3);
        let register = ops.msr_write_sequence.lock().unwrap()[index].0;
        ops.msr_write_sequence.lock().unwrap()[index].2 = Err(Errno::EACCES);
        let detail = exhaustive_profile(&Runtime::new(&ops, true), &MsrDescriptor::Fake, 3, basic)
            .expect_err("valid AMD configuration write failed");
        assert!(
            detail.contains(&format!("MSR {register:#x} failed")),
            "{detail}"
        );
        assert_eq!(ops.msr_writes.lock().unwrap().len(), index + 1);
    }
}

#[test]
fn exhaustive_reports_format_results_escape_details_and_count_only_failures() {
    let mut state = exhaustive_state();
    state.failures = 2;
    let mut output = Vec::new();
    exhaustive_report(&mut output, &mut state, "X1", 3, &Ok("valid".to_owned()));
    assert_eq!(state.failures, 2);
    exhaustive_report(
        &mut output,
        &mut state,
        "X7",
        1,
        &Err("bad \"clock\"\\\n".to_owned()),
    );
    assert_eq!(state.failures, 3);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        concat!(
            "NVX-TIME-ABI-EXHAUSTIVE: v=1 check=X1 cpu=3 status=pass detail=\"valid\"\n",
            "NVX-TIME-ABI-EXHAUSTIVE: v=1 check=X7 cpu=1 status=fail detail=\"",
            r#"bad \"clock\"\\\x0a"#,
            "\"\n",
        )
    );
}

#[test]
fn exhaustive_reports_bound_details_without_splitting_an_escape() {
    for (plain, escaped) in [(379, true), (382, false)] {
        let mut state = exhaustive_state();
        let mut output = Vec::new();
        let detail = format!("{}\nz", "a".repeat(plain));
        exhaustive_report(&mut output, &mut state, "X2", 0, &Err(detail));
        let expected = format!(
            "{}{}",
            "a".repeat(plain),
            if escaped { r"\x0a" } else { "" }
        );
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!(
                "NVX-TIME-ABI-EXHAUSTIVE: v=1 check=X2 cpu=0 status=fail detail=\"{expected}\"\n"
            )
        );
        assert_eq!(state.failures, 1);
    }
}

fn timer_information() -> Vec<u8> {
    b"Tick Device: mode: 1\nPer CPU device: 0\nClock Event Device: lapic\n\
      mode: 3\nevent_handler: hrtimer_interrupt\n"
        .to_vec()
}

#[test]
fn timers_accept_one_shot_lapic_and_reject_invalid_or_missing_devices() {
    let valid = String::from_utf8(timer_information()).unwrap();
    for text in [
        valid.clone(),
        valid.replace("lapic", "lapic-deadline"),
        valid.replace("mode: 3", "mode: 2"),
        String::new(),
    ] {
        let ops = kernel_ops(kernel::TIMER_LIST, Ok(text.as_bytes().to_vec()));
        let verdict = check_timer_list(
            &Runtime::new(&ops, true),
            CpuMask::EMPTY.with(0),
            Duration::ZERO,
        );
        if text == valid {
            assert_eq!(verdict, Ok(()));
        } else {
            let failure = verdict.expect_err("invalid timer configuration");
            assert_eq!(failure.id, CheckId::C7);
            assert!(String::from_utf8(failure.detail).unwrap().contains("cpu 0"));
        }
    }
    let ops = kernel_ops(kernel::TIMER_LIST, Ok(timer_information()));
    assert!(
        check_timer_list(
            &Runtime::new(&ops, true),
            CpuMask::EMPTY.with(1),
            Duration::ZERO
        )
        .is_err()
    );
}

#[test]
fn timers_retry_until_the_kernel_reports_a_valid_configuration() {
    let ops = FakeOps::new([]);
    ops.file_sequence
        .lock()
        .unwrap()
        .extend([Ok(Vec::new()), Ok(timer_information())]);
    assert_eq!(
        check_timer_list(
            &Runtime::new(&ops, true),
            CpuMask::EMPTY.with(0),
            Duration::from_secs(1)
        ),
        Ok(())
    );
    assert!(ops.file_sequence.lock().unwrap().is_empty());
}

#[test]
fn timers_report_unreadable_files_without_retrying() {
    for error in [Errno::ENOENT, Errno::EACCES] {
        let ops = FakeOps::new([]);
        ops.file_sequence
            .lock()
            .unwrap()
            .extend([Err(error), Ok(timer_information())]);
        let failure = check_timer_list(
            &Runtime::new(&ops, true),
            CpuMask::EMPTY.with(0),
            Duration::from_secs(1),
        )
        .expect_err("unreadable timer list");
        assert_eq!(failure.id, CheckId::C7);
        let detail = String::from_utf8(failure.detail).unwrap();
        assert!(detail.contains("/proc/timer_list"), "{detail}");
        assert!(detail.contains(error.desc()), "{detail}");
        assert_eq!(ops.file_sequence.lock().unwrap().len(), 1);
    }
}

fn platform_ops() -> FakeOps {
    let mut ops = FakeOps::new([]);
    ops.paths.extend([
        (kernel::VMBUS.to_owned(), false),
        (kernel::CPU_FREQUENCY_POLICY.to_owned(), false),
    ]);
    ops.numbers.extend([
        (kernel::RCU_STALL_SUPPRESS.to_owned(), Ok(0)),
        (kernel::RCU_STALL_TIMEOUT.to_owned(), Ok(21)),
    ]);
    ops
}

#[test]
fn platform_accepts_required_settings_and_rejects_unsupported_devices() {
    assert_eq!(check_platform(&Runtime::new(&platform_ops(), true)), Ok(()));
    for (path, context) in [
        (kernel::VMBUS, "exists"),
        (kernel::CPU_FREQUENCY_POLICY, "cpufreq policy0"),
    ] {
        let mut ops = platform_ops();
        ops.paths.insert(path.to_owned(), true);
        let failure = check_platform(&Runtime::new(&ops, true)).expect_err("unsupported device");
        assert_eq!(failure.id, CheckId::C8);
        assert!(String::from_utf8(failure.detail).unwrap().contains(context));
    }
}

#[test]
fn platform_rejects_invalid_unreadable_and_malformed_stall_settings() {
    for (path, name, invalid) in [
        (kernel::RCU_STALL_SUPPRESS, "rcu_cpu_stall_suppress", 1),
        (kernel::RCU_STALL_TIMEOUT, "rcu_cpu_stall_timeout", 20),
    ] {
        for result in [
            Ok(invalid),
            Err(Errno::ENOENT),
            Err(Errno::EACCES),
            Err(Errno::EINVAL),
        ] {
            let mut ops = platform_ops();
            ops.numbers.insert(path.to_owned(), result);
            let failure =
                check_platform(&Runtime::new(&ops, true)).expect_err("invalid stall setting");
            assert_eq!(failure.id, CheckId::C8);
            let detail = String::from_utf8(failure.detail).unwrap();
            assert!(detail.contains(name), "{detail}");
            assert!(
                detail.contains(&format!("is {}", result.unwrap_or(-1))),
                "{detail}"
            );
        }
    }
}

/// CPU flags required by the guest-kernel contract in doc/design/3.2-clock-and-time.md.
fn cpu_information() -> Vec<u8> {
    b"processor: 0\ncpu MHz: 2194.8439\n\
      flags: tsc constant_tsc nonstop_tsc tsc_known_freq tsc_reliable rdtscp hypervisor arat\n"
        .to_vec()
}

#[test]
fn cpuinfo_checks_selected_processors_and_records_their_rates() {
    let ops = kernel_ops(kernel::CPU_INFORMATION, Ok(cpu_information()));
    let runtime = Runtime::new(&ops, true);
    let mut checks = Checks::empty(Phase::Boot);
    assert_eq!(
        check_cpuinfo(&runtime, &mut checks, CpuMask::EMPTY.with(0), true),
        Ok(())
    );
    assert_eq!(checks.cpuinfo.khz[0], Some(2_194_843));
    let failure = check_cpuinfo(&runtime, &mut checks, CpuMask::EMPTY.with(1), true)
        .expect_err("the selected processor is absent");
    assert_eq!(failure.id, CheckId::C5);
    assert!(String::from_utf8(failure.detail).unwrap().contains("cpu 1"));
    assert_eq!(checks.cpuinfo.khz[0], Some(2_194_843));
}

#[test]
fn cpuinfo_reports_invalid_features_but_can_collect_rates_without_checking_flags() {
    let valid = String::from_utf8(cpu_information()).unwrap();
    for text in [
        valid.replace("tsc_reliable ", ""),
        valid.replace("flags:", "flags: tsc_adjust"),
    ] {
        let ops = kernel_ops(kernel::CPU_INFORMATION, Ok(text.into_bytes()));
        let runtime = Runtime::new(&ops, true);
        let mut checks = Checks::empty(Phase::Boot);
        let failure = check_cpuinfo(&runtime, &mut checks, CpuMask::EMPTY.with(0), true)
            .expect_err("invalid timekeeping flags");
        assert_eq!(failure.id, CheckId::C5);
        assert!(String::from_utf8(failure.detail).unwrap().contains("flag"));
        assert_eq!(checks.cpuinfo.khz[0], Some(2_194_843));
        assert_eq!(
            check_cpuinfo(&runtime, &mut checks, CpuMask::EMPTY.with(0), false),
            Ok(())
        );
    }
}

#[test]
fn clocksource_checks_current_and_available_sources() {
    for (current, available, problem) in [
        ("tsc\n", "tsc jiffies refined-jiffies\n", None),
        ("hpet\n", "tsc\n", Some("current clocksource")),
        ("tsc\n", "jiffies\n", Some("not an available clocksource")),
        ("tsc\n", "tsc hpet\n", Some("hpet")),
        ("", "", Some("current clocksource")),
    ] {
        let mut ops = kernel_ops(kernel::CURRENT_CLOCKSOURCE, Ok(current.as_bytes().to_vec()));
        ops.files.insert(
            kernel::AVAILABLE_CLOCKSOURCES.to_owned(),
            Ok(available.as_bytes().to_vec()),
        );
        let verdict = check_clocksource(&Runtime::new(&ops, true));
        if let Some(problem) = problem {
            let failure = verdict.expect_err("invalid clocksource configuration");
            assert_eq!(failure.id, CheckId::C6);
            assert!(String::from_utf8(failure.detail).unwrap().contains(problem));
        } else {
            assert_eq!(verdict, Ok(()));
        }
    }
}

#[test]
fn clocksource_reports_failure_reading_either_file() {
    for path in [kernel::CURRENT_CLOCKSOURCE, kernel::AVAILABLE_CLOCKSOURCES] {
        for error in [Errno::ENOENT, Errno::EACCES] {
            let mut ops = kernel_ops(kernel::CURRENT_CLOCKSOURCE, Ok(b"tsc\n".to_vec()));
            ops.files.insert(
                kernel::AVAILABLE_CLOCKSOURCES.to_owned(),
                Ok(b"tsc\n".to_vec()),
            );
            ops.files.insert(path.to_owned(), Err(error));
            let failure = check_clocksource(&Runtime::new(&ops, true))
                .expect_err("unreadable clocksource file");
            assert_eq!(failure.id, CheckId::C6);
            let detail = String::from_utf8(failure.detail).unwrap();
            assert!(detail.contains("clocksource sysfs"), "{detail}");
            assert!(detail.contains(error.desc()), "{detail}");
        }
    }
}

#[test]
fn cmdline_checks_timekeeping_overrides_without_rejecting_unrelated_arguments() {
    for text in [
        "console=ttyS0 root=/dev/vda\n",
        "clocksource=tsc clock=tsc\n",
        "console=ttyS0 -- clocksource=hpet\n",
    ] {
        let ops = kernel_ops(kernel::COMMAND_LINE, Ok(text.as_bytes().to_vec()));
        assert_eq!(check_cmdline(&Runtime::new(&ops, true)), Ok(()));
    }
    for argument in ["clocksource=hpet", "notsc", "tsc=unstable", "nolapic_timer"] {
        let text = format!("console=ttyS0 {argument}\n");
        let ops = kernel_ops(kernel::COMMAND_LINE, Ok(text.into_bytes()));
        let failure =
            check_cmdline(&Runtime::new(&ops, true)).expect_err("forbidden timekeeping option");
        assert_eq!(failure.id, CheckId::C9);
        assert!(
            String::from_utf8(failure.detail)
                .unwrap()
                .contains(argument)
        );
    }
}

#[test]
fn cpuinfo_and_cmdline_read_errors_name_the_file_and_the_check() {
    for error in [Errno::ENOENT, Errno::EACCES] {
        for (path, id) in [
            (kernel::CPU_INFORMATION, CheckId::C5),
            (kernel::COMMAND_LINE, CheckId::C9),
        ] {
            let ops = kernel_ops(path, Err(error));
            let runtime = Runtime::new(&ops, true);
            let mut checks = Checks::empty(Phase::Boot);
            checks.cpuinfo.khz[0] = Some(2_000_000);
            let verdict = match id {
                CheckId::C5 => check_cpuinfo(&runtime, &mut checks, CpuMask::EMPTY.with(0), true),
                CheckId::C9 => check_cmdline(&runtime),
                _ => unreachable!(),
            };
            let failure = verdict.expect_err("unreadable kernel file");
            assert_eq!(failure.id, id);
            let detail = String::from_utf8(failure.detail).unwrap();
            assert!(detail.contains(path.to_str().unwrap()), "{detail}");
            assert!(detail.contains(error.desc()), "{detail}");
            assert_eq!(checks.cpuinfo.khz[0], Some(2_000_000));
        }
    }
}

#[test]
fn wait_timeout_math_uses_the_abi_constants() {
    assert_eq!(STATUS_WAIT, Duration::from_nanos(30_000_000_000));
    assert_eq!(STATUS_POLL, Duration::from_nanos(10_000_000));
    assert_eq!(TIMER_LIST_WAIT, Duration::from_nanos(200_000_000));
}

#[test]
fn identity_constants_match_the_hyperv_leaves() {
    assert_eq!(HYPERV_MAXIMUM_LEAF, 0x4000_0005);
    assert_eq!(HYPERV_VENDOR, [0x7263_694d, 0x666f_736f, 0x7648_2074]);
    assert_eq!(HYPERV_INTERFACE, 0x3123_7648);
    assert_eq!(HYPERV_BUILD, [0x0058_564e, 0x0001_0000]);
    assert_eq!(HYPERV_PRIVILEGES, 0x8860);
    assert_eq!(HYPERV_FEATURES, 0x100);
}

#[test]
fn feature_bits_are_labeled_as_the_c_program_labels_them() {
    let labels = LEAF1_TIME_BITS
        .iter()
        .chain([&TSC_ADJUST_BIT, &RDTSCP_BIT])
        .map(FeatureBit::label)
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            "CPUID.1:ECX[31] (hypervisor)",
            "CPUID.1:ECX[24] (TSC-deadline)",
            "CPUID.1:ECX[15] (PDCM)",
            "CPUID.1:EDX[4] (TSC)",
            "CPUID.7.0:EBX[1] (TSC_ADJUST)",
            "CPUID.80000001:EDX[27] (RDTSCP)",
        ]
    );
}

#[test]
fn msr_diagnostics_name_the_registers_in_hexadecimal() {
    assert_eq!(format!("{:#010x}", msr::HV_VP_INDEX), "0x40000002");
    assert_eq!(format!("{:#x}", msr::IA32_TSC_DEADLINE), "0x6e0");
    assert_eq!(MsrFile::path(3), "/dev/cpu/3/msr");
}

#[test]
fn amd_topology_rejects_bsp_identity_on_an_ap_and_non_flat_topologies() {
    let cpu = 3;
    let valid = CpuidResult {
        eax: 3,
        ebx: 0xffff_0003,
        ecx: 0xffff_f800,
        edx: u32::MAX,
    };
    assert!(check_amd_topology(cpu, valid).is_ok());
    for invalid in [
        CpuidResult { eax: 0, ..valid },
        CpuidResult { ebx: 0, ..valid },
        CpuidResult {
            ebx: 0x103,
            ..valid
        },
        CpuidResult { ecx: 1, ..valid },
        CpuidResult {
            ecx: 0x100,
            ..valid
        },
    ] {
        assert!(check_amd_topology(cpu, invalid).is_err());
    }
}

#[test]
fn config_msrs_reject_ignored_writes_and_wrong_faults() {
    let fixed = |reg| if reg == msr::AMD_HWCR { 1 << 24 } else { 2 };
    let read = |reg| Ok(fixed(reg));
    let write = |reg, value| {
        if value == fixed(reg) {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    };
    assert!(check_amd_config_msrs(true, read, write).is_ok());
    assert!(check_amd_config_msrs(true, read, |_, _| Ok(())).is_err());
    assert!(check_amd_config_msrs(true, |_| Ok(0), write).is_err());

    let fault = |_| Err(Errno::EIO);
    assert!(check_amd_config_msrs(false, fault, |_, _| Err(Errno::EIO)).is_ok());
    assert!(check_amd_config_msrs(false, fault, write).is_err());
    assert!(check_amd_config_msrs(false, fault, |_, _| Err(Errno::EPERM)).is_err());
}

#[test]
fn config_msr_mismatches_name_the_access_on_one_line() {
    let fixed = |reg| if reg == msr::AMD_HWCR { 1 << 24 } else { 2 };
    let read = |reg| Ok(fixed(reg));
    let write = |reg, value| {
        if value == fixed(reg) {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    };
    let fault = |_| Err(Errno::EIO);
    let wrong_de_cfg = |reg| {
        Ok(if reg == msr::AMD_DE_CFG {
            6
        } else {
            fixed(reg)
        })
    };
    // A VMM that faults the write of 0 but applies it.
    let cleared = std::cell::Cell::new(false);
    let clearing_read = |reg| Ok(if cleared.get() { 0 } else { fixed(reg) });
    let clearing_write = |reg, value| {
        cleared.set(value == 0);
        write(reg, value)
    };
    let cases = [
        (
            check_amd_config_msrs(true, |_| Ok(0), write),
            "MSR 0xc0010015 is 0x0 (error 0), expected 0x1000000",
        ),
        (
            check_amd_config_msrs(true, fault, write),
            "MSR 0xc0010015 is 0x0 (error -5), expected 0x1000000",
        ),
        (
            check_amd_config_msrs(true, wrong_de_cfg, write),
            "MSR 0xc0011029 is 0x6 (error 0), expected 0x2",
        ),
        (
            check_amd_config_msrs(true, read, |_, _| Err(Errno::EIO)),
            "write of 0x1000000 to MSR 0xc0010015 failed (error -5)",
        ),
        (
            check_amd_config_msrs(true, read, |_, _| Ok(())),
            "write of 0x0 to MSR 0xc0010015 did not fail with EIO (error 0)",
        ),
        (
            check_amd_config_msrs(true, clearing_read, clearing_write),
            "MSR 0xc0010015 is 0x0 (error 0), expected 0x1000000",
        ),
        (
            check_amd_config_msrs(false, read, write),
            "read of MSR 0xc0010015 did not fail with EIO (error 0)",
        ),
        (
            check_amd_config_msrs(false, fault, write),
            "write of 0x1000000 to MSR 0xc0010015 did not fail with EIO (error 0)",
        ),
        (
            check_amd_config_msrs(false, fault, |_, _| Err(Errno::EPERM)),
            "write of 0x1000000 to MSR 0xc0010015 did not fail with EIO (error -1)",
        ),
    ];
    for (outcome, detail) in cases {
        assert_eq!(outcome, Err(detail.to_owned()));
    }
}
