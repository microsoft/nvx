//! The Hyper-V reference TSC page, through which the kernel reads its clock when its clocksource
//! is `hyperv_clocksource_tsc_page`, and the guest's reads of reference time through it.
//!
//! The page holds a sequence number, a scale, and an offset, from which reference time, in 100 ns
//! units, is `((TSC * scale) >> 64) + offset`. A reader takes the TSC between two reads of the
//! sequence number, and reads again while they differ, since the hypervisor was then updating
//! the page. A sequence number of 0 marks the page invalid, which the NVX kernel treats as fatal.
//!
//! The kernel maps the page read-only into every process for its vDSO, as the second page of the
//! `[vvar_vclock]` mapping (`VDSO_PAGE_HVCLOCK_OFFSET` in Linux's
//! `arch/x86/include/asm/vdso/vsyscall.h`), but backs it only once its clocksource used the page:
//! a read before then raises `SIGBUS`. So [`ReferencePage::find`] returns the page only while it
//! is the current clocksource, from when the kernel backs it for the process's lifetime.

use std::ffi::CStr;
use std::sync::atomic::{Ordering, compiler_fence};

use super::x86;
use super::{Errno, kernel, page_size, read_file, read_line};

/// The clocksource that reads the reference TSC page.
pub(crate) const REFERENCE_CLOCKSOURCE: &[u8] = b"hyperv_clocksource_tsc_page";
/// The rate of reference time, in Hz: one tick per 100 ns.
pub(crate) const REFERENCE_HZ: u64 = 10_000_000;
/// The calling process's memory mappings.
const MAPPINGS: &CStr = c"/proc/self/maps";
/// The name that `/proc/self/maps` gives the mapping of the vDSO's clock pages.
const VCLOCK_MAPPING: &[u8] = b"[vvar_vclock]";
/// The page's index within that mapping, Linux's `VDSO_PAGE_HVCLOCK_OFFSET`.
const PAGE_INDEX: usize = 1;
/// The offset of the page's sequence number, a `u32`.
const SEQUENCE_OFFSET: usize = 0;
/// The offset of the page's scale, a `u64`.
const SCALE_OFFSET: usize = 8;
/// The offset of the page's offset, an `i64`.
const OFFSET_OFFSET: usize = 16;

/// The reference TSC page that the kernel maps into the calling process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReferencePage {
    /// The page's address.
    address: usize,
}

impl ReferencePage {
    /// Finds the page in the calling process's mappings, which fails with `ENODEV` unless the
    /// kernel's current clocksource is the page, with `ENOENT` when no mapping holds it, and
    /// with the error of a read of the clocksource or the mappings.
    pub(crate) fn find() -> Result<Self, Errno> {
        if read_line(kernel::CURRENT_CLOCKSOURCE)? != REFERENCE_CLOCKSOURCE {
            return Err(Errno::ENODEV);
        }
        let page_size = page_size().ok_or(Errno::EINVAL)?;
        let address = page_address(&read_file(MAPPINGS)?, page_size).ok_or(Errno::ENOENT)?;
        Ok(Self { address })
    }

    /// Reads reference time through the page, in 100 ns units, or returns `None` when the
    /// page is invalid.
    pub(crate) fn read(&self) -> Option<u64> {
        let load_sequence = || {
            // SAFETY: `find` found the page in a mapping that the kernel backs, read-only, for the
            // process's lifetime, since its clocksource used the page; the field lies within the
            // page, aligned. The hypervisor writes the page, so the load is volatile.
            unsafe {
                std::ptr::with_exposed_provenance::<u32>(self.address + SEQUENCE_OFFSET)
                    .read_volatile()
            }
        };
        loop {
            let sequence = load_sequence();
            if sequence == 0 {
                return None;
            }
            // x86 keeps loads in order, so ordering the loads of the page against each other,
            // as Linux's `smp_rmb` does there, takes only a compiler barrier.
            compiler_fence(Ordering::Acquire);
            // SAFETY: as for the sequence number.
            let (scale, offset) = unsafe {
                (
                    std::ptr::with_exposed_provenance::<u64>(self.address + SCALE_OFFSET)
                        .read_volatile(),
                    std::ptr::with_exposed_provenance::<u64>(self.address + OFFSET_OFFSET)
                        .read_volatile(),
                )
            };
            let tsc = x86::rdtsc_lfence();
            compiler_fence(Ordering::Acquire);
            if load_sequence() == sequence {
                return Some(reference_time(tsc, scale, offset));
            }
        }
    }
}

/// Returns reference time, in 100 ns units, at `tsc`, by a page with `scale` and `offset`, the
/// latter of which the page stores as a signed number in two's complement, so the sum wraps.
pub(crate) fn reference_time(tsc: u64, scale: u64, offset: u64) -> u64 {
    (((u128::from(tsc) * u128::from(scale)) >> 64) as u64).wrapping_add(offset)
}

/// Returns the address of the reference TSC page, the page of index [`PAGE_INDEX`] in the
/// `[vvar_vclock]` mapping, from `maps`, the text of `/proc/self/maps`, whose lines give a
/// mapping's range in hexadecimal and end with its name, or `None` when no mapping of that name
/// holds the page.
pub(crate) fn page_address(maps: &[u8], page_size: usize) -> Option<usize> {
    let line = maps
        .split(|&byte| byte == b'\n')
        .find(|line| line.ends_with(VCLOCK_MAPPING))?;
    let range = line.split(|&byte| byte == b' ').next()?;
    let dash = range.iter().position(|&byte| byte == b'-')?;
    let hex = |text: &[u8]| usize::from_str_radix(std::str::from_utf8(text).ok()?, 16).ok();
    let (start, end) = (hex(&range[..dash])?, hex(&range[dash + 1..])?);
    let address = start.checked_add(PAGE_INDEX * page_size)?;
    (address.checked_add(page_size)? <= end && start % page_size == 0).then_some(address)
}

#[cfg(test)]
mod tests;
