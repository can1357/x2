//! The x86-64 (System V) ahead-of-time backend: one forward pass per function body over the
//! shared [`VStack`], emitting into an [`X64Buf`].
//!
//! It is compiled on every host (no `cfg(target_arch)` gating), so arm64 machines can build and
//! disassemble x86-64 code too.
//!
//! Register conventions (see the plan's section 6.2): `r12` holds the `VmCtx`, `r13`/`r14`
//! cache the base and byte size of memory 0, `r11` and `xmm15` are scratch, `rbp` is the frame
//! pointer. Operand values live in `rax`, `rcx`, `rdx`, `rsi`, `rdi`, `r8`-`r10` and
//! `xmm0`-`xmm14`; `rbx` and `r15` hold pinned integer locals when needed. Functions
//! without returning calls can also pin locals in caller-saved GPRs and XMMs; their
//! expression register pool excludes those homes.
//!
//! Internal calling convention: integer and reference parameters in `rdi`, `rsi`, `rdx`,
//! `rcx`, `r8`, `r9`, float and `v128` parameters in `xmm0`-`xmm7` (each class counted
//! separately), the rest in order on the stack at `[rsp + 8k]` (a `v128` takes two words, low
//! word first). Results travel in `rax`/`rdx` and `xmm0`/`xmm1` when there are at most two of
//! each class, otherwise every result is stored to the caller-provided buffer whose address is
//! in `r10`, at the word offsets of a raw value array. An `i32` value always has its upper
//! 32 bits clear in a register, and every frame slot written for an `i32` or `f32` value holds
//! it zero-extended; 32-bit values are read back with 32-bit loads.
//!
//! Raw value arrays (trampoline arguments, return and host-call buffers) put value `i` at word
//! `raw_words(types[..i])`. Every type of [`Module::types`] gets an export trampoline
//! (`WasmTrampolineFn`): `args_and_results` holds the parameters, word
//! `max(raw_words(params), raw_words(results))` the code address of the function to call, and
//! the results are written back from word 0.
//!
//! Host imports go through `RuntimeHelpers::call_host(current vmctx, callee_ctx as u32, buf)`;
//! host `call_indirect` targets through `call_host(entry.vmctx, entry.is_host - 1, buf)`, with
//! `buf = [u64; max(raw_words(params), raw_words(results))]` in the caller's frame.
//!
//! `v128` values need SSE4.1 (which implies SSSE3); they live in whole XMM registers and in the
//! 16-byte slots of wide frames, and move with `movaps` / `movups`.

use isa::x64::{
    Alu, Cond, Emitter, Ext, FpCmp, Gpr, Mem, Parity, PdOp, PsOp, RegMem, Round, Scale, Shift, ShiftX, Sse41,
    SseOp, Width, Xmm, forms, fp_branch,
};
use isa::x64::CpuFeatures;

use super::asm_x64::{FP_SCRATCH, SCRATCH, X64Buf, patch_module_calls, splat64};
use super::vstack::{
    ControlFrame, CtrlKind, FrameLayout, FrameShape, Label, LocalHome, LocalPlan, Move, RegPool,
    StackSlot, VStack, ValLoc, X64_ALLOCATABLE_FPRS, X64_ALLOCATABLE_GPRS,
};
use crate::runtime::vmctx::{
    IMPORT_FUNC_SIZE, OFF_GLOBALS, OFF_HELPER_CALL_HOST, OFF_HELPER_DATA_DROP,
    OFF_HELPER_ELEM_DROP, OFF_HELPER_F32_CEIL, OFF_HELPER_F32_FLOOR, OFF_HELPER_F32_NEAREST,
    OFF_HELPER_F32_TRUNC, OFF_HELPER_F64_CEIL, OFF_HELPER_F64_FLOOR, OFF_HELPER_F64_NEAREST,
    OFF_HELPER_F64_TRUNC, OFF_HELPER_I32_POPCNT, OFF_HELPER_I64_POPCNT, OFF_HELPER_MEMORY_COPY,
    OFF_HELPER_MEMORY_FILL, OFF_HELPER_MEMORY_GROW, OFF_HELPER_MEMORY_INIT, OFF_HELPER_REF_FUNC,
    OFF_HELPER_TABLE_COPY, OFF_HELPER_TABLE_FILL, OFF_HELPER_TABLE_GET, OFF_HELPER_TABLE_GROW,
    OFF_HELPER_TABLE_INIT, OFF_HELPER_TABLE_SET, OFF_HELPER_TRAP, OFF_HELPERS,
    OFF_IMPORT_CALLEE_CTX, OFF_IMPORT_CODE_PTR, OFF_IMPORT_IS_HOST, OFF_IMPORTED_FUNCS,
    OFF_MEM_BASE, OFF_MEM_SIZE, OFF_STACK_LIMIT, OFF_TABLE_DESC_BASE, OFF_TABLE_DESC_LEN,
    OFF_TABLE_ENTRY_CODE_PTR, OFF_TABLE_ENTRY_EXTERN_VAL, OFF_TABLE_ENTRY_IS_HOST, OFF_TABLE_ENTRY_TYPE_ID,
    OFF_TABLE_ENTRY_VMCTX, OFF_TABLES, OFF_TYPE_IDS, TABLE_DESC_SIZE, TABLE_ENTRY_SHIFT,
};
use crate::types::{
    ArchFeatures, BlockType, CompileError, CompiledArtifact, ExportKind, FuncType, MemArg, Module, Op,
    TargetArch, TrapCode, ValType, ValidatedFunc, ValidatedModule, raw_words,
};

#[path = "x64_simd.rs"]
mod simd;

type CResult<T = ()> = Result<T, CompileError>;

/// Pinned `VmCtx` register.
const VMCTX: Gpr = Gpr::R12;
/// Pinned memory-0 base register.
const MEM_BASE: Gpr = Gpr::R13;
/// Pinned memory-0 byte-size register.
const MEM_SIZE: Gpr = Gpr::R14;
/// Return-buffer register of the internal calling convention.
const RET_BUF: Gpr = Gpr::R10;

/// Integer parameter registers, in order.
const ARG_GPRS: [Gpr; 6] = [Gpr::RDI, Gpr::RSI, Gpr::RDX, Gpr::RCX, Gpr::R8, Gpr::R9];
/// Integer result registers, in order.
const RET_GPRS: [Gpr; 2] = [Gpr::RAX, Gpr::RDX];
/// Number of float and `v128` parameter registers (`xmm0`-`xmm7`).
const NUM_ARG_XMMS: u8 = 8;

/// Every SSE register, by encoding.
const XMMS: [Xmm; 16] = [
    Xmm::XMM0,
    Xmm::XMM1,
    Xmm::XMM2,
    Xmm::XMM3,
    Xmm::XMM4,
    Xmm::XMM5,
    Xmm::XMM6,
    Xmm::XMM7,
    Xmm::XMM8,
    Xmm::XMM9,
    Xmm::XMM10,
    Xmm::XMM11,
    Xmm::XMM12,
    Xmm::XMM13,
    Xmm::XMM14,
    Xmm::XMM15,
];

/// Trap-stub table size (trap codes are small positive integers).
const NUM_TRAP_CODES: usize = 16;

/// The GPR with hardware number `n`.
const fn g(n: u8) -> Gpr {
    Gpr::ALL[(n & 15) as usize]
}

/// The SSE register with hardware number `n`.
const fn xr(n: u8) -> Xmm {
    XMMS[(n & 15) as usize]
}

/// `[base + disp]`.
const fn at(base: Gpr, disp: i32) -> Mem {
    Mem::base(base, disp)
}

/// `[rbp + disp]` (a frame slot).
const fn frame(disp: i32) -> Mem {
    Mem::base(Gpr::RBP, disp)
}

/// Whether values of `ty` are 32 bits wide.
const fn is32(ty: ValType) -> bool {
    matches!(ty, ValType::I32 | ValType::F32)
}

/// The integer operand width of `ty` (also the load width of its frame slot).
const fn width(ty: ValType) -> Width {
    if is32(ty) { Width::W32 } else { Width::W64 }
}

/// The raw 64-bit pattern of a constant location (32-bit values zero-extended).
const fn const_value(loc: ValLoc) -> u64 {
    match loc.const_bits() {
        Some(bits) => bits,
        None => 0,
    }
}

/// An internal error (a backend bug or a validation summary that does not match the module).
fn internal(message: &str) -> CompileError {
    CompileError::Unsupported {
        func: None,
        message: format!("internal x86-64 backend error: {message}").into(),
    }
}

/// The SSE4.1 capability every function using `v128` needs.
fn simd_isa(cpu: CpuFeatures) -> CResult<Sse41> {
    cpu.sse41().ok_or_else(|| CompileError::Unsupported {
        func: None,
        message: "WebAssembly SIMD requires SSE4.1".into(),
    })
}

/// `v` as an `i32` displacement.
fn disp(v: u64) -> CResult<i32> {
    i32::try_from(v).map_err(|_| internal("displacement out of range"))
}

/// Where one parameter or result travels in the internal calling convention.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ArgLoc {
    Gpr(Gpr),
    Xmm(Xmm),
    /// Stack argument word `k` (`[rsp + 8k]` at the call, `[rbp + 16 + 8k]` in the callee;
    /// a `v128` takes words `k` and `k + 1`).
    Stack(u32),
}

/// Parameter locations in signature order.
fn arg_locs(params: &[ValType]) -> impl Iterator<Item = ArgLoc> + Clone + '_ {
    params.iter().scan((0usize, 0u8, 0u32), |(gprs, fprs, stack), ty| {
        Some(if ty.in_fpr() && *fprs < NUM_ARG_XMMS {
            *fprs += 1;
            ArgLoc::Xmm(xr(*fprs - 1))
        } else if !ty.in_fpr() && *gprs < ARG_GPRS.len() {
            *gprs += 1;
            ArgLoc::Gpr(ARG_GPRS[*gprs - 1])
        } else {
            let k = *stack;
            *stack += ty.words() as u32;
            ArgLoc::Stack(k)
        })
    })
}

/// Stack argument words of a call with `params`.
fn stack_arg_words(params: &[ValType]) -> u32 {
    arg_locs(params)
        .zip(params)
        .filter(|(loc, _)| matches!(loc, ArgLoc::Stack(_)))
        .map(|(_, ty)| ty.words() as u32)
        .sum()
}

/// The word index of each of `types` in a raw value array.
fn raw_offsets(types: &[ValType]) -> impl Iterator<Item = usize> + Clone + '_ {
    types.iter().scan(0, |words, ty| {
        let at = *words;
        *words += ty.words();
        Some(at)
    })
}

/// Whether `results` come back in registers (at most two of each class).
fn fits_in_regs(results: &[ValType]) -> bool {
    let fprs = results.iter().filter(|ty| ty.in_fpr()).count();
    fprs <= 2 && results.len() - fprs <= 2
}

/// Register locations of `results`, or `None` when they go through the return buffer.
fn ret_locs(results: &[ValType]) -> Option<Vec<ArgLoc>> {
    if !fits_in_regs(results) {
        return None;
    }
    let (mut gprs, mut fprs) = (0usize, 0u8);
    Some(
        results
            .iter()
            .map(|ty| {
                if ty.in_fpr() {
                    fprs += 1;
                    ArgLoc::Xmm(xr(fprs - 1))
                } else {
                    gprs += 1;
                    ArgLoc::Gpr(RET_GPRS[gprs - 1])
                }
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------------------------
// Low-level emission shared by functions and trampolines.

/// `mov r13, [r12]; mov r14, [r12 + 8]`: refreshes the cached memory base and size.
fn reload_mem(buf: &mut X64Buf) {
    buf.emit(|e| e.mov_rm(Width::W64, MEM_BASE, at(VMCTX, OFF_MEM_BASE)));
    reload_mem_size(buf);
}

/// Memory growth never moves the base in the current instance.
fn reload_mem_size(buf: &mut X64Buf) {
    buf.emit(|e| e.mov_rm(Width::W64, MEM_SIZE, at(VMCTX, OFF_MEM_SIZE)));
}

/// What a same-instance direct call may change about the caller's cached memory.
#[derive(Clone, Copy)]
enum DirectMemoryReload {
    None,
    Size,
    BaseAndSize,
}

impl DirectMemoryReload {
    fn for_module(module: &Module, num_imported_funcs: usize) -> Self {
        let Some(mem) = module.memory_type(0) else { return Self::None };
        let can_grow = mem.limits.max != Some(mem.limits.min);
        let mut reload = if can_grow
            && (module.num_imported_memories() != 0
                || module.exports.iter().any(|e| e.kind == ExportKind::Memory))
        {
            Self::Size
        } else {
            Self::None
        };
        for op in module.bodies.iter().flat_map(|body| body.ops.iter()) {
            match *op {
                // Host code can replace the memory even when its limits forbid growth.
                Op::CallIndirect { .. } => return Self::BaseAndSize,
                Op::Call(f) if (f as usize) < num_imported_funcs => return Self::BaseAndSize,
                Op::MemoryGrow(_) if can_grow => reload = Self::Size,
                _ => {}
            }
        }
        reload
    }
}

/// Calls the runtime helper at byte offset `off` of the helper table (arguments already set).
fn call_helper(buf: &mut X64Buf, off: i32) {
    buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_HELPERS)));
    buf.emit(|e| e.call_m(at(SCRATCH, off)));
}

/// `push rbp; mov rbp, rsp`.
fn prologue_enter(buf: &mut X64Buf) {
    buf.emit(|e| e.push_r(Gpr::RBP));
    buf.emit(|e| e.mov_rr(Width::W64, Gpr::RBP, Gpr::RSP));
}

/// `mov rsp, rbp; pop rbp; ret`.
fn epilogue(buf: &mut X64Buf) {
    buf.emit(|e| e.mov_rr(Width::W64, Gpr::RSP, Gpr::RBP));
    buf.emit(|e| e.pop_r(Gpr::RBP));
    buf.emit(|e| e.ret());
}

/// Loads the float or `v128` of `ty` at `mem` into `dst` (`movss`, `movsd` or `movups`).
const fn load_xmm(e: &mut Emitter<'_>, ty: ValType, dst: Xmm, mem: Mem) {
    match ty {
        ValType::F32 => e.movss_rm(dst, mem),
        ValType::V128 => forms::movups_xmm_xmmm128(e, dst, RegMem::Mem(mem)),
        _ => e.movsd_rm(dst, mem),
    }
}

/// Stores the `f64` (`movsd`) or `v128` (`movups`) of `ty` in `src` to `mem`.
fn store_xmm(e: &mut Emitter<'_>, ty: ValType, mem: Mem, src: Xmm) {
    if ty == ValType::V128 {
        forms::movups_xmmm128_xmm(e, RegMem::Mem(mem), src);
    } else {
        e.movsd_mr(mem, src);
    }
}

/// `cdq` / `cqo`: sign-extends `eax` / `rax` into `edx` / `rdx` before `idiv`.
const fn sign_extend_rax(e: &mut Emitter<'_>, wide: bool) {
    if wide {
        e.cqo();
    } else {
        e.cdq();
    }
}

/// The 16-byte pool entry of the float `value` (an `f32` splatted into both halves, matching
/// `X64Buf::movss_rip_pool`).
fn float_pool(buf: &mut X64Buf, single: bool, value: f64) -> Label {
    let bits = if single {
        let b = u64::from((value as f32).to_bits());
        (b << 32) | b
    } else {
        value.to_bits()
    };
    buf.pool_label(splat64(bits))
}

// ---------------------------------------------------------------------------------------------
// Module.

/// Compiles every defined function of `module` plus one export trampoline per type to x86-64
/// machine code, using the optional extensions in `features` (baseline SSE2 otherwise).
///
/// # Errors
/// [`CompileError`] when a function is too large to encode or the validation summary does not
/// match the module.
pub fn compile_module(
    module: &Module,
    validated: &ValidatedModule,
    features: ArchFeatures,
) -> Result<CompiledArtifact, CompileError> {
    let cpu = match features {
        ArchFeatures::X64(cpu) => cpu,
        ArchFeatures::Arm64 => CpuFeatures::BASELINE,
    };
    let mut buf = X64Buf::new();
    let mut code = Vec::new();
    let mut func_offsets = Vec::with_capacity(module.funcs.len());
    let mut func_sizes = Vec::with_capacity(module.funcs.len());
    let mut fixups = Vec::new();
    let num_imported = module.num_imported_funcs();
    let direct_reload = DirectMemoryReload::for_module(module, num_imported);
    let mut vs = VStack::new(TargetArch::X64, FrameLayout::new(FrameShape::default())?);

    for (i, &type_idx) in module.funcs.iter().enumerate() {
        let func_idx =
            u32::try_from(num_imported + i).map_err(|_| CompileError::CodeTooLarge { func: None })?;
        let func = Some(func_idx);
        buf.set_func(func);
        let vf = validated.funcs.get(i).ok_or_else(|| internal("missing validation summary"));
        let body = module.bodies.get(i).ok_or_else(|| internal("missing function body"));
        let ty = module.types.get(type_idx as usize).ok_or_else(|| internal("missing function type"));
        let compiled = vf.and_then(|vf| {
            let body = body?;
            let ty = ty?;
            FuncCompiler::run(module, (cpu, direct_reload), &mut buf, &mut vs, ty, vf, &body.ops)
        });
        compiled.map_err(|error| match error {
            CompileError::Unsupported { func: None, message } => {
                CompileError::Unsupported { func, message }
            }
            error => error,
        })?;
        let code_len = buf.pos();
        let (bytes, calls) = buf.finish_function()?;
        let at = code.len();
        func_offsets.push(at);
        func_sizes.push(code_len);
        fixups.extend(calls.into_iter().map(|(off, callee)| (at + off, callee)));
        code.extend_from_slice(&bytes);
    }

    buf.set_func(None);
    let mut trampoline_offsets = Vec::with_capacity(module.types.len());
    for ty in &module.types {
        emit_trampoline(&mut buf, ty)?;
        let (bytes, _) = buf.finish_function()?;
        trampoline_offsets.push(code.len());
        code.extend_from_slice(&bytes);
    }

    patch_module_calls(&mut code, &func_offsets, &fixups)?;
    Ok(CompiledArtifact {
        code,
        func_offsets,
        func_sizes,
        trampoline_offsets,
        arch: TargetArch::X64,
    })
}

/// The export trampoline of `ty` (see the module docs for the contract).
///
/// Frame: `[rbp - 8]` saves `args_and_results`; the return buffer (when the results do not fit
/// in registers) sits right above the outgoing stack arguments at `[rsp]`.
fn emit_trampoline(buf: &mut X64Buf, ty: &FuncType) -> CResult {
    let locs = arg_locs(&ty.params);
    let rets = ret_locs(&ty.results);
    let slot_count = raw_words(&ty.params).max(raw_words(&ty.results)) as u64;
    let ret_words = if rets.is_none() { raw_words(&ty.results) as u64 } else { 0 };
    let out_base = 8 * u64::from(stack_arg_words(&ty.params));
    let frame_size = disp((8 + out_base + 8 * ret_words).next_multiple_of(16))?;
    // `rbp`-relative offset of the return buffer (`rsp + out_base`).
    let ret_buf = disp(out_base)? - frame_size;
    let args = SCRATCH;

    prologue_enter(buf);
    buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RSP, frame_size));
    buf.emit(|e| e.mov_mr(Width::W64, frame(-8), Gpr::RSI));
    buf.emit(|e| e.mov_rr(Width::W64, args, Gpr::RSI));
    // Stack arguments first (through `rax`, which carries no parameter), then registers
    // (which may include `rsi`, the incoming pointer: `r11` keeps it).
    let params = locs.clone().zip(ty.params.iter().copied()).zip(raw_offsets(&ty.params));
    for ((loc, pty), w) in params.clone() {
        if let ArgLoc::Stack(k) = loc {
            for j in 0..pty.words() {
                let src = at(args, disp(8 * (w + j) as u64)?);
                let dst = at(Gpr::RSP, disp(8 * (u64::from(k) + j as u64))?);
                buf.emit(|e| e.mov_rm(width(pty), Gpr::RAX, src));
                buf.emit(|e| e.mov_mr(Width::W64, dst, Gpr::RAX));
            }
        }
    }
    for ((loc, pty), w) in params {
        let src = at(args, disp(8 * w as u64)?);
        match loc {
            ArgLoc::Gpr(r) => buf.emit(|e| e.mov_rm(width(pty), r, src)),
            ArgLoc::Xmm(x) => buf.emit(|e| load_xmm(e, pty, x, src)),
            ArgLoc::Stack(_) => {}
        }
    }
    if rets.is_none() {
        let buf_addr = at(Gpr::RSP, disp(out_base)?);
        buf.emit(|e| e.lea(Width::W64, RET_BUF, buf_addr));
    }
    let callee = at(args, disp(8 * slot_count)?);
    buf.emit(|e| e.call_m(callee));
    buf.emit(|e| e.mov_rm(Width::W64, args, frame(-8)));
    match rets {
        Some(locs) => {
            // Integer results first: `rax` then serves as scratch for the float ones.
            let results = locs.iter().zip(ty.results.iter()).zip(raw_offsets(&ty.results));
            for ((&loc, &rty), w) in results.clone() {
                let dst = at(args, disp(8 * w as u64)?);
                match loc {
                    ArgLoc::Gpr(r) => {
                        if rty == ValType::I32 {
                            buf.emit(|e| e.mov_rr(Width::W32, r, r));
                        }
                        buf.emit(|e| e.mov_mr(Width::W64, dst, r));
                    }
                    ArgLoc::Xmm(_) | ArgLoc::Stack(_) => {}
                }
            }
            for ((&loc, &rty), w) in results {
                let dst = at(args, disp(8 * w as u64)?);
                match loc {
                    ArgLoc::Xmm(x) if rty == ValType::F32 => {
                        buf.emit(|e| e.movd_rx(Gpr::RAX, x));
                        buf.emit(|e| e.mov_mr(Width::W64, dst, Gpr::RAX));
                    }
                    ArgLoc::Xmm(x) => buf.emit(|e| store_xmm(e, rty, dst, x)),
                    ArgLoc::Gpr(_) | ArgLoc::Stack(_) => {}
                }
            }
        }
        None => {
            // The buffer has the raw array layout already.
            for w in 0..raw_words(&ty.results) {
                let off = disp(8 * w as u64)?;
                buf.emit(|e| e.mov_rm(Width::W64, Gpr::RAX, frame(ret_buf + off)));
                buf.emit(|e| e.mov_mr(Width::W64, at(args, off), Gpr::RAX));
            }
        }
    }
    epilogue(buf);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Functions.

