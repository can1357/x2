//! Entering `WebAssembly` code and unwinding out of it on a trap, without signals or Rust
//! unwinding.
//!
//! [`enter_wasm`] records the machine state of a naked entry function (`wasm_enter_asm`)
//! in a [`TrapBuf`] on the Rust stack, links it as the thread's innermost entry
//! (`ACTIVE_TRAP_BUF`) and calls an export trampoline. A trap anywhere below —
//! AOT code calling [`wasm_raise_trap`] directly or through the trap helper, or a runtime
//! helper after its own cleanup — stores the trap code in the innermost buffer and
//! `wasm_longjmp_trap` restores the recorded stack pointer and callee-saved registers and
//! resumes inside `wasm_enter_asm`, which returns "trapped" to `enter_wasm`. Buffers chain
//! through [`TrapBuf::prev`], so `WebAssembly` → host → `WebAssembly` re-entry nests: a trap
//! lands in the innermost entry and the outer one continues.
//!
//! The discarded frames between the trap and the entry must own nothing that needs
//! dropping: AOT frames own nothing, and runtime helpers finish all Rust work (dropping every
//! guard and allocation) before calling [`wasm_raise_trap`].
//!
//! ## Machine state (`TrapBuf::regs`)
//!
//! - arm64: `regs[0..10]` = x19–x28, `regs[10]` = x29, `regs[11]` = x30, `regs[12]` = sp,
//!   `regs[13..21]` = d8–d15, `regs[21]` = recovery pc. x18 (platform register) is never
//!   touched.
//! - x86-64: `regs[0..6]` = rbx, rbp, r12, r13, r14, r15, `regs[6]` = rsp, `regs[7]` = recovery
//!   rip. The entry and the trap jump are `extern "sysv64"` on every OS, so on Windows the
//!   Rust caller itself preserves rdi, rsi and xmm6–xmm15, which Win64 makes callee-saved.
//!
//! Before calling the trampoline the entry pins `VMCTX` (x19 / r12) and loads `MEM_BASE`
//! (x20 / r13) and `MEM_SIZE` (x21 / r14) from the `VmCtx`.

use core::arch::naked_asm;
use core::cell::Cell;
use core::mem::offset_of;
use core::ptr;

use crate::runtime::vmctx::{OFF_MEM_BASE, OFF_MEM_SIZE, VmCtx};
use crate::types::Trap;

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("the WebAssembly runtime supports only aarch64 and x86-64");

/// Saved machine state of one active [`enter_wasm`], the target of a trap.
#[repr(C)]
#[derive(Debug)]
pub struct TrapBuf {
    /// The next outer active entry on this thread (null for the outermost).
    pub prev: *mut Self,
    /// Callee-saved registers, stack pointer and recovery address (see the module docs).
    pub regs: [u64; 22],
    /// The trap code stored by [`wasm_raise_trap`].
    pub trap_code: u32,
    /// The trap payload stored by [`wasm_raise_trap`] (for example a `proc_exit` code).
    pub trap_detail: u32,
}

impl TrapBuf {
    /// An unlinked buffer with no state recorded.
    pub const fn new() -> Self {
        Self {
            prev: ptr::null_mut(),
            regs: [0; 22],
            trap_code: 0,
            trap_detail: 0,
        }
    }
}

impl Default for TrapBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// Byte offset of `regs[i]` inside a [`TrapBuf`].
const fn reg(i: usize) -> usize {
    offset_of!(TrapBuf, regs) + 8 * i
}

/// Byte offset of [`TrapBuf::trap_code`].
const OFF_TRAP_CODE: usize = offset_of!(TrapBuf, trap_code);

const _: () = assert!(offset_of!(TrapBuf, prev) == 0);
const _: () = assert!(offset_of!(TrapBuf, regs) == 8);
const _: () = assert!(OFF_TRAP_CODE == 184);
const _: () = assert!(offset_of!(TrapBuf, trap_detail) == 188);
const _: () = assert!(size_of::<TrapBuf>() == 192);
// Every slot offset the arm64 `stp`/`ldp` pairs use must be a multiple of 8 within imm7 * 8.
const _: () = assert!(reg(21) + 8 <= 504);
// The arm64 entry loads `MEM_BASE` and `MEM_SIZE` with one `ldp`.
const _: () = assert!(OFF_MEM_SIZE == OFF_MEM_BASE + 8);

