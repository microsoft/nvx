//! Checks of the reference TSC page's arithmetic, of its lookup in the process's mappings, and,
//! on a build host whose clocksource is the page, of reads through it.

use super::*;

/// A `/proc/self/maps` excerpt of a process that Linux 7.3 started, without the stack.
const MAPS: &[u8] = b"\
55d0c0a00000-55d0c0a48000 r--p 00000000 fd:01 1043          /usr/bin/nvx-time
7ffd5a5f4000-7ffd5a5f8000 r--p 00000000 00:00 0                          [vvar]
7ffd5a5f8000-7ffd5a5fa000 r--p 00000000 00:00 0                          [vvar_vclock]
7ffd5a5fa000-7ffd5a5fc000 r-xp 00000000 00:00 0                          [vdso]
";

#[test]
fn the_page_is_the_second_page_of_the_vclock_mapping() {
    assert_eq!(page_address(MAPS, 4096), Some(0x7ffd_5a5f_9000));
}

#[test]
fn no_page_without_a_whole_aligned_vclock_mapping() {
    let one_page = b"7ffd5a5f8000-7ffd5a5f9000 r--p 00000000 00:00 0   [vvar_vclock]\n";
    assert_eq!(page_address(one_page, 4096), None);
    let unaligned = b"7ffd5a5f8100-7ffd5a5fa100 r--p 00000000 00:00 0   [vvar_vclock]\n";
    assert_eq!(page_address(unaligned, 4096), None);
    let malformed = b"7ffd5a5f8000_7ffd5a5fa000 r--p 00000000 00:00 0   [vvar_vclock]\n";
    assert_eq!(page_address(malformed, 4096), None);
    let not_hex = b"7ffd5a5f8000-7ffd5a5fz000 r--p 00000000 00:00 0   [vvar_vclock]\n";
    assert_eq!(page_address(not_hex, 4096), None);
    let older = b"7ffd5a5f4000-7ffd5a5f8000 r--p 00000000 00:00 0   [vvar]\n";
    assert_eq!(page_address(older, 4096), None);
    assert_eq!(page_address(b"", 4096), None);
}

#[test]
fn reference_time_scales_the_tsc_and_adds_the_signed_offset() {
    // A page for a 2.9184 GHz TSC counts 10 MHz: one second of TSC is 10^7 ticks, less the
    // scale's rounding down.
    let tsc_hz = 2_918_400_840_u128;
    let scale = ((u128::from(REFERENCE_HZ) << 64) / tsc_hz) as u64;
    assert_eq!(reference_time(tsc_hz as u64, scale, 0), 9_999_999);
    assert_eq!(reference_time(tsc_hz as u64, scale, 1_000), 10_000_999);
    assert_eq!(
        reference_time(tsc_hz as u64, scale, (-5_i64) as u64),
        9_999_994
    );
    assert_eq!(reference_time(0, u64::MAX, u64::MAX), u64::MAX);
}

#[test]
fn the_page_is_read_only_while_it_is_the_clocksource() {
    match ReferencePage::find() {
        // The build host's kernel reads another clocksource, or maps no `[vvar_vclock]`.
        Err(error) => assert!(matches!(error, Errno::ENODEV | Errno::ENOENT), "{error}"),
        Ok(page) => {
            let first = page.read().expect("the current clocksource is valid");
            let second = page.read().expect("the current clocksource is valid");
            assert!(first <= second, "{first} then {second}");
        }
    }
}