/// Outgoing-call needs of one function body, which size its frame.
#[derive(Clone, Copy, Default, Debug)]
struct CallNeeds {
    /// Stack argument words of the largest call.
    stack_args: u32,
    /// Words of the return / host-call buffer.
    buf_words: u32,
    /// Whether some call may switch `VmCtx` (imported functions, `call_indirect`), needing a
    /// save slot for the caller's.
    save_vmctx: bool,
    /// Includes returning helper calls, but not non-returning cold trap stubs.
    has_calls: bool,
    /// Nested control frames can force stack canonicalization regardless of register pressure.
    nested_control: bool,
}

impl CallNeeds {
    fn scan(module: &Module, cpu: CpuFeatures, ops: &[Op]) -> CResult<Self> {
        let mut needs = Self::default();
        for op in ops {
            let (ty, may_switch) = match *op {
                Op::Call(func) => {
                    let ty = module.func_type(func).ok_or_else(|| internal("call target type"))?;
                    (ty, module.defined_func_idx(func).is_none())
                }
                Op::CallIndirect { type_idx, .. } => (
                    module
                        .types
                        .get(type_idx as usize)
                        .ok_or_else(|| internal("call_indirect type"))?,
                    true,
                ),
                Op::Block(_) | Op::Loop(_) | Op::If(_) => {
                    needs.nested_control = true;
                    continue;
                }
                _ => {
                    needs.has_calls = needs.has_calls || match *op {
                        Op::TableGet(t) => !super::is_private_table(module, t),
                        Op::I32Popcnt | Op::I64Popcnt => cpu.popcnt().is_none(),
                        Op::F32Ceil | Op::F32Floor | Op::F32Trunc | Op::F32Nearest
                        | Op::F64Ceil | Op::F64Floor | Op::F64Trunc | Op::F64Nearest => cpu.sse41().is_none(),
                        Op::RefFunc(_) | Op::TableSet(_) | Op::TableInit { .. } | Op::ElemDrop(_)
                        | Op::TableCopy { .. } | Op::TableGrow(_) | Op::TableFill(_)
                        | Op::MemoryGrow(_) | Op::MemoryInit { .. } | Op::DataDrop(_)
                        | Op::MemoryCopy { .. } | Op::MemoryFill(_) => true,
                        _ => false,
                    };
                    continue;
                }
            };
            needs.has_calls = true;
            needs.stack_args = needs.stack_args.max(stack_arg_words(&ty.params));
            let words = if may_switch {
                needs.save_vmctx = true;
                // A host callee exchanges every parameter and result through the buffer.
                raw_words(&ty.params).max(raw_words(&ty.results))
            } else if fits_in_regs(&ty.results) {
                0
            } else {
                raw_words(&ty.results)
            };
            needs.buf_words = needs.buf_words.max(
                u32::try_from(words).map_err(|_| internal("too many call values"))?,
            );
        }
        Ok(needs)
    }
}

/// Selector of the two-operand integer operations.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IntOp {
    Add,
    Sub,
    Mul,
    And,
    Or,
    Xor,
    Shl,
    ShrS,
    ShrU,
    Rotl,
    Rotr,
}

impl IntOp {
    const fn commutative(self) -> bool {
        matches!(self, Self::Add | Self::Mul | Self::And | Self::Or | Self::Xor)
    }

    const fn alu(self) -> Option<Alu> {
        match self {
            Self::Add => Some(Alu::Add),
            Self::Sub => Some(Alu::Sub),
            Self::And => Some(Alu::And),
            Self::Or => Some(Alu::Or),
            Self::Xor => Some(Alu::Xor),
            _ => None,
        }
    }

    const fn shift(self) -> Option<Shift> {
        match self {
            Self::Shl => Some(Shift::Shl),
            Self::ShrS => Some(Shift::Sar),
            Self::ShrU => Some(Shift::Shr),
            Self::Rotl => Some(Shift::Rol),
            Self::Rotr => Some(Shift::Ror),
            _ => None,
        }
    }
}

/// Compile-time evaluation of an integer comparison on two constants.
fn eval_int_cmp_x64(ty: ValType, cond: Cond, a: u64, b: u64) -> bool {
    if is32(ty) {
        let (ua, ub) = (a as u32, b as u32);
        let (sa, sb) = (ua as i32, ub as i32);
        match cond {
            Cond::E => ua == ub,
            Cond::Ne => ua != ub,
            Cond::L => sa < sb,
            Cond::Le => sa <= sb,
            Cond::G => sa > sb,
            Cond::Ge => sa >= sb,
            Cond::B => ua < ub,
            Cond::Be => ua <= ub,
            Cond::A => ua > ub,
            Cond::Ae => ua >= ub,
            _ => unreachable!("unsupported integer comparison cond"),
        }
    } else {
        let (sa, sb) = (a as i64, b as i64);
        match cond {
            Cond::E => a == b,
            Cond::Ne => a != b,
            Cond::L => sa < sb,
            Cond::Le => sa <= sb,
            Cond::G => sa > sb,
            Cond::Ge => sa >= sb,
            Cond::B => a < b,
            Cond::Be => a <= b,
            Cond::A => a > b,
            Cond::Ae => a >= b,
            _ => unreachable!("unsupported integer comparison cond"),
        }
    }
}

/// Compile-time evaluation of `a op b` on `ty` (`i32` or `i64`).
fn fold_int(ty: ValType, op: IntOp, a: u64, b: u64) -> ValLoc {
    if ty == ValType::I32 {
        let (a, b) = (a as u32, b as u32);
        let r = match op {
            IntOp::Add => a.wrapping_add(b),
            IntOp::Sub => a.wrapping_sub(b),
            IntOp::Mul => a.wrapping_mul(b),
            IntOp::And => a & b,
            IntOp::Or => a | b,
            IntOp::Xor => a ^ b,
            IntOp::Shl => a.wrapping_shl(b),
            IntOp::ShrS => (a as i32).wrapping_shr(b) as u32,
            IntOp::ShrU => a.wrapping_shr(b),
            IntOp::Rotl => a.rotate_left(b & 31),
            IntOp::Rotr => a.rotate_right(b & 31),
        };
        ValLoc::ConstI32(r as i32)
    } else {
        let r = match op {
            IntOp::Add => a.wrapping_add(b),
            IntOp::Sub => a.wrapping_sub(b),
            IntOp::Mul => a.wrapping_mul(b),
            IntOp::And => a & b,
            IntOp::Or => a | b,
            IntOp::Xor => a ^ b,
            IntOp::Shl => a.wrapping_shl(b as u32),
            IntOp::ShrS => (a as i64).wrapping_shr(b as u32) as u64,
            IntOp::ShrU => a.wrapping_shr(b as u32),
            IntOp::Rotl => a.rotate_left((b & 63) as u32),
            IntOp::Rotr => a.rotate_right((b & 63) as u32),
        };
        ValLoc::ConstI64(r as i64)
    }
}

/// Selector of the division-like operations.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DivOp {
    DivS,
    DivU,
    RemS,
    RemU,
}


const fn int_const(ty: ValType, bits: u64) -> ValLoc {
    if is32(ty) { ValLoc::ConstI32(bits as i32) } else { ValLoc::ConstI64(bits as i64) }
}

const fn signed_int(ty: ValType, bits: u64) -> i64 {
    if is32(ty) { bits as i32 as i64 } else { bits as i64 }
}

const fn mul_scale(bits: u64) -> Option<Scale> {
    match bits {
        3 => Some(Scale::S2),
        5 => Some(Scale::S4),
        9 => Some(Scale::S8),
        _ => None,
    }
}

/// A memory load: access size and how the loaded bits become the result.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoadKind {
    /// `i32.load`.
    I32,
    /// `i64.load`.
    I64,
    /// `f32.load`.
    F32,
    /// `f64.load`.
    F64,
    /// Sign- or zero-extending 8/16-bit load into a register of `width`.
    Ext(Width, Ext, bool),
    /// `i64.load32_s`.
    I64S32,
    /// `i64.load32_u`.
    I64U32,
}

impl LoadKind {
    const fn size(self) -> u32 {
        match self {
            Self::I32 | Self::F32 | Self::I64S32 | Self::I64U32 => 4,
            Self::I64 | Self::F64 => 8,
            Self::Ext(_, Ext::Byte, _) => 1,
            Self::Ext(_, Ext::Word, _) => 2,
        }
    }

    const fn result(self) -> ValType {
        match self {
            Self::I32 | Self::Ext(Width::W32, ..) => ValType::I32,
            Self::F32 => ValType::F32,
            Self::F64 => ValType::F64,
            Self::I64 | Self::Ext(Width::W64, ..) | Self::I64S32 | Self::I64U32 => ValType::I64,
        }
    }
}

/// The width of a memory store.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StoreKind {
    S8,
    S16,
    S32,
    S64,
    F32,
    F64,
}

impl StoreKind {
    const fn size(self) -> u32 {
        match self {
            Self::S8 => 1,
            Self::S16 => 2,
            Self::S32 | Self::F32 => 4,
            Self::S64 | Self::F64 => 8,
        }
    }
}

/// A float-to-integer truncation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Trunc {
    /// Source is `f32` (else `f64`).
    single: bool,
    /// Result is `i64` (else `i32`).
    wide: bool,
    /// Signed conversion.
    signed: bool,
    /// `trunc_sat` (else trapping).
    saturating: bool,
}

impl Trunc {
    /// The truncation from float type `from` to integer type `to`.
    const fn new(from: ValType, to: ValType, signed: bool, saturating: bool) -> Self {
        Self {
            single: matches!(from, ValType::F32),
            wide: matches!(to, ValType::I64),
            signed,
            saturating,
        }
    }
}

/// One argument of a runtime helper call.
#[derive(Clone, Copy, Debug)]
enum HArg {
    /// The current `VmCtx` (`r12`).
    Vmctx,
    /// A 32-bit immediate (an index from the instruction).
    Imm(u32),
    /// An operand (already spilled or constant).
    Slot(StackSlot),
}

/// How a call reaches its callee.
#[derive(Clone, Copy, Debug)]
enum CallTarget {
    /// Defined function (index into [`Module::funcs`]).
    Defined(u32),
    /// Imported function (index into the imported functions).
    Imported(u32),
    /// `call_indirect` through `table`; the element index is popped first.
    Indirect { type_idx: u32, table: u32 },
}

/// An operation that can consume comparison flags directly.
#[derive(Clone, Copy)]
enum FlagUse {
    BrIf(u32),
    If(BlockType),
    Select,
}

/// Second operand of an integer ALU instruction.
#[derive(Clone, Copy, Debug)]
enum Rhs {
    Imm(i32),
    Reg(Gpr),
    Mem(Mem),
}

/// Compiles one function body.
struct FuncCompiler<'a> {
    module: &'a Module,
    cpu: CpuFeatures,
    buf: &'a mut X64Buf,
    vs: &'a mut VStack,
    locals: LocalPlan,
    results: &'a [ValType],
    local_types: &'a [ValType],
    ops: &'a [Op],
    pc: usize,
    /// Reusable move list.
    moves: Vec<Move>,
    /// Lazily created trap stubs, by trap code.
    traps: [Option<Label>; NUM_TRAP_CODES],
    /// Per open control frame: whether it was entered in dead code (its whole body is dead).
    dead: Vec<bool>,
    /// `rbp`-relative offset of the return / host-call buffer passed to callees.
    out_buf: i32,
    /// `rbp`-relative offset of the slot saving `r12` across `VmCtx`-switching calls.
    vmctx_save: i32,
    direct_reload: DirectMemoryReload,
    call_args: Vec<StackSlot>,
    frameless: bool,
    /// Integer constant materialization must not clobber a fused comparison's flags.
    keep_flags: bool,
}

impl<'a> FuncCompiler<'a> {
    fn run(
        module: &'a Module,
        (cpu, direct_reload): (CpuFeatures, DirectMemoryReload),
        buf: &'a mut X64Buf,
        vs: &'a mut VStack,
        ty: &'a FuncType,
        vf: &'a ValidatedFunc,
        ops: &'a [Op],
    ) -> CResult {
        if vf.local_types.len() != vf.total_locals as usize
            || vf.local_types.get(..ty.params.len()) != Some(&ty.params[..])
        {
            return Err(internal("local types do not match the signature"));
        }
        if vf.uses_v128 {
            simd_isa(cpu)?;
        }
        let needs = CallNeeds::scan(module, cpu, ops)?;
        let has_ret_buf = !fits_in_regs(&ty.results);
        let max_depth = vf
            .max_stack_depth
            .max(u32::try_from(ty.results.len()).map_err(|_| internal("too many results"))?);
        let locals = LocalPlan::build_x64(&vf.local_types, ops, !needs.has_calls);
        let layout = FrameLayout::new(FrameShape {
            num_locals: vf.total_locals,
            max_stack_depth: max_depth,
            has_ret_buf,
            max_out_stack_args: needs.stack_args,
            max_out_ret_buf: needs.buf_words + u32::from(needs.save_vmctx),
            saved_area_bytes: locals.saved_area_bytes(),
            wide: vf.uses_v128,
        })?;
        vs.reset(layout);
        let out_buf = layout.out_ret_buf_offset();
        let vmctx_save = out_buf + 8 * needs.buf_words as i32;
        let mut gprs = X64_ALLOCATABLE_GPRS;
        let mut fprs = X64_ALLOCATABLE_FPRS;
        let mut all_pinned = true;
        if !needs.has_calls {
            for idx in 0..vf.total_locals {
                match locals.home(&layout, idx) {
                    LocalHome::Gpr(r) => gprs &= !(1 << r),
                    LocalHome::Fpr(r) => fprs &= !(1 << r),
                    LocalHome::Stack(_) => all_pinned = false,
                }
            }
        }
        if vs.regs().allocatable_gprs() != gprs || vs.regs().allocatable_fprs() != fprs {
            *vs.regs_mut() = RegPool::new(gprs, fprs);
        }
        // Single-result function exits merge directly into rax/xmm0. Without nested
        // merges, each stack value needs at most one register, even when snapshotting a
        // local. Reserve two extra GPRs for the largest transient (magic division uses
        // four registers while consuming two operands). Fixed-register evictions move
        // to free registers before resorting to a spill.
        let register_budget = gprs.count_ones().min(fprs.count_ones());
        let register_only = !needs.nested_control && ty.results.len() <= 1 && all_pinned
            && locals.saved_area_bytes() == 0 && max_depth.saturating_add(2) <= register_budget
            && stack_arg_words(&ty.params) == 0;
        let frameless = !needs.has_calls && (layout.total_frame_size() == 0 || register_only);
        let mut c = Self {
            module,
            cpu,
            buf,
            vs,
            locals,
            results: &ty.results,
            local_types: &vf.local_types,
            ops,
            pc: 0,
            moves: Vec::new(),
            traps: [None; NUM_TRAP_CODES],
            dead: Vec::new(),
            out_buf,
            vmctx_save,
            direct_reload,
            call_args: Vec::new(),
            frameless,
            keep_flags: false,
        };
        if !frameless {
            c.prologue_frame()?;
        }
        c.init_locals(ty);
        let start_label = c.buf.new_label();
        let end_label = c.buf.new_label();
        c.vs.push_control(ControlFrame {
            kind: CtrlKind::Function,
            stack_height: 0,
            params: Box::new([]),
            results: ty.results.clone(),
            start_label,
            end_label,
            else_label: None,
            unreachable: false,
        });
        c.dead.push(false);
        while c.pc < ops.len() {
            if c.vs.control_depth() == 0 {
                break;
            }
            let op = &ops[c.pc];
            c.pc += 1;
            let control = matches!(op, Op::Block(_) | Op::Loop(_) | Op::If(_) | Op::Else | Op::End);
            if c.vs.is_unreachable() && !control {
                continue;
            }
            c.op(op)?;
        }
        if c.vs.control_depth() != 0 {
            return Err(internal("function body does not end its outermost block"));
        }
        c.emit_trap_stubs();
        Ok(())
    }