/// Slots of [`TrapBuf::regs`] used by the arm64 entry.
#[cfg(target_arch = "aarch64")]
mod slot {
    pub const X19: usize = super::reg(0);
    pub const X21: usize = super::reg(2);
    pub const X23: usize = super::reg(4);
    pub const X25: usize = super::reg(6);
    pub const X27: usize = super::reg(8);
    pub const X29: usize = super::reg(10);
    pub const SP: usize = super::reg(12);
    pub const D8: usize = super::reg(13);
    pub const D10: usize = super::reg(15);
    pub const D12: usize = super::reg(17);
    pub const D14: usize = super::reg(19);
    pub const PC: usize = super::reg(21);
}

/// Slots of [`TrapBuf::regs`] used by the x86-64 entry.
#[cfg(target_arch = "x86_64")]
mod slot {
    pub const RBX: usize = super::reg(0);
    pub const RBP: usize = super::reg(1);
    pub const R12: usize = super::reg(2);
    pub const R13: usize = super::reg(3);
    pub const R14: usize = super::reg(4);
    pub const R15: usize = super::reg(5);
    pub const RSP: usize = super::reg(6);
    pub const RIP: usize = super::reg(7);
}

thread_local! {
    /// The innermost active entry's buffer on this thread (null outside `WebAssembly`).
    static ACTIVE_TRAP_BUF: Cell<*mut TrapBuf> = const { Cell::new(ptr::null_mut()) };
    /// The stack limit of the innermost active entry (0 outside `WebAssembly`), so nested
    /// entries — of any instance — never extend the stack budget.
    static ACTIVE_STACK_LIMIT: Cell<usize> = const { Cell::new(0) };
    /// The lowest address of this thread's stack (0 until first asked).
    static THREAD_STACK_LOW: Cell<usize> = const { Cell::new(0) };
    /// The lowest address down to which this thread's stack is known to be committed
    /// (`usize::MAX` until [`commit_stack_to`] first runs).
    #[cfg(windows)]
    static STACK_COMMITTED_LOW: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// Uniform C signature of a compiled export trampoline: `args_and_results` holds the raw
/// parameters on entry and the raw results on return.
pub type WasmTrampolineFn = unsafe extern "C" fn(vmctx: *mut VmCtx, args_and_results: *mut u64);

/// Native stack `WebAssembly` code may use below the entry point of [`enter_wasm`] (less when
/// the thread's stack or an enclosing entry's budget is smaller).
pub const DEFAULT_WASM_STACK_BYTES: usize = 1024 * 1024;

/// Stack kept free above the thread's lowest stack address for the runtime helpers and host
/// functions that `WebAssembly` code calls at its stack limit.
const STACK_RESERVE_BYTES: usize = 256 * 1024;

/// The current stack pointer.
#[inline(always)]
fn current_sp() -> usize {
    let sp: usize;
    #[cfg(target_arch = "aarch64")]
    // SAFETY: copies sp into a register; touches no memory or flags.
    unsafe {
        core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: copies rsp into a register; touches no memory or flags.
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    sp
}

/// The lowest address of the calling thread's stack, if the system reports it.
#[cfg(target_os = "macos")]
fn query_stack_low() -> Option<usize> {
    // SAFETY: querying the calling thread's own stack has no preconditions.
    let (high, size) = unsafe {
        let this = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(this).addr(),
            libc::pthread_get_stacksize_np(this),
        )
    };
    high.checked_sub(size)
}

/// The lowest address of the calling thread's stack, if the system reports it.
#[cfg(target_os = "linux")]
fn query_stack_low() -> Option<usize> {
    let mut attr = core::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `attr` is valid for writes; on success it is initialised and destroyed below.
    if unsafe { libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) } != 0 {
        return None;
    }
    let mut low = ptr::null_mut();
    let mut size = 0;
    // SAFETY: `attr` was initialised above and the out-pointers are valid.
    let status = unsafe { libc::pthread_attr_getstack(attr.as_ptr(), &raw mut low, &raw mut size) };
    // SAFETY: `attr` was initialised above and is not used again.
    unsafe {
        libc::pthread_attr_destroy(attr.as_mut_ptr());
    }
    (status == 0).then_some(low.addr())
}

/// The lowest address of the calling thread's stack: the deallocation base of its
/// reservation, below the guard pages and the overflow guarantee, which
/// [`STACK_RESERVE_BYTES`] has to cover.
#[cfg(windows)]
fn query_stack_low() -> Option<usize> {
    let mut low = 0;
    let mut high = 0;
    // SAFETY: both out-pointers are valid for writes; the call reads the calling thread's
    // environment block and cannot fail.
    unsafe { win32::GetCurrentThreadStackLimits(&raw mut low, &raw mut high) };
    (low != 0).then_some(low)
}

