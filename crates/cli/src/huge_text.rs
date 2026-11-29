//! Backs the executable's machine code with 2 MiB pages where the kernel can.
//!
//! x2's text is ~27 MB and the interpreter, runtime and JIT helpers jump all over it, so with
//! 4 KiB pages instruction fetch keeps missing the iTLB. Linux executables link with 2 MiB
//! congruent segments (`crates/cli/build.rs`), and [`install`] has the kernel map the 2 MiB
//! aligned part of the text segment with huge pages (`MADV_COLLAPSE`). The mapping stays
//! file-backed, so profilers and the crash handler still find the executable behind every
//! address. The kernel can do this only for files whose page cache holds large folios: xfs's
//! does; btrfs's does not unless built with `CONFIG_BTRFS_EXPERIMENTAL`, and there the advice
//! fails and the 4 KiB mapping stays. Once one process has collapsed the text, the page cache
//! keeps the huge folios and later processes only map them.

use std::ffi::c_int;

/// `MADV_COLLAPSE` (Linux 6.1), absent from the libc crate.
const MADV_COLLAPSE: c_int = 25;
/// The PMD size of x86-64.
const HUGE: usize = 2 << 20;

/// Maps the executable's 2 MiB-aligned text with huge pages when the filesystem allows it.
pub fn install() {
    let mut range = (0usize, 0usize);
    // SAFETY: the callback only reads the program headers `dl_iterate_phdr` passes it.
    unsafe { libc::dl_iterate_phdr(Some(text_segment), (&raw mut range).cast()) };
    let start = range.0.next_multiple_of(HUGE);
    let end = range.1 & !(HUGE - 1);
    if start < end {
        // SAFETY: the range lies inside the executable's own read-only text mapping; the advice
        // changes only which pages back it. Failure leaves the 4 KiB mapping, which is fine.
        unsafe { libc::madvise(start as *mut _, end - start, MADV_COLLAPSE) };
    }
}

/// `dl_iterate_phdr`'s callback: records the main program's executable `PT_LOAD` range and
/// stops (the main program comes first).
unsafe extern "C" fn text_segment(
    info: *mut libc::dl_phdr_info,
    _: usize,
    data: *mut libc::c_void,
) -> c_int {
    // SAFETY: `dl_iterate_phdr` passes a valid `info` for the duration of the call, and
    // `data` is [`install`]'s `range`.
    let (info, range) = unsafe { (&*info, &mut *data.cast::<(usize, usize)>()) };
    // SAFETY: `dlpi_phdr` points at `dlpi_phnum` program headers.
    let headers =
        unsafe { std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) };
    if let Some(text) = headers
        .iter()
        .find(|h| h.p_type == libc::PT_LOAD && h.p_flags & libc::PF_X != 0)
    {
        let start = info.dlpi_addr as usize + text.p_vaddr as usize;
        *range = (start, start + text.p_memsz as usize);
    }
    1
}