    fn peek_next_op(&self) -> Option<&'a Op> {
        self.ops.get(self.pc)
    }

    fn flag_use(&self, select: bool) -> Option<FlagUse> {
        match self.peek_next_op()? {
            Op::BrIf(depth) => Some(FlagUse::BrIf(*depth)),
            Op::If(bt) => Some(FlagUse::If(*bt)),
            Op::Select | Op::SelectTyped(_) if select => Some(FlagUse::Select),
            _ => None,
        }
    }

    fn fuse_flags(&mut self, next: FlagUse, cond: Cond, parity: Parity) -> CResult {
        self.consume_next_op();
        match next {
            FlagUse::BrIf(depth) => self.emit_br_if_flags(depth, cond, parity),
            FlagUse::If(bt) => self.open_frame(CtrlKind::If, bt, Some((cond, parity))),
            FlagUse::Select => self.select(Some(cond)),
        }
    }

    fn consume_next_op(&mut self) -> Option<&'a Op> {
        let op = self.ops.get(self.pc)?;
        self.pc += 1;
        Some(op)
    }

    // -----------------------------------------------------------------------------------------
    // Prologue, epilogue, traps.

    fn prologue_frame(&mut self) -> CResult {
        let layout = *self.vs.layout();
        let total = disp(u64::from(layout.total_frame_size()))?;
        prologue_enter(self.buf);
        // Stack-overflow check before touching the new frame. `rsp` is 16-byte aligned after
        // `push rbp` and `total` is a multiple of 16, so it stays aligned at every call.
        self.buf.emit(|e| e.lea(Width::W64, SCRATCH, at(Gpr::RSP, -total)));
        self.buf.emit(|e| e.alu_rm(Alu::Cmp, Width::W64, SCRATCH, at(VMCTX, OFF_STACK_LIMIT)));
        let overflow = self.trap(TrapCode::StackOverflow);
        self.buf.jcc(Cond::B, overflow)?;
        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RSP, SCRATCH));
        // Save callee-saved GPRs used for pinned locals before modifying them.
        for (k, &reg) in self.locals.saved_gprs().iter().enumerate() {
            let slot = frame(FrameLayout::saved_reg_offset(k as u32));
            self.buf.emit(|e| e.mov_mr(Width::W64, slot, g(reg)));
        }
        let fpr_base = self.locals.saved_gprs().len() as u32;
        for (k, &reg) in self.locals.saved_fprs().iter().enumerate() {
            let slot = frame(FrameLayout::saved_reg_offset(fpr_base + k as u32));
            self.buf.emit(|e| e.movsd_mr(slot, xr(reg)));
        }
        if layout.has_ret_buf() {
            let slot = frame(layout.ret_buf_slot_offset());
            self.buf.emit(|e| e.mov_mr(Width::W64, slot, RET_BUF));
        }
        Ok(())
    }

    fn init_locals(&mut self, ty: &FuncType) {
        let layout = *self.vs.layout();
        // An incoming argument register may be another parameter's home. Only writes
        // to such registers must wait until all the other arguments have been read.
        let mut pending = [None; ARG_GPRS.len() + NUM_ARG_XMMS as usize];
        let mut count = 0;
        for (i, (arg, &pty)) in arg_locs(&ty.params).zip(ty.params.iter()).enumerate() {
            let from = match arg {
                ArgLoc::Gpr(r) => ValLoc::Gpr(r.code()),
                ArgLoc::Xmm(x) => ValLoc::Fpr(x.code()),
                ArgLoc::Stack(k) => ValLoc::Stack(FrameLayout::in_stack_arg_offset(k)),
            };
            let to = match self.locals.home(&layout, i as u32) {
                LocalHome::Gpr(r) => ValLoc::Gpr(r),
                LocalHome::Fpr(r) => ValLoc::Fpr(r),
                LocalHome::Stack(off) => {
                    self.store(pty, from, frame(off));
                    continue;
                }
            };
            if from != to {
                let overlaps_args = match to {
                    ValLoc::Gpr(r) => ARG_GPRS.contains(&g(r)),
                    ValLoc::Fpr(r) => r < NUM_ARG_XMMS,
                    _ => unreachable!(),
                };
                if overlaps_args {
                    pending[count] = Some((StackSlot { ty: pty, loc: from }, to));
                    count += 1;
                } else {
                    self.transfer(pty, from, to);
                }
            }
        }
        self.parallel_copies(&mut pending[..count]);
        let num_params = ty.params.len() as u32;
        if layout.num_locals() > num_params {
            let mut zeroed_scratch = false;
            let mut zeroed_fp_scratch = false;
            for i in num_params..layout.num_locals() {
                match self.locals.home(&layout, i) {
                    LocalHome::Gpr(dst) => {
                        let dst = g(dst);
                        self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, dst, dst));
                    }
                    LocalHome::Fpr(dst) => {
                        let dst = xr(dst);
                        self.buf.emit(|e| e.xorps_rr(dst, dst));
                    }
                    LocalHome::Stack(off) if self.local_types[i as usize] == ValType::V128 => {
                        if !zeroed_fp_scratch {
                            self.buf.emit(|e| e.xorps_rr(FP_SCRATCH, FP_SCRATCH));
                            zeroed_fp_scratch = true;
                        }
                        self.buf.emit(|e| store_xmm(e, ValType::V128, frame(off), FP_SCRATCH));
                    }
                    LocalHome::Stack(off) => {
                        if !zeroed_scratch {
                            self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, SCRATCH, SCRATCH));
                            zeroed_scratch = true;
                        }
                        self.buf.emit(|e| e.mov_mr(Width::W64, frame(off), SCRATCH));
                    }
                }
            }
        }
    }

    /// Moves the results (in their merge locations) to their ABI locations and returns.
    fn epilogue_results(&mut self) {
        let results = self.results;
        match ret_locs(results) {
            Some(locs) => {
                if results.len() >= 2 {
                    for (i, (&loc, &ty)) in locs.iter().zip(results.iter()).enumerate() {
                        let src = self.vs.stack_slot_loc(i);
                        match loc {
                            ArgLoc::Gpr(r) => self.load_gpr(ty, src, r),
                            ArgLoc::Xmm(x) => self.load_fpr(ty, src, x),
                            ArgLoc::Stack(_) => {}
                        }
                    }
                }
            }
            None => {
                let slot = frame(self.vs.layout().ret_buf_slot_offset());
                self.buf.emit(|e| e.mov_rm(Width::W64, Gpr::RAX, slot));
                for (i, (&ty, w)) in results.iter().zip(raw_offsets(results)).enumerate() {
                    let src = self.vs.stack_slot_loc(i);
                    self.store(ty, src, at(Gpr::RAX, 8 * w as i32));
                }
            }
        }
        for (k, &reg) in self.locals.saved_gprs().iter().enumerate() {
            let slot = frame(FrameLayout::saved_reg_offset(k as u32));
            self.buf.emit(|e| e.mov_rm(Width::W64, g(reg), slot));
        }
        let fpr_base = self.locals.saved_gprs().len() as u32;
        for (k, &reg) in self.locals.saved_fprs().iter().enumerate() {
            let slot = frame(FrameLayout::saved_reg_offset(fpr_base + k as u32));
            self.buf.emit(|e| e.movsd_rm(xr(reg), slot));
        }
        if self.frameless {
            self.buf.emit(|e| e.ret());
        } else {
            epilogue(self.buf);
        }
    }

    /// The cold stub raising `code`.
    fn trap(&mut self, code: TrapCode) -> Label {
        let idx = code as usize % NUM_TRAP_CODES;
        if let Some(label) = self.traps[idx] {
            return label;
        }
        let label = self.buf.new_label();
        self.traps[idx] = Some(label);
        label
    }

    /// Calls the non-returning trap helper, aligning `rsp` here when the function has no frame.
    fn emit_trap_stubs(&mut self) {
        for (code, label) in self.traps.iter().enumerate() {
            if let Some(label) = *label {
                self.buf.bind_label(label);
                self.buf.emit(|e| e.mov_ri32(Gpr::RDI, code as u32));
                self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, Gpr::RSI, Gpr::RSI));
                if self.frameless {
                    self.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RSP, 8));
                }
                call_helper(self.buf, OFF_HELPER_TRAP);
                self.buf.emit(|e| e.int3());
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Value transfers.

    /// Where the `v128` at `loc` (a register, a local or a frame slot) can be read.
    fn v128_operand(&self, loc: ValLoc) -> RegMem<Xmm> {
        match loc {
            ValLoc::Fpr(r) => RegMem::Reg(xr(r)),
            ValLoc::Stack(off) => RegMem::Mem(frame(off)),
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Fpr(r) => RegMem::Reg(xr(r)),
                LocalHome::Stack(off) => RegMem::Mem(frame(off)),
                LocalHome::Gpr(_) => unreachable!("v128 local pinned in a GPR"),
            },
            _ => unreachable!("v128 operand in a GPR or a scalar constant"),
        }
    }

    /// Loads the value of `ty` at `loc` into the GPR `dst` (32-bit values zero-extended).
    fn load_gpr(&mut self, ty: ValType, loc: ValLoc, dst: Gpr) {
        let w = width(ty);
        match loc {
            ValLoc::Gpr(r) => {
                if r != dst.code() {
                    self.buf.emit(|e| e.mov_rr(w, dst, g(r)));
                }
            }
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Gpr(r) => {
                    if r != dst.code() {
                        self.buf.emit(|e| e.mov_rr(w, dst, g(r)));
                    }
                }
                LocalHome::Fpr(r) => self.load_gpr(ty, ValLoc::Fpr(r), dst),
                LocalHome::Stack(off) => self.buf.emit(|e| e.mov_rm(w, dst, frame(off))),
            },
            ValLoc::Fpr(r) => {
                if is32(ty) {
                    self.buf.emit(|e| e.movd_rx(dst, xr(r)));
                } else {
                    self.buf.emit(|e| e.movq_rx(dst, xr(r)));
                }
            }
            ValLoc::Stack(off) => self.buf.emit(|e| e.mov_rm(w, dst, frame(off))),
            c => {
                let value = const_value(c);
                let keep_flags = self.keep_flags;
                self.buf.emit(|e| e.load_imm(dst, value, keep_flags));
            }
        }
    }

    /// Loads the float or `v128` of `ty` at `loc` into `dst`.
    fn load_fpr(&mut self, ty: ValType, loc: ValLoc, dst: Xmm) {
        if ty == ValType::V128 {
            match self.v128_operand(loc) {
                RegMem::Reg(src) if src == dst => {}
                RegMem::Reg(src) => self.buf.emit(|e| e.movaps_rr(dst, src)),
                RegMem::Mem(mem) => self.buf.emit(|e| load_xmm(e, ty, dst, mem)),
            }
            return;
        }
        let single = is32(ty);
        match loc {
            ValLoc::Fpr(r) => {
                if r != dst.code() {
                    self.buf.emit(|e| e.movaps_rr(dst, xr(r)));
                }
            }
            ValLoc::Gpr(r) => {
                if single {
                    self.buf.emit(|e| e.movd_xr(dst, g(r)));
                } else {
                    self.buf.emit(|e| e.movq_xr(dst, g(r)));
                }
            }
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Gpr(r) => {
                    if single {
                        self.buf.emit(|e| e.movd_xr(dst, g(r)));
                    } else {
                        self.buf.emit(|e| e.movq_xr(dst, g(r)));
                    }
                }
                LocalHome::Fpr(r) => self.load_fpr(ty, ValLoc::Fpr(r), dst),
                LocalHome::Stack(off) => {
                    if single {
                        self.buf.emit(|e| e.movss_rm(dst, frame(off)));
                    } else {
                        self.buf.emit(|e| e.movsd_rm(dst, frame(off)));
                    }
                }
            },
            ValLoc::Stack(off) => {
                if single {
                    self.buf.emit(|e| e.movss_rm(dst, frame(off)));
                } else {
                    self.buf.emit(|e| e.movsd_rm(dst, frame(off)));
                }
            }
            c => {
                let bits = const_value(c);
                if bits == 0 {
                    self.buf.emit(|e| e.xorps_rr(dst, dst));
                } else if single {
                    self.buf.movss_rip_pool(dst, bits as u32);
                } else {
                    self.buf.movsd_rip_pool(dst, bits);
                }
            }
        }
    }

    /// Stores the value of `ty` at `loc` into the 8-byte slot (16 bytes for `v128`) `mem`,
    /// zero-extending 32-bit values. May clobber `r11` (never part of `mem`) and `xmm15`.
    fn store(&mut self, ty: ValType, loc: ValLoc, mem: Mem) {
        if ty == ValType::V128 {
            let src = match self.v128_operand(loc) {
                RegMem::Reg(src) => src,
                RegMem::Mem(src) if src == mem => return,
                RegMem::Mem(src) => {
                    self.buf.emit(|e| load_xmm(e, ty, FP_SCRATCH, src));
                    FP_SCRATCH
                }
            };
            self.buf.emit(|e| store_xmm(e, ty, mem, src));
            return;
        }
        match loc {
            ValLoc::Gpr(r) => self.buf.emit(|e| e.mov_mr(Width::W64, mem, g(r))),
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Gpr(r) => self.buf.emit(|e| e.mov_mr(Width::W64, mem, g(r))),
                LocalHome::Fpr(r) => self.store(ty, ValLoc::Fpr(r), mem),
                LocalHome::Stack(off) => {
                    if frame(off) != mem {
                        self.buf.emit(|e| e.mov_rm(width(ty), SCRATCH, frame(off)));
                        self.buf.emit(|e| e.mov_mr(Width::W64, mem, SCRATCH));
                    }
                }
            },
            ValLoc::Fpr(r) => {
                if is32(ty) {
                    self.buf.emit(|e| e.movd_rx(SCRATCH, xr(r)));
                    self.buf.emit(|e| e.mov_mr(Width::W64, mem, SCRATCH));
                } else {
                    self.buf.emit(|e| store_xmm(e, ty, mem, xr(r)));
                }
            }
            ValLoc::Stack(off) => {
                if frame(off) != mem {
                    self.buf.emit(|e| e.mov_rm(width(ty), SCRATCH, frame(off)));
                    self.buf.emit(|e| e.mov_mr(Width::W64, mem, SCRATCH));
                }
            }
            c => {
                let value = const_value(c);
                if let Ok(imm) = i32::try_from(value as i64) {
                    self.buf.emit(|e| e.mov_mi(Width::W64, mem, imm));
                } else {
                    self.buf.emit(|e| e.load_imm(SCRATCH, value, false));
                    self.buf.emit(|e| e.mov_mr(Width::W64, mem, SCRATCH));
                }
            }
        }
    }

    /// Emits the transfer of a value of `ty` from `from` to `to`.
    fn transfer(&mut self, ty: ValType, from: ValLoc, to: ValLoc) {
        debug_assert!(!self.frameless || !matches!((from, to), (ValLoc::Stack(_), _) | (_, ValLoc::Stack(_))));
        match to {
            ValLoc::Gpr(r) => self.load_gpr(ty, from, g(r)),
            ValLoc::Fpr(r) => self.load_fpr(ty, from, xr(r)),
            ValLoc::Stack(off) => self.store(ty, from, frame(off)),
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Gpr(r) => self.load_gpr(ty, from, g(r)),
                LocalHome::Fpr(r) => self.load_fpr(ty, from, xr(r)),
                LocalHome::Stack(off) => self.store(ty, from, frame(off)),
            },
            ValLoc::ConstI32(_) | ValLoc::ConstI64(_) | ValLoc::ConstF32(_) | ValLoc::ConstF64(_) => {}
        }
    }

    fn emit_move(&mut self, mv: Option<Move>) {
        if let Some(mv) = mv {
            self.transfer(mv.ty, mv.from, mv.to);
        }
    }

    /// Emits and clears the pending moves.
    fn flush_moves(&mut self) {
        let moves = core::mem::take(&mut self.moves);
        for mv in &moves {
            self.transfer(mv.ty, mv.from, mv.to);
        }
        self.moves = moves;
        self.moves.clear();
    }

    fn spill_all(&mut self) {
        self.vs.spill_all(&mut self.moves);
        self.flush_moves();
    }

    // -----------------------------------------------------------------------------------------
    // Operands.

    fn pop(&mut self) -> CResult<StackSlot> {
        self.vs.pop().ok_or_else(|| internal("operand stack underflow"))
    }

    /// Spills everything, then pops the top `N` operands (bottom first); none is in a register.
    fn spill_pop<const N: usize>(&mut self) -> CResult<[StackSlot; N]> {
        self.spill_all();
        let base = self.vs.len().checked_sub(N).ok_or_else(|| internal("operand stack underflow"))?;
        let vs = &*self.vs;
        let out = core::array::from_fn(|i| vs.slot(base + i));
        self.vs.truncate(base);
        Ok(out)
    }

    fn alloc_gpr(&mut self) -> u8 {
        let (reg, spill) = self.vs.alloc_gpr(None);
        self.emit_move(spill);
        reg
    }

    fn alloc_fpr(&mut self) -> u8 {
        let (reg, spill) = self.vs.alloc_fpr(None);
        self.emit_move(spill);
        reg
    }

    /// A temporary GPR holding the popped `slot` (its own register, or a new one).
    fn gpr_of(&mut self, slot: StackSlot) -> u8 {
        if let ValLoc::Gpr(r) = slot.loc {
            return r;
        }
        let r = self.alloc_gpr();
        self.load_gpr(slot.ty, slot.loc, g(r));
        r
    }

    /// A temporary FPR holding the popped `slot` (its own register, or a new one).
    fn fpr_of(&mut self, slot: StackSlot) -> u8 {
        if let ValLoc::Fpr(r) = slot.loc {
            return r;
        }
        let r = self.alloc_fpr();
        self.load_fpr(slot.ty, slot.loc, xr(r));
        r
    }

    fn push_gpr(&mut self, ty: ValType, r: u8) {
        self.vs.push(ty, ValLoc::Gpr(r));
    }

    fn push_fpr(&mut self, ty: ValType, r: u8) {
        self.vs.push(ty, ValLoc::Fpr(r));
    }

    fn release_gpr(&mut self, r: u8) {
        self.vs.release_loc(ValLoc::Gpr(r));
    }

    fn release_fpr(&mut self, r: u8) {
        self.vs.release_loc(ValLoc::Fpr(r));
    }

    fn int_reg(&self, loc: ValLoc) -> Option<Gpr> {
        match loc {
            ValLoc::Gpr(r) => Some(g(r)),
            ValLoc::Local(idx) => self.locals.pinned_gpr(idx).map(g),
            _ => None,
        }
    }

    /// A read-only integer input, plus whether its GPR can be reused for the result.
    fn int_input(&mut self, slot: StackSlot) -> (Gpr, bool) {
        if let ValLoc::Local(idx) = slot.loc
            && let Some(r) = self.locals.pinned_gpr(idx)
        {
            (g(r), false)
        } else {
            (g(self.gpr_of(slot)), true)
        }
    }

    /// The second operand of an integer instruction on `ty`: an immediate when the constant
    /// fits a sign-extended `imm32`, else a register or frame slot (`r11` for wide constants).
    fn int_rhs(&mut self, ty: ValType, slot: StackSlot) -> Rhs {
        match slot.loc {
            ValLoc::Gpr(r) => Rhs::Reg(g(r)),
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Gpr(r) => Rhs::Reg(g(r)),
                LocalHome::Fpr(r) => {
                    self.load_gpr(ty, ValLoc::Fpr(r), SCRATCH);
                    Rhs::Reg(SCRATCH)
                }
                LocalHome::Stack(off) => Rhs::Mem(frame(off)),
            },
            ValLoc::Stack(off) => Rhs::Mem(frame(off)),
            ValLoc::Fpr(_) => {
                self.load_gpr(ty, slot.loc, SCRATCH);
                Rhs::Reg(SCRATCH)
            }
            ValLoc::ConstI32(v) => Rhs::Imm(v),
            c => {
                let value = const_value(c);
                if is32(ty) {
                    Rhs::Imm(value as u32 as i32)
                } else if let Ok(imm) = i32::try_from(value as i64) {
                    Rhs::Imm(imm)
                } else {
                    self.buf.emit(|e| e.load_imm(SCRATCH, value, false));
                    Rhs::Reg(SCRATCH)
                }
            }
        }
    }

    fn alu(&mut self, op: Alu, w: Width, dst: Gpr, rhs: Rhs) {
        match rhs {
            Rhs::Imm(imm) => self.buf.emit(|e| e.alu_ri(op, w, dst, imm)),
            Rhs::Reg(r) => self.buf.emit(|e| e.alu_rr(op, w, dst, r)),
            Rhs::Mem(m) => self.buf.emit(|e| e.alu_rm(op, w, dst, m)),
        }
    }

    /// Tests an integer operand against zero (sets `ZF` when it is zero).
    fn test_zero(&mut self, w: Width, loc: ValLoc) -> CResult {
        let at = self.buf.pos();
        match loc {
            ValLoc::Gpr(r) => self.buf.emit(|e| e.test_rr(w, g(r), g(r))),
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Gpr(r) => self.buf.emit(|e| e.test_rr(w, g(r), g(r))),
                LocalHome::Fpr(_) => return Err(internal("condition in a float register")),
                LocalHome::Stack(off) => self.buf.emit(|e| e.alu_mi(Alu::Cmp, w, frame(off), 0)),
            },
            ValLoc::Stack(off) => self.buf.emit(|e| e.alu_mi(Alu::Cmp, w, frame(off), 0)),
            _ => return Err(internal("condition is not in a register or slot")),
        }
        self.buf.mark_test(at);
        Ok(())
    }

    fn branch_on_flags(&mut self, cond: Cond, parity: Parity, label: Label) -> CResult {
        match parity {
            Parity::Ignore => self.buf.jcc(cond, label),
            Parity::True => {
                self.buf.jcc(Cond::P, label)?;
                self.buf.jcc(cond, label)
            }
            Parity::False => {
                let unordered = self.buf.new_label();
                self.buf.jcc(Cond::P, unordered)?;
                self.buf.jcc(cond, label)?;
                self.buf.bind_label(unordered);
                Ok(())
            }
        }
    }

    fn branch_on_false(&mut self, cond: Cond, parity: Parity, label: Label) -> CResult {
        let parity = match parity {
            Parity::False => Parity::True,
            Parity::True => Parity::False,
            Parity::Ignore => Parity::Ignore,
        };
        self.branch_on_flags(cond.invert(), parity, label)
    }

    /// Emits `br_if(depth)` assuming CPU flags are already set so `cond` means "branch taken".
    fn emit_br_if_flags(&mut self, depth: u32, cond: Cond, parity: Parity) -> CResult {
        let label = self.branch_moves(depth)?;
        if self.moves.is_empty() {
            self.branch_on_flags(cond, parity, label)
        } else {
            let skip = self.buf.new_label();
            self.branch_on_false(cond, parity, skip)?;
            self.flush_moves();
            self.buf.jmp(label)?;
            self.buf.bind_label(skip);
            Ok(())
        }
    }

    // -----------------------------------------------------------------------------------------
    // Runtime helpers.

    /// Calls helper `off` with `args` (operands already spilled), pushing its result of type
    /// `ret`; `reload` refreshes the cached memory size afterwards.
    fn helper(&mut self, off: i32, args: &[HArg], ret: Option<ValType>, reload: bool) -> CResult {
        // Keep CallNeeds::scan in sync with lowering: returning calls require a
        // checked frame and cannot have live caller-saved local homes.
        debug_assert!(!self.frameless && self.vs.regs().allocatable_gprs() == X64_ALLOCATABLE_GPRS
            && self.vs.regs().allocatable_fprs() == X64_ALLOCATABLE_FPRS);
        let (mut gi, mut fi) = (0usize, 0u8);
        for &arg in args {
            let dst = *ARG_GPRS.get(gi).ok_or_else(|| internal("too many helper arguments"))?;
            match arg {
                HArg::Vmctx => {
                    self.buf.emit(|e| e.mov_rr(Width::W64, dst, VMCTX));
                    gi += 1;
                }
                HArg::Imm(v) => {
                    self.buf.emit(|e| e.load_imm(dst, u64::from(v), false));
                    gi += 1;
                }
                HArg::Slot(slot) if slot.ty.in_fpr() => {
                    self.load_fpr(slot.ty, slot.loc, xr(fi));
                    fi += 1;
                }
                HArg::Slot(slot) => {
                    self.load_gpr(slot.ty, slot.loc, dst);
                    gi += 1;
                }
            }
        }
        call_helper(self.buf, off);
        if reload {
            reload_mem_size(self.buf);
        }
        match ret {
            Some(ty) if ty.in_fpr() => {
                let mv = self.vs.take_specific_fpr(0, None);
                self.emit_move(mv);
                self.push_fpr(ty, 0);
            }
            Some(ty) => {
                let mv = self.vs.take_specific_gpr(0, None);
                self.emit_move(mv);
                if ty == ValType::I32 {
                    self.buf.emit(|e| e.mov_rr(Width::W32, Gpr::RAX, Gpr::RAX));
                }
                self.push_gpr(ty, 0);
            }
            None => {}
        }
        Ok(())
    }
}