#[cfg(windows)]
mod win32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentThreadStackLimits(low_limit: *mut usize, high_limit: *mut usize);
    }
}

/// The lowest address of the calling thread's stack, if the system reports it.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
const fn query_stack_low() -> Option<usize> {
    None
}

/// The lowest address of the calling thread's stack (cached), or 1 if the system does not
/// report it.
fn thread_stack_low() -> usize {
    THREAD_STACK_LOW.with(|cell| {
        if cell.get() == 0 {
            cell.set(query_stack_low().unwrap_or(1));
        }
        cell.get()
    })
}

/// Spacing of the probes in [`commit_stack_to`]: the smallest page size of Windows on x86-64
/// and arm64, so no probe skips a page whatever the actual page size.
#[cfg(windows)]
const STACK_PROBE_BYTES: usize = 4096;

/// Commits the calling thread's stack down to `limit` by reading one byte per page, from
/// the current stack pointer downwards.
///
/// Windows commits a thread stack lazily, one guard page at a time, and an access that lands
/// below the guard page is an access violation rather than growth. AOT prologues move the
/// stack pointer by whole frames after comparing against `VmCtx::stack_limit`, without
/// probing, so every page above the limit must be committed before `WebAssembly` runs. The
/// system never decommits a thread's stack, so pages committed once stay committed and the
/// thread remembers how far down it already probed.
#[cfg(windows)]
fn commit_stack_to(limit: usize) {
    STACK_COMMITTED_LOW.with(|cell| {
        let mut addr = cell.get().min(current_sp()) & !(STACK_PROBE_BYTES - 1);
        while addr > limit {
            addr -= STACK_PROBE_BYTES;
            // SAFETY: `addr` lies in this thread's stack reservation, between the stack
            // pointer and `limit` (which `stack_limit_for` keeps at least
            // `STACK_RESERVE_BYTES` above the reservation's low end), one page below a page
            // that is already committed: the read hits committed memory or the guard page,
            // which the system then commits. The read changes no Rust-visible state.
            unsafe { probe_stack_page(addr) };
        }
        cell.set(addr);
    });
}

/// Reads the byte at `addr`.
///
/// # Safety
/// `addr` is readable or is the calling thread's stack guard page.
#[cfg(windows)]
#[inline(always)]
unsafe fn probe_stack_page(addr: usize) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: guaranteed by the caller.
    unsafe {
        core::arch::asm!(
            "ldrb {tmp:w}, [{addr}]",
            addr = in(reg) addr,
            tmp = out(reg) _,
            options(nostack, readonly, preserves_flags),
        );
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: guaranteed by the caller.
    unsafe {
        core::arch::asm!(
            "mov {tmp:l}, byte ptr [{addr}]",
            addr = in(reg) addr,
            tmp = out(reg_abcd) _,
            options(nostack, readonly, preserves_flags),
        );
    }
}

/// The stack limit for an entry whose stack pointer is `sp`; on Windows [`enter_wasm`]
/// commits the stack down to it.
fn stack_limit_for(sp: usize) -> usize {
    let budget = sp.saturating_sub(DEFAULT_WASM_STACK_BYTES);
    let floor = thread_stack_low().saturating_add(STACK_RESERVE_BYTES);
    budget.max(floor).max(ACTIVE_STACK_LIMIT.with(Cell::get))
}

