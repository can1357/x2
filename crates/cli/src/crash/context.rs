//! A thread's registers at one instant, read from the `ucontext_t` a signal handler receives:
//! what the crash report prints, the native stack walk starts from and the minidump records.

/// General registers: arm64 x0–x30 (x29 is the frame pointer, x30 the link register).
#[cfg(target_arch = "aarch64")]
pub const GPRS: usize = 31;
/// General registers: x86-64 in encoding order (rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi,
/// r8–r15), which is also the minidump `CONTEXT_AMD64` order.
#[cfg(target_arch = "x86_64")]
pub const GPRS: usize = 16;

/// The name of each [`Registers::gpr`] entry.
#[cfg(target_arch = "aarch64")]
pub const GPR_NAMES: [&str; GPRS] = [
    "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13", "x14",
    "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26", "x27",
    "x28", "fp", "lr",
];
/// The name of each [`Registers::gpr`] entry.
#[cfg(target_arch = "x86_64")]
pub const GPR_NAMES: [&str; GPRS] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];

/// The integer register file of one thread.
#[derive(Clone, Copy, Debug)]
pub struct Registers {
    /// The general registers, in the order [`GPR_NAMES`] names them.
    pub gpr: [u64; GPRS],
    /// The stack pointer (on x86-64 also `gpr[4]`).
    pub sp: u64,
    /// The program counter.
    pub pc: u64,
    /// `cpsr` on arm64, `rflags` on x86-64.
    pub flags: u64,
}

impl Registers {
    /// The frame pointer: x29 or rbp.
    pub const fn fp(&self) -> u64 {
        cfg_select! {
            target_arch = "aarch64" => self.gpr[29],
            _ => self.gpr[5],
        }
    }

    /// The link register (x30): the return address of a leaf function that has not saved it
    /// yet. `None` on x86-64, where a call pushes the return address.
    #[cfg_attr(
        target_arch = "aarch64",
        expect(clippy::unnecessary_wraps, reason = "x86-64 has no link register")
    )]
    #[cfg_attr(
        target_arch = "x86_64",
        expect(clippy::unused_self, reason = "arm64 reads its link register")
    )]
    pub const fn lr(&self) -> Option<u64> {
        cfg_select! {
            target_arch = "aarch64" => Some(self.gpr[30]),
            _ => None,
        }
    }

    /// The registers a signal interrupted.
    ///
    /// # Safety
    /// `context` is the `ucontext_t` the kernel passed to an `SA_SIGINFO` handler.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub unsafe fn from_ucontext(context: *const libc::c_void) -> Self {
        // SAFETY: caller contract: a Darwin `ucontext_t` whose machine context is filled in.
        let state = unsafe { &(*(*context.cast::<libc::ucontext_t>()).uc_mcontext).__ss };
        Self::from_mach(state)
    }

    /// The registers of a Mach arm64 thread state (a signal's machine context, or
    /// `thread_get_state(ARM_THREAD_STATE64)` of a suspended thread).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn from_mach(state: &libc::__darwin_arm_thread_state64) -> Self {
        let mut gpr = [0; GPRS];
        gpr[..29].copy_from_slice(&state.__x);
        gpr[29] = state.__fp;
        gpr[30] = state.__lr;
        Self {
            gpr,
            sp: state.__sp,
            pc: state.__pc,
            flags: u64::from(state.__cpsr),
        }
    }

    /// The registers a signal interrupted.
    ///
    /// # Safety
    /// `context` is the `ucontext_t` the kernel passed to an `SA_SIGINFO` handler.
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    pub unsafe fn from_ucontext(context: *const libc::c_void) -> Self {
        // SAFETY: caller contract: a Darwin `ucontext_t` whose machine context is filled in.
        let state = unsafe { &(*(*context.cast::<libc::ucontext_t>()).uc_mcontext).__ss };
        Self::from_mach(state)
    }

    /// The registers of a Mach x86-64 thread state (a signal's machine context, or
    /// `thread_get_state(x86_THREAD_STATE64)` of a suspended thread).
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    pub const fn from_mach(state: &libc::__darwin_x86_thread_state64) -> Self {
        Self {
            gpr: [
                state.__rax,
                state.__rcx,
                state.__rdx,
                state.__rbx,
                state.__rsp,
                state.__rbp,
                state.__rsi,
                state.__rdi,
                state.__r8,
                state.__r9,
                state.__r10,
                state.__r11,
                state.__r12,
                state.__r13,
                state.__r14,
                state.__r15,
            ],
            sp: state.__rsp,
            pc: state.__rip,
            flags: state.__rflags,
        }
    }

    /// The registers a signal interrupted.
    ///
    /// # Safety
    /// `context` is the `ucontext_t` the kernel passed to an `SA_SIGINFO` handler.
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub unsafe fn from_ucontext(context: *const libc::c_void) -> Self {
        // SAFETY: caller contract.
        let machine = unsafe { &(*context.cast::<libc::ucontext_t>()).uc_mcontext };
        Self {
            gpr: machine.regs,
            sp: machine.sp,
            pc: machine.pc,
            flags: machine.pstate,
        }
    }

    /// The registers a signal interrupted.
    ///
    /// # Safety
    /// `context` is the `ucontext_t` the kernel passed to an `SA_SIGINFO` handler.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub unsafe fn from_ucontext(context: *const libc::c_void) -> Self {
        // SAFETY: caller contract.
        let regs = unsafe { &(*context.cast::<libc::ucontext_t>()).uc_mcontext.gregs };
        let reg = |index: libc::c_int| regs[index as usize] as u64;
        Self {
            gpr: [
                reg(libc::REG_RAX),
                reg(libc::REG_RCX),
                reg(libc::REG_RDX),
                reg(libc::REG_RBX),
                reg(libc::REG_RSP),
                reg(libc::REG_RBP),
                reg(libc::REG_RSI),
                reg(libc::REG_RDI),
                reg(libc::REG_R8),
                reg(libc::REG_R9),
                reg(libc::REG_R10),
                reg(libc::REG_R11),
                reg(libc::REG_R12),
                reg(libc::REG_R13),
                reg(libc::REG_R14),
                reg(libc::REG_R15),
            ],
            sp: reg(libc::REG_RSP),
            pc: reg(libc::REG_RIP),
            flags: reg(libc::REG_EFL),
        }
    }
}
