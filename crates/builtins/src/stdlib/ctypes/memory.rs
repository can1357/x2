//! C memory blocks owned by a hidden Python object: the `wchar_t` copy of a `str` passed
//! as `c_wchar_p`, a structure copied for a by-value call (CPython's `PyMem` capsules and
//! `StructParam_Type`). The object keeps the memory valid while something references it.

use core::ptr::{self, NonNull};

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{ErrArg, Exc, PyResult, Rt, TypeFlags, native};
use vm::VmThread;

/// An owned, zero-initialised `malloc` block.
pub struct Block {
    data: NonNull<u8>,
    size: usize,
}

impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: `data` came from `calloc` and is freed exactly once.
        unsafe { libc::free(self.data.as_ptr().cast()) };
    }
}

// SAFETY: no GC references; destruction frees only the owned block.
unsafe impl native::NativeObject for Block {
    fn external_bytes(&self) -> usize {
        self.size
    }
}

/// `calloc(size, 1)` (at least one byte, 16-byte aligned); `MemoryError` when it fails.
pub fn calloc(rt: &mut Rt, size: usize) -> PyResult<NonNull<u8>> {
    // SAFETY: `calloc` has no preconditions.
    let data = unsafe { libc::calloc(size.max(1), 1) }.cast::<u8>();
    NonNull::new(data).ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))
}

/// A new zeroed block of `size` bytes: the owner object and the block's address.
pub fn new_block(rt: &mut Rt, size: usize) -> PyResult<(Value, *mut u8)> {
    let data = calloc(rt, size)?;
    let ty = super::registered(rt, &super::BLOCK);
    let owner = native::alloc(rt, ty, Block { data, size })?;
    Ok((owner, data.as_ptr()))
}

/// A new block holding a copy of `size` bytes at `source`.
///
/// # Safety
/// `source` is readable for `size` bytes.
pub unsafe fn copy_block(
    rt: &mut Rt,
    source: *const u8,
    size: usize,
) -> PyResult<(Value, *mut u8)> {
    let (owner, data) = new_block(rt, size)?;
    // SAFETY: caller contract for the source; the block holds `size` bytes.
    unsafe { ptr::copy_nonoverlapping(source, data, size) };
    Ok((owner, data))
}

/// Creates the hidden block owner type.
pub fn init_type(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "MemoryBlock",
            module: "_ctypes",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&super::BLOCK, ty);
    Ok(())
}