/// Calls `trampoline(vmctx, args_and_results)` with `VMCTX`, `MEM_BASE` and `MEM_SIZE`
/// pinned, returning normally or with the trap that unwound it.
///
/// For the call `(*vmctx).stack_limit` is set to at most [`DEFAULT_WASM_STACK_BYTES`] below
/// the current stack pointer (never below an enclosing entry's limit or into the last
/// 256 KiB of the thread's stack), then restored, so re-entrant calls nest.
///
/// # Safety
/// `vmctx` points to a live `VmCtx` whose memory fields describe its memory 0;
/// `trampoline` is a compiled export trampoline of that instance (or a function honouring the
/// same contract: it returns normally or traps through [`wasm_raise_trap`] with only
/// drop-free frames above this call) and `args_and_results` is valid for the slots its
/// signature reads and writes.
pub unsafe fn enter_wasm(
    vmctx: *mut VmCtx,
    trampoline: WasmTrampolineFn,
    args_and_results: *mut u64,
) -> Result<(), Trap> {
    let mut buf = TrapBuf::new();
    // Every later access goes through `bufp`, which the asm and `wasm_raise_trap` also use.
    let bufp = &raw mut buf;
    let limit = stack_limit_for(current_sp());
    #[cfg(windows)]
    commit_stack_to(limit);
    let outer_limit = ACTIVE_STACK_LIMIT.replace(limit);
    // SAFETY: the caller guarantees `vmctx` is live.
    let saved_limit = unsafe { (*vmctx).stack_limit };
    // SAFETY: as above.
    unsafe {
        (*vmctx).stack_limit = limit;
    }
    let prev = ACTIVE_TRAP_BUF.replace(bufp);
    // SAFETY: `bufp` points to `buf`, alive until this function returns.
    unsafe {
        (*bufp).prev = prev;
    }
    // SAFETY: `bufp` is a live buffer linked as the innermost entry; the caller guarantees
    // `vmctx`, `trampoline` and `args_and_results`.
    let trapped = unsafe { wasm_enter_asm(bufp, vmctx, trampoline, args_and_results) };
    ACTIVE_TRAP_BUF.set(prev);
    ACTIVE_STACK_LIMIT.set(outer_limit);
    // SAFETY: the caller guarantees `vmctx` is live.
    unsafe {
        (*vmctx).stack_limit = saved_limit;
    }
    if trapped == 0 {
        Ok(())
    } else {
        // SAFETY: `bufp` still points to `buf`; `wasm_raise_trap` filled in the trap.
        let (code, detail) = unsafe { ((*bufp).trap_code, (*bufp).trap_detail) };
        Err(Trap::from_raw(code, detail))
    }
}

/// Raises the trap `code` (a [`crate::types::TrapCode`] value) with payload `detail`:
/// unwinds to the innermost active [`enter_wasm`] on this thread, which returns it as an
/// error. Aborts the process when no entry is active.
///
/// # Safety
/// Every frame between the caller and the innermost [`enter_wasm`] owns nothing that needs
/// dropping (AOT frames, or runtime helpers that finished their Rust work).
pub unsafe extern "C" fn wasm_raise_trap(code: u32, detail: u32) -> ! {
    let buf = ACTIVE_TRAP_BUF.with(Cell::get);
    if buf.is_null() {
        eprintln!("fatal: WebAssembly trap {code} raised outside enter_wasm");
        std::process::abort();
    }
    // SAFETY: a non-null active buffer belongs to a live `enter_wasm` frame further up this
    // thread's stack; the caller guarantees the frames in between need no cleanup.
    unsafe {
        (*buf).trap_code = code;
        (*buf).trap_detail = detail;
        wasm_longjmp_trap(buf)
    }
}

/// Records the callee-saved state in `buf`, pins the `VmCtx` registers and calls
/// `trampoline(vmctx, args)`; returns 0 on a normal return and 1 when a trap resumed it
/// through [`wasm_longjmp_trap`].
///
/// # Safety
/// As [`enter_wasm`]; `buf` is linked as the thread's innermost entry.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn wasm_enter_asm(
    _buf: *mut TrapBuf,
    _vmctx: *mut VmCtx,
    _trampoline: WasmTrampolineFn,
    _args: *mut u64,
) -> u32 {
    naked_asm!(
        // Frame: x29/x30 at [sp], `buf` at [sp, #16]; sp stays 16-byte aligned.
        "stp x29, x30, [sp, #-32]!",
        "mov x29, sp",
        "str x0, [sp, #16]",
        "stp x19, x20, [x0, #{o_x19}]",
        "stp x21, x22, [x0, #{o_x21}]",
        "stp x23, x24, [x0, #{o_x23}]",
        "stp x25, x26, [x0, #{o_x25}]",
        "stp x27, x28, [x0, #{o_x27}]",
        "stp x29, x30, [x0, #{o_x29}]",
        "mov x9, sp",
        "str x9, [x0, #{o_sp}]",
        "stp d8, d9, [x0, #{o_d8}]",
        "stp d10, d11, [x0, #{o_d10}]",
        "stp d12, d13, [x0, #{o_d12}]",
        "stp d14, d15, [x0, #{o_d14}]",
        "adr x9, 2f",
        "str x9, [x0, #{o_pc}]",
        // Pin VMCTX, MEM_BASE, MEM_SIZE and call trampoline(vmctx, args).
        "mov x19, x1",
        "ldp x20, x21, [x1, #{o_mem_base}]",
        "mov x0, x1",
        "mov x1, x3",
        "blr x2",
        // Normal return: `WebAssembly` code may clobber any callee-saved register, so
        // restore them all from `buf`.
        "ldr x9, [sp, #16]",
        "ldp x19, x20, [x9, #{o_x19}]",
        "ldp x21, x22, [x9, #{o_x21}]",
        "ldp x23, x24, [x9, #{o_x23}]",
        "ldp x25, x26, [x9, #{o_x25}]",
        "ldp x27, x28, [x9, #{o_x27}]",
        "ldp d8, d9, [x9, #{o_d8}]",
        "ldp d10, d11, [x9, #{o_d10}]",
        "ldp d12, d13, [x9, #{o_d12}]",
        "ldp d14, d15, [x9, #{o_d14}]",
        "mov w0, #0",
        "ldp x29, x30, [sp], #32",
        "ret",
        // Trap: `wasm_longjmp_trap` restored every register and sp from `buf`.
        "2:",
        "mov w0, #1",
        "ldp x29, x30, [sp], #32",
        "ret",
        o_x19 = const slot::X19,
        o_x21 = const slot::X21,
        o_x23 = const slot::X23,
        o_x25 = const slot::X25,
        o_x27 = const slot::X27,
        o_x29 = const slot::X29,
        o_sp = const slot::SP,
        o_d8 = const slot::D8,
        o_d10 = const slot::D10,
        o_d12 = const slot::D12,
        o_d14 = const slot::D14,
        o_pc = const slot::PC,
        o_mem_base = const OFF_MEM_BASE,
    )
}

