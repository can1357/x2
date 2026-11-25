//! Reading memory of this process that may not be mapped, without faulting: the kernel copies
//! it (`mach_vm_read_overwrite` on macOS, `process_vm_readv` on Linux) and reports what it
//! could not read. The crash report walks frame chains and the minidump copies stacks and code
//! this way; a corrupt pointer then ends a walk instead of faulting inside the handler.

/// The page granularity reads are split at: a read stops at the first page it cannot read.
const PAGE: u64 = 4096;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_vm_read_overwrite(
        task: u32,
        address: u64,
        size: u64,
        data: u64,
        actual: *mut u64,
    ) -> i32;
    /// The task port of this process (`mach_task_self()` is a C macro reading it).
    static mach_task_self_: u32;
}

/// Copies one span that does not cross a page boundary into `out`; whether all of it was
/// readable.
#[cfg(target_os = "macos")]
fn read_span(address: u64, out: &mut [u8]) -> bool {
    let mut actual = 0;
    // SAFETY: `out` is a live writable buffer of `out.len()` bytes; Mach validates the source.
    let result = unsafe {
        mach_vm_read_overwrite(
            mach_task_self_,
            address,
            out.len() as u64,
            out.as_mut_ptr().addr() as u64,
            &raw mut actual,
        )
    };
    result == 0 && actual == out.len() as u64
}

/// Copies one span that does not cross a page boundary into `out`; whether all of it was
/// readable.
#[cfg(target_os = "linux")]
fn read_span(address: u64, out: &mut [u8]) -> bool {
    let local = libc::iovec {
        iov_base: out.as_mut_ptr().cast(),
        iov_len: out.len(),
    };
    let remote = libc::iovec {
        iov_base: core::ptr::with_exposed_provenance_mut(address as usize),
        iov_len: out.len(),
    };
    // SAFETY: both iovecs describe live buffers of the given lengths (the remote one is only
    // read by the kernel, which checks its mapping).
    let copied = unsafe {
        libc::process_vm_readv(libc::getpid(), &raw const local, 1, &raw const remote, 1, 0)
    };
    usize::try_from(copied).is_ok_and(|copied| copied == out.len())
}

/// Copies the bytes at `address` into `out` up to the first page that cannot be read; the
/// number of bytes copied (a prefix of `out`).
pub fn read(address: u64, out: &mut [u8]) -> usize {
    let mut done = 0;
    while done < out.len() {
        let at = address.wrapping_add(done as u64);
        let room = (PAGE - at % PAGE) as usize;
        let span = room.min(out.len() - done);
        if !read_span(at, &mut out[done..done + span]) {
            break;
        }
        done += span;
    }
    done
}

/// The 8-byte word at `address`, if it can be read.
pub fn word(address: u64) -> Option<u64> {
    let mut bytes = [0; 8];
    (read(address, &mut bytes) == 8).then(|| u64::from_ne_bytes(bytes))
}

/// Whether every byte of `[address, address + len)` can be read.
pub fn readable(address: u64, len: u64) -> bool {
    let end = address.saturating_add(len);
    let mut at = address;
    let mut byte = [0];
    while at < end {
        if !read_span(at, &mut byte) {
            return false;
        }
        at = (at / PAGE + 1) * PAGE;
    }
    true
}
