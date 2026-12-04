use super::*;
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
    assert!(detail.contains(&format!("cpu {cpu} ")), "{detail}");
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