/// Restores the state `buf` recorded and resumes `wasm_enter_asm` at its trap exit.
///
/// # Safety
/// `buf` was recorded by a `wasm_enter_asm` that has not returned, and the frames below it
/// need no cleanup.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn wasm_longjmp_trap(_buf: *mut TrapBuf) -> ! {
    naked_asm!(
        "ldp x19, x20, [x0, #{o_x19}]",
        "ldp x21, x22, [x0, #{o_x21}]",
        "ldp x23, x24, [x0, #{o_x23}]",
        "ldp x25, x26, [x0, #{o_x25}]",
        "ldp x27, x28, [x0, #{o_x27}]",
        "ldp x29, x30, [x0, #{o_x29}]",
        "ldp d8, d9, [x0, #{o_d8}]",
        "ldp d10, d11, [x0, #{o_d10}]",
        "ldp d12, d13, [x0, #{o_d12}]",
        "ldp d14, d15, [x0, #{o_d14}]",
        "ldr x9, [x0, #{o_sp}]",
        "mov sp, x9",
        "ldr x9, [x0, #{o_pc}]",
        "br x9",
        o_x19 = const slot::X19,
        o_x21 = const slot::X21,
        o_x23 = const slot::X23,
        o_x25 = const slot::X25,
        o_x27 = const slot::X27,
        o_x29 = const slot::X29,
        o_sp = const slot::SP,
        o_d8 = const slot::D8,
        o_d10 = const slot::D10,
        o_d12 = const slot::D12,
        o_d14 = const slot::D14,
        o_pc = const slot::PC,
    )
}

/// Records the callee-saved state in `buf`, pins the `VmCtx` registers and calls
/// `trampoline(vmctx, args)`; returns 0 on a normal return and 1 when a trap resumed it
/// through [`wasm_longjmp_trap`].
///
/// # Safety
/// As [`enter_wasm`]; `buf` is linked as the thread's innermost entry.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "sysv64" fn wasm_enter_asm(
    _buf: *mut TrapBuf,
    _vmctx: *mut VmCtx,
    _trampoline: WasmTrampolineFn,
    _args: *mut u64,
) -> u32 {
    naked_asm!(
        // On entry rsp % 16 == 8. Frame: rbp at [rsp + 16], `buf` at [rsp + 8], 8 bytes of
        // padding at [rsp]; afterwards rsp % 16 == 0, as `call` requires.
        "push rbp",
        "mov rbp, rsp",
        "push rdi",
        "sub rsp, 8",
        "mov [rdi + {o_rbx}], rbx",
        "mov [rdi + {o_rbp}], rbp",
        "mov [rdi + {o_r12}], r12",
        "mov [rdi + {o_r13}], r13",
        "mov [rdi + {o_r14}], r14",
        "mov [rdi + {o_r15}], r15",
        "mov [rdi + {o_rsp}], rsp",
        "lea rax, [rip + 2f]",
        "mov [rdi + {o_rip}], rax",
        // Pin VMCTX, MEM_BASE, MEM_SIZE and call trampoline(vmctx, args).
        "mov r12, rsi",
        "mov r13, [rsi + {o_mem_base}]",
        "mov r14, [rsi + {o_mem_size}]",
        "mov rdi, rsi",
        "mov rsi, rcx",
        "call rdx",
        // Normal return: `WebAssembly` code may clobber any callee-saved register, so
        // restore them all from `buf` (rbp comes back from the frame).
        "mov rdi, [rsp + 8]",
        "mov rbx, [rdi + {o_rbx}]",
        "mov r12, [rdi + {o_r12}]",
        "mov r13, [rdi + {o_r13}]",
        "mov r14, [rdi + {o_r14}]",
        "mov r15, [rdi + {o_r15}]",
        "xor eax, eax",
        "add rsp, 16",
        "pop rbp",
        "ret",
        // Trap: `wasm_longjmp_trap` restored every register and rsp (as recorded above,
        // 16-byte aligned) from `buf`.
        "2:",
        "mov eax, 1",
        "add rsp, 16",
        "pop rbp",
        "ret",
        o_rbx = const slot::RBX,
        o_rbp = const slot::RBP,
        o_r12 = const slot::R12,
        o_r13 = const slot::R13,
        o_r14 = const slot::R14,
        o_r15 = const slot::R15,
        o_rsp = const slot::RSP,
        o_rip = const slot::RIP,
        o_mem_base = const OFF_MEM_BASE,
        o_mem_size = const OFF_MEM_SIZE,
    )
}