impl FuncCompiler<'_> {
    // -----------------------------------------------------------------------------------------
    // Control flow.

    fn block_sig(&self, bt: BlockType) -> CResult<(Box<[ValType]>, Box<[ValType]>)> {
        let (params, results) =
            self.module.block_signature(bt).ok_or_else(|| internal("block type index"))?;
        Ok((params.into(), results.into()))
    }

    /// Moves the top `types.len()` operands to the merge locations of a frame starting at
    /// `height` and records them there (both arms of an `if` and every loop back-edge then
    /// start from the same state).
    fn place_at_merge(&mut self, height: usize, types: &[ValType]) {
        self.vs.merge_moves(height, types, &mut self.moves);
        let moves = core::mem::take(&mut self.moves);
        for mv in &moves {
            let evicted = match mv.to {
                ValLoc::Gpr(r) => self.vs.take_specific_gpr(r, None),
                ValLoc::Fpr(r) => self.vs.take_specific_fpr(r, None),
                _ => None,
            };
            self.emit_move(evicted);
            self.transfer(mv.ty, mv.from, mv.to);
            self.vs.set_loc(mv.slot, mv.to);
        }
        self.moves = moves;
        self.moves.clear();
    }

    /// Pushes `types` living in the merge locations of a frame starting at `height`.
    fn push_merged(&mut self, height: usize, types: &[ValType]) {
        for (i, &ty) in types.iter().enumerate() {
            let loc = self.vs.merge_loc(height, types.len(), i, ty);
            let evicted = match loc {
                ValLoc::Gpr(r) => self.vs.take_specific_gpr(r, None),
                ValLoc::Fpr(r) => self.vs.take_specific_fpr(r, None),
                _ => None,
            };
            self.emit_move(evicted);
            self.vs.push(ty, loc);
        }
    }

    /// Opens a `block`, `loop` or `if` (popping the `if` condition). Operands below the frame
    /// are spilled; `loop`/`if` parameters move to their merge locations.
    fn open_frame(&mut self, kind: CtrlKind, bt: BlockType, flags: Option<(Cond, Parity)>) -> CResult {
        let (params, results) = self.block_sig(bt)?;
        let start_label = self.buf.new_label();
        let end_label = self.buf.new_label();
        if self.vs.is_unreachable() {
            let stack_height = self.vs.len();
            self.vs.push_control(ControlFrame {
                kind,
                stack_height,
                params,
                results,
                start_label,
                end_label,
                else_label: None,
                unreachable: true,
            });
            self.dead.push(true);
            return Ok(());
        }
        let cond = if kind == CtrlKind::If && flags.is_none() { Some(self.pop()?) } else { None };
        let height = self
            .vs
            .len()
            .checked_sub(params.len())
            .ok_or_else(|| internal("block parameters underflow"))?;
        // With parameters to place, park a register condition in its own (free) spill slot so
        // the placement cannot clobber it. A pinned `ValLoc::Local` sits in a callee-saved GPR
        // that `place_at_merge` never writes, so it stays valid directly.
        let cond_loc = match cond {
            Some(StackSlot { loc: ValLoc::Gpr(r), .. }) if !params.is_empty() => {
                let off = self.vs.layout().stack_slot_offset(self.vs.len());
                self.buf.emit(|e| e.mov_mr(Width::W32, frame(off), g(r)));
                self.release_gpr(r);
                Some(ValLoc::Stack(off))
            }
            other => other.map(|slot| slot.loc),
        };
        self.keep_flags = flags.is_some();
        self.vs.spill_range(0..height, &mut self.moves);
        self.flush_moves();
        if kind != CtrlKind::Block {
            self.place_at_merge(height, &params);
        }
        self.keep_flags = false;
        let else_label = if let Some((cond, parity)) = flags {
            let label = self.buf.new_label();
            self.branch_on_false(cond, parity, label)?;
            Some(label)
        } else if let Some(loc) = cond_loc {
            let label = self.buf.new_label();
            match loc {
                ValLoc::ConstI32(0) => self.buf.jmp(label)?,
                ValLoc::ConstI32(_) => {}
                loc => {
                    self.test_zero(Width::W32, loc)?;
                    self.vs.release_loc(loc);
                    self.buf.jcc(Cond::E, label)?;
                }
            }
            Some(label)
        } else {
            None
        };
        if kind == CtrlKind::Loop {
            self.buf.bind_loop_header(start_label);
        }
        self.vs.push_control(ControlFrame {
            kind,
            stack_height: height,
            params,
            results,
            start_label,
            end_label,
            else_label,
            unreachable: false,
        });
        self.dead.push(false);
        Ok(())
    }

    fn op_else(&mut self) -> CResult {
        if self.dead.last().copied().unwrap_or(true) {
            return Ok(());
        }
        let frame = self.vs.current_control().ok_or_else(|| internal("else outside if"))?;
        let (height, end_label, reachable) = (frame.stack_height, frame.end_label, !frame.unreachable);
        let else_label = frame.else_label.ok_or_else(|| internal("else without if"))?;
        let (params, results) = (frame.params.clone(), frame.results.clone());
        if reachable {
            self.vs.merge_moves(height, &results, &mut self.moves);
            self.flush_moves();
            self.buf.jmp(end_label)?;
        }
        self.vs.truncate(height);
        self.buf.bind_label(else_label);
        if let Some(frame) = self.vs.current_control_mut() {
            frame.else_label = None;
            frame.unreachable = false;
        }
        self.push_merged(height, &params);
        Ok(())
    }

    fn op_end(&mut self) -> CResult {
        let entered_dead = self.dead.pop().ok_or_else(|| internal("end without block"))?;
        if entered_dead {
            self.vs.pop_control();
            return Ok(());
        }
        let frame = self.vs.current_control().ok_or_else(|| internal("end without block"))?;
        let (height, kind, reachable) = (frame.stack_height, frame.kind, !frame.unreachable);
        let (end_label, else_label) = (frame.end_label, frame.else_label);
        let results = frame.results.clone();
        if reachable {
            self.vs.merge_moves(height, &results, &mut self.moves);
            self.flush_moves();
        }
        self.vs.truncate(height);
        if let Some(label) = else_label {
            // `if` without `else`: the parameters (validated equal to the results) already sit
            // in the shared merge locations.
            self.buf.bind_label(label);
        }
        self.buf.bind_label(end_label);
        self.vs.pop_control();
        if kind == CtrlKind::Function {
            self.epilogue_results();
        } else {
            self.push_merged(height, &results);
        }
        Ok(())
    }

    /// The pending moves and target label of a branch to label `depth`.
    fn branch_moves(&mut self, depth: u32) -> CResult<Label> {
        let frame = self.vs.frame_at_depth(depth).ok_or_else(|| internal("branch depth"))?;
        let label = frame.branch_label();
        self.vs.merge_moves(frame.stack_height, frame.branch_types(), &mut self.moves);
        Ok(label)
    }

    fn op_br(&mut self, depth: u32) -> CResult {
        let label = self.branch_moves(depth)?;
        self.flush_moves();
        self.buf.jmp(label)?;
        self.vs.set_unreachable();
        Ok(())
    }

    fn op_br_if(&mut self, depth: u32) -> CResult {
        let cond = self.pop()?;
        match cond.loc {
            ValLoc::ConstI32(0) => Ok(()),
            ValLoc::ConstI32(_) => self.op_br(depth),
            loc => {
                self.test_zero(Width::W32, loc)?;
                self.vs.release_loc(loc);
                self.emit_br_if_flags(depth, Cond::Ne, Parity::Ignore)
            }
        }
    }

    fn op_br_table(&mut self, targets: &[u32], default: u32) -> CResult {
        let idx = self.pop()?;
        if let ValLoc::ConstI32(v) = idx.loc {
            let depth = targets.get(v as u32 as usize).copied().unwrap_or(default);
            return self.op_br(depth);
        }
        let n = u32::try_from(targets.len()).map_err(|_| internal("br_table too large"))?;
        let reg = self.gpr_of(idx);
        // Clamp out-of-range indices to the default entry `n`.
        self.buf.emit(|e| e.mov_ri32(SCRATCH, n));
        self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W32, g(reg), SCRATCH));
        self.buf.emit(|e| e.cmov_rr(Cond::A, Width::W32, g(reg), SCRATCH));
        self.release_gpr(reg);
        // One entry per index: the target itself when no value moves, else a stub per depth.
        let mut stubs: Vec<(u32, Label)> = Vec::new();
        let mut entries = Vec::with_capacity(targets.len() + 1);
        for &depth in targets.iter().chain(core::iter::once(&default)) {
            if let Some(&(_, stub)) = stubs.iter().find(|(d, _)| *d == depth) {
                entries.push(stub);
                continue;
            }
            let label = self.branch_moves(depth)?;
            if self.moves.is_empty() {
                entries.push(label);
            } else {
                self.moves.clear();
                let stub = self.buf.new_label();
                stubs.push((depth, stub));
                entries.push(stub);
            }
        }
        self.buf.emit_jump_table(g(reg), &entries)?;
        for (depth, stub) in stubs {
            self.buf.bind_label(stub);
            let label = self.branch_moves(depth)?;
            self.flush_moves();
            self.buf.jmp(label)?;
        }
        self.vs.set_unreachable();
        Ok(())
    }

    fn op_return(&mut self) -> CResult {
        let depth = self.vs.control_depth().checked_sub(1).ok_or_else(|| internal("return"))?;
        self.op_br(depth as u32)
    }

    // -----------------------------------------------------------------------------------------
    // Calls.

    /// Moves arguments to their ABI locations: stack words first, then parallel register
    /// copies, then loads from constants and frame slots.
    fn setup_args(&mut self, ty: &FuncType, args: &[StackSlot]) -> CResult {
        let total = disp(u64::from(self.vs.layout().total_frame_size()))?;
        let mut pending = [None; ARG_GPRS.len() + NUM_ARG_XMMS as usize];
        let mut count = 0;
        for (loc, &slot) in arg_locs(&ty.params).zip(args) {
            let to = match loc {
                ArgLoc::Stack(k) => {
                    let off = -total + FrameLayout::out_stack_arg_sp_offset(k);
                    self.store(slot.ty, slot.loc, frame(off));
                    continue;
                }
                ArgLoc::Gpr(r) => ValLoc::Gpr(r.code()),
                ArgLoc::Xmm(x) => ValLoc::Fpr(x.code()),
            };
            if to != slot.loc {
                pending[count] = Some((slot, to));
                count += 1;
            }
        }
        self.parallel_copies(&mut pending[..count]);
        Ok(())
    }

    fn parallel_copies(&mut self, pending: &mut [Option<(StackSlot, ValLoc)>]) {
        fn reg_bit(loc: ValLoc) -> u32 {
            match loc {
                ValLoc::Gpr(r) => 1 << r,
                ValLoc::Fpr(r) => 1 << (16 + r),
                _ => 0,
            }
        }
        loop {
            let mut sources = pending.iter().flatten().fold(0, |set, (s, _)| set | reg_bit(s.loc));
            if sources == 0 {
                break;
            }
            let mut changed = false;
            for entry in &mut *pending {
                if let Some((s, to)) = *entry
                    && s.loc.is_reg() && sources & reg_bit(to) == 0
                {
                    self.transfer(s.ty, s.loc, to);
                    sources &= !reg_bit(s.loc);
                    *entry = None;
                    changed = true;
                }
            }
            if !changed {
                // Cut a cycle with the scratch register of its class. The deferred loads
                // below cannot clobber scratch while it still holds a parallel-copy source.
                let (slot, _) = pending.iter().flatten().find(|(s, _)| s.loc.is_reg()).unwrap();
                let from = slot.loc;
                let tmp = if slot.ty.in_fpr() {
                    ValLoc::Fpr(FP_SCRATCH.code())
                } else {
                    ValLoc::Gpr(SCRATCH.code())
                };
                self.transfer(slot.ty, from, tmp);
                for (s, _) in pending.iter_mut().flatten() {
                    if s.loc == from {
                        s.loc = tmp;
                    }
                }
            }
        }
        for (slot, to) in pending.iter().flatten() {
            self.transfer(slot.ty, slot.loc, *to);
        }
    }

    /// `lea r10, [out_buf]` when the results of `ty` come back through the return buffer.
    fn setup_ret_buf(&mut self, ty: &FuncType) {
        if !fits_in_regs(&ty.results) {
            let addr = frame(self.out_buf);
            self.buf.emit(|e| e.lea(Width::W64, RET_BUF, addr));
        }
    }

    /// Host path of a call: arguments to the buffer, `set_ctx` loads `rdi`/`esi` (it may use
    /// `r11`), `call_host`, then register-sized results back into their ABI registers so the
    /// code after the call is shared with the `WebAssembly` path.
    fn host_call(&mut self, ty: &FuncType, args: &[StackSlot], set_ctx: impl FnOnce(&mut X64Buf)) {
        for (slot, w) in args.iter().zip(raw_offsets(&ty.params)) {
            let dst = frame(self.out_buf + 8 * w as i32);
            self.store(slot.ty, slot.loc, dst);
        }
        set_ctx(&mut *self.buf);
        let addr = frame(self.out_buf);
        self.buf.emit(|e| e.lea(Width::W64, Gpr::RDX, addr));
        call_helper(self.buf, OFF_HELPER_CALL_HOST);
        // HostCaller can replace the allocation, rather than just growing it in place.
        reload_mem(self.buf);
        if let Some(locs) = ret_locs(&ty.results) {
            for ((&loc, &rty), w) in locs.iter().zip(ty.results.iter()).zip(raw_offsets(&ty.results)) {
                let src = ValLoc::Stack(self.out_buf + 8 * w as i32);
                match loc {
                    ArgLoc::Gpr(r) => self.load_gpr(rty, src, r),
                    ArgLoc::Xmm(x) => self.load_fpr(rty, src, x),
                    ArgLoc::Stack(_) => {}
                }
            }
        }
    }

    /// Bounds-checks the index in `entry` and replaces it with the table slot address.
    fn table_entry(&mut self, table: u32, entry: Gpr) -> CResult {
        let desc = disp(u64::from(table) * TABLE_DESC_SIZE as u64)?;
        self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_TABLES)));
        let len = at(SCRATCH, desc + OFF_TABLE_DESC_LEN);
        self.buf.emit(|e| e.alu_rm(Alu::Cmp, Width::W32, entry, len));
        let oob = self.trap(TrapCode::TableOutOfBounds);
        self.buf.jcc(Cond::Ae, oob)?;
        self.buf.emit(|e| e.shift_ri(Shift::Shl, Width::W64, entry, TABLE_ENTRY_SHIFT as u8));
        let base = at(SCRATCH, desc + OFF_TABLE_DESC_BASE);
        self.buf.emit(|e| e.alu_rm(Alu::Add, Width::W64, entry, base));
        Ok(())
    }

    /// Calls `callee` through the `VmCtx`-switching `WebAssembly` path: the callee context is
    /// loaded by `load_ctx` into `r12`, the code address is at `code`.
    fn switch_call(&mut self, ty: &FuncType, load_ctx: Mem, code: Mem) {
        let save = frame(self.vmctx_save);
        self.buf.emit(|e| e.mov_mr(Width::W64, save, VMCTX));
        self.buf.emit(|e| e.mov_rm(Width::W64, VMCTX, load_ctx));
        reload_mem(self.buf);
        self.setup_ret_buf(ty);
        self.buf.emit(|e| e.call_m(code));
        self.buf.emit(|e| e.mov_rm(Width::W64, VMCTX, save));
        reload_mem(self.buf);
    }

    fn emit_call(&mut self, ty: &FuncType, target: CallTarget) -> CResult {
        let idx = match target {
            CallTarget::Indirect { .. } => Some(self.pop()?),
            _ => None,
        };
        let base = self
            .vs
            .len()
            .checked_sub(ty.params.len())
            .ok_or_else(|| internal("call arguments underflow"))?;
        // Preserve values live after the call, but arguments are consumed by it and may
        // travel directly from a register, a pinned local, a frame slot or a constant.
        for i in 0..base {
            if self.vs.slot(i).loc.is_reg()
                && let Some(mv) = self.vs.spill_slot(i)
            {
                self.transfer(mv.ty, mv.from, mv.to);
            }
        }
        let entry = Gpr::RAX;
        if let Some(idx) = idx
            && idx.loc != ValLoc::Gpr(entry.code())
        {
            // Not an ABI argument register, so it survives both argument setups below.
            let mv = self.vs.take_specific_gpr(entry.code(), None);
            self.emit_move(mv);
            self.load_gpr(idx.ty, idx.loc, entry);
            self.vs.release_loc(idx.loc);
        }
        let mut args = core::mem::take(&mut self.call_args);
        args.extend_from_slice(&self.vs.slots()[base..]);
        self.vs.truncate(base);
        match target {
            CallTarget::Defined(def) => {
                self.setup_args(ty, &args)?;
                self.setup_ret_buf(ty);
                self.buf.call_func(def);
                match self.direct_reload {
                    DirectMemoryReload::None => {}
                    DirectMemoryReload::Size => reload_mem_size(self.buf),
                    DirectMemoryReload::BaseAndSize => reload_mem(self.buf),
                }
            }
            CallTarget::Imported(imp) => {
                let entry = disp(u64::from(imp) * IMPORT_FUNC_SIZE as u64)?;
                let host = self.buf.new_label();
                let done = self.buf.new_label();
                self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_IMPORTED_FUNCS)));
                let is_host = at(SCRATCH, entry + OFF_IMPORT_IS_HOST);
                self.buf.emit(|e| e.alu_mi(Alu::Cmp, Width::W32, is_host, 0));
                self.buf.jcc(Cond::Ne, host)?;
                self.setup_args(ty, &args)?;
                self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_IMPORTED_FUNCS)));
                self.switch_call(
                    ty,
                    at(SCRATCH, entry + OFF_IMPORT_CALLEE_CTX),
                    at(SCRATCH, entry + OFF_IMPORT_CODE_PTR),
                );
                self.buf.jmp(done)?;
                self.buf.bind_label(host);
                self.host_call(ty, &args, |buf| {
                    buf.emit(|e| e.mov_rr(Width::W64, Gpr::RDI, VMCTX));
                    buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_IMPORTED_FUNCS)));
                    let ctx = at(SCRATCH, entry + OFF_IMPORT_CALLEE_CTX);
                    buf.emit(|e| e.mov_rm(Width::W32, Gpr::RSI, ctx));
                });
                self.buf.bind_label(done);
            }
            CallTarget::Indirect { type_idx, table } => {
                let type_off = disp(u64::from(type_idx) * 4)?;
                self.table_entry(table, entry)?;
                // 4. Null check.
                let code = at(entry, OFF_TABLE_ENTRY_CODE_PTR);
                self.buf.emit(|e| e.alu_mi(Alu::Cmp, Width::W64, code, 0));
                let null = self.trap(TrapCode::IndirectCallNull);
                self.buf.jcc(Cond::E, null)?;
                // 5. Signature check.
                self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_TYPE_IDS)));
                self.buf.emit(|e| e.mov_rm(Width::W32, SCRATCH, at(SCRATCH, type_off)));
                let type_id = at(entry, OFF_TABLE_ENTRY_TYPE_ID);
                self.buf.emit(|e| e.alu_rm(Alu::Cmp, Width::W32, SCRATCH, type_id));
                let mismatch = self.trap(TrapCode::IndirectCallTypeMismatch);
                self.buf.jcc(Cond::Ne, mismatch)?;
                // 6. `WebAssembly` callee (switching to its `VmCtx`) or host function.
                let host = self.buf.new_label();
                let cross = self.buf.new_label();
                let done = self.buf.new_label();
                let is_host = at(entry, OFF_TABLE_ENTRY_IS_HOST);
                self.buf.emit(|e| e.alu_mi(Alu::Cmp, Width::W32, is_host, 0));
                self.buf.jcc(Cond::Ne, host)?;
                self.setup_args(ty, &args)?;
                let ctx = at(entry, OFF_TABLE_ENTRY_VMCTX);
                self.buf.emit(|e| e.alu_rm(Alu::Cmp, Width::W64, VMCTX, ctx));
                self.buf.jcc(Cond::Ne, cross)?;
                self.setup_ret_buf(ty);
                self.buf.emit(|e| e.call_m(code));
                self.buf.jmp(done)?;
                self.buf.bind_label(cross);
                self.switch_call(ty, ctx, code);
                self.buf.jmp(done)?;
                self.buf.bind_label(host);
                self.host_call(ty, &args, |buf| {
                    buf.emit(|e| e.mov_rm(Width::W64, Gpr::RDI, at(entry, OFF_TABLE_ENTRY_VMCTX)));
                    buf.emit(|e| e.mov_rm(Width::W32, Gpr::RSI, is_host));
                    buf.emit(|e| e.alu_ri(Alu::Sub, Width::W32, Gpr::RSI, 1));
                });
                self.buf.bind_label(done);
            }
        }
        if idx.is_some() {
            self.release_gpr(entry.code());
        }
        args.clear();
        self.call_args = args;
        self.push_call_results(ty);
        Ok(())
    }

    /// Pushes the results of a call that just returned: from the ABI registers, or copied from
    /// the return buffer into their own spill slots (later calls reuse the buffer).
    fn push_call_results(&mut self, ty: &FuncType) {
        match ret_locs(&ty.results) {
            Some(locs) => {
                for (&loc, &rty) in locs.iter().zip(ty.results.iter()) {
                    match loc {
                        ArgLoc::Gpr(r) => {
                            let mv = self.vs.take_specific_gpr(r.code(), None);
                            self.emit_move(mv);
                            self.push_gpr(rty, r.code());
                        }
                        ArgLoc::Xmm(x) => {
                            let mv = self.vs.take_specific_fpr(x.code(), None);
                            self.emit_move(mv);
                            self.push_fpr(rty, x.code());
                        }
                        ArgLoc::Stack(_) => {}
                    }
                }
            }
            None => {
                for (&rty, w) in ty.results.iter().zip(raw_offsets(&ty.results)) {
                    let own = self.vs.stack_slot_loc(self.vs.len());
                    let src = ValLoc::Stack(self.out_buf + 8 * w as i32);
                    self.transfer(rty, src, own);
                    self.vs.push(rty, own);
                }
            }
        }
    }
}

