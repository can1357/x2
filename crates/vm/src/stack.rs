//! The value stack's reserved region (PLAN.md §2.5, F1).
//!
//! One mapping per thread, reserved once and never moved, so `BASE` pointers stay valid for
//! the life of a frame and the collector can scan `[start, top)` linearly. The usable part is
//! readable and writable and starts zeroed (zero bits are the float `0.0`, a valid `Value`);
//! one inaccessible guard page follows it, so a frame that overruns the `ENTER` check faults
//! instead of corrupting memory.

use core::ptr::{NonNull, null_mut};
use std::io;

use abi::Value;

/// Usable bytes of every thread's value stack.
pub const STACK_BYTES: usize = 64 << 20;

/// A reserved value-stack mapping: `[start, end)` usable, then one guard page.
#[derive(Debug)]
pub struct StackRegion {
    /// First byte of the mapping.
    base: NonNull<u8>,
    /// Bytes mapped, guard page included.
    mapped: usize,
    /// Bytes usable for slots.
    usable: usize,
}

impl StackRegion {
    /// Maps `usable` bytes (rounded up to whole pages) of zeroed slots followed by a guard page.
    pub fn reserve(usable: usize) -> io::Result<Self> {
        let page = page_size();
        let usable = usable.next_multiple_of(page);
        let mapped = usable + page;
        // SAFETY: a fresh anonymous private mapping touches no existing memory.
        let base = unsafe {
            libc::mmap(
                null_mut(),
                mapped,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(base) = NonNull::new(base.cast::<u8>()) else {
            return Err(io::Error::other("mmap returned null"));
        };
        // SAFETY: the guard page is the last page of the mapping created above.
        let guarded =
            unsafe { libc::mprotect(base.as_ptr().add(usable).cast(), page, libc::PROT_NONE) };
        if guarded != 0 {
            let error = io::Error::last_os_error();
            // SAFETY: unmaps exactly the mapping created above, which nothing references yet.
            unsafe { libc::munmap(base.as_ptr().cast(), mapped) };
            return Err(error);
        }
        Ok(Self {
            base,
            mapped,
            usable,
        })
    }

    /// First slot.
    pub const fn start(&self) -> *mut Value {
        self.base.as_ptr().cast()
    }

    /// One past the last usable slot; the guard page starts here.
    pub const fn end(&self) -> *mut Value {
        // SAFETY: `usable` bytes from `base` lie inside the mapping.
        unsafe { self.base.as_ptr().add(self.usable).cast() }
    }
}

impl Drop for StackRegion {
    fn drop(&mut self) {
        // SAFETY: the region owns this mapping; the thread state that used it is gone.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.mapped) };
    }
}

/// The system page size.
fn page_size() -> usize {
    // SAFETY: `sysconf` has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).unwrap_or(1 << 14)
}

#[cfg(test)]
mod tests {
    use abi::Value;

    use super::StackRegion;

    #[test]
    fn region_is_zeroed_writable_and_rounded_to_pages() {
        let region = StackRegion::reserve(1000).expect("reserve");
        let slots = region.end().addr() - region.start().addr();
        assert!(slots >= 1000 && slots.is_multiple_of(4096), "{slots} bytes");
        // SAFETY: both slots are inside the usable part of the mapping.
        unsafe {
            assert_eq!(region.start().read().to_bits(), 0);
            let last = region.end().sub(1);
            assert_eq!(last.read().to_bits(), 0);
            last.write(Value::NONE);
            assert_eq!(last.read(), Value::NONE);
        }
    }

    #[test]
    fn guard_page_faults() {
        let region = StackRegion::reserve(1 << 16).expect("reserve");
        // SAFETY: the child only writes into the guard page (which must kill it) and exits
        // without touching any state shared with the parent's other threads.
        unsafe {
            let child = libc::fork();
            assert!(child >= 0, "fork failed");
            if child == 0 {
                region.end().cast::<u64>().write_volatile(1);
                libc::_exit(0);
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &raw mut status, 0), child);
            assert!(
                libc::WIFSIGNALED(status),
                "writing the guard page did not fault (status {status})"
            );
        }
    }
}