/// Restores the state `buf` recorded and resumes `wasm_enter_asm` at its trap exit.
///
/// # Safety
/// `buf` was recorded by a `wasm_enter_asm` that has not returned, and the frames below it
/// need no cleanup.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "sysv64" fn wasm_longjmp_trap(_buf: *mut TrapBuf) -> ! {
    naked_asm!(
        "mov rbx, [rdi + {o_rbx}]",
        "mov rbp, [rdi + {o_rbp}]",
        "mov r12, [rdi + {o_r12}]",
        "mov r13, [rdi + {o_r13}]",
        "mov r14, [rdi + {o_r14}]",
        "mov r15, [rdi + {o_r15}]",
        "mov rsp, [rdi + {o_rsp}]",
        "jmp qword ptr [rdi + {o_rip}]",
        o_rbx = const slot::RBX,
        o_rbp = const slot::RBP,
        o_r12 = const slot::R12,
        o_r13 = const slot::R13,
        o_r14 = const slot::R14,
        o_r15 = const slot::R15,
        o_rsp = const slot::RSP,
        o_rip = const slot::RIP,
    )
}

#[cfg(test)]
mod tests {
    use core::hint::black_box;

    use super::*;
    use crate::types::TrapCode;

    unsafe extern "C" fn add(_vmctx: *mut VmCtx, args: *mut u64) {
        // SAFETY: the tests pass at least two slots.
        unsafe {
            *args = (*args).wrapping_add(*args.add(1));
        }
    }

    unsafe extern "C" fn divide_by_zero(_vmctx: *mut VmCtx, args: *mut u64) {
        // SAFETY: the tests pass one slot; this frame owns nothing.
        unsafe { wasm_raise_trap(TrapCode::IntDivideByZero.to_u32(), *args as u32) }
    }

    /// Enters `divide_by_zero` re-entrantly, records the inner trap code in `args[0]` and
    /// returns normally.
    unsafe extern "C" fn nested_then_return(vmctx: *mut VmCtx, args: *mut u64) {
        let mut inner = [5u64];
        // SAFETY: `vmctx` is live and `inner` has the one slot `divide_by_zero` reads.
        let result = unsafe { enter_wasm(vmctx, divide_by_zero, inner.as_mut_ptr()) };
        let trap = result.unwrap_err();
        assert_eq!(trap.detail, 5);
        // SAFETY: the tests pass one slot.
        unsafe {
            *args = u64::from(trap.code.to_u32());
        }
    }

    /// Like `nested_then_return`, then traps itself with `unreachable`.
    unsafe extern "C" fn nested_then_trap(vmctx: *mut VmCtx, args: *mut u64) {
        let code = {
            let mut inner = [6u64];
            // SAFETY: as in `nested_then_return`.
            let result = unsafe { enter_wasm(vmctx, divide_by_zero, inner.as_mut_ptr()) };
            result.unwrap_err().code.to_u32()
        };
        // SAFETY: the tests pass one slot; everything owning resources was dropped above.
        unsafe {
            *args = u64::from(code);
            wasm_raise_trap(TrapCode::Unreachable.to_u32(), 77)
        }
    }

