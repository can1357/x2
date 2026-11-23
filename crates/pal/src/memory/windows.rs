use super::{Access, NonNull, io};
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ptr;
use std::sync::LazyLock;

const COMMIT: u32 = 0x1000;
const RESERVE: u32 = 0x2000;
const DECOMMIT: u32 = 0x4000;
const RELEASE: u32 = 0x8000;

#[repr(C)]
struct SystemInfo {
    architecture: u32,
    page_size: u32,
    min: *mut c_void,
    max: *mut c_void,
    processor_mask: usize,
    processor_count: u32,
    processor_type: u32,
    granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

#[repr(C)]
struct AddressRequirements {
    min: *mut c_void,
    max: *mut c_void,
    align: usize,
}

#[repr(C)]
struct ExtendedParameter {
    kind: u64,
    pointer: *mut c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemInfo(info: *mut SystemInfo);
    fn VirtualAlloc(base: *mut c_void, size: usize, kind: u32, protection: u32) -> *mut c_void;
    fn VirtualFree(base: *mut c_void, size: usize, kind: u32) -> i32;
    fn VirtualProtect(base: *mut c_void, size: usize, protection: u32, previous: *mut u32) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn FlushInstructionCache(process: *mut c_void, base: *const c_void, size: usize) -> i32;
}

// Windows 10 1803 / Server 2019 or later.
#[link(
    name = "api-ms-win-core-memory-l1-1-6.dll",
    kind = "raw-dylib",
    modifiers = "+verbatim"
)]
unsafe extern "system" {
    fn VirtualAlloc2(
        process: *mut c_void,
        base: *mut c_void,
        size: usize,
        kind: u32,
        protection: u32,
        parameters: *mut ExtendedParameter,
        count: u32,
    ) -> *mut c_void;
}

static SYSTEM: LazyLock<(usize, usize, usize)> = LazyLock::new(|| {
    let mut info = MaybeUninit::<SystemInfo>::uninit();
    // SAFETY: GetSystemInfo fills the output structure.
    let info = unsafe {
        GetSystemInfo(info.as_mut_ptr());
        info.assume_init()
    };
    (
        info.page_size as usize,
        info.granularity as usize,
        info.max.addr(),
    )
});

/// Returns the cached OS page size.
#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
pub fn page_size() -> usize {
    SYSTEM.0
}

const fn protection(access: Access) -> u32 {
    match access {
        Access::Reserved => 1,
        Access::ReadWrite => 4,
        Access::ReadExecute => 0x20,
    }
}

const fn allocation(access: Access) -> u32 {
    match access {
        Access::Reserved => RESERVE,
        Access::ReadWrite | Access::ReadExecute => RESERVE | COMMIT,
    }
}

/// Maps zero-filled pages or reserves inaccessible address space.
pub fn allocate(len: usize, access: Access) -> io::Result<NonNull<u8>> {
    // SAFETY: null requests a fresh mapping.
    let base =
        unsafe { VirtualAlloc(ptr::null_mut(), len, allocation(access), protection(access)) };
    NonNull::new(base.cast()).ok_or_else(io::Error::last_os_error)
}

/// Maps aligned pages whose end is at most `limit` (exclusive upper address bound).
pub fn allocate_below(
    len: usize,
    align: usize,
    limit: usize,
    access: Access,
) -> io::Result<NonNull<u8>> {
    let (_, granularity, highest) = *SYSTEM;
    let end = limit.min(highest.saturating_add(1)) & !(granularity - 1);
    if end <= len {
        return Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "address range too small",
        ));
    }
    let mut requirements = AddressRequirements {
        min: ptr::null_mut(),
        max: ptr::without_provenance_mut(end - 1),
        align: if align > granularity { align } else { 0 },
    };
    let mut parameter = ExtendedParameter {
        kind: 1,
        pointer: (&raw mut requirements).cast(),
    };
    // SAFETY: the initialized parameter and its address requirements outlive the call.
    let base = unsafe {
        VirtualAlloc2(
            ptr::null_mut(),
            ptr::null_mut(),
            len,
            allocation(access),
            protection(access),
            &raw mut parameter,
            1,
        )
    };
    NonNull::new(base.cast()).ok_or_else(io::Error::last_os_error)
}

/// Releases a whole reservation. `base` must be the original reservation start.
///
/// # Safety
/// Caller owns the whole reservation and relinquishes every access to it.
pub unsafe fn release(base: NonNull<u8>, _: usize) -> io::Result<()> {
    // SAFETY: caller relinquishes the whole mapping at its original base.
    status(unsafe { VirtualFree(base.as_ptr().cast(), 0, RELEASE) })
}

pub(super) unsafe fn commit(base: NonNull<u8>, len: usize) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    // SAFETY: caller owns the reservation.
    let address = unsafe {
        VirtualAlloc(
            base.as_ptr().cast(),
            len,
            COMMIT,
            protection(Access::ReadWrite),
        )
    };
    if address.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Changes protection on committed pages.
/// # Safety
/// Caller owns and synchronizes access to the committed, page-aligned range.
pub unsafe fn protect(base: NonNull<u8>, len: usize, access: Access) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    let mut previous = 0;
    // SAFETY: caller owns the committed range and the output is writable.
    status(unsafe {
        VirtualProtect(
            base.as_ptr().cast(),
            len,
            protection(access),
            &raw mut previous,
        )
    })
}

/// Decommits pages without releasing the address reservation.
///
/// # Safety
/// Caller owns and relinquishes access to the entire page-aligned range.
pub unsafe fn discard(base: NonNull<u8>, len: usize) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    // SAFETY: caller owns the range; nonzero length prevents decommitting the whole reservation.
    status(unsafe { VirtualFree(base.as_ptr().cast(), len, DECOMMIT) })
}

/// Synchronizes newly written instructions with instruction fetch.
///
/// # Safety
/// The range must be live and readable for the duration of the call.
pub unsafe fn flush_instruction_cache(base: NonNull<u8>, len: usize) -> io::Result<()> {
    // SAFETY: the pseudo-handle is valid and caller owns the code range.
    status(unsafe { FlushInstructionCache(GetCurrentProcess(), base.as_ptr().cast(), len) })
}

fn status(code: i32) -> io::Result<()> {
    if code == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
