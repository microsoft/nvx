use super::*;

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
        read_kernel_file(CheckId::C9, kernel::COMMAND_LINE),
        Ok(std::fs::read("/proc/cmdline").expect("read the kernel command line"))
    );
    assert_eq!(
        read_kernel_file(CheckId::C7, c"/proc/nvx-time-missing"),
        Err(Failure::new(
            CheckId::C7,
            "read /proc/nvx-time-missing: No such file or directory"
        ))
    );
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