    unsafe extern "C" fn read_stack_limit(vmctx: *mut VmCtx, args: *mut u64) {
        // SAFETY: `vmctx` is live; the tests pass two slots.
        unsafe {
            *args = (*vmctx).stack_limit as u64;
            *args.add(1) = current_sp() as u64;
        }
    }

    /// Stores the pinned VMCTX, `MEM_BASE` and `MEM_SIZE` registers into `args[0..3]`.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn read_pinned(_vmctx: *mut VmCtx, _args: *mut u64) {
        naked_asm!("stp x19, x20, [x1]", "str x21, [x1, #16]", "ret")
    }

    /// Stores the pinned VMCTX, `MEM_BASE` and `MEM_SIZE` registers into `args[0..3]`.
    #[cfg(target_arch = "x86_64")]
    #[unsafe(naked)]
    unsafe extern "C" fn read_pinned(_vmctx: *mut VmCtx, _args: *mut u64) {
        naked_asm!(
            "mov [rsi], r12",
            "mov [rsi + 8], r13",
            "mov [rsi + 16], r14",
            "ret"
        )
    }

    /// Overwrites every callee-saved register (but the return address), then returns.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn clobber_and_return(_vmctx: *mut VmCtx, _args: *mut u64) {
        naked_asm!(
            "mov x19, #0x1919",
            "mov x20, #0x2020",
            "mov x21, #0x2121",
            "mov x22, #0x2222",
            "mov x23, #0x2323",
            "mov x24, #0x2424",
            "mov x25, #0x2525",
            "mov x26, #0x2626",
            "mov x27, #0x2727",
            "mov x28, #0x2828",
            "mov x29, #0x2929",
            "fmov d8, x19",
            "fmov d9, x20",
            "fmov d10, x21",
            "fmov d11, x22",
            "fmov d12, x23",
            "fmov d13, x24",
            "fmov d14, x25",
            "fmov d15, x26",
            "ret",
        )
    }

    /// Overwrites every callee-saved register, then traps with `IntOverflow` / 9.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn clobber_and_trap(_vmctx: *mut VmCtx, _args: *mut u64) {
        naked_asm!(
            "mov x19, #0x1919",
            "mov x20, #0x2020",
            "mov x21, #0x2121",
            "mov x22, #0x2222",
            "mov x23, #0x2323",
            "mov x24, #0x2424",
            "mov x25, #0x2525",
            "mov x26, #0x2626",
            "mov x27, #0x2727",
            "mov x28, #0x2828",
            "mov x29, #0",
            "fmov d8, x19",
            "fmov d9, x20",
            "fmov d10, x21",
            "fmov d11, x22",
            "fmov d12, x23",
            "fmov d13, x24",
            "fmov d14, x25",
            "fmov d15, x26",
            "mov w0, #{code}",
            "mov w1, #9",
            "b {raise}",
            code = const TrapCode::IntOverflow as u32,
            raise = sym wasm_raise_trap,
        )
    }

    /// Overwrites every callee-saved register (but the return address), then returns.
    #[cfg(target_arch = "x86_64")]
    #[unsafe(naked)]
    unsafe extern "C" fn clobber_and_return(_vmctx: *mut VmCtx, _args: *mut u64) {
        naked_asm!(
            "mov rbx, 0x1111",
            "mov rbp, 0x2222",
            "mov r12, 0x3333",
            "mov r13, 0x4444",
            "mov r14, 0x5555",
            "mov r15, 0x6666",
            "ret",
        )
    }

    /// Overwrites every callee-saved register, then traps with `IntOverflow` / 9.
    #[cfg(target_arch = "x86_64")]
    #[unsafe(naked)]
    unsafe extern "C" fn clobber_and_trap(_vmctx: *mut VmCtx, _args: *mut u64) {
        naked_asm!(
            "mov rbx, 0x1111",
            "mov rbp, 0",
            "mov r12, 0x3333",
            "mov r13, 0x4444",
            "mov r14, 0x5555",
            "mov r15, 0x6666",
            "mov edi, {code}",
            "mov esi, 9",
            "jmp {raise}",
            code = const TrapCode::IntOverflow as u32,
            raise = sym wasm_raise_trap,
        )
    }

    fn assert_idle(vmctx: &VmCtx) {
        assert!(ACTIVE_TRAP_BUF.with(Cell::get).is_null());
        assert_eq!(ACTIVE_STACK_LIMIT.with(Cell::get), 0);
        assert_eq!(vmctx.stack_limit, 0);
    }

    #[test]
    fn normal_return() {
        let mut vmctx = VmCtx::new();
        let mut args = [40u64, 2];
        // SAFETY: `add` reads and writes two slots.
        unsafe { enter_wasm(&raw mut vmctx, add, args.as_mut_ptr()) }.unwrap();
        assert_eq!(args[0], 42);
        assert_idle(&vmctx);
    }

    #[test]
    fn direct_trap_recovers() {
        let mut vmctx = VmCtx::new();
        for detail in 0..3u64 {
            let mut args = [detail];
            // SAFETY: `divide_by_zero` reads one slot.
            let trap = unsafe { enter_wasm(&raw mut vmctx, divide_by_zero, args.as_mut_ptr()) }
                .unwrap_err();
            assert_eq!(trap.code, TrapCode::IntDivideByZero);
            assert_eq!(u64::from(trap.detail), detail);
            assert_idle(&vmctx);
        }
        let mut args = [1u64, 2];
        // SAFETY: `add` reads and writes two slots.
        unsafe { enter_wasm(&raw mut vmctx, add, args.as_mut_ptr()) }.unwrap();
        assert_eq!(args[0], 3);
    }

    #[test]
    fn nested_trap_recovers_and_outer_finishes() {
        let mut vmctx = VmCtx::new();
        let mut args = [0u64];
        // SAFETY: `nested_then_return` writes one slot.
        unsafe { enter_wasm(&raw mut vmctx, nested_then_return, args.as_mut_ptr()) }.unwrap();
        assert_eq!(args[0], u64::from(TrapCode::IntDivideByZero.to_u32()));
        assert_idle(&vmctx);
    }

    #[test]
    fn nested_trap_then_outer_trap() {
        let mut vmctx = VmCtx::new();
        let mut args = [0u64];
        // SAFETY: `nested_then_trap` writes one slot.
        let trap = unsafe { enter_wasm(&raw mut vmctx, nested_then_trap, args.as_mut_ptr()) }
            .unwrap_err();
        assert_eq!(args[0], u64::from(TrapCode::IntDivideByZero.to_u32()));
        assert_eq!((trap.code, trap.detail), (TrapCode::Unreachable, 77));
        assert_idle(&vmctx);
    }

    #[test]
    fn pins_vmctx_registers() {
        let mut vmctx = VmCtx::new();
        vmctx.mem_base = 0x1234_5000 as *mut u8;
        vmctx.mem_size = 0x5_0000;
        let mut args = [0u64; 3];
        // SAFETY: `read_pinned` writes three slots.
        unsafe { enter_wasm(&raw mut vmctx, read_pinned, args.as_mut_ptr()) }.unwrap();
        assert_eq!(args, [(&raw mut vmctx) as u64, 0x1234_5000, 0x5_0000]);
    }

    #[test]
    fn stack_limit_is_set_and_restored() {
        let mut vmctx = VmCtx::new();
        let mut args = [0u64; 2];
        // SAFETY: `read_stack_limit` writes two slots.
        unsafe { enter_wasm(&raw mut vmctx, read_stack_limit, args.as_mut_ptr()) }.unwrap();
        let (limit, sp) = (args[0] as usize, args[1] as usize);
        assert!(limit != 0 && limit < sp, "limit {limit:#x}, sp {sp:#x}");
        assert!(sp - limit <= DEFAULT_WASM_STACK_BYTES);
        assert_idle(&vmctx);
    }

    /// Values the compiler keeps in callee-saved registers or stack slots across the call
    /// must survive `WebAssembly` code clobbering every callee-saved register.
    fn run_clobbering(trampoline: WasmTrampolineFn) -> Result<(), Trap> {
        let ints: [u64; 12] = core::array::from_fn(|i| black_box(0x0101_0101_0101_0101 * i as u64));
        let floats: [f64; 8] = core::array::from_fn(|i| black_box(i as f64 + 0.5));
        let mut vmctx = VmCtx::new();
        let mut args = [0u64];
        // SAFETY: the clobbering trampolines touch no memory.
        let result = unsafe { enter_wasm(&raw mut vmctx, trampoline, args.as_mut_ptr()) };
        for (i, v) in ints.iter().enumerate() {
            assert_eq!(black_box(*v), 0x0101_0101_0101_0101 * i as u64);
        }
        for (i, v) in floats.iter().enumerate() {
            assert_eq!(black_box(*v), i as f64 + 0.5);
        }
        assert_idle(&vmctx);
        result
    }

    #[test]
    fn callee_saved_registers_survive() {
        run_clobbering(clobber_and_return).unwrap();
        let trap = run_clobbering(clobber_and_trap).unwrap_err();
        assert_eq!((trap.code, trap.detail), (TrapCode::IntOverflow, 9));
    }
}