impl FuncCompiler<'_> {
    // -----------------------------------------------------------------------------------------
    // Integer arithmetic.

    /// Folds an immediately following `const; add` into a LEA displacement.
    fn lea_displacement(&mut self, ty: ValType, initial: i32) -> i32 {
        let disp = match (ty, self.ops.get(self.pc..).and_then(|ops| ops.first_chunk::<2>())) {
            (ValType::I32, Some([Op::I32Const(d), Op::I32Add])) => initial.wrapping_add(*d),
            (ValType::I64, Some([Op::I64Const(d), Op::I64Add])) => {
                let Some(sum) = d.checked_add(i64::from(initial)) else { return initial };
                let Ok(sum) = i32::try_from(sum) else { return initial };
                sum
            }
            _ => return initial,
        };
        self.pc += 2;
        disp
    }

    fn lea_sum(&mut self, ty: ValType, lhs: StackSlot, rhs: StackSlot, scale: Scale) {
        let (base, base_owned) = self.int_input(lhs);
        let (index, index_owned) = self.int_input(rhs);
        let dst = if base_owned {
            base.code()
        } else if index_owned {
            index.code()
        } else {
            self.alloc_gpr()
        };
        let disp = self.lea_displacement(ty, 0);
        let mem = Mem::indexed(base, index, scale, disp).expect("operand index is not rsp");
        self.buf.emit(|e| e.lea(width(ty), g(dst), mem));
        if index_owned && index.code() != dst {
            self.release_gpr(index.code());
        }
        self.push_gpr(ty, dst);
    }

    fn int_binop(&mut self, ty: ValType, op: IntOp) -> CResult {
        let mut rhs = self.pop()?;
        let mut lhs = self.pop()?;
        if let (Some(a), Some(b)) = (lhs.loc.const_bits(), rhs.loc.const_bits()) {
            self.vs.push(ty, fold_int(ty, op, a, b));
            return Ok(());
        }
        if let Some(shift) = op.shift() {
            return self.int_shift(ty, shift, lhs, rhs);
        }
        if op.commutative() && lhs.loc.const_bits().is_some() {
            core::mem::swap(&mut lhs, &mut rhs);
        }
        let rhs_bits = rhs.loc.const_bits();
        if let Some(bits) = rhs_bits {
            let identity = match op {
                IntOp::Add | IntOp::Sub | IntOp::Or | IntOp::Xor => bits == 0,
                IntOp::Mul => bits == 1,
                IntOp::And => signed_int(ty, bits) == -1,
                _ => false,
            };
            if identity {
                let loc = if matches!(lhs.loc, ValLoc::Stack(_)) {
                    ValLoc::Gpr(self.gpr_of(lhs))
                } else {
                    lhs.loc
                };
                self.vs.push(ty, loc);
                return Ok(());
            }
            if op == IntOp::Mul && bits.is_power_of_two() {
                let rhs = StackSlot { ty, loc: int_const(ty, u64::from(bits.trailing_zeros())) };
                return self.int_shift(ty, Shift::Shl, lhs, rhs);
            }
        }
        let w = width(ty);
        // Fast path: when the next op is `local.set(idx)` into a pinned GPR `dst` and `lhs`
        // (or `rhs` for a commutative op) is that same pinned local, update `dst` in place.
        if let Some(&Op::LocalSet(idx)) = self.peek_next_op()
            && let Some(pinned) = self.locals.pinned_gpr(idx)
            && !self.vs.slots().iter().any(|s| s.loc == ValLoc::Local(idx))
        {
            if op.commutative() && lhs.loc != ValLoc::Local(idx) && rhs.loc == ValLoc::Local(idx) {
                core::mem::swap(&mut lhs, &mut rhs);
            }
            if lhs.loc == ValLoc::Local(idx) {
                self.consume_next_op();
                let d = g(pinned);
                if op == IntOp::Mul
                    && let Some(scale) = rhs_bits.and_then(mul_scale)
                {
                    let mem = Mem::indexed(d, d, scale, 0).expect("pinned register is not rsp");
                    self.buf.emit(|e| e.lea(w, d, mem));
                    return Ok(());
                }
                let rhs_op = self.int_rhs(ty, rhs);
                if let Some(alu) = op.alu() {
                    self.alu(alu, w, d, rhs_op);
                } else {
                    match rhs_op {
                        Rhs::Imm(imm) => self.buf.emit(|e| e.imul_rri(w, d, d, imm)),
                        Rhs::Reg(r) => self.buf.emit(|e| e.imul_rr(w, d, r)),
                        Rhs::Mem(m) => self.buf.emit(|e| e.imul_rm(w, d, m)),
                    }
                }
                self.vs.release_loc(rhs.loc);
                return Ok(());
            }
        }
        if op == IntOp::Add {
            if self.int_reg(lhs.loc).is_some() && self.int_reg(rhs.loc).is_some()
                && (!lhs.loc.is_reg() && !rhs.loc.is_reg() || matches!(
                    (ty, self.ops.get(self.pc..).and_then(|ops| ops.first_chunk::<2>())),
                    (ValType::I32, Some([Op::I32Const(_), Op::I32Add]))
                        | (ValType::I64, Some([Op::I64Const(_), Op::I64Add]))
                ))
            {
                self.lea_sum(ty, lhs, rhs, Scale::S1);
                return Ok(());
            }
            if let Some(src) = self.int_reg(lhs.loc)
                && let Some(imm) = rhs_bits.and_then(|v| i32::try_from(signed_int(ty, v)).ok())
                && !lhs.loc.is_reg()
            {
                let dst = self.alloc_gpr();
                let disp = self.lea_displacement(ty, imm);
                self.buf.emit(|e| e.lea(w, g(dst), at(src, disp)));
                self.push_gpr(ty, dst);
                return Ok(());
            }
        }
        if op == IntOp::Mul
            && let Some(scale) = rhs_bits.and_then(mul_scale)
        {
            let (src, owned) = self.int_input(lhs);
            let dst = if owned { src.code() } else { self.alloc_gpr() };
            let disp = self.lea_displacement(ty, 0);
            let mem = Mem::indexed(src, src, scale, disp).expect("operand register is not rsp");
            self.buf.emit(|e| e.lea(w, g(dst), mem));
            self.push_gpr(ty, dst);
            return Ok(());
        }
        // Keep a register operand as the destination when the operation commutes.
        if op.commutative() && !lhs.loc.is_reg() && rhs.loc.is_reg() {
            core::mem::swap(&mut lhs, &mut rhs);
        }
        let dst = self.gpr_of(lhs);
        let rhs_op = self.int_rhs(ty, rhs);
        let d = g(dst);
        if let Some(alu) = op.alu() {
            self.alu(alu, w, d, rhs_op);
        } else {
            match rhs_op {
                Rhs::Imm(imm) => self.buf.emit(|e| e.imul_rri(w, d, d, imm)),
                Rhs::Reg(r) => self.buf.emit(|e| e.imul_rr(w, d, r)),
                Rhs::Mem(m) => self.buf.emit(|e| e.imul_rm(w, d, m)),
            }
        }
        self.vs.release_loc(rhs.loc);
        self.push_gpr(ty, dst);
        Ok(())
    }

    /// Shifts and rotates: an immediate count, BMI2 three-operand shifts, or the count in `cl`
    /// (the hardware masks it modulo the operand width as `WebAssembly` requires).
    fn int_shift(&mut self, ty: ValType, op: Shift, lhs: StackSlot, rhs: StackSlot) -> CResult {
        let w = width(ty);
        if let Some(count) = rhs.loc.const_bits() {
            let count = (count & if is32(ty) { 31 } else { 63 }) as u8;
            if op == Shift::Shl && (1..=3).contains(&count)
                && matches!((ty, self.peek_next_op()),
                    (ValType::I32, Some(Op::I32Add)) | (ValType::I64, Some(Op::I64Add)))
            {
                let base = self.pop()?;
                self.consume_next_op();
                self.lea_sum(ty, base, lhs, Scale::from_factor(1 << count).unwrap());
                return Ok(());
            }
            if let Some(&Op::LocalSet(idx)) = self.peek_next_op()
                && lhs.loc == ValLoc::Local(idx)
                && let Some(pinned) = self.locals.pinned_gpr(idx)
                && !self.vs.slots().iter().any(|s| s.loc == ValLoc::Local(idx))
            {
                self.consume_next_op();
                if count != 0 {
                    self.buf.emit(|e| e.shift_ri(op, w, g(pinned), count));
                }
                return Ok(());
            }
            if count == 0 {
                self.vs.push(ty, lhs.loc);
            } else {
                let dst = self.gpr_of(lhs);
                self.buf.emit(|e| e.shift_ri(op, w, g(dst), count));
                self.push_gpr(ty, dst);
            }
            return Ok(());
        }
        if let Some(bmi2) = self.cpu.bmi2()
            && let Some(shift) = match op {
                Shift::Shl => Some(ShiftX::Shl),
                Shift::Shr => Some(ShiftX::Shr),
                Shift::Sar => Some(ShiftX::Sar),
                _ => None,
            }
        {
            let (value, value_owned) = self.int_input(lhs);
            let (count, count_owned) = self.int_input(rhs);
            let dst = if value_owned {
                value.code()
            } else if count_owned {
                count.code()
            } else {
                self.alloc_gpr()
            };
            self.buf.emit(|e| e.shiftx_rrr(bmi2, shift, w, g(dst), value, count));
            if count_owned && count.code() != dst {
                self.release_gpr(count.code());
            }
            self.push_gpr(ty, dst);
            return Ok(());
        }
        let rcx = Gpr::RCX.code();
        let mut lhs = lhs;
        if lhs.loc == ValLoc::Gpr(rcx) {
            // The value occupies the count register: move it out first.
            let r = self.alloc_gpr();
            self.buf.emit(|e| e.mov_rr(Width::W64, g(r), Gpr::RCX));
            self.release_gpr(rcx);
            lhs.loc = ValLoc::Gpr(r);
        }
        if rhs.loc != ValLoc::Gpr(rcx) {
            let mv = self.vs.take_specific_gpr(rcx, None);
            self.emit_move(mv);
            self.load_gpr(rhs.ty, rhs.loc, Gpr::RCX);
            self.vs.release_loc(rhs.loc);
        }
        let dst = self.gpr_of(lhs);
        self.buf.emit(|e| e.shift_cl(op, w, g(dst)));
        self.release_gpr(rcx);
        self.push_gpr(ty, dst);
        Ok(())
    }

    fn int_cmp(&mut self, ty: ValType, cond: Cond) -> CResult {
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        if let (Some(a), Some(b)) = (lhs.loc.const_bits(), rhs.loc.const_bits()) {
            self.vs.push(ValType::I32, ValLoc::ConstI32(i32::from(eval_int_cmp_x64(ty, cond, a, b))));
            return Ok(());
        }
        if let Some(next) = self.flag_use(true) {
            let rhs_op = self.int_rhs(ty, rhs);
            let w = width(ty);
            if let (Some(mem), Rhs::Imm(imm)) = (self.stack_mem(lhs.loc), rhs_op) {
                let at = self.buf.pos();
                self.buf.emit(|e| e.alu_mi(Alu::Cmp, w, mem, imm));
                self.buf.mark_test(at);
            } else {
                let (reg, owned) = self.int_input(lhs);
                let at = self.buf.pos();
                self.alu(Alu::Cmp, w, reg, rhs_op);
                self.buf.mark_test(at);
                if owned {
                    self.release_gpr(reg.code());
                }
            }
            self.vs.release_loc(rhs.loc);
            return self.fuse_flags(next, cond, Parity::Ignore);
        }
        let dst = self.gpr_of(lhs);
        let rhs_op = self.int_rhs(ty, rhs);
        self.alu(Alu::Cmp, width(ty), g(dst), rhs_op);
        self.vs.release_loc(rhs.loc);
        self.set_bool(cond, dst);
        self.push_gpr(ValType::I32, dst);
        Ok(())
    }

    /// `setcc dst8; movzx dst32, dst8`.
    fn set_bool(&mut self, cond: Cond, dst: u8) {
        let d = g(dst);
        self.buf.emit(|e| e.setcc(cond, d));
        self.buf.emit(|e| e.movzx_rr(Width::W32, d, Ext::Byte, d));
    }

    /// `i32.eqz` / `i64.eqz` / `ref.is_null`.
    fn eqz(&mut self, ty: ValType) -> CResult {
        let src = self.pop()?;
        if let Some(v) = src.loc.const_bits() {
            let zero = if is32(ty) { v as u32 == 0 } else { v == 0 };
            self.vs.push(ValType::I32, ValLoc::ConstI32(i32::from(zero)));
            return Ok(());
        }
        let w = width(ty);
        if let Some(next) = self.flag_use(true) {
            self.test_zero(w, src.loc)?;
            self.vs.release_loc(src.loc);
            return self.fuse_flags(next, Cond::E, Parity::Ignore);
        }
        let r = self.gpr_of(src);
        self.buf.emit(|e| e.test_rr(w, g(r), g(r)));
        self.set_bool(Cond::E, r);
        self.push_gpr(ValType::I32, r);
        Ok(())
    }

    fn div_const_trap(&mut self, lhs: StackSlot, code: TrapCode) -> CResult {
        self.vs.release_loc(lhs.loc);
        let target = self.trap(code);
        self.buf.jmp(target)?;
        self.vs.set_unreachable();
        Ok(())
    }

    fn div_const(&mut self, ty: ValType, op: DivOp, lhs: StackSlot, rhs: u64) -> CResult {
        let signed = matches!(op, DivOp::DivS | DivOp::RemS);
        let rem = matches!(op, DivOp::RemS | DivOp::RemU);
        let neg = signed && signed_int(ty, rhs) < 0;
        let d = if signed { signed_int(ty, rhs).unsigned_abs() } else { rhs };
        let w = width(ty);
        let bits = if is32(ty) { 32 } else { 64 };
        let min = 1u64 << (bits - 1);
        if d == 0 {
            return self.div_const_trap(lhs, TrapCode::IntDivideByZero);
        }
        if let Some(n) = lhs.loc.const_bits() {
            let result = match op {
                DivOp::DivS if n == min && neg && d == 1 => {
                    return self.div_const_trap(lhs, TrapCode::IntOverflow);
                }
                DivOp::DivS => (signed_int(ty, n) / signed_int(ty, rhs)) as u64,
                DivOp::RemS => signed_int(ty, n).wrapping_rem(signed_int(ty, rhs)) as u64,
                DivOp::DivU => n / d,
                DivOp::RemU => n % d,
            };
            self.vs.push(ty, int_const(ty, result));
            return Ok(());
        }
        if d == 1 {
            if rem {
                self.vs.release_loc(lhs.loc);
                self.vs.push(ty, int_const(ty, 0));
            } else if neg {
                let r = self.gpr_of(lhs);
                let dst = g(r);
                if is32(ty) {
                    self.buf.emit(|e| e.alu_ri(Alu::Cmp, w, dst, i32::MIN));
                } else {
                    self.buf.emit(|e| e.load_imm(SCRATCH, min, false));
                    self.buf.emit(|e| e.alu_rr(Alu::Cmp, w, dst, SCRATCH));
                }
                let overflow = self.trap(TrapCode::IntOverflow);
                self.buf.jcc(Cond::E, overflow)?;
                self.buf.emit(|e| e.neg_r(w, dst));
                self.push_gpr(ty, r);
            } else {
                self.vs.push(ty, lhs.loc);
            }
            return Ok(());
        }
        if d.is_power_of_two() {
            let r = self.gpr_of(lhs);
            let dst = g(r);
            let shift = d.trailing_zeros() as u8;
            if signed {
                // Bias negative numerators by d-1 to round toward zero.
                self.buf.emit(|e| e.mov_rr(w, SCRATCH, dst));
                self.buf.emit(|e| e.shift_ri(Shift::Sar, w, SCRATCH, (bits - 1) as u8));
                self.buf.emit(|e| e.shift_ri(Shift::Shr, w, SCRATCH, bits as u8 - shift));
                if rem {
                    self.buf.emit(|e| e.alu_rr(Alu::Add, w, SCRATCH, dst));
                    self.buf.emit(|e| e.shift_ri(Shift::Sar, w, SCRATCH, shift));
                    self.buf.emit(|e| e.shift_ri(Shift::Shl, w, SCRATCH, shift));
                    self.buf.emit(|e| e.alu_rr(Alu::Sub, w, dst, SCRATCH));
                } else {
                    self.buf.emit(|e| e.alu_rr(Alu::Add, w, dst, SCRATCH));
                    self.buf.emit(|e| e.shift_ri(Shift::Sar, w, dst, shift));
                    if neg {
                        self.buf.emit(|e| e.neg_r(w, dst));
                    }
                }
            } else if rem {
                if let Ok(mask) = i32::try_from(d - 1) {
                    self.buf.emit(|e| e.alu_ri(Alu::And, w, dst, mask));
                } else {
                    let high = bits as u8 - shift;
                    self.buf.emit(|e| e.shift_ri(Shift::Shl, w, dst, high));
                    self.buf.emit(|e| e.shift_ri(Shift::Shr, w, dst, high));
                }
            } else {
                self.buf.emit(|e| e.shift_ri(Shift::Shr, w, dst, shift));
            }
            self.push_gpr(ty, r);
            return Ok(());
        }

        // Granlund–Montgomery unsigned quotient; for signed division, apply it to the
        // unsigned magnitude and restore the quotient/remainder sign after the multiply.
        let (magic, shift, add) = super::unsigned_magic(d, bits);
        let (rax, rdx) = (Gpr::RAX, Gpr::RDX);
        if lhs.loc != ValLoc::Gpr(rax.code()) {
            let mv = self.vs.take_specific_gpr(rax.code(), None);
            self.emit_move(mv);
            self.load_gpr(ty, lhs.loc, rax);
            self.vs.release_loc(lhs.loc);
        }
        let mv = self.vs.take_specific_gpr(rdx.code(), None);
        self.emit_move(mv);
        let sign = if signed {
            let sign = g(self.alloc_gpr());
            self.buf.emit(|e| e.mov_rr(w, sign, rax));
            self.buf.emit(|e| e.shift_ri(Shift::Sar, w, sign, (bits - 1) as u8));
            self.buf.emit(|e| e.alu_rr(Alu::Xor, w, rax, sign));
            self.buf.emit(|e| e.alu_rr(Alu::Sub, w, rax, sign));
            Some(sign)
        } else {
            None
        };
        let n = if add || rem {
            let copy = g(self.alloc_gpr());
            self.buf.emit(|e| e.mov_rr(w, copy, rax));
            Some(copy)
        } else {
            None
        };
        let magic = if is32(ty) { u64::from(magic as u32) } else { magic };
        self.buf.emit(|e| e.load_imm(SCRATCH, magic, false));
        self.buf.emit(|e| e.mul_r(w, SCRATCH));
        if let Some(n) = n
            && add
        {
            self.buf.emit(|e| e.mov_rr(w, rax, n));
            self.buf.emit(|e| e.alu_rr(Alu::Sub, w, rax, rdx));
            self.buf.emit(|e| e.shift_ri(Shift::Shr, w, rax, 1));
            self.buf.emit(|e| e.alu_rr(Alu::Add, w, rdx, rax));
        }
        self.buf.emit(|e| e.shift_ri(Shift::Shr, w, rdx, shift));
        self.release_gpr(rax.code());
        let dst = if rem {
            let n = n.unwrap();
            if let Ok(imm) = i32::try_from(signed_int(ty, d)) {
                self.buf.emit(|e| e.imul_rri(w, rdx, rdx, imm));
            } else {
                self.buf.emit(|e| e.load_imm(SCRATCH, d, false));
                self.buf.emit(|e| e.imul_rr(w, rdx, SCRATCH));
            }
            self.buf.emit(|e| e.alu_rr(Alu::Sub, w, n, rdx));
            self.release_gpr(rdx.code());
            n
        } else {
            if let Some(n) = n {
                self.release_gpr(n.code());
            }
            rdx
        };
        if let Some(sign) = sign {
            if neg && !rem {
                self.buf.emit(|e| e.not_r(w, sign));
            }
            self.buf.emit(|e| e.alu_rr(Alu::Xor, w, dst, sign));
            self.buf.emit(|e| e.alu_rr(Alu::Sub, w, dst, sign));
            self.release_gpr(sign.code());
        }
        self.push_gpr(ty, dst.code());
        Ok(())
    }

    /// Division and remainder through `rax`/`rdx`, with the divisor in `r11` and every
    /// `WebAssembly` edge case checked before `div`/`idiv` can raise `#DE`.
    fn div_rem(&mut self, ty: ValType, op: DivOp) -> CResult {
        let w = width(ty);
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        if let Some(divisor) = rhs.loc.const_bits() {
            return self.div_const(ty, op, lhs, divisor);
        }
        self.load_gpr(rhs.ty, rhs.loc, SCRATCH);
        self.vs.release_loc(rhs.loc);
        let (rax, rdx) = (Gpr::RAX.code(), Gpr::RDX.code());
        if lhs.loc != ValLoc::Gpr(rax) {
            let mv = self.vs.take_specific_gpr(rax, None);
            self.emit_move(mv);
            self.load_gpr(ty, lhs.loc, Gpr::RAX);
            self.vs.release_loc(lhs.loc);
        }
        let mv = self.vs.take_specific_gpr(rdx, None);
        self.emit_move(mv);

        self.buf.emit(|e| e.test_rr(w, SCRATCH, SCRATCH));
        let div0 = self.trap(TrapCode::IntDivideByZero);
        self.buf.jcc(Cond::E, div0)?;
        let wide = !is32(ty);
        match op {
            DivOp::DivS => {
                // `INT_MIN / -1` overflows.
                let ok = self.buf.new_label();
                self.buf.emit(|e| e.alu_ri(Alu::Cmp, w, SCRATCH, -1));
                self.buf.jcc(Cond::Ne, ok)?;
                let min = if is32(ty) { u64::from(i32::MIN as u32) } else { i64::MIN as u64 };
                self.buf.emit(|e| e.load_imm(Gpr::RDX, min, false));
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, w, Gpr::RAX, Gpr::RDX));
                let overflow = self.trap(TrapCode::IntOverflow);
                self.buf.jcc(Cond::E, overflow)?;
                self.buf.bind_label(ok);
                self.buf.emit(|e| sign_extend_rax(e, wide));
                self.buf.emit(|e| e.idiv_r(w, SCRATCH));
            }
            DivOp::RemS => {
                // `x % -1 == 0`, and `idiv` would fault on `INT_MIN % -1`.
                let divide = self.buf.new_label();
                let done = self.buf.new_label();
                self.buf.emit(|e| e.alu_ri(Alu::Cmp, w, SCRATCH, -1));
                self.buf.jcc(Cond::Ne, divide)?;
                self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, Gpr::RDX, Gpr::RDX));
                self.buf.jmp(done)?;
                self.buf.bind_label(divide);
                self.buf.emit(|e| sign_extend_rax(e, wide));
                self.buf.emit(|e| e.idiv_r(w, SCRATCH));
                self.buf.bind_label(done);
            }
            DivOp::DivU | DivOp::RemU => {
                self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, Gpr::RDX, Gpr::RDX));
                self.buf.emit(|e| e.div_r(w, SCRATCH));
            }
        }
        let (result, other) = match op {
            DivOp::DivS | DivOp::DivU => (rax, rdx),
            DivOp::RemS | DivOp::RemU => (rdx, rax),
        };
        self.release_gpr(other);
        self.push_gpr(ty, result);
        Ok(())
    }

    /// `clz`, `ctz` (`lzcnt`/`tzcnt` when available, else `bsr`/`bsf` with a branchless zero
    /// fix-up) and `popcnt` (or its runtime helper).
    fn bit_count(&mut self, ty: ValType, op: &Op) -> CResult {
        let w = width(ty);
        let bits: u32 = if is32(ty) { 32 } else { 64 };
        let popcnt = matches!(op, Op::I32Popcnt | Op::I64Popcnt);
        if popcnt && self.cpu.popcnt().is_none() {
            let [src] = self.spill_pop::<1>()?;
            let off = if is32(ty) { OFF_HELPER_I32_POPCNT } else { OFF_HELPER_I64_POPCNT };
            return self.helper(off, &[HArg::Slot(src)], Some(ty), false);
        }
        let src = self.pop()?;
        let r = self.gpr_of(src);
        let d = g(r);
        match op {
            Op::I32Clz | Op::I64Clz => {
                if let Some(lzcnt) = self.cpu.lzcnt() {
                    self.buf.emit(|e| e.lzcnt_rr(lzcnt, w, d, d));
                } else {
                    // bsr gives the top set bit (ZF on zero); `index ^ (bits - 1)` is the count
                    // and `(2 * bits - 1) ^ (bits - 1) == bits` covers zero.
                    self.buf.emit(|e| e.bsr(w, SCRATCH, d));
                    self.buf.emit(|e| e.mov_ri32(d, 2 * bits - 1));
                    self.buf.emit(|e| e.cmov_rr(Cond::Ne, w, d, SCRATCH));
                    self.buf.emit(|e| e.alu_ri(Alu::Xor, w, d, bits as i32 - 1));
                }
            }
            Op::I32Ctz | Op::I64Ctz => {
                if let Some(bmi1) = self.cpu.bmi1() {
                    self.buf.emit(|e| e.tzcnt_rr(bmi1, w, d, d));
                } else {
                    self.buf.emit(|e| e.bsf(w, SCRATCH, d));
                    self.buf.emit(|e| e.mov_ri32(d, bits));
                    self.buf.emit(|e| e.cmov_rr(Cond::Ne, w, d, SCRATCH));
                }
            }
            _ => {
                let token = self.cpu.popcnt().ok_or_else(|| internal("popcnt token"))?;
                self.buf.emit(|e| e.popcnt_rr(token, w, d, d));
            }
        }
        self.push_gpr(ty, r);
        Ok(())
    }

    /// A one-register integer conversion `dst = f(src)` producing `to`; constants fold.
    fn int_convert(&mut self, op: &Op) -> CResult {
        let src = self.pop()?;
        let to = match op {
            Op::I32WrapI64 | Op::I32Extend8S | Op::I32Extend16S => ValType::I32,
            _ => ValType::I64,
        };
        if let Some(v) = src.loc.const_bits() {
            let folded = match op {
                Op::I32WrapI64 => ValLoc::ConstI32(v as i32),
                Op::I32Extend8S => ValLoc::ConstI32(i32::from(v as i8)),
                Op::I32Extend16S => ValLoc::ConstI32(i32::from(v as i16)),
                Op::I64ExtendI32S => ValLoc::ConstI64(i64::from(v as i32)),
                Op::I64ExtendI32U => ValLoc::ConstI64(i64::from(v as u32)),
                Op::I64Extend8S => ValLoc::ConstI64(i64::from(v as i8)),
                Op::I64Extend16S => ValLoc::ConstI64(i64::from(v as i16)),
                _ => ValLoc::ConstI64(i64::from(v as i32)),
            };
            self.vs.push(to, folded);
            return Ok(());
        }
        let r = self.gpr_of(src);
        let d = g(r);
        match op {
            Op::I32WrapI64 | Op::I64ExtendI32U => self.buf.emit(|e| e.mov_rr(Width::W32, d, d)),
            Op::I32Extend8S => self.buf.emit(|e| e.movsx_rr(Width::W32, d, Ext::Byte, d)),
            Op::I32Extend16S => self.buf.emit(|e| e.movsx_rr(Width::W32, d, Ext::Word, d)),
            Op::I64Extend8S => self.buf.emit(|e| e.movsx_rr(Width::W64, d, Ext::Byte, d)),
            Op::I64Extend16S => self.buf.emit(|e| e.movsx_rr(Width::W64, d, Ext::Word, d)),
            _ => self.buf.emit(|e| e.movsxd_rr(d, d)),
        }
        self.push_gpr(to, r);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Float arithmetic.

    fn sse_rr(&mut self, single: bool, op: SseOp, dst: Xmm, src: Xmm) {
        if single {
            self.buf.emit(|e| e.ss_rr(op, dst, src));
        } else {
            self.buf.emit(|e| e.sse_rr(op, dst, src));
        }
    }

    fn ucomi_rr(&mut self, single: bool, a: Xmm, b: Xmm) {
        if single {
            self.buf.emit(|e| e.ucomiss_rr(a, b));
        } else {
            self.buf.emit(|e| e.ucomisd_rr(a, b));
        }
    }

    /// `ucomiss/ucomisd a, [pool(value)]`.
    fn ucomi_const(&mut self, single: bool, a: Xmm, value: f64) {
        let label = float_pool(self.buf, single, value);
        if single {
            self.buf.emit_rip(label, |e, m| e.ucomiss_rm(a, m));
        } else {
            self.buf.emit_rip(label, |e, m| e.ucomisd_rm(a, m));
        }
    }

    /// An operand that can be read directly by a scalar SSE memory instruction.
    fn stack_mem(&self, loc: ValLoc) -> Option<Mem> {
        match loc {
            ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                LocalHome::Stack(off) => Some(frame(off)),
                _ => None,
            },
            ValLoc::Stack(off) => Some(frame(off)),
            _ => None,
        }
    }

    fn ucomi_rhs(&mut self, single: bool, a: Xmm, rhs: StackSlot) {
        if let Some(mem) = self.stack_mem(rhs.loc) {
            if single {
                self.buf.emit(|e| e.ucomiss_rm(a, mem));
            } else {
                self.buf.emit(|e| e.ucomisd_rm(a, mem));
            }
        } else if let Some(bits) = rhs.loc.const_bits() {
            let label = self.buf.pool_label(splat64(if single { bits | bits << 32 } else { bits }));
            if single {
                self.buf.emit_rip(label, |e, m| e.ucomiss_rm(a, m));
            } else {
                self.buf.emit_rip(label, |e, m| e.ucomisd_rm(a, m));
            }
        } else {
            let (b, _) = self.float_rhs(rhs);
            self.ucomi_rr(single, a, b);
        }
        self.vs.release_loc(rhs.loc);
    }

    /// The second operand of a float instruction as a register (`xmm15` for slots and
    /// constants), plus whether it is a temporary FPR to release.
    fn float_rhs(&mut self, slot: StackSlot) -> (Xmm, bool) {
        if let ValLoc::Fpr(r) = slot.loc {
            (xr(r), true)
        } else if let ValLoc::Local(idx) = slot.loc
            && let Some(r) = self.locals.pinned_fpr(idx)
        {
            (xr(r), false)
        } else {
            self.load_fpr(slot.ty, slot.loc, FP_SCRATCH);
            (FP_SCRATCH, false)
        }
    }

    /// `add`, `sub`, `mul`, `div`.
    fn float_binop(&mut self, ty: ValType, op: SseOp) -> CResult {
        let single = is32(ty);
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        // An accumulator can be updated directly in its XMM home unless the stack
        // still carries an older snapshot of that local.
        let update = match (lhs.loc, self.peek_next_op()) {
            (ValLoc::Local(idx), Some(Op::LocalSet(to) | Op::LocalTee(to))) if idx == *to =>
                self.locals.pinned_fpr(idx).filter(|_| !self.vs.slots().iter().any(|s| s.loc == lhs.loc)),
            _ => None,
        };
        let dst = update.unwrap_or_else(|| self.fpr_of(lhs));
        let d = xr(dst);
        if let Some(mem) = self.stack_mem(rhs.loc) {
            if single {
                self.buf.emit(|e| e.ss_rm(op, d, mem));
            } else {
                self.buf.emit(|e| e.sse_rm(op, d, mem));
            }
        } else if let Some(bits) = rhs.loc.const_bits() {
            let label = self.buf.pool_label(splat64(if single { bits | bits << 32 } else { bits }));
            if single {
                self.buf.emit_rip(label, |e, m| e.ss_rm(op, d, m));
            } else {
                self.buf.emit_rip(label, |e, m| e.sse_rm(op, d, m));
            }
        } else {
            let (src, _) = self.float_rhs(rhs);
            self.sse_rr(single, op, d, src);
        }
        self.vs.release_loc(rhs.loc);
        if update.is_some() {
            if matches!(self.consume_next_op(), Some(Op::LocalTee(_))) {
                self.vs.push(ty, lhs.loc);
            }
        } else {
            self.push_fpr(ty, dst);
        }
        Ok(())
    }

    /// `min`/`max` with `WebAssembly` semantics: any `NaN` operand gives a `NaN`, and
    /// `min(-0, +0) == -0`, `max(-0, +0) == +0` (raw `minss`/`maxss` return the second operand
    /// in both cases).
    fn float_min_max(&mut self, ty: ValType, max: bool) -> CResult {
        let single = is32(ty);
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        let dst = self.fpr_of(lhs);
        let (src, temp) = self.float_rhs(rhs);
        let d = xr(dst);
        let (nan, equal, done) = (self.buf.new_label(), self.buf.new_label(), self.buf.new_label());
        self.ucomi_rr(single, d, src);
        self.buf.jcc(Cond::P, nan)?;
        self.buf.jcc(Cond::E, equal)?;
        self.sse_rr(single, if max { SseOp::Max } else { SseOp::Min }, d, src);
        self.buf.jmp(done)?;
        self.buf.bind_label(equal);
        // Equal operands: only the signs of zeros can differ.
        match (single, max) {
            (true, false) => self.buf.emit(|e| e.ps_rr(PsOp::Or, d, src)),
            (true, true) => self.buf.emit(|e| e.ps_rr(PsOp::And, d, src)),
            (false, false) => self.buf.emit(|e| e.pd_rr(PdOp::Or, d, src)),
            (false, true) => self.buf.emit(|e| e.pd_rr(PdOp::And, d, src)),
        }
        self.buf.jmp(done)?;
        self.buf.bind_label(nan);
        // A `NaN` operand: the sum is a quiet `NaN`.
        self.sse_rr(single, SseOp::Add, d, src);
        self.buf.bind_label(done);
        if temp {
            self.release_fpr(src.code());
        }
        self.push_fpr(ty, dst);
        Ok(())
    }

    /// `abs`, `neg` (sign-mask pool constants), `sqrt`, and the four roundings (`roundss` /
    /// `roundsd` with SSE4.1, else the runtime helpers).
    fn float_unary(&mut self, ty: ValType, op: &Op) -> CResult {
        let single = is32(ty);
        let round = match op {
            Op::F32Ceil | Op::F64Ceil => Some(Round::Ceil),
            Op::F32Floor | Op::F64Floor => Some(Round::Floor),
            Op::F32Trunc | Op::F64Trunc => Some(Round::Trunc),
            Op::F32Nearest | Op::F64Nearest => Some(Round::Nearest),
            _ => None,
        };
        if let Some(mode) = round
            && self.cpu.sse41().is_none()
        {
            let [src] = self.spill_pop::<1>()?;
            let off = match (single, mode) {
                (true, Round::Ceil) => OFF_HELPER_F32_CEIL,
                (true, Round::Floor) => OFF_HELPER_F32_FLOOR,
                (true, Round::Trunc) => OFF_HELPER_F32_TRUNC,
                (true, Round::Nearest) => OFF_HELPER_F32_NEAREST,
                (false, Round::Ceil) => OFF_HELPER_F64_CEIL,
                (false, Round::Floor) => OFF_HELPER_F64_FLOOR,
                (false, Round::Trunc) => OFF_HELPER_F64_TRUNC,
                (false, Round::Nearest) => OFF_HELPER_F64_NEAREST,
            };
            return self.helper(off, &[HArg::Slot(src)], Some(ty), false);
        }
        let src = self.pop()?;
        let r = self.fpr_of(src);
        let d = xr(r);
        if let Some(mode) = round {
            let sse41 = self.cpu.sse41().ok_or_else(|| internal("sse4.1 token"))?;
            if single {
                self.buf.emit(|e| e.roundss_rr(sse41, d, d, mode as u8));
            } else {
                self.buf.emit(|e| e.roundsd_rr(sse41, d, d, mode as u8));
            }
        } else {
            match op {
                Op::F32Abs => self.buf.ps_rip_pool(PsOp::And, d, 0x7fff_ffff),
                Op::F32Neg => self.buf.ps_rip_pool(PsOp::Xor, d, 0x8000_0000),
                Op::F64Abs => self.buf.pd_rip_pool(PdOp::And, d, 0x7fff_ffff_ffff_ffff),
                Op::F64Neg => self.buf.pd_rip_pool(PdOp::Xor, d, 0x8000_0000_0000_0000),
                _ => self.sse_rr(single, SseOp::Sqrt, d, d),
            }
        }
        self.push_fpr(ty, r);
        Ok(())
    }

    /// `copysign(a, b) = (a & !SIGN) | (b & SIGN)`.
    fn float_copysign(&mut self, ty: ValType) -> CResult {
        let single = is32(ty);
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        let dst = self.fpr_of(lhs);
        let d = xr(dst);
        self.load_fpr(rhs.ty, rhs.loc, FP_SCRATCH);
        self.vs.release_loc(rhs.loc);
        if single {
            self.buf.ps_rip_pool(PsOp::And, FP_SCRATCH, 0x8000_0000);
            self.buf.ps_rip_pool(PsOp::And, d, 0x7fff_ffff);
            self.buf.emit(|e| e.ps_rr(PsOp::Or, d, FP_SCRATCH));
        } else {
            self.buf.pd_rip_pool(PdOp::And, FP_SCRATCH, 0x8000_0000_0000_0000);
            self.buf.pd_rip_pool(PdOp::And, d, 0x7fff_ffff_ffff_ffff);
            self.buf.emit(|e| e.pd_rr(PdOp::Or, d, FP_SCRATCH));
        }
        self.push_fpr(ty, dst);
        Ok(())
    }

    /// Float comparisons with exact unordered (`NaN`) semantics via [`fp_branch`].
    fn float_cmp(&mut self, ty: ValType, cmp: FpCmp) -> CResult {
        let single = is32(ty);
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        let branch = fp_branch(cmp);
        let (lhs, rhs) = if branch.swap { (rhs, lhs) } else { (lhs, rhs) };
        let a = self.fpr_of(lhs);
        if let Some(next) = self.flag_use(false) {
            self.ucomi_rhs(single, xr(a), rhs);
            self.release_fpr(a);
            return self.fuse_flags(next, branch.cond, branch.parity);
        }
        let dst = self.alloc_gpr();
        let d = g(dst);
        self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, d, d));
        if branch.parity != Parity::Ignore {
            self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, SCRATCH, SCRATCH));
        }
        self.ucomi_rhs(single, xr(a), rhs);
        self.buf.emit(|e| e.setcc(branch.cond, d));
        match branch.parity {
            Parity::Ignore => {}
            Parity::False => {
                // Equal and ordered.
                self.buf.emit(|e| e.setcc(Cond::Np, SCRATCH));
                self.buf.emit(|e| e.alu_rr(Alu::And, Width::W32, d, SCRATCH));
            }
            Parity::True => {
                // Not equal, or unordered.
                self.buf.emit(|e| e.setcc(Cond::P, SCRATCH));
                self.buf.emit(|e| e.alu_rr(Alu::Or, Width::W32, d, SCRATCH));
            }
        }
        self.release_fpr(a);
        self.push_gpr(ValType::I32, dst);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Conversions.

    /// Float-to-integer truncation, trapping or saturating.
    ///
    /// The source is checked for `NaN`, then against exact float bounds: values `<= low` (or
    /// `< low` when `low` itself converts) and `>= high` are out of range. `u64` results above
    /// `2^63` subtract `2^63` before the signed conversion and set the top bit afterwards.
    fn trunc(&mut self, t: Trunc) -> CResult {
        let (single, wide, signed) = (t.single, t.wide, t.signed);
        let (low, low_cond, high) = match (signed, wide) {
            // `-2^31 - 1` is exact in f64 only; in f32 `-2^31` is the last valid value.
            (true, false) if single => (-2_147_483_648.0, Cond::B, 2_147_483_648.0),
            (true, false) => (-2_147_483_649.0, Cond::Be, 2_147_483_648.0),
            (true, true) => (-9_223_372_036_854_775_808.0, Cond::B, 9_223_372_036_854_775_808.0),
            (false, false) => (-1.0, Cond::Be, 4_294_967_296.0),
            (false, true) => (-1.0, Cond::Be, 18_446_744_073_709_551_616.0),
        };
        let src_slot = self.pop()?;
        let src = self.fpr_of(src_slot);
        let s = xr(src);
        let dst = self.alloc_gpr();
        let d = g(dst);
        let (nan, below, above) = if t.saturating {
            (self.buf.new_label(), self.buf.new_label(), self.buf.new_label())
        } else {
            let overflow = self.trap(TrapCode::IntOverflow);
            (self.trap(TrapCode::InvalidConversionToInt), overflow, overflow)
        };
        self.ucomi_rr(single, s, s);
        self.buf.jcc(Cond::P, nan)?;
        self.ucomi_const(single, s, low);
        self.buf.jcc(low_cond, below)?;
        self.ucomi_const(single, s, high);
        self.buf.jcc(Cond::Ae, above)?;
        let cvtt = |buf: &mut X64Buf, w: Width, dst: Gpr, src: Xmm| {
            if single {
                buf.emit(|e| e.cvttss2si_rr(w, dst, src));
            } else {
                buf.emit(|e| e.cvttsd2si_rr(w, dst, src));
            }
        };
        match (signed, wide) {
            (true, false) => cvtt(&mut *self.buf, Width::W32, d, s),
            (true, true) => cvtt(&mut *self.buf, Width::W64, d, s),
            (false, false) => {
                // In range `[0, 2^32)`: the 64-bit conversion is exact; keep the low half.
                cvtt(&mut *self.buf, Width::W64, d, s);
                self.buf.emit(|e| e.mov_rr(Width::W32, d, d));
            }
            (false, true) => {
                let big = self.buf.new_label();
                let done = self.buf.new_label();
                let two63 = 9_223_372_036_854_775_808.0;
                self.ucomi_const(single, s, two63);
                self.buf.jcc(Cond::Ae, big)?;
                cvtt(&mut *self.buf, Width::W64, d, s);
                self.buf.jmp(done)?;
                self.buf.bind_label(big);
                self.buf.emit(|e| e.movaps_rr(FP_SCRATCH, s));
                let label = float_pool(self.buf, single, two63);
                if single {
                    self.buf.emit_rip(label, |e, m| e.ss_rm(SseOp::Sub, FP_SCRATCH, m));
                } else {
                    self.buf.emit_rip(label, |e, m| e.sse_rm(SseOp::Sub, FP_SCRATCH, m));
                }
                cvtt(&mut *self.buf, Width::W64, d, FP_SCRATCH);
                self.buf.emit(|e| e.load_imm(SCRATCH, 1u64 << 63, false));
                self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W64, d, SCRATCH));
                self.buf.bind_label(done);
            }
        }
        if t.saturating {
            let done = self.buf.new_label();
            let (min, max): (u64, u64) = match (signed, wide) {
                (true, false) => (u64::from(i32::MIN as u32), i32::MAX as u64),
                (true, true) => (i64::MIN as u64, i64::MAX as u64),
                (false, false) => (0, u64::from(u32::MAX)),
                (false, true) => (0, u64::MAX),
            };
            self.buf.jmp(done)?;
            self.buf.bind_label(below);
            self.buf.emit(|e| e.load_imm(d, min, false));
            self.buf.jmp(done)?;
            self.buf.bind_label(above);
            self.buf.emit(|e| e.load_imm(d, max, false));
            self.buf.jmp(done)?;
            self.buf.bind_label(nan);
            self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, d, d));
            self.buf.bind_label(done);
        }
        self.release_fpr(src);
        self.push_gpr(if wide { ValType::I64 } else { ValType::I32 }, dst);
        Ok(())
    }

    /// Integer-to-float conversion (`from` is `i32` or `i64`).
    fn convert(&mut self, to: ValType, from: ValType, signed: bool) -> CResult {
        let single = is32(to);
        let src_slot = self.pop()?;
        let src = self.gpr_of(src_slot);
        let s = g(src);
        let dst = self.alloc_fpr();
        let d = xr(dst);
        let cvt = |buf: &mut X64Buf, w: Width, src: Gpr| {
            if single {
                buf.emit(|e| e.cvtsi2ss_rr(w, d, src));
            } else {
                buf.emit(|e| e.cvtsi2sd_rr(w, d, src));
            }
        };
        match (from, signed) {
            (ValType::I32, true) => cvt(&mut *self.buf, Width::W32, s),
            (ValType::I32, false) => {
                // Zero-extended to 64 bits, every `u32` is a non-negative `i64`.
                self.buf.emit(|e| e.mov_rr(Width::W32, SCRATCH, s));
                cvt(&mut *self.buf, Width::W64, SCRATCH);
            }
            (_, true) => cvt(&mut *self.buf, Width::W64, s),
            (_, false) => {
                let big = self.buf.new_label();
                let done = self.buf.new_label();
                self.buf.emit(|e| e.test_rr(Width::W64, s, s));
                self.buf.jcc(Cond::S, big)?;
                cvt(&mut *self.buf, Width::W64, s);
                self.buf.jmp(done)?;
                self.buf.bind_label(big);
                // Halve with the lost bit kept sticky (`(x >> 1) | (x & 1)`), convert, double:
                // rounds exactly like a direct unsigned conversion.
                self.buf.emit(|e| e.mov_rr(Width::W64, SCRATCH, s));
                self.buf.emit(|e| e.shift_ri(Shift::Shr, Width::W64, SCRATCH, 1));
                self.buf.emit(|e| e.alu_ri(Alu::And, Width::W64, s, 1));
                self.buf.emit(|e| e.alu_rr(Alu::Or, Width::W64, SCRATCH, s));
                cvt(&mut *self.buf, Width::W64, SCRATCH);
                self.sse_rr(single, SseOp::Add, d, d);
                self.buf.bind_label(done);
            }
        }
        self.release_gpr(src);
        self.push_fpr(to, dst);
        Ok(())
    }

    /// `promote` / `demote`.
    fn float_resize(&mut self, to: ValType) -> CResult {
        let src = self.pop()?;
        let r = self.fpr_of(src);
        let d = xr(r);
        if to == ValType::F64 {
            self.buf.emit(|e| e.cvtss2sd_rr(d, d));
        } else {
            self.buf.emit(|e| e.cvtsd2ss_rr(d, d));
        }
        self.push_fpr(to, r);
        Ok(())
    }

    /// Bit-preserving moves between the register classes; constants just change type.
    fn reinterpret(&mut self, to: ValType) -> CResult {
        let src = self.pop()?;
        if let Some(bits) = src.loc.const_bits() {
            let loc = match to {
                ValType::I32 => ValLoc::ConstI32(bits as u32 as i32),
                ValType::I64 => ValLoc::ConstI64(bits as i64),
                ValType::F32 => ValLoc::ConstF32(bits as u32),
                _ => ValLoc::ConstF64(bits),
            };
            self.vs.push(to, loc);
            return Ok(());
        }
        if to.is_float() {
            let dst = self.alloc_fpr();
            self.load_fpr(to, src.loc, xr(dst));
            self.vs.release_loc(src.loc);
            self.push_fpr(to, dst);
        } else {
            let dst = self.alloc_gpr();
            self.load_gpr(to, src.loc, g(dst));
            self.vs.release_loc(src.loc);
            self.push_gpr(to, dst);
        }
        Ok(())
    }
}

impl FuncCompiler<'_> {
    // -----------------------------------------------------------------------------------------
    // Memory.

    /// Bounds-checks `addr + offset + size` without 32-bit wraparound, and returns the
    /// address of the first accessed byte.
    fn mem_addr(&mut self, addr: StackSlot, memarg: MemArg, size: u32) -> CResult<Mem> {
        if matches!(addr.loc, ValLoc::Fpr(_)) {
            return Err(internal("address in a float register"));
        }
        let oob = self.trap(TrapCode::MemoryOutOfBounds);
        let tail = u64::from(memarg.offset) + u64::from(size);
        if let ValLoc::ConstI32(i) = addr.loc {
            let start = u64::from(i as u32) + u64::from(memarg.offset);
            let end = start + u64::from(size);
            if let Ok(end) = i32::try_from(end) {
                self.buf.emit(|e| e.alu_ri(Alu::Cmp, Width::W64, MEM_SIZE, end));
                self.buf.jcc(Cond::B, oob)?;
                return Ok(at(MEM_BASE, start as i32));
            }
            self.buf.emit(|e| e.load_imm(SCRATCH, end, false));
        } else {
            let reg = match addr.loc {
                ValLoc::Gpr(r) => Some(g(r)),
                ValLoc::Local(idx) => self.locals.pinned_gpr(idx).map(g),
                _ => None,
            };
            if let Ok(tail) = i32::try_from(tail) {
                if let Some(reg) = reg {
                    self.buf.emit(|e| e.lea(Width::W64, SCRATCH, at(reg, tail)));
                    self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, SCRATCH, MEM_SIZE));
                    self.buf.jcc(Cond::A, oob)?;
                    return Mem::indexed(MEM_BASE, reg, Scale::S1, memarg.offset as i32)
                        .ok_or_else(|| internal("memory operand"));
                }
                self.load_gpr(ValType::I32, addr.loc, SCRATCH);
                self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, SCRATCH, tail));
            } else {
                let index = reg.unwrap_or_else(|| g(self.gpr_of(addr)));
                self.buf.emit(|e| e.load_imm(SCRATCH, tail, false));
                self.buf.emit(|e| e.alu_rr(Alu::Add, Width::W64, SCRATCH, index));
                if reg.is_none() {
                    self.release_gpr(index.code());
                }
            }
        }
        self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, SCRATCH, MEM_SIZE));
        self.buf.jcc(Cond::A, oob)?;
        Mem::indexed(MEM_BASE, SCRATCH, Scale::S1, -(size as i32))
            .ok_or_else(|| internal("memory operand"))
    }

    fn load(&mut self, kind: LoadKind, memarg: MemArg) -> CResult {
        let addr = self.pop()?;
        let ty = kind.result();
        let dst = if ty.is_float() {
            ValLoc::Fpr(self.alloc_fpr())
        } else if let ValLoc::Gpr(r) = addr.loc {
            ValLoc::Gpr(r)
        } else {
            ValLoc::Gpr(self.alloc_gpr())
        };
        let m = self.mem_addr(addr, memarg, kind.size())?;
        match (kind, dst) {
            (LoadKind::F32, ValLoc::Fpr(r)) => self.buf.emit(|e| e.movss_rm(xr(r), m)),
            (LoadKind::F64, ValLoc::Fpr(r)) => self.buf.emit(|e| e.movsd_rm(xr(r), m)),
            (LoadKind::I32 | LoadKind::I64U32, ValLoc::Gpr(r)) => {
                self.buf.emit(|e| e.mov_rm(Width::W32, g(r), m));
            }
            (LoadKind::I64, ValLoc::Gpr(r)) => self.buf.emit(|e| e.mov_rm(Width::W64, g(r), m)),
            (LoadKind::I64S32, ValLoc::Gpr(r)) => self.buf.emit(|e| e.movsxd_rm(g(r), m)),
            (LoadKind::Ext(w, ext, true), ValLoc::Gpr(r)) => {
                self.buf.emit(|e| e.movsx_rm(w, g(r), ext, m));
            }
            // A zero-extending 32-bit load clears the upper half too.
            (LoadKind::Ext(_, ext, false), ValLoc::Gpr(r)) => {
                self.buf.emit(|e| e.movzx_rm(Width::W32, g(r), ext, m));
            }
            _ => return Err(internal("load destination class")),
        }
        if dst != addr.loc {
            self.vs.release_loc(addr.loc);
        }
        self.vs.push(ty, dst);
        Ok(())
    }

    fn store_mem(&mut self, kind: StoreKind, memarg: MemArg) -> CResult {
        let val = self.pop()?;
        let addr = self.pop()?;
        // Integer constants that fit the immediate forms need no register.
        let imm = match (kind, val.loc.const_bits()) {
            (StoreKind::S8 | StoreKind::S16 | StoreKind::S32, Some(v)) => Some(v as u32 as i32),
            (StoreKind::S64, Some(v)) => i32::try_from(v as i64).ok(),
            _ => None,
        };
        let src = match imm {
            Some(_) => None,
            None if kind == StoreKind::F32 || kind == StoreKind::F64 => {
                Some(ValLoc::Fpr(self.fpr_of(val)))
            }
            None => Some(ValLoc::Gpr(self.gpr_of(val))),
        };
        let m = self.mem_addr(addr, memarg, kind.size())?;
        match (src, imm) {
            (Some(ValLoc::Gpr(r)), _) => {
                let r = g(r);
                match kind {
                    StoreKind::S8 => self.buf.emit(|e| e.mov_mr8(m, r)),
                    StoreKind::S16 => self.buf.emit(|e| e.mov_mr16(m, r)),
                    StoreKind::S32 => self.buf.emit(|e| e.mov_mr(Width::W32, m, r)),
                    _ => self.buf.emit(|e| e.mov_mr(Width::W64, m, r)),
                }
            }
            (Some(ValLoc::Fpr(r)), _) => {
                let x = xr(r);
                if kind == StoreKind::F32 {
                    self.buf.emit(|e| e.movss_mr(m, x));
                } else {
                    self.buf.emit(|e| e.movsd_mr(m, x));
                }
            }
            (_, Some(v)) => match kind {
                StoreKind::S8 => self.buf.emit(|e| e.mov_mi8(m, v as u8)),
                StoreKind::S16 => self.buf.emit(|e| e.mov_mi16(m, v as u16)),
                StoreKind::S32 => self.buf.emit(|e| e.mov_mi(Width::W32, m, v)),
                _ => self.buf.emit(|e| e.mov_mi(Width::W64, m, v)),
            },
            _ => return Err(internal("store source")),
        }
        if let Some(loc) = src {
            self.vs.release_loc(loc);
        }
        self.vs.release_loc(addr.loc);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Variables, references, tables.

    fn local_type(&self, idx: u32) -> CResult<ValType> {
        self.local_types.get(idx as usize).copied().ok_or_else(|| internal("local index"))
    }

    fn local_get(&mut self, idx: u32) -> CResult {
        let ty = self.local_type(idx)?;
        self.vs.push(ty, ValLoc::Local(idx));
        Ok(())
    }

    fn local_set(&mut self, idx: u32, tee: bool) -> CResult {
        let ty = self.local_type(idx)?;
        let val = self.pop()?;
        if val.loc != ValLoc::Local(idx) {
            self.vs.spill_local_refs(idx, &mut self.moves);
            self.flush_moves();
            self.transfer(ty, val.loc, ValLoc::Local(idx));
        }
        if tee {
            self.vs.push(ty, val.loc);
        } else {
            self.vs.release_loc(val.loc);
        }
        Ok(())
    }

    /// `r11 = &global[idx]` (the cell pointer from `VmCtx::globals`).
    fn global_cell(&mut self, idx: u32) -> CResult {
        let off = disp(u64::from(idx) * 8)?;
        self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_GLOBALS)));
        self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(SCRATCH, off)));
        Ok(())
    }

    fn global_get(&mut self, idx: u32) -> CResult {
        let ty = self.module.global_type(idx).ok_or_else(|| internal("global index"))?.val_type;
        let (loc, spill) = self.vs.alloc_reg(ty, None);
        self.emit_move(spill);
        self.global_cell(idx)?;
        let cell = at(SCRATCH, 0);
        match loc {
            ValLoc::Gpr(r) => self.buf.emit(|e| e.mov_rm(width(ty), g(r), cell)),
            ValLoc::Fpr(r) => self.buf.emit(|e| load_xmm(e, ty, xr(r), cell)),
            _ => return Err(internal("global register class")),
        }
        self.vs.push(ty, loc);
        Ok(())
    }

    fn global_set(&mut self, idx: u32) -> CResult {
        let val = self.pop()?;
        // The whole 64-bit cell is written, 32-bit values zero-extended; a `v128` fills the
        // 16-byte cell.
        let (src, temp) = match val.loc {
            ValLoc::Gpr(r) => (r, ValLoc::Gpr(r)),
            _ if matches!(val.ty, ValType::F64 | ValType::V128) => {
                let r = self.fpr_of(val);
                (r, ValLoc::Fpr(r))
            }
            loc => {
                let r = self.alloc_gpr();
                self.load_gpr(val.ty, loc, g(r));
                self.vs.release_loc(loc);
                (r, ValLoc::Gpr(r))
            }
        };
        self.global_cell(idx)?;
        let cell = at(SCRATCH, 0);
        match temp {
            ValLoc::Fpr(_) => self.buf.emit(|e| store_xmm(e, val.ty, cell, xr(src))),
            _ => self.buf.emit(|e| e.mov_mr(Width::W64, cell, g(src))),
        }
        self.vs.release_loc(temp);
        Ok(())
    }

    fn table_size(&mut self, table: u32) -> CResult {
        let len = disp(u64::from(table) * TABLE_DESC_SIZE as u64)? + OFF_TABLE_DESC_LEN;
        let dst = self.alloc_gpr();
        self.buf.emit(|e| e.mov_rm(Width::W64, SCRATCH, at(VMCTX, OFF_TABLES)));
        self.buf.emit(|e| e.mov_rm(Width::W32, g(dst), at(SCRATCH, len)));
        self.push_gpr(ValType::I32, dst);
        Ok(())
    }

    /// `select` / `select t`: `cond ? a : b`.
    fn select(&mut self, flags: Option<Cond>) -> CResult {
        let cond = if flags.is_none() { Some(self.pop()?.loc) } else { None };
        let b = self.pop()?;
        let a = self.pop()?;
        let ty = a.ty;
        if let Some(c) = cond.and_then(ValLoc::const_bits) {
            let (keep, other) = if c as u32 != 0 { (a, b) } else { (b, a) };
            self.vs.release_loc(other.loc);
            // A frame-slot operand must move: the result lives one position lower.
            if ty.in_fpr() {
                let r = self.fpr_of(keep);
                self.push_fpr(ty, r);
            } else {
                let r = self.gpr_of(keep);
                self.push_gpr(ty, r);
            }
            return Ok(());
        }
        self.keep_flags = flags.is_some();
        let cond_true = flags.unwrap_or(Cond::Ne);
        if ty.in_fpr() {
            let dst = self.fpr_of(a);
            let (src, temp) = self.float_rhs(b);
            if let Some(loc) = cond {
                self.test_zero(Width::W32, loc)?;
            }
            let skip = self.buf.new_label();
            self.buf.jcc(cond_true, skip)?;
            let d = xr(dst);
            self.buf.emit(|e| e.movaps_rr(d, src));
            self.buf.bind_label(skip);
            if temp {
                self.release_fpr(src.code());
            }
            self.push_fpr(ty, dst);
        } else {
            let dst = self.gpr_of(a);
            let w = width(ty);
            let src = match b.loc {
                ValLoc::Gpr(r) => Rhs::Reg(g(r)),
                ValLoc::Local(idx) => match self.locals.home(self.vs.layout(), idx) {
                    LocalHome::Gpr(r) => Rhs::Reg(g(r)),
                    LocalHome::Stack(off) => Rhs::Mem(frame(off)),
                    LocalHome::Fpr(r) => {
                        self.load_gpr(ty, ValLoc::Fpr(r), SCRATCH);
                        Rhs::Reg(SCRATCH)
                    }
                },
                ValLoc::Stack(off) => Rhs::Mem(frame(off)),
                loc => {
                    self.load_gpr(ty, loc, SCRATCH);
                    Rhs::Reg(SCRATCH)
                }
            };
            if let Some(loc) = cond {
                self.test_zero(Width::W32, loc)?;
            }
            let d = g(dst);
            let cond_false = cond_true.invert();
            match src {
                Rhs::Reg(r) => self.buf.emit(|e| e.cmov_rr(cond_false, w, d, r)),
                Rhs::Mem(m) => self.buf.emit(|e| e.cmov_rm(cond_false, w, d, m)),
                Rhs::Imm(_) => return Err(internal("select immediate")),
            }
            self.vs.release_loc(b.loc);
            self.push_gpr(ty, dst);
        }
        self.keep_flags = false;
        if let Some(loc) = cond {
            self.vs.release_loc(loc);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Dispatch.

    fn op(&mut self, op: &Op) -> CResult {
        use ValType::{F32, F64, I32, I64};
        match op {
            // ── Control ──────────────────────────────────────────────────────────────
            Op::Unreachable => {
                let label = self.trap(TrapCode::Unreachable);
                self.buf.jmp(label)?;
                self.vs.set_unreachable();
            }
            Op::Nop => {}
            Op::Block(bt) => self.open_frame(CtrlKind::Block, *bt, None)?,
            Op::Loop(bt) => self.open_frame(CtrlKind::Loop, *bt, None)?,
            Op::If(bt) => self.open_frame(CtrlKind::If, *bt, None)?,
            Op::Else => self.op_else()?,
            Op::End => self.op_end()?,
            Op::Br(depth) => self.op_br(*depth)?,
            Op::BrIf(depth) => self.op_br_if(*depth)?,
            Op::BrTable { targets, default } => self.op_br_table(targets, *default)?,
            Op::Return => self.op_return()?,
            Op::Call(func) => {
                let ty = self.module.func_type(*func).ok_or_else(|| internal("call target type"))?;
                let target = match self.module.defined_func_idx(*func) {
                    Some(def) => CallTarget::Defined(def as u32),
                    None => CallTarget::Imported(*func),
                };
                self.emit_call(ty, target)?;
            }
            Op::CallIndirect { type_idx, table_idx } => {
                let ty = self
                    .module
                    .types
                    .get(*type_idx as usize)
                    .ok_or_else(|| internal("call_indirect type"))?;
                self.emit_call(ty, CallTarget::Indirect { type_idx: *type_idx, table: *table_idx })?;
            }

            // ── Reference ────────────────────────────────────────────────────────────
            Op::RefNull(ty) => {
                self.vs.push(*ty, ValLoc::ConstI64(0));
            }
            Op::RefIsNull => self.eqz(I64)?,
            Op::RefFunc(func) => {
                self.spill_all();
                self.helper(
                    OFF_HELPER_REF_FUNC,
                    &[HArg::Vmctx, HArg::Imm(*func)],
                    Some(ValType::FuncRef),
                    false,
                )?;
            }

            // ── Parametric ───────────────────────────────────────────────────────────
            Op::Drop => self.vs.drop_top(1),
            Op::Select | Op::SelectTyped(_) => self.select(None)?,

            // ── Variable ─────────────────────────────────────────────────────────────
            Op::LocalGet(idx) => self.local_get(*idx)?,
            Op::LocalSet(idx) => self.local_set(*idx, false)?,
            Op::LocalTee(idx) => self.local_set(*idx, true)?,
            Op::GlobalGet(idx) => self.global_get(*idx)?,
            Op::GlobalSet(idx) => self.global_set(*idx)?,

            // ── Table ────────────────────────────────────────────────────────────────
            Op::TableGet(table) => {
                let elem = self.module.table_type(*table).map_or(ValType::FuncRef, |t| t.elem);
                if super::is_private_table(self.module, *table) {
                    let idx = self.pop()?;
                    let r = self.gpr_of(idx);
                    let entry = g(r);
                    self.table_entry(*table, entry)?;
                    self.buf.emit(|e| e.mov_rm(Width::W64, entry, at(entry, OFF_TABLE_ENTRY_EXTERN_VAL)));
                    self.push_gpr(elem, r);
                } else {
                    let [idx] = self.spill_pop::<1>()?;
                    self.helper(
                        OFF_HELPER_TABLE_GET,
                        &[HArg::Vmctx, HArg::Imm(*table), HArg::Slot(idx)],
                        Some(elem),
                        false,
                    )?;
                }
            }
            Op::TableSet(table) => {
                let [idx, val] = self.spill_pop::<2>()?;
                self.helper(
                    OFF_HELPER_TABLE_SET,
                    &[HArg::Vmctx, HArg::Imm(*table), HArg::Slot(idx), HArg::Slot(val)],
                    None,
                    false,
                )?;
            }
            Op::TableInit { elem_idx, table_idx } => {
                let [d, s, n] = self.spill_pop::<3>()?;
                self.helper(
                    OFF_HELPER_TABLE_INIT,
                    &[
                        HArg::Vmctx,
                        HArg::Imm(*elem_idx),
                        HArg::Imm(*table_idx),
                        HArg::Slot(d),
                        HArg::Slot(s),
                        HArg::Slot(n),
                    ],
                    None,
                    false,
                )?;
            }
            Op::ElemDrop(elem) => {
                self.spill_all();
                self.helper(OFF_HELPER_ELEM_DROP, &[HArg::Vmctx, HArg::Imm(*elem)], None, false)?;
            }
            Op::TableCopy { dst, src } => {
                let [d, s, n] = self.spill_pop::<3>()?;
                self.helper(
                    OFF_HELPER_TABLE_COPY,
                    &[
                        HArg::Vmctx,
                        HArg::Imm(*dst),
                        HArg::Imm(*src),
                        HArg::Slot(d),
                        HArg::Slot(s),
                        HArg::Slot(n),
                    ],
                    None,
                    false,
                )?;
            }
            Op::TableGrow(table) => {
                let [init, delta] = self.spill_pop::<2>()?;
                self.helper(
                    OFF_HELPER_TABLE_GROW,
                    &[HArg::Vmctx, HArg::Imm(*table), HArg::Slot(init), HArg::Slot(delta)],
                    Some(I32),
                    false,
                )?;
            }
            Op::TableSize(table) => self.table_size(*table)?,
            Op::TableFill(table) => {
                let [d, val, n] = self.spill_pop::<3>()?;
                self.helper(
                    OFF_HELPER_TABLE_FILL,
                    &[HArg::Vmctx, HArg::Imm(*table), HArg::Slot(d), HArg::Slot(val), HArg::Slot(n)],
                    None,
                    false,
                )?;
            }

            // ── Memory ───────────────────────────────────────────────────────────────
            Op::I32Load(m) => self.load(LoadKind::I32, *m)?,
            Op::I64Load(m) => self.load(LoadKind::I64, *m)?,
            Op::F32Load(m) => self.load(LoadKind::F32, *m)?,
            Op::F64Load(m) => self.load(LoadKind::F64, *m)?,
            Op::I32Load8S(m) => self.load(LoadKind::Ext(Width::W32, Ext::Byte, true), *m)?,
            Op::I32Load8U(m) => self.load(LoadKind::Ext(Width::W32, Ext::Byte, false), *m)?,
            Op::I32Load16S(m) => self.load(LoadKind::Ext(Width::W32, Ext::Word, true), *m)?,
            Op::I32Load16U(m) => self.load(LoadKind::Ext(Width::W32, Ext::Word, false), *m)?,
            Op::I64Load8S(m) => self.load(LoadKind::Ext(Width::W64, Ext::Byte, true), *m)?,
            Op::I64Load8U(m) => self.load(LoadKind::Ext(Width::W64, Ext::Byte, false), *m)?,
            Op::I64Load16S(m) => self.load(LoadKind::Ext(Width::W64, Ext::Word, true), *m)?,
            Op::I64Load16U(m) => self.load(LoadKind::Ext(Width::W64, Ext::Word, false), *m)?,
            Op::I64Load32S(m) => self.load(LoadKind::I64S32, *m)?,
            Op::I64Load32U(m) => self.load(LoadKind::I64U32, *m)?,
            Op::I32Store(m) | Op::I64Store32(m) => self.store_mem(StoreKind::S32, *m)?,
            Op::I64Store(m) => self.store_mem(StoreKind::S64, *m)?,
            Op::F32Store(m) => self.store_mem(StoreKind::F32, *m)?,
            Op::F64Store(m) => self.store_mem(StoreKind::F64, *m)?,
            Op::I32Store8(m) | Op::I64Store8(m) => self.store_mem(StoreKind::S8, *m)?,
            Op::I32Store16(m) | Op::I64Store16(m) => self.store_mem(StoreKind::S16, *m)?,
            Op::MemorySize(_) => {
                let dst = self.alloc_gpr();
                self.buf.emit(|e| e.mov_rr(Width::W64, g(dst), MEM_SIZE));
                self.buf.emit(|e| e.shift_ri(Shift::Shr, Width::W64, g(dst), 16));
                self.push_gpr(I32, dst);
            }
            Op::MemoryGrow(mem) => {
                let [delta] = self.spill_pop::<1>()?;
                self.helper(
                    OFF_HELPER_MEMORY_GROW,
                    &[HArg::Vmctx, HArg::Imm(*mem), HArg::Slot(delta)],
                    Some(I32),
                    true,
                )?;
            }
            Op::MemoryInit { data_idx, mem_idx } => {
                let [d, s, n] = self.spill_pop::<3>()?;
                self.helper(
                    OFF_HELPER_MEMORY_INIT,
                    &[
                        HArg::Vmctx,
                        HArg::Imm(*data_idx),
                        HArg::Imm(*mem_idx),
                        HArg::Slot(d),
                        HArg::Slot(s),
                        HArg::Slot(n),
                    ],
                    None,
                    false,
                )?;
            }
            Op::DataDrop(data) => {
                self.spill_all();
                self.helper(OFF_HELPER_DATA_DROP, &[HArg::Vmctx, HArg::Imm(*data)], None, false)?;
            }
            Op::MemoryCopy { dst, src } => {
                let [d, s, n] = self.spill_pop::<3>()?;
                self.helper(
                    OFF_HELPER_MEMORY_COPY,
                    &[
                        HArg::Vmctx,
                        HArg::Imm(*dst),
                        HArg::Imm(*src),
                        HArg::Slot(d),
                        HArg::Slot(s),
                        HArg::Slot(n),
                    ],
                    None,
                    false,
                )?;
            }
            Op::MemoryFill(mem) => {
                let [d, val, n] = self.spill_pop::<3>()?;
                self.helper(
                    OFF_HELPER_MEMORY_FILL,
                    &[HArg::Vmctx, HArg::Imm(*mem), HArg::Slot(d), HArg::Slot(val), HArg::Slot(n)],
                    None,
                    false,
                )?;
            }

            // ── Constants ────────────────────────────────────────────────────────────
            Op::I32Const(v) => {
                self.vs.push(I32, ValLoc::ConstI32(*v));
            }
            Op::I64Const(v) => {
                self.vs.push(I64, ValLoc::ConstI64(*v));
            }
            Op::F32Const(bits) => {
                self.vs.push(F32, ValLoc::ConstF32(*bits));
            }
            Op::F64Const(bits) => {
                self.vs.push(F64, ValLoc::ConstF64(*bits));
            }

            // ── Integer comparison ───────────────────────────────────────────────────
            Op::I32Eqz => self.eqz(I32)?,
            Op::I32Eq => self.int_cmp(I32, Cond::E)?,
            Op::I32Ne => self.int_cmp(I32, Cond::Ne)?,
            Op::I32LtS => self.int_cmp(I32, Cond::L)?,
            Op::I32LtU => self.int_cmp(I32, Cond::B)?,
            Op::I32GtS => self.int_cmp(I32, Cond::G)?,
            Op::I32GtU => self.int_cmp(I32, Cond::A)?,
            Op::I32LeS => self.int_cmp(I32, Cond::Le)?,
            Op::I32LeU => self.int_cmp(I32, Cond::Be)?,
            Op::I32GeS => self.int_cmp(I32, Cond::Ge)?,
            Op::I32GeU => self.int_cmp(I32, Cond::Ae)?,
            Op::I64Eqz => self.eqz(I64)?,
            Op::I64Eq => self.int_cmp(I64, Cond::E)?,
            Op::I64Ne => self.int_cmp(I64, Cond::Ne)?,
            Op::I64LtS => self.int_cmp(I64, Cond::L)?,
            Op::I64LtU => self.int_cmp(I64, Cond::B)?,
            Op::I64GtS => self.int_cmp(I64, Cond::G)?,
            Op::I64GtU => self.int_cmp(I64, Cond::A)?,
            Op::I64LeS => self.int_cmp(I64, Cond::Le)?,
            Op::I64LeU => self.int_cmp(I64, Cond::Be)?,
            Op::I64GeS => self.int_cmp(I64, Cond::Ge)?,
            Op::I64GeU => self.int_cmp(I64, Cond::Ae)?,

            // ── Float comparison ─────────────────────────────────────────────────────
            Op::F32Eq => self.float_cmp(F32, FpCmp::Eq)?,
            Op::F32Ne => self.float_cmp(F32, FpCmp::Ne)?,
            Op::F32Lt => self.float_cmp(F32, FpCmp::Lt)?,
            Op::F32Gt => self.float_cmp(F32, FpCmp::Gt)?,
            Op::F32Le => self.float_cmp(F32, FpCmp::Le)?,
            Op::F32Ge => self.float_cmp(F32, FpCmp::Ge)?,
            Op::F64Eq => self.float_cmp(F64, FpCmp::Eq)?,
            Op::F64Ne => self.float_cmp(F64, FpCmp::Ne)?,
            Op::F64Lt => self.float_cmp(F64, FpCmp::Lt)?,
            Op::F64Gt => self.float_cmp(F64, FpCmp::Gt)?,
            Op::F64Le => self.float_cmp(F64, FpCmp::Le)?,
            Op::F64Ge => self.float_cmp(F64, FpCmp::Ge)?,

            // ── Integer arithmetic ───────────────────────────────────────────────────
            Op::I32Clz | Op::I32Ctz | Op::I32Popcnt => self.bit_count(I32, op)?,
            Op::I64Clz | Op::I64Ctz | Op::I64Popcnt => self.bit_count(I64, op)?,
            Op::I32Add => self.int_binop(I32, IntOp::Add)?,
            Op::I32Sub => self.int_binop(I32, IntOp::Sub)?,
            Op::I32Mul => self.int_binop(I32, IntOp::Mul)?,
            Op::I32DivS => self.div_rem(I32, DivOp::DivS)?,
            Op::I32DivU => self.div_rem(I32, DivOp::DivU)?,
            Op::I32RemS => self.div_rem(I32, DivOp::RemS)?,
            Op::I32RemU => self.div_rem(I32, DivOp::RemU)?,
            Op::I32And => self.int_binop(I32, IntOp::And)?,
            Op::I32Or => self.int_binop(I32, IntOp::Or)?,
            Op::I32Xor => self.int_binop(I32, IntOp::Xor)?,
            Op::I32Shl => self.int_binop(I32, IntOp::Shl)?,
            Op::I32ShrS => self.int_binop(I32, IntOp::ShrS)?,
            Op::I32ShrU => self.int_binop(I32, IntOp::ShrU)?,
            Op::I32Rotl => self.int_binop(I32, IntOp::Rotl)?,
            Op::I32Rotr => self.int_binop(I32, IntOp::Rotr)?,
            Op::I64Add => self.int_binop(I64, IntOp::Add)?,
            Op::I64Sub => self.int_binop(I64, IntOp::Sub)?,
            Op::I64Mul => self.int_binop(I64, IntOp::Mul)?,
            Op::I64DivS => self.div_rem(I64, DivOp::DivS)?,
            Op::I64DivU => self.div_rem(I64, DivOp::DivU)?,
            Op::I64RemS => self.div_rem(I64, DivOp::RemS)?,
            Op::I64RemU => self.div_rem(I64, DivOp::RemU)?,
            Op::I64And => self.int_binop(I64, IntOp::And)?,
            Op::I64Or => self.int_binop(I64, IntOp::Or)?,
            Op::I64Xor => self.int_binop(I64, IntOp::Xor)?,
            Op::I64Shl => self.int_binop(I64, IntOp::Shl)?,
            Op::I64ShrS => self.int_binop(I64, IntOp::ShrS)?,
            Op::I64ShrU => self.int_binop(I64, IntOp::ShrU)?,
            Op::I64Rotl => self.int_binop(I64, IntOp::Rotl)?,
            Op::I64Rotr => self.int_binop(I64, IntOp::Rotr)?,

            // ── Float arithmetic ─────────────────────────────────────────────────────
            Op::F32Abs
            | Op::F32Neg
            | Op::F32Ceil
            | Op::F32Floor
            | Op::F32Trunc
            | Op::F32Nearest
            | Op::F32Sqrt => self.float_unary(F32, op)?,
            Op::F32Add => self.float_binop(F32, SseOp::Add)?,
            Op::F32Sub => self.float_binop(F32, SseOp::Sub)?,
            Op::F32Mul => self.float_binop(F32, SseOp::Mul)?,
            Op::F32Div => self.float_binop(F32, SseOp::Div)?,
            Op::F32Min => self.float_min_max(F32, false)?,
            Op::F32Max => self.float_min_max(F32, true)?,
            Op::F32Copysign => self.float_copysign(F32)?,
            Op::F64Abs
            | Op::F64Neg
            | Op::F64Ceil
            | Op::F64Floor
            | Op::F64Trunc
            | Op::F64Nearest
            | Op::F64Sqrt => self.float_unary(F64, op)?,
            Op::F64Add => self.float_binop(F64, SseOp::Add)?,
            Op::F64Sub => self.float_binop(F64, SseOp::Sub)?,
            Op::F64Mul => self.float_binop(F64, SseOp::Mul)?,
            Op::F64Div => self.float_binop(F64, SseOp::Div)?,
            Op::F64Min => self.float_min_max(F64, false)?,
            Op::F64Max => self.float_min_max(F64, true)?,
            Op::F64Copysign => self.float_copysign(F64)?,

            // ── Conversions ──────────────────────────────────────────────────────────
            Op::I32WrapI64
            | Op::I64ExtendI32S
            | Op::I64ExtendI32U
            | Op::I32Extend8S
            | Op::I32Extend16S
            | Op::I64Extend8S
            | Op::I64Extend16S
            | Op::I64Extend32S => self.int_convert(op)?,
            Op::Simd(op) => self.simd(op)?,
            Op::I32TruncF32S => self.trunc(Trunc::new(F32, I32, true, false))?,
            Op::I32TruncF32U => self.trunc(Trunc::new(F32, I32, false, false))?,
            Op::I32TruncF64S => self.trunc(Trunc::new(F64, I32, true, false))?,
            Op::I32TruncF64U => self.trunc(Trunc::new(F64, I32, false, false))?,
            Op::I64TruncF32S => self.trunc(Trunc::new(F32, I64, true, false))?,
            Op::I64TruncF32U => self.trunc(Trunc::new(F32, I64, false, false))?,
            Op::I64TruncF64S => self.trunc(Trunc::new(F64, I64, true, false))?,
            Op::I64TruncF64U => self.trunc(Trunc::new(F64, I64, false, false))?,
            Op::I32TruncSatF32S => self.trunc(Trunc::new(F32, I32, true, true))?,
            Op::I32TruncSatF32U => self.trunc(Trunc::new(F32, I32, false, true))?,
            Op::I32TruncSatF64S => self.trunc(Trunc::new(F64, I32, true, true))?,
            Op::I32TruncSatF64U => self.trunc(Trunc::new(F64, I32, false, true))?,
            Op::I64TruncSatF32S => self.trunc(Trunc::new(F32, I64, true, true))?,
            Op::I64TruncSatF32U => self.trunc(Trunc::new(F32, I64, false, true))?,
            Op::I64TruncSatF64S => self.trunc(Trunc::new(F64, I64, true, true))?,
            Op::I64TruncSatF64U => self.trunc(Trunc::new(F64, I64, false, true))?,
            Op::F32ConvertI32S => self.convert(F32, I32, true)?,
            Op::F32ConvertI32U => self.convert(F32, I32, false)?,
            Op::F32ConvertI64S => self.convert(F32, I64, true)?,
            Op::F32ConvertI64U => self.convert(F32, I64, false)?,
            Op::F64ConvertI32S => self.convert(F64, I32, true)?,
            Op::F64ConvertI32U => self.convert(F64, I32, false)?,
            Op::F64ConvertI64S => self.convert(F64, I64, true)?,
            Op::F64ConvertI64U => self.convert(F64, I64, false)?,
            Op::F32DemoteF64 => self.float_resize(F32)?,
            Op::F64PromoteF32 => self.float_resize(F64)?,
            Op::I32ReinterpretF32 => self.reinterpret(I32)?,
            Op::I64ReinterpretF64 => self.reinterpret(I64)?,
            Op::F32ReinterpretI32 => self.reinterpret(F32)?,
            Op::F64ReinterpretI64 => self.reinterpret(F64)?,
        }
        Ok(())
    }
}
