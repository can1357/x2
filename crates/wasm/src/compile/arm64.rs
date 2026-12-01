//! The arm64 ahead-of-time backend: one forward pass per function body over the shared
//! [`VStack`], emitting into an [`Arm64Buf`].
//!
//! Register conventions (see the plan's section 6.2): `x19` holds the `VmCtx`, `x20`/`x21`
//! cache the base and byte size of memory 0, `x16`/`x17` and `d30`/`d31` are scratch, `x18` is
//! never touched, and `x30` doubles as a short-lived scratch in framed bodies. Operand
//! registers are `x0`–`x15`, `d0`–`d7` and `d16`–`d29`; hot locals can use `x22`–`x28`
//! and `d8`–`d15`.
//!
//! Internal calling convention: integer and reference parameters in `x0`-`x7`, float and
//! `v128` parameters in `v0`-`v7` (each class counted separately), the rest in order on the
//! stack from `[sp]`, one 8-byte word each (two for a `v128`, low half first). Results travel
//! in `x0`/`x1` and `v0`/`v1` when there are at most two of each class, otherwise every result
//! is stored to the caller-provided buffer whose address is in `x8`, at the same word offsets.
//! An `i32` (or `f32`) value always has its upper 32 bits clear in a register and in an 8-byte
//! slot. A `v128` occupies a whole `q` register and a 16-byte frame slot (wide frames).
//!
//! Every type of [`Module::types`] gets an export trampoline (`WasmTrampolineFn`): the
//! parameters start at word 0 of `args_and_results` (value `i` at word `Σ words(params[..i])`),
//! the code address of the function to call sits at word `max(raw_words(params),
//! raw_words(results))`, and the results are written back from word 0 the same way.

use std::collections::HashMap;

use isa::arm64::{
    self as enc, AddSub, Addr, BranchReg, Cond, CondSel, DataReg, DataReg1, EmitError, Extend,
    ExtendOp, Fp1, Fp2, FpInt, FpMem, Fpr, Gpr, IndexExt, IntMem, Logic, MoveWide, MulOp,
    PairAddr, PairOp, Shift, Width,
};

use super::asm_arm64::{Arm64Buf, FP_SCRATCH0, FP_SCRATCH1, SCRATCH0, SCRATCH1, patch_module_calls};
use super::vstack::{
    ControlFrame, CtrlKind, FrameLayout, FrameShape, Label, LocalHome, LocalPlan, Move, StackSlot,
    VStack, ValLoc,
};
use crate::runtime::vmctx::{
    IMPORT_FUNC_SIZE, OFF_GLOBALS, OFF_HELPER_CALL_HOST, OFF_HELPER_DATA_DROP,
    OFF_HELPER_ELEM_DROP, OFF_HELPER_MEMORY_COPY, OFF_HELPER_MEMORY_FILL, OFF_HELPER_MEMORY_GROW,
    OFF_HELPER_MEMORY_INIT, OFF_HELPER_REF_FUNC, OFF_HELPER_TABLE_COPY, OFF_HELPER_TABLE_FILL,
    OFF_HELPER_TABLE_GET, OFF_HELPER_TABLE_GROW, OFF_HELPER_TABLE_INIT, OFF_HELPER_TABLE_SET,
    OFF_HELPER_TRAP, OFF_HELPERS, OFF_IMPORT_CALLEE_CTX, OFF_IMPORT_CODE_PTR, OFF_IMPORT_IS_HOST,
    OFF_IMPORTED_FUNCS, OFF_MEM_BASE, OFF_STACK_LIMIT, OFF_TABLE_DESC_BASE, OFF_TABLE_DESC_LEN,
    OFF_TABLE_ENTRY_CODE_PTR, OFF_TABLE_ENTRY_EXTERN_VAL, OFF_TABLE_ENTRY_IS_HOST, OFF_TABLE_ENTRY_TYPE_ID,
    OFF_TABLE_ENTRY_VMCTX, OFF_TABLES, OFF_TYPE_IDS, TABLE_DESC_SIZE, TABLE_ENTRY_SHIFT,
};
use crate::types::{
    raw_words, ArchFeatures, CompileError, CompiledArtifact, FuncType, InitExpr, MemArg, Module, Op, TargetArch,
    TrapCode, ValType, ValidatedFunc, ValidatedModule,
};

mod simd;

type CResult<T = ()> = Result<T, CompileError>;

/// Pinned `VmCtx` register.
const VMCTX: Gpr = Gpr::X19;
/// Pinned memory-0 base register.
const MEM_BASE: Gpr = Gpr::X20;
/// Pinned memory-0 byte-size register.
const MEM_SIZE: Gpr = Gpr::x(21).unwrap();
/// Indirect result (return buffer) register.
const RET_BUF: Gpr = Gpr::x(8).unwrap();

/// `x{n}`.
fn x(n: u8) -> Gpr {
    Gpr::x(n).expect("valid general-purpose register number")
}

/// `d{n}`.
fn d(n: u8) -> Fpr {
    Fpr::d(n).expect("valid floating-point register number")
}

/// The register width of an integer or reference type.
const fn width(ty: ValType) -> Width {
    match ty {
        ValType::I32 | ValType::F32 => Width::W,
        _ => Width::X,
    }
}

const fn int_ty(w: Width) -> ValType {
    match w {
        Width::W => ValType::I32,
        Width::X => ValType::I64,
    }
}

/// Where one parameter or result travels in the internal calling convention.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ArgLoc {
    Gpr(u8),
    Fpr(u8),
    /// Stack argument starting at word `k` (`[sp + 8k]` at the call).
    Stack(u32),
}

/// Parameter locations plus the number of stack argument words.
fn arg_locs(params: &[ValType]) -> (Vec<ArgLoc>, u32) {
    let (mut gprs, mut fprs, mut stack) = (0u8, 0u8, 0u32);
    let locs = params
        .iter()
        .map(|ty| {
            if ty.in_fpr() && fprs < 8 {
                fprs += 1;
                ArgLoc::Fpr(fprs - 1)
            } else if !ty.in_fpr() && gprs < 8 {
                gprs += 1;
                ArgLoc::Gpr(gprs - 1)
            } else {
                stack += ty.words() as u32;
                ArgLoc::Stack(stack - ty.words() as u32)
            }
        })
        .collect();
    (locs, stack)
}

/// Byte offset of each value of `types` in a raw value array (see the module docs).
fn word_offsets(types: &[ValType]) -> impl Iterator<Item = i64> + '_ {
    types.iter().scan(0i64, |at, ty| {
        let off = *at;
        *at += 8 * ty.words() as i64;
        Some(off)
    })
}

/// Number of FP/SIMD-class values in `types`.
fn fpr_count(types: &[ValType]) -> usize {
    types.iter().filter(|ty| ty.in_fpr()).count()
}

/// Whether `results` come back in registers (at most two of each class).
fn fits_in_regs(results: &[ValType]) -> bool {
    let floats = fpr_count(results);
    floats <= 2 && results.len() - floats <= 2
}

/// Register locations of `results`, or `None` when they go through the return buffer.
fn ret_locs(results: &[ValType]) -> Option<Vec<ArgLoc>> {
    if !fits_in_regs(results) {
        return None;
    }
    let (mut gprs, mut fprs) = (0u8, 0u8);
    Some(
        results
            .iter()
            .map(|ty| {
                if ty.in_fpr() {
                    fprs += 1;
                    ArgLoc::Fpr(fprs - 1)
                } else {
                    gprs += 1;
                    ArgLoc::Gpr(gprs - 1)
                }
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------------------------
// Low-level emission shared by functions and trampolines.

/// `rd = rn + imm` (any 64-bit `imm`); `rn` may be `sp`. The fallback materialises `imm` in
/// `rd` (or `x16` when `rd == rn`).
fn add_const(buf: &mut Arm64Buf, rd: Gpr, rn: Gpr, imm: i64) -> CResult {
    if imm == 0 && rd == rn {
        return Ok(());
    }
    let (op, mag) = if imm < 0 {
        (AddSub::Sub, imm.unsigned_abs())
    } else {
        (AddSub::Add, imm as u64)
    };
    if let Ok(word) = enc::add_imm_any(op, Width::X, rd, rn, mag) {
        buf.emit(word);
        return Ok(());
    }
    let tmp = if rd == rn { SCRATCH0 } else { rd };
    debug_assert!(tmp != rn, "add_const scratch collides with its base");
    buf.load_imm64(tmp, imm as u64)?;
    buf.emit_res(enc::add_extended(AddSub::Add, Width::X, rd, rn, tmp, Extend::Uxtx, 0))
}

/// The address `[base + off]` for an access of `size` bytes, computing it into `x17` when no
/// immediate form reaches.
fn mem_off(buf: &mut Arm64Buf, base: Gpr, off: i64, size: u32) -> CResult<Addr> {
    match Addr::offset(base, off, size) {
        addr @ Addr::Scaled(..) => Ok(addr),
        addr @ Addr::Unscaled(_, o) if (-256..=255).contains(&o) => Ok(addr),
        _ => {
            add_const(buf, SCRATCH1, base, off)?;
            Ok(Addr::Unscaled(SCRATCH1, 0))
        }
    }
}

fn ldst(buf: &mut Arm64Buf, op: IntMem, rt: Gpr, base: Gpr, off: i64) -> CResult {
    let addr = mem_off(buf, base, off, op.size())?;
    buf.emit_res(enc::ldst(op, rt, addr))
}

/// A 16-byte `ldr q`/`str q` at `[base + off]`.
fn ldst_q(buf: &mut Arm64Buf, op: FpMem, rt: Fpr, base: Gpr, off: i64) -> CResult {
    let addr = mem_off(buf, base, off, 16)?;
    buf.emit_res(enc::ldst_q(op, rt, addr))
}

/// Loads or stores the FP/SIMD-class value of type `ty` (`f32`/`f64`: 8-byte slot; `v128`: 16
/// bytes) at `[base + off]`.
fn ldst_fpr(buf: &mut Arm64Buf, op: FpMem, ty: ValType, rt: Fpr, base: Gpr, off: i64) -> CResult {
    if ty == ValType::V128 {
        ldst_q(buf, op, rt, base, off)
    } else {
        ldst_fp(buf, op, rt, base, off, false)
    }
}

/// Copies the FP/SIMD register `rn` to `rd` for a value of type `ty`.
fn copy_fpr(buf: &mut Arm64Buf, ty: ValType, rd: Fpr, rn: Fpr) {
    if rd != rn {
        buf.emit(if ty == ValType::V128 { enc::mov_16b(rd, rn) } else { enc::fp1(Fp1::Fmov, rd, rn) });
    }
}

fn ldst_fp(buf: &mut Arm64Buf, op: FpMem, rt: Fpr, base: Gpr, off: i64, single: bool) -> CResult {
    let addr = mem_off(buf, base, off, if single { 4 } else { 8 })?;
    if single {
        buf.emit_res(enc::ldst_fp_s(op, rt, addr))
    } else {
        buf.emit_res(enc::ldst_fp(op, rt, addr))
    }
}

fn prologue_enter(buf: &mut Arm64Buf) -> CResult {
    buf.emit_res(enc::ldst_pair(PairOp::StpX, Gpr::FP, Gpr::LR, PairAddr::Pre(Gpr::SP, -16)))?;
    buf.emit_res(enc::add_imm(AddSub::Add, Width::X, Gpr::FP, Gpr::SP, 0, false))
}

fn epilogue(buf: &mut Arm64Buf) -> CResult {
    buf.emit_res(enc::add_imm(AddSub::Add, Width::X, Gpr::SP, Gpr::FP, 0, false))?;
    buf.emit_res(enc::ldst_pair(PairOp::LdpX, Gpr::FP, Gpr::LR, PairAddr::Post(Gpr::SP, 16)))?;
    buf.emit_res(enc::branch_reg(BranchReg::Ret, Gpr::LR))
}

/// `ldp x20, x21, [x19]`: refreshes the cached memory base and size.
fn reload_mem(buf: &mut Arm64Buf) -> CResult {
    buf.emit_res(enc::ldst_pair(
        PairOp::LdpX,
        MEM_BASE,
        MEM_SIZE,
        PairAddr::Offset(VMCTX, i64::from(OFF_MEM_BASE)),
    ))
}

/// Calls the runtime helper at byte offset `off` of the helper table (arguments already set).
fn call_helper(buf: &mut Arm64Buf, off: i32) -> CResult {
    ldst(buf, IntMem::LdrX, SCRATCH0, VMCTX, i64::from(OFF_HELPERS))?;
    ldst(buf, IntMem::LdrX, SCRATCH0, SCRATCH0, i64::from(off))?;
    buf.emit_res(enc::branch_reg(BranchReg::Blr, SCRATCH0))
}

// ---------------------------------------------------------------------------------------------
// Module.

/// Compiles every defined function of `module` plus one export trampoline per type to arm64
/// machine code.
///
/// # Errors
/// [`CompileError`] when a function is too large to encode or the validation summary does not
/// match the module.
pub fn compile_module(
    module: &Module,
    validated: &ValidatedModule,
    _features: ArchFeatures,
) -> Result<CompiledArtifact, CompileError> {
    let mut buf = Arm64Buf::new();
    let mut code = Vec::new();
    let mut func_offsets = Vec::with_capacity(module.funcs.len());
    let mut func_sizes = Vec::with_capacity(module.funcs.len());
    let mut fixups = Vec::new();
    let num_imported = module.num_imported_funcs();
    // An open call graph can reach host callbacks that replace even fixed-size memory.
    let wasm_call_may_change_memory = module.memory_type(0).is_some()
        && (num_imported != 0 || module.bodies.iter().any(|body| {
            body.ops.iter().any(|op| matches!(op, Op::MemoryGrow(_) | Op::CallIndirect { .. }))
        }));
    let mut vs = VStack::new(TargetArch::Arm64, FrameLayout::new(FrameShape::default())?);

    for (i, &type_idx) in module.funcs.iter().enumerate() {
        let func_idx = u32::try_from(num_imported + i).map_err(|_| CompileError::CodeTooLarge { func: None })?;
        let func = Some(func_idx);
        buf.set_func(func);
        let mismatch = |what: &str| CompileError::Unsupported {
            func,
            message: format!("internal arm64 backend error: missing {what}").into(),
        };
        let vf = validated.funcs.get(i).ok_or_else(|| mismatch("validation summary"))?;
        let body = module.bodies.get(i).ok_or_else(|| mismatch("function body"))?;
        let ty = module.types.get(type_idx as usize).ok_or_else(|| mismatch("function type"))?;
        FuncCompiler::run(module, &mut buf, &mut vs, ty, vf, &body.ops, wasm_call_may_change_memory).map_err(|error| match error {
            CompileError::Unsupported { func: None, message } => CompileError::Unsupported { func, message },
            error => error,
        })?;
        buf.rotate_compare_tests();
        let code_len = buf.pos_bytes();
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
        arch: TargetArch::Arm64,
    })
}

/// The export trampoline of `ty` (see the module docs for the contract).
fn emit_trampoline(buf: &mut Arm64Buf, ty: &FuncType) -> CResult {
    let (locs, n_stack) = arg_locs(&ty.params);
    let rets = ret_locs(&ty.results);
    let ret_buf = rets.is_none();
    let slot_count = raw_words(&ty.params).max(raw_words(&ty.results));
    let ret_words = if ret_buf { raw_words(&ty.results) as u64 } else { 0 };
    let out_base = 8 * u64::from(n_stack);
    let frame = (8 + out_base + 8 * ret_words).next_multiple_of(16);
    let args = x(9);

    prologue_enter(buf)?;
    add_const(buf, Gpr::SP, Gpr::SP, -(frame as i64))?;
    buf.emit_res(enc::mov(Width::X, args, x(1)))?;
    ldst(buf, IntMem::StrX, args, Gpr::FP, -8)?;
    for ((&loc, &pty), off) in locs.iter().zip(ty.params.iter()).zip(word_offsets(&ty.params)) {
        let int_load = if width(pty) == Width::W { IntMem::LdrW } else { IntMem::LdrX };
        match loc {
            ArgLoc::Gpr(n) => ldst(buf, int_load, x(n), args, off)?,
            ArgLoc::Fpr(n) if pty == ValType::V128 => ldst_q(buf, FpMem::Ldr, d(n), args, off)?,
            ArgLoc::Fpr(n) => ldst_fp(buf, FpMem::Ldr, d(n), args, off, pty == ValType::F32)?,
            ArgLoc::Stack(k) if pty == ValType::V128 => {
                ldst_q(buf, FpMem::Ldr, FP_SCRATCH0, args, off)?;
                ldst_q(buf, FpMem::Str, FP_SCRATCH0, Gpr::SP, 8 * i64::from(k))?;
            }
            ArgLoc::Stack(k) => {
                ldst(buf, int_load, SCRATCH0, args, off)?;
                ldst(buf, IntMem::StrX, SCRATCH0, Gpr::SP, 8 * i64::from(k))?;
            }
        }
    }
    if ret_buf {
        add_const(buf, RET_BUF, Gpr::SP, out_base as i64)?;
    }
    ldst(buf, IntMem::LdrX, SCRATCH0, args, 8 * slot_count as i64)?;
    buf.emit_res(enc::branch_reg(BranchReg::Blr, SCRATCH0))?;
    ldst(buf, IntMem::LdrX, args, Gpr::FP, -8)?;
    match rets {
        Some(locs) => {
            for ((&loc, &rty), off) in locs.iter().zip(ty.results.iter()).zip(word_offsets(&ty.results)) {
                match loc {
                    ArgLoc::Gpr(n) => {
                        if rty == ValType::I32 {
                            buf.emit_res(enc::mov(Width::W, x(n), x(n)))?;
                        }
                        ldst(buf, IntMem::StrX, x(n), args, off)?;
                    }
                    ArgLoc::Fpr(n) if rty == ValType::F32 => {
                        buf.emit_res(enc::fmov_s_to_gpr(SCRATCH0, d(n)))?;
                        ldst(buf, IntMem::StrX, SCRATCH0, args, off)?;
                    }
                    ArgLoc::Fpr(n) => ldst_fpr(buf, FpMem::Str, rty, d(n), args, off)?,
                    ArgLoc::Stack(_) => unreachable!("results never travel as stack arguments"),
                }
            }
        }
        None => {
            for i in 0..ret_words as i64 {
                ldst(buf, IntMem::LdrX, SCRATCH0, Gpr::SP, out_base as i64 + 8 * i)?;
                ldst(buf, IntMem::StrX, SCRATCH0, args, 8 * i)?;
            }
        }
    }
    epilogue(buf)
}

// ---------------------------------------------------------------------------------------------
// Functions.

/// How a call reaches its callee.
#[derive(Clone, Copy, Debug)]
enum CallTarget {
    /// Defined function (index into [`Module::funcs`]).
    Defined(u32),
    /// Imported function (index into the imported functions).
    Import(u32),
    /// `call_indirect` through a table.
    Indirect { type_idx: u32, table_idx: u32 },
}

/// One argument of a runtime helper call after the `VmCtx`.
#[derive(Clone, Copy, Debug)]
enum HArg {
    Imm(u64),
    /// Popped operand `i` (0 = deepest of the popped ones).
    Op(usize),
}

/// Binary integer operations with a shared lowering.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IntBin {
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

/// What a load produces.
#[derive(Clone, Copy, Debug)]
enum LoadKind {
    Int(IntMem, ValType),
    F32,
    F64,
}

/// What a store writes.
#[derive(Clone, Copy, Debug)]
enum StoreKind {
    Int(IntMem),
    F32,
    F64,
}

/// Outgoing-call frame requirements found by pre-scanning a body.
#[derive(Clone, Copy, Debug, Default)]
struct CallNeeds {
    stack_args: u32,
    buf_words: u32,
    save_vmctx: bool,
}

fn scan_calls(module: &Module, ops: &[Op]) -> CResult<CallNeeds> {
    let num_imported = module.num_imported_funcs();
    let mut needs = CallNeeds::default();
    let mut consider = |ty: &FuncType, foreign: bool| {
        let (params, results) = (raw_words(&ty.params) as u32, raw_words(&ty.results) as u32);
        needs.stack_args = needs.stack_args.max(arg_locs(&ty.params).1);
        if !fits_in_regs(&ty.results) {
            needs.buf_words = needs.buf_words.max(results);
        }
        if foreign {
            needs.buf_words = needs.buf_words.max(params.max(results));
            needs.save_vmctx = true;
        }
    };
    let missing = || CompileError::Unsupported {
        func: None,
        message: "internal arm64 backend error: call to an unknown function or type".into(),
    };
    for op in ops {
        match op {
            Op::Call(f) => consider(module.func_type(*f).ok_or_else(missing)?, (*f as usize) < num_imported),
            Op::CallIndirect { type_idx, .. } => {
                consider(module.types.get(*type_idx as usize).ok_or_else(missing)?, true);
            }
            _ => {}
        }
    }
    Ok(needs)
}

/// An immediate shift deferred until its consumer can fold it into a shifted-register
/// instruction (or materialise it on demand).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct DeferredShift {
    slot_idx: usize,
    width: Width,
    shift: Shift,
    amount: u32,
    src_reg: Gpr,
    /// Temporary GPR owned by this deferred shift (to release when consumed), or `None` when
    /// `src_reg` is a pinned local register.
    own_gpr: Option<u8>,
    /// If `src_reg` came from a pinned local, its index (so a write to that local forces
    /// materialisation).
    pinned_local: Option<u32>,
}

struct FuncCompiler<'a, 'b> {
    module: &'a Module,
    buf: &'b mut Arm64Buf,
    vs: &'b mut VStack,
    layout: FrameLayout,
    locals: LocalPlan,
    results: &'a [ValType],
    local_types: &'a [ValType],
    ops: &'a [Op],
    pc: usize,
    num_imported: u32,
    traps: Vec<(TrapCode, Label)>,
    moves: Vec<Move>,
    dead_depth: u32,
    /// `fp`-relative slot saving `x19` around cross-instance calls.
    save_slot: i32,
    deferred_shift: Option<DeferredShift>,
    /// Read-only incoming parameter homes in a leaf that needs no native frame.
    leaf_params: Option<Vec<ArgLoc>>,
    wasm_call_may_change_memory: bool,
}

impl<'a, 'b> FuncCompiler<'a, 'b> {
    fn run(
        module: &'a Module,
        buf: &'b mut Arm64Buf,
        vs: &'b mut VStack,
        ty: &'a FuncType,
        vf: &'a ValidatedFunc,
        ops: &'a [Op],
        wasm_call_may_change_memory: bool,
    ) -> CResult {
        let needs = scan_calls(module, ops)?;
        let has_ret_buf = !fits_in_regs(&ty.results);
        let buf_words = needs.buf_words + u32::from(needs.save_vmctx);
        let leaf_params = if !vf.has_calls
            && needs.stack_args == 0
            && buf_words == 0
            && !has_ret_buf
            && vf.total_locals as usize == ty.params.len()
            && (vf.max_stack_depth == 0 || !ops.iter().any(|op| matches!(op,
                Op::LocalSet(_) | Op::LocalTee(_) | Op::Block(_) | Op::Loop(_) | Op::If(_)
                | Op::Br(_) | Op::BrIf(_) | Op::BrTable { .. } | Op::Return
            )))
        {
            let (params, stack_args) = arg_locs(&ty.params);
            let floats = fpr_count(&ty.params);
            let gprs = ty.params.len() - floats;
            // Without control-flow spills, each stack value owns at most one register.
            // Leave room for the emitter's transient destinations as well.
            let needed = vf.max_stack_depth as usize + 2;
            (stack_args == 0 && gprs + needed <= 16 && floats + needed <= 22).then_some(params)
        } else {
            None
        };
        let locals = if leaf_params.is_some() {
            LocalPlan::default()
        } else {
            LocalPlan::build(TargetArch::Arm64, &vf.local_types, ops)
        };
        let layout = FrameLayout::new(FrameShape {
            num_locals: vf.total_locals,
            max_stack_depth: vf.max_stack_depth,
            has_ret_buf,
            max_out_stack_args: needs.stack_args,
            max_out_ret_buf: buf_words,
            saved_area_bytes: locals.saved_area_bytes(),
            wide: vf.uses_v128,
        })?;
        vs.reset(layout);
        let save_slot = layout.out_ret_buf_offset() + 8 * needs.buf_words as i32;
        let mut fc = FuncCompiler {
            module,
            buf,
            vs,
            layout,
            locals,
            results: &ty.results,
            local_types: &vf.local_types,
            ops,
            pc: 0,
            num_imported: module.num_imported_funcs() as u32,
            traps: Vec::new(),
            moves: Vec::new(),
            dead_depth: 0,
            save_slot,
            deferred_shift: None,
            leaf_params,
            wasm_call_may_change_memory,
        };
        fc.prologue(&ty.params)?;
        while fc.pc < ops.len() {
            if fc.vs.control_depth() == 0 {
                break;
            }
            let op = &ops[fc.pc];
            fc.pc += 1;
            if fc.vs.is_unreachable() {
                match op {
                    Op::Block(_) | Op::Loop(_) | Op::If(_) => {
                        fc.dead_depth += 1;
                        continue;
                    }
                    Op::End if fc.dead_depth > 0 => {
                        fc.dead_depth -= 1;
                        continue;
                    }
                    Op::Else | Op::End if fc.dead_depth == 0 => {}
                    _ => continue,
                }
            }
            fc.op(op)?;
        }
        fc.trap_stubs()
    }

    fn peek_next_op(&self) -> Option<&'a Op> {
        self.ops.get(self.pc)
    }

    fn consume_next_op(&mut self) -> Option<&'a Op> {
        let op = self.ops.get(self.pc)?;
        self.pc += 1;
        Some(op)
    }

    fn internal(&self, message: &str) -> CompileError {
        CompileError::Unsupported {
            func: None,
            message: format!("internal arm64 backend error: {message}").into(),
        }
    }

    fn e(&mut self, word: Result<u32, EmitError>) -> CResult {
        self.buf.emit_res(word)
    }

    fn trap(&mut self, code: TrapCode) -> Label {
        if let Some(&(_, label)) = self.traps.iter().find(|(c, _)| *c == code) {
            return label;
        }
        let label = self.buf.new_label();
        self.traps.push((code, label));
        label
    }

    fn trap_stubs(&mut self) -> CResult {
        // This call never returns, including in frameless leaves: TrapBuf restores the
        // entry SP, FP and LR directly instead of unwinding the current activation.
        for (code, label) in core::mem::take(&mut self.traps) {
            self.buf.bind_label(label);
            self.buf.load_imm64(x(0), u64::from(code.to_u32()))?;
            self.e(enc::move_wide(MoveWide::Movz, Width::W, x(1), 0, 0))?;
            call_helper(self.buf, OFF_HELPER_TRAP)?;
            self.buf.emit(enc::brk(0));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Prologue.

    fn prologue(&mut self, params: &'a [ValType]) -> CResult {
        if let Some(locs) = &self.leaf_params {
            let regs = self.vs.regs_mut();
            for &loc in locs {
                let taken = match loc {
                    ArgLoc::Gpr(r) => regs.take_specific_gpr(r, None),
                    ArgLoc::Fpr(r) => regs.take_specific_fpr(r, None),
                    ArgLoc::Stack(_) => false,
                };
                debug_assert!(taken);
            }
        } else {
            self.prologue_frame(params)?;
        }
        let start_label = self.buf.new_label();
        let end_label = self.buf.new_label();
        self.vs.push_control(ControlFrame {
            kind: CtrlKind::Function,
            stack_height: 0,
            params: Box::new([]),
            results: self.results.into(),
            start_label,
            end_label,
            else_label: None,
            unreachable: false,
        });
        Ok(())
    }

    fn prologue_frame(&mut self, params: &[ValType]) -> CResult {
        prologue_enter(self.buf)?;
        ldst(self.buf, IntMem::LdrX, SCRATCH0, VMCTX, i64::from(OFF_STACK_LIMIT))?;
        let frame = u64::from(self.layout.total_frame_size());
        if let Ok(word) = enc::add_imm_any(AddSub::Sub, Width::X, SCRATCH1, Gpr::SP, frame) {
            self.buf.emit(word);
        } else {
            self.buf.load_imm64(SCRATCH1, frame)?;
            self.e(enc::add_extended(AddSub::Sub, Width::X, SCRATCH1, Gpr::SP, SCRATCH1, Extend::Uxtx, 0))?;
        }
        self.e(enc::cmp(Width::X, SCRATCH1, SCRATCH0, Shift::Lsl, 0))?;
        let overflow = self.trap(TrapCode::StackOverflow);
        self.buf.b_cond(Cond::Lo, overflow)?;
        self.e(enc::add_imm(AddSub::Add, Width::X, Gpr::SP, SCRATCH1, 0, false))?;
        self.preserve_locals(false)?;
        if self.layout.has_ret_buf() {
            let off = self.layout.ret_buf_slot_offset();
            ldst(self.buf, IntMem::StrX, RET_BUF, Gpr::FP, off.into())?;
        }
        let (locs, _) = arg_locs(params);
        for (i, loc) in locs.iter().enumerate() {
            let idx = i as u32;
            match self.locals.home(&self.layout, idx) {
                LocalHome::Gpr(dst) => match *loc {
                    ArgLoc::Gpr(n) => {
                        let w = if params[i] == ValType::I32 { Width::W } else { Width::X };
                        self.e(enc::mov(w, x(dst), x(n)))?;
                    }
                    ArgLoc::Fpr(_) => return Err(self.internal("float parameter pinned to GPR")),
                    ArgLoc::Stack(k) => {
                        let op = if params[i] == ValType::I32 { IntMem::LdrW } else { IntMem::LdrX };
                        ldst(self.buf, op, x(dst), Gpr::FP, FrameLayout::in_stack_arg_offset(k).into())?;
                    }
                },
                LocalHome::Fpr(dst) => match *loc {
                    ArgLoc::Fpr(n) => copy_fpr(self.buf, params[i], d(dst), d(n)),
                    ArgLoc::Gpr(_) => return Err(self.internal("integer parameter pinned to FPR")),
                    ArgLoc::Stack(k) => {
                        let off = FrameLayout::in_stack_arg_offset(k).into();
                        ldst_fpr(self.buf, FpMem::Ldr, params[i], d(dst), Gpr::FP, off)?;
                    }
                },
                LocalHome::Stack(off) => match *loc {
                    ArgLoc::Gpr(n) => ldst(self.buf, IntMem::StrX, x(n), Gpr::FP, off.into())?,
                    ArgLoc::Fpr(n) => ldst_fpr(self.buf, FpMem::Str, params[i], d(n), Gpr::FP, off.into())?,
                    ArgLoc::Stack(k) => {
                        let src = ValLoc::Stack(FrameLayout::in_stack_arg_offset(k));
                        self.store_to(params[i], src, Gpr::FP, off.into())?;
                    }
                },
            }
        }
        for i in params.len() as u32..self.layout.num_locals() {
            match self.locals.home(&self.layout, i) {
                LocalHome::Gpr(dst) => {
                    self.e(enc::mov(Width::X, x(dst), Gpr::ZR))?;
                }
                LocalHome::Fpr(dst) => self.e(enc::movi(d(dst), 0))?,
                LocalHome::Stack(off) => {
                    let off = i64::from(off);
                    ldst(self.buf, IntMem::StrX, Gpr::ZR, Gpr::FP, off)?;
                    if self.local_types[i as usize] == ValType::V128 {
                        ldst(self.buf, IntMem::StrX, Gpr::ZR, Gpr::FP, off + 8)?;
                    }
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Value movement.

    fn epilogue_restore(&mut self) -> CResult {
        if self.leaf_params.is_some() {
            return self.e(enc::branch_reg(BranchReg::Ret, Gpr::LR));
        }
        self.preserve_locals(true)?;
        epilogue(self.buf)
    }

    /// Save or restore both register banks in adjacent 8-byte slots, separately paired.
    fn preserve_locals(&mut self, restore: bool) -> CResult {
        let (int, pair, fp) = if restore {
            (IntMem::LdrX, PairOp::LdpX, FpMem::Ldr)
        } else {
            (IntMem::StrX, PairOp::StpX, FpMem::Str)
        };
        let gprs = self.locals.saved_gprs();
        for (k, regs) in gprs.chunks(2).enumerate() {
            let k = (k * 2) as u32;
            if let [hi, lo] = *regs {
                let addr = PairAddr::Offset(Gpr::FP, FrameLayout::saved_reg_offset(k + 1).into());
                self.buf.emit_res(enc::ldst_pair(pair, x(lo), x(hi), addr))?;
            } else {
                ldst(self.buf, int, x(regs[0]), Gpr::FP, FrameLayout::saved_reg_offset(k).into())?;
            }
        }
        for (k, regs) in self.locals.saved_fprs().chunks(2).enumerate() {
            let k = (gprs.len() + k * 2) as u32;
            if let [hi, lo] = *regs {
                let addr = PairAddr::Offset(Gpr::FP, FrameLayout::saved_reg_offset(k + 1).into());
                self.buf.emit_res(enc::ldst_pair_fp(fp, d(lo), d(hi), addr))?;
            } else {
                ldst_fp(self.buf, fp, d(regs[0]), Gpr::FP, FrameLayout::saved_reg_offset(k).into(), false)?;
            }
        }
        Ok(())
    }

    fn local_home(&self, idx: u32) -> LocalHome {
        if let Some(locs) = &self.leaf_params {
            return match locs[idx as usize] {
                ArgLoc::Gpr(r) => LocalHome::Gpr(r),
                ArgLoc::Fpr(r) => LocalHome::Fpr(r),
                ArgLoc::Stack(_) => unreachable!("frameless stack parameter"),
            };
        }
        self.locals.home(&self.layout, idx)
    }

    /// Materialises any pending deferred shift into an allocatable GPR and updates its
    /// virtual stack slot.
    fn materialize_deferred_shift(&mut self) -> CResult {
        let Some(ds) = self.deferred_shift.take() else {
            return Ok(());
        };
        if ds.slot_idx >= self.vs.len() {
            if let Some(r) = ds.own_gpr {
                self.release_gpr(r);
            }
            return Ok(());
        }
        let dst = if let Some(r) = ds.own_gpr {
            r
        } else {
            self.alloc_gpr()?
        };
        if ds.amount == 0 {
            if x(dst) != ds.src_reg {
                self.e(enc::mov(ds.width, x(dst), ds.src_reg))?;
            }
        } else {
            self.e(enc::shift_imm(ds.shift, ds.width, x(dst), ds.src_reg, ds.amount))?;
        }
        self.vs.set_loc(ds.slot_idx, ValLoc::Gpr(dst));
        Ok(())
    }

    /// Consume a pending shift in either operand when its encoding permits the swap.
    fn take_shift_operand(&mut self, w: Width, allow_lhs: bool, allow_ror: bool) -> CResult<Option<(DeferredShift, StackSlot, bool)>> {
        let Some(ds) = self.deferred_shift else {
            return Ok(None);
        };
        let top = ds.slot_idx + 1 == self.vs.len();
        let lhs = ds.slot_idx + 2 == self.vs.len();
        if ds.width != w || (!allow_ror && ds.shift == Shift::Ror) || !(top || (lhs && allow_lhs)) {
            return Ok(None);
        }
        self.deferred_shift = None;
        if top {
            self.vs.pop();
        }
        let other = self.pop()?;
        if lhs {
            self.vs.pop();
        }
        Ok(Some((ds, other, lhs)))
    }

    /// Drops any deferred shift without emitting code (used when entering unreachable code or
    /// truncating dead operands), releasing any temporary register it owns.
    fn discard_deferred_shift(&mut self) {
        if let Some(ds) = self.deferred_shift.take()
            && let Some(r) = ds.own_gpr
        {
            self.release_gpr(r);
        }
    }

    /// Takes a pending shift that occupies the top stack slot, without emitting code:
    /// `drop` discards the slot, so the caller releases any temporary register it owns.
    fn take_top_deferred_shift(&mut self) -> Option<DeferredShift> {
        let ds = self.deferred_shift?;
        if ds.slot_idx + 1 != self.vs.len() {
            return None;
        }
        self.deferred_shift = None;
        Some(ds)
    }

    fn set_unreachable(&mut self) {
        self.discard_deferred_shift();
        self.vs.set_unreachable();
    }

    /// Materialises every lazy reference to `local_idx` (and any deferred shift reading it)
    /// before `local_idx` is overwritten.
    fn detach_local(&mut self, local_idx: u32) -> CResult {
        if self
            .deferred_shift
            .is_some_and(|ds| ds.pinned_local == Some(local_idx))
        {
            self.materialize_deferred_shift()?;
        }
        let mut moves = core::mem::take(&mut self.moves);
        self.vs.spill_local_refs(local_idx, &mut moves);
        let res = self.flush_moves(&mut moves);
        self.moves = moves;
        res
    }

    fn load_gpr(&mut self, loc: ValLoc, ty: ValType, rd: Gpr) -> CResult {
        let w = if ty == ValType::I32 { Width::W } else { Width::X };
        match loc {
            ValLoc::Gpr(r) => {
                if x(r) != rd {
                    self.e(enc::mov(w, rd, x(r)))?;
                }
                Ok(())
            }
            ValLoc::Local(idx) => match self.local_home(idx) {
                LocalHome::Gpr(r) => {
                    if x(r) != rd {
                        self.e(enc::mov(w, rd, x(r)))?;
                    }
                    Ok(())
                }
                LocalHome::Fpr(_) => Err(self.internal("float pinned local used as an integer")),
                LocalHome::Stack(off) => {
                    let op = if ty == ValType::I32 { IntMem::LdrW } else { IntMem::LdrX };
                    ldst(self.buf, op, rd, Gpr::FP, off.into())
                }
            },
            ValLoc::Stack(off) => {
                let op = if ty == ValType::I32 { IntMem::LdrW } else { IntMem::LdrX };
                ldst(self.buf, op, rd, Gpr::FP, off.into())
            }
            ValLoc::Fpr(_) => Err(self.internal("float register used as an integer")),
            ValLoc::ConstI32(_) | ValLoc::ConstI64(_) | ValLoc::ConstF32(_) | ValLoc::ConstF64(_) => {
                let bits = loc.const_bits().unwrap_or(0);
                self.buf.load_imm64(rd, bits)
            }
        }
    }

    fn load_fpr(&mut self, loc: ValLoc, rd: Fpr) -> CResult {
        match loc {
            ValLoc::Fpr(r) => {
                if d(r) != rd {
                    self.buf.emit(enc::fp1(Fp1::Fmov, rd, d(r)));
                }
                Ok(())
            }
            ValLoc::Local(idx) => match self.local_home(idx) {
                LocalHome::Fpr(r) => self.load_fpr(ValLoc::Fpr(r), rd),
                LocalHome::Stack(off) => ldst_fp(self.buf, FpMem::Ldr, rd, Gpr::FP, off.into(), false),
                LocalHome::Gpr(_) => Err(self.internal("integer pinned local used as a float")),
            },
            ValLoc::Stack(off) => ldst_fp(self.buf, FpMem::Ldr, rd, Gpr::FP, off.into(), false),
            ValLoc::ConstF32(bits) => self.buf.load_f32_const(rd, bits),
            ValLoc::ConstF64(bits) => self.buf.load_f64_const(rd, bits),
            ValLoc::ConstI32(_) | ValLoc::ConstI64(_) => {
                let bits = loc.const_bits().unwrap_or(0);
                self.buf.load_f64_const(rd, bits)
            }
            ValLoc::Gpr(_) => Err(self.internal("integer register used as a float")),
        }
    }

    /// Loads the `v128` at `loc` into the whole `q` register `rd`.
    fn load_v128(&mut self, loc: ValLoc, rd: Fpr) -> CResult {
        match loc {
            ValLoc::Fpr(r) => {
                copy_fpr(self.buf, ValType::V128, rd, d(r));
                Ok(())
            }
            ValLoc::Local(idx) => match self.local_home(idx) {
                LocalHome::Fpr(r) => self.load_v128(ValLoc::Fpr(r), rd),
                LocalHome::Stack(off) => ldst_q(self.buf, FpMem::Ldr, rd, Gpr::FP, off.into()),
                LocalHome::Gpr(_) => Err(self.internal("integer pinned local used as a v128")),
            },
            ValLoc::Stack(off) => ldst_q(self.buf, FpMem::Ldr, rd, Gpr::FP, off.into()),
            _ => Err(self.internal("v128 operand in a GPR or a scalar constant")),
        }
    }

    /// Loads the FP/SIMD-class value of type `ty` at `loc` into `rd`.
    fn load_fp(&mut self, ty: ValType, loc: ValLoc, rd: Fpr) -> CResult {
        if ty == ValType::V128 {
            self.load_v128(loc, rd)
        } else {
            self.load_fpr(loc, rd)
        }
    }

    /// Stores the raw value of type `ty` at `loc` to `[base + off]`: 16 bytes for a `v128`,
    /// else 8 (`base` is not `x16`/`x17`).
    fn store_to(&mut self, ty: ValType, loc: ValLoc, base: Gpr, off: i64) -> CResult {
        if ty == ValType::V128 {
            let (reg, _) = self.read_fpr(StackSlot { ty, loc }, FP_SCRATCH1)?;
            return ldst_q(self.buf, FpMem::Str, reg, base, off);
        }
        match loc {
            ValLoc::Gpr(r) => ldst(self.buf, IntMem::StrX, x(r), base, off),
            ValLoc::Fpr(r) => ldst_fp(self.buf, FpMem::Str, d(r), base, off, false),
            ValLoc::Local(idx) => match self.local_home(idx) {
                LocalHome::Gpr(r) => ldst(self.buf, IntMem::StrX, x(r), base, off),
                LocalHome::Fpr(r) => ldst_fp(self.buf, FpMem::Str, d(r), base, off, false),
                LocalHome::Stack(src) => {
                    ldst(self.buf, IntMem::LdrX, SCRATCH0, Gpr::FP, src.into())?;
                    ldst(self.buf, IntMem::StrX, SCRATCH0, base, off)
                }
            },
            ValLoc::Stack(src) => {
                ldst(self.buf, IntMem::LdrX, SCRATCH0, Gpr::FP, src.into())?;
                ldst(self.buf, IntMem::StrX, SCRATCH0, base, off)
            }
            ValLoc::ConstI32(_) | ValLoc::ConstI64(_) | ValLoc::ConstF32(_) | ValLoc::ConstF64(_) => {
                let bits = loc.const_bits().unwrap_or(0);
                if bits == 0 {
                    ldst(self.buf, IntMem::StrX, Gpr::ZR, base, off)
                } else {
                    self.buf.load_imm64(SCRATCH0, bits)?;
                    ldst(self.buf, IntMem::StrX, SCRATCH0, base, off)
                }
            }
        }
    }

    fn move_loc(&mut self, ty: ValType, from: ValLoc, to: ValLoc) -> CResult {
        match to {
            ValLoc::Gpr(r) => self.load_gpr(from, ty, x(r)),
            ValLoc::Fpr(r) => self.load_fp(ty, from, d(r)),
            ValLoc::Stack(off) => self.store_to(ty, from, Gpr::FP, off.into()),
            _ => Err(self.internal("move to a constant")),
        }
    }

    fn opt_move(&mut self, mv: Option<Move>) -> CResult {
        match mv {
            Some(mv) => self.move_loc(mv.ty, mv.from, mv.to),
            None => Ok(()),
        }
    }

    fn flush_moves(&mut self, moves: &mut Vec<Move>) -> CResult {
        for mv in moves.iter() {
            self.move_loc(mv.ty, mv.from, mv.to)?;
        }
        moves.clear();
        Ok(())
    }

    fn spill_range(&mut self, range: core::ops::Range<usize>) -> CResult {
        if self.deferred_shift.is_some_and(|ds| range.contains(&ds.slot_idx)) {
            self.materialize_deferred_shift()?;
        }
        let mut moves = core::mem::take(&mut self.moves);
        self.vs.spill_range(range, &mut moves);
        let res = self.flush_moves(&mut moves);
        self.moves = moves;
        res
    }

    /// Caller locals' homes survive every call. Only allocatable registers need saving.
    fn spill_call_live(&mut self, base: usize) -> CResult {
        self.materialize_deferred_shift()?;
        for i in 0..base {
            if self.vs.slot(i).loc.is_reg() {
                let mv = self.vs.spill_slot(i);
                self.opt_move(mv)?;
            }
        }
        Ok(())
    }

    /// Emits the moves bringing the top operands to the merge locations of `frame`.
    fn branch_moves(&mut self, height: usize, types: &[ValType]) -> CResult {
        self.materialize_deferred_shift()?;
        let mut moves = core::mem::take(&mut self.moves);
        self.vs.merge_moves(height, types, &mut moves);
        let res = self.flush_moves(&mut moves);
        self.moves = moves;
        res
    }

    fn pop(&mut self) -> CResult<StackSlot> {
        if self
            .deferred_shift
            .is_some_and(|ds| ds.slot_idx + 1 == self.vs.len())
        {
            self.materialize_deferred_shift()?;
        }
        self.vs.pop().ok_or_else(|| self.internal("operand stack underflow"))
    }

    fn alloc_gpr(&mut self) -> CResult<u8> {
        let (reg, spill) = self.vs.alloc_gpr(None);
        self.opt_move(spill)?;
        Ok(reg)
    }

    fn alloc_fpr(&mut self) -> CResult<u8> {
        let (reg, spill) = self.vs.alloc_fpr(None);
        self.opt_move(spill)?;
        Ok(reg)
    }

    /// A temporary GPR holding the popped `slot`.
    fn into_gpr(&mut self, slot: StackSlot) -> CResult<u8> {
        if let ValLoc::Gpr(r) = slot.loc {
            return Ok(r);
        }
        let reg = self.alloc_gpr()?;
        self.load_gpr(slot.loc, slot.ty, x(reg))?;
        Ok(reg)
    }

    /// A temporary FPR holding the popped `slot`.
    fn into_fpr(&mut self, slot: StackSlot) -> CResult<u8> {
        if let ValLoc::Fpr(r) = slot.loc {
            return Ok(r);
        }
        let reg = self.alloc_fpr()?;
        self.load_fp(slot.ty, slot.loc, d(reg))?;
        Ok(reg)
    }

    fn pop_gpr(&mut self) -> CResult<u8> {
        let slot = self.pop()?;
        self.into_gpr(slot)
    }

    fn resident_gpr(&self, loc: ValLoc) -> Option<Gpr> {
        match loc {
            ValLoc::Gpr(r) => Some(x(r)),
            ValLoc::Local(i) => match self.local_home(i) {
                LocalHome::Gpr(r) => Some(x(r)),
                _ => None,
            },
            _ => None,
        }
    }

    /// A read-only GPR holding `slot`: its own register (temporary or pinned local), or
    /// `scratch` holding it (never allocates).
    fn read_gpr(&mut self, slot: StackSlot, scratch: Gpr) -> CResult<(Gpr, Option<u8>)> {
        if let Some(reg) = self.resident_gpr(slot.loc) {
            return Ok((reg, slot.loc.gpr()));
        }
        self.load_gpr(slot.loc, slot.ty, scratch)?;
        Ok((scratch, None))
    }

    /// Read a float without copying a pinned local to an allocatable register.
    fn read_fpr(&mut self, slot: StackSlot, scratch: Fpr) -> CResult<(Fpr, Option<u8>)> {
        if let ValLoc::Fpr(r) = slot.loc {
            return Ok((d(r), Some(r)));
        }
        if let ValLoc::Local(idx) = slot.loc
            && let LocalHome::Fpr(r) = self.local_home(idx)
        {
            return Ok((d(r), None));
        }
        self.load_fp(slot.ty, slot.loc, scratch)?;
        Ok((scratch, None))
    }

    fn float_dest(&mut self, reuse: Option<u8>) -> CResult<(Fpr, Option<ValLoc>)> {
        if let Some((dst, out)) = self.take_pinned_dest(true) {
            return Ok((d(dst), out));
        }
        if self.leaf_params.is_some() && let [ty] = self.results && ty.is_float()
            && self.vs.control_depth() == 1 && matches!(self.peek_next_op(), Some(Op::End))
        {
            // At the final result an incoming parameter register can be overwritten.
            self.vs.regs_mut().take_specific_fpr(0, None);
            return Ok((d(0), Some(ValLoc::Fpr(0))));
        }
        let dst = match reuse {
            Some(reg) => reg,
            None => self.alloc_fpr()?,
        };
        Ok((d(dst), Some(ValLoc::Fpr(dst))))
    }

    fn finish_float(&mut self, single: bool, dst: Option<ValLoc>, a: Option<u8>, b: Option<u8>) {
        for reg in [a, b].into_iter().flatten() {
            if dst != Some(ValLoc::Fpr(reg)) {
                self.release_fpr(reg);
            }
        }
        if let Some(loc) = dst {
            self.vs.push(if single { ValType::F32 } else { ValType::F64 }, loc);
        }
    }

    /// The register of a right-hand operand: its own register (temporary or pinned local), or
    /// `x16` holding it.
    fn rhs_reg(&mut self, slot: StackSlot) -> CResult<(Gpr, Option<u8>)> {
        self.read_gpr(slot, SCRATCH0)
    }

    /// Consume a pinned set/tee unless it would overwrite an older operand's value.
    /// A tee leaves a lazy alias, not a second owner of the pinned register.
    fn take_pinned_dest(&mut self, float: bool) -> Option<(u8, Option<ValLoc>)> {
        let (idx, tee) = match *self.peek_next_op()? {
            Op::LocalSet(idx) => (idx, false),
            Op::LocalTee(idx) => (idx, true),
            _ => return None,
        };
        let dst = if float { self.locals.pinned_fpr(idx)? } else { self.locals.pinned_gpr(idx)? };
        if self.vs.slots().iter().any(|s| s.loc == ValLoc::Local(idx))
            || self.deferred_shift.is_some_and(|ds| ds.pinned_local == Some(idx))
        {
            return None;
        }
        self.consume_next_op();
        Some((dst, tee.then_some(ValLoc::Local(idx))))
    }

    fn release_gpr(&mut self, reg: u8) {
        self.vs.release_loc(ValLoc::Gpr(reg));
    }

    fn release_fpr(&mut self, reg: u8) {
        self.vs.release_loc(ValLoc::Fpr(reg));
    }

    /// Pushes a value at `loc`, taking `loc`'s register first when it is free.
    fn push_at(&mut self, ty: ValType, loc: ValLoc) -> CResult {
        let taken = match loc {
            ValLoc::Gpr(r) => self.vs.regs_mut().take_specific_gpr(r, None),
            ValLoc::Fpr(r) => self.vs.regs_mut().take_specific_fpr(r, None),
            _ => true,
        };
        if !taken {
            return Err(self.internal("merge register is not free"));
        }
        self.vs.push(ty, loc);
        Ok(())
    }

    /// Moves operands `height..height + types.len()` to their merge locations, updating the
    /// stack. The prefix below `height` must already be reconciled.
    fn place_at_merge(&mut self, height: usize, types: &[ValType]) -> CResult {
        self.materialize_deferred_shift()?;
        let arity = types.len();
        for (i, &ty) in types.iter().enumerate() {
            let idx = height + i;
            let from = self.vs.slot(idx).loc;
            let to = self.vs.merge_loc(height, arity, i, ty);
            if from == to {
                continue;
            }
            let taken = match to {
                ValLoc::Gpr(r) => self.vs.regs_mut().take_specific_gpr(r, None),
                ValLoc::Fpr(r) => self.vs.regs_mut().take_specific_fpr(r, None),
                _ => true,
            };
            if !taken {
                return Err(self.internal("merge register is not free"));
            }
            self.move_loc(ty, from, to)?;
            self.vs.set_loc(idx, to);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Returns.

    /// Puts the top `results.len()` operands where the caller expects them (no stack change).
    fn emit_return_values(&mut self) -> CResult {
        self.materialize_deferred_shift()?;
        let n = self.results.len();
        let base = self.vs.len() - n;
        if let [ty] = self.results {
            let loc = self.vs.slot(base).loc;
            return if ty.in_fpr() {
                self.load_fp(*ty, loc, d(0))
            } else {
                self.load_gpr(loc, *ty, x(0))
            };
        }
        let slots: Vec<StackSlot> = self.vs.slots()[base..].to_vec();
        if let Some(locs) = ret_locs(self.results) {
            let mut gprs = Vec::new();
            let mut fprs = Vec::new();
            for (loc, mut slot) in locs.iter().zip(slots) {
                // A frameless parameter is also a potential source in the return shuffle.
                if let ValLoc::Local(idx) = slot.loc {
                    slot.loc = match self.local_home(idx) {
                        LocalHome::Gpr(r) => ValLoc::Gpr(r),
                        LocalHome::Fpr(r) => ValLoc::Fpr(r),
                        LocalHome::Stack(off) => ValLoc::Stack(off),
                    };
                }
                match *loc {
                    ArgLoc::Gpr(_) => gprs.push(slot),
                    _ => fprs.push(slot),
                }
            }
            if let [a, b] = gprs[..] {
                if a.loc == ValLoc::Gpr(1) && b.loc == ValLoc::Gpr(0) {
                    self.e(enc::mov(Width::X, SCRATCH0, x(0)))?;
                    self.e(enc::mov(Width::X, x(0), x(1)))?;
                    self.e(enc::mov(Width::X, x(1), SCRATCH0))?;
                } else if b.loc == ValLoc::Gpr(0) {
                    self.load_gpr(b.loc, b.ty, x(1))?;
                    self.load_gpr(a.loc, a.ty, x(0))?;
                } else {
                    self.load_gpr(a.loc, a.ty, x(0))?;
                    self.load_gpr(b.loc, b.ty, x(1))?;
                }
            } else if let [a] = gprs[..] {
                self.load_gpr(a.loc, a.ty, x(0))?;
            }
            if let [a, b] = fprs[..] {
                if a.loc == ValLoc::Fpr(1) && b.loc == ValLoc::Fpr(0) {
                    copy_fpr(self.buf, b.ty, FP_SCRATCH0, d(0));
                    copy_fpr(self.buf, a.ty, d(0), d(1));
                    copy_fpr(self.buf, b.ty, d(1), FP_SCRATCH0);
                } else if b.loc == ValLoc::Fpr(0) {
                    self.load_fp(b.ty, b.loc, d(1))?;
                    self.load_fp(a.ty, a.loc, d(0))?;
                } else {
                    self.load_fp(a.ty, a.loc, d(0))?;
                    self.load_fp(b.ty, b.loc, d(1))?;
                }
            } else if let [a] = fprs[..] {
                self.load_fp(a.ty, a.loc, d(0))?;
            }
        } else {
            let off = self.layout.ret_buf_slot_offset();
            ldst(self.buf, IntMem::LdrX, Gpr::LR, Gpr::FP, off.into())?;
            for (slot, off) in slots.iter().zip(word_offsets(self.results)) {
                self.store_to(slot.ty, slot.loc, Gpr::LR, off)?;
            }
        }
        Ok(())
    }

    fn function_end_label(&self) -> CResult<Label> {
        self.vs
            .frame_at_depth(self.vs.control_depth().saturating_sub(1) as u32)
            .map(|frame| frame.end_label)
            .ok_or_else(|| self.internal("no function frame"))
    }

    /// Emits the transfer to the frame at `depth` (moves plus jump); the stack is unchanged.
    fn emit_branch(&mut self, depth: u32) -> CResult {
        let frame = self.vs.frame_at_depth(depth).ok_or_else(|| self.internal("bad branch depth"))?;
        if frame.kind == CtrlKind::Function {
            let end = frame.end_label;
            self.emit_return_values()?;
            return self.buf.b(end);
        }
        let (height, types, label) = (frame.stack_height, frame.branch_types().to_vec(), frame.branch_label());
        self.branch_moves(height, &types)?;
        self.buf.b(label)
    }

    /// Whether a branch to `depth` needs code beyond a plain jump, and its direct target.
    fn branch_direct(&self, depth: u32) -> CResult<Option<Label>> {
        if self.deferred_shift.is_some() {
            return Ok(None);
        }
        let frame = self.vs.frame_at_depth(depth).ok_or_else(|| self.internal("bad branch depth"))?;
        if frame.kind == CtrlKind::Function && !frame.results.is_empty() {
            return Ok(None);
        }
        if frame.kind == CtrlKind::Function {
            return Ok(Some(frame.end_label));
        }
        let mut moves = Vec::new();
        self.vs.merge_moves(frame.stack_height, frame.branch_types(), &mut moves);
        Ok(moves.is_empty().then_some(frame.branch_label()))
    }

    // -----------------------------------------------------------------------------------------
    // Control flow.

    fn block_types(&self, bt: crate::types::BlockType) -> CResult<(Box<[ValType]>, Box<[ValType]>)> {
        let (params, results) = self
            .module
            .block_signature(bt)
            .ok_or_else(|| self.internal("block type out of range"))?;
        Ok((params.into(), results.into()))
    }

    fn push_frame(&mut self, kind: CtrlKind, height: usize, params: Box<[ValType]>, results: Box<[ValType]>, else_label: Option<Label>) -> Label {
        let start_label = self.buf.new_label();
        let end_label = self.buf.new_label();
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
        start_label
    }

    fn op_block(&mut self, bt: crate::types::BlockType) -> CResult {
        let (params, results) = self.block_types(bt)?;
        let height = self.vs.len() - params.len();
        self.spill_range(0..height)?;
        self.push_frame(CtrlKind::Block, height, params, results, None);
        Ok(())
    }

    fn op_loop(&mut self, bt: crate::types::BlockType) -> CResult {
        let (params, results) = self.block_types(bt)?;
        let height = self.vs.len() - params.len();
        self.spill_range(0..height)?;
        self.place_at_merge(height, &params)?;
        let start = self.push_frame(CtrlKind::Loop, height, params, results, None);
        self.buf.bind_label(start);
        Ok(())
    }

    fn op_if(&mut self, bt: crate::types::BlockType, flags: Option<Cond>) -> CResult {
        let (params, results) = self.block_types(bt)?;
        let mut condition = flags;
        let cond = if condition.is_some() { None } else { Some(self.pop()?) };
        // The sole integer block parameter merges in x0. Preserve the condition in NZCV
        // rather than storing and reloading it when the incoming value also lives in x0.
        if let Some(StackSlot { loc: ValLoc::Gpr(0), .. }) = cond
            && let [ty] = params.as_ref() && !ty.in_fpr()
        {
            self.e(enc::cmp_imm(Width::W, x(0), 0, false))?;
            self.release_gpr(0);
            condition = Some(Cond::Ne);
        }
        let height = self.vs.len() - params.len();
        // Reconciliation uses only flag-preserving instructions.
        self.spill_range(0..height)?;
        self.place_at_merge(height, &params)?;
        let else_label = self.buf.new_label();
        if let Some(cc) = condition {
            self.buf.b_cond(cc.invert(), else_label)?;
        } else {
            let slot = cond.expect("non-fused if pops its condition");
            let (reg, _) = self.read_gpr(slot, SCRATCH0)?;
            self.buf.cbz(false, Width::W, reg, else_label)?;
            self.vs.release_loc(slot.loc);
        }
        self.push_frame(CtrlKind::If, height, params, results, Some(else_label));
        Ok(())
    }

    fn op_else(&mut self) -> CResult {
        let frame = self.vs.current_control().cloned().ok_or_else(|| self.internal("else without if"))?;
        if !frame.unreachable {
            self.branch_moves(frame.stack_height, &frame.results)?;
            self.buf.b(frame.end_label)?;
        }
        let else_label = frame.else_label.ok_or_else(|| self.internal("else without if"))?;
        self.buf.bind_label(else_label);
        self.discard_deferred_shift();
        self.vs.truncate(frame.stack_height);
        if let Some(current) = self.vs.current_control_mut() {
            current.else_label = None;
            current.unreachable = false;
        }
        let arity = frame.params.len();
        for (i, &ty) in frame.params.iter().enumerate() {
            let loc = self.vs.merge_loc(frame.stack_height, arity, i, ty);
            self.push_at(ty, loc)?;
        }
        Ok(())
    }

    fn op_end(&mut self) -> CResult {
        self.materialize_deferred_shift()?;
        let frame = self.vs.current_control().cloned().ok_or_else(|| self.internal("unbalanced end"))?;
        if frame.kind == CtrlKind::Function {
            if !frame.unreachable {
                self.emit_return_values()?;
            }
            self.buf.bind_label(frame.end_label);
            self.epilogue_restore()?;
            self.vs.pop_control();
            return Ok(());
        }
        if !frame.unreachable {
            self.branch_moves(frame.stack_height, &frame.results)?;
        }
        if let Some(else_label) = frame.else_label {
            self.buf.bind_label(else_label);
        }
        self.buf.bind_label(frame.end_label);
        self.vs.pop_control();
        self.vs.truncate(frame.stack_height);
        let arity = frame.results.len();
        for (i, &ty) in frame.results.iter().enumerate() {
            let loc = self.vs.merge_loc(frame.stack_height, arity, i, ty);
            self.push_at(ty, loc)?;
        }
        Ok(())
    }

    fn op_br_if(&mut self, depth: u32) -> CResult {
        let cond = self.pop()?;
        if let Some(bits) = cond.loc.const_bits() {
            if bits as u32 != 0 {
                self.emit_branch(depth)?;
                self.set_unreachable();
            }
            return Ok(());
        }
        let (reg, own) = self.read_gpr(cond, SCRATCH0)?;
        self.emit_branch_on_zero(depth, Width::W, reg, true)?;
        if let Some(r) = own {
            self.release_gpr(r);
        }
        Ok(())
    }

    /// Emits `br_if(depth)` testing `reg` against zero (`nonzero == true` branches when
    /// `reg != 0`, `nonzero == false` branches when `reg == 0`).
    fn emit_branch_on_zero(&mut self, depth: u32, w: Width, reg: Gpr, nonzero: bool) -> CResult {
        if let Some(target) = self.branch_direct(depth)? {
            self.buf.cbz(nonzero, w, reg, target)?;
        } else {
            let skip = self.buf.new_label();
            self.buf.cbz(!nonzero, w, reg, skip)?;
            self.emit_branch(depth)?;
            self.buf.bind_label(skip);
        }
        Ok(())
    }

    /// Emits `br_if(depth)` using current NZCV flags (branches when `cond` holds).
    fn emit_branch_on_cond(&mut self, depth: u32, cond: Cond) -> CResult {
        if let Some(target) = self.branch_direct(depth)? {
            self.buf.b_cond(cond, target)?;
        } else {
            let skip = self.buf.new_label();
            self.buf.b_cond(cond.invert(), skip)?;
            self.emit_branch(depth)?;
            self.buf.bind_label(skip);
        }
        Ok(())
    }

    fn op_br_table(&mut self, targets: &[u32], default: u32) -> CResult {
        let idx = self.pop_gpr()?;
        let n = targets.len() as u64;
        self.buf.load_imm64(SCRATCH1, n)?;
        self.e(enc::cmp(Width::W, x(idx), SCRATCH1, Shift::Lsl, 0))?;
        self.e(enc::cond_select(CondSel::Csel, Width::W, x(idx), x(idx), SCRATCH1, Cond::Lo))?;
        let mut cache: HashMap<u32, Label> = HashMap::new();
        let mut stubs = Vec::new();
        let mut labels = Vec::with_capacity(targets.len() + 1);
        for &depth in targets.iter().chain(core::iter::once(&default)) {
            let label = if let Some(&label) = cache.get(&depth) {
                label
            } else {
                let label = if let Some(direct) = self.branch_direct(depth)? {
                    direct
                } else {
                    let stub = self.buf.new_label();
                    stubs.push((stub, depth));
                    stub
                };
                cache.insert(depth, label);
                label
            };
            labels.push(label);
        }
        self.buf.emit_jump_table(x(idx), &labels)?;
        for (stub, depth) in stubs {
            self.buf.bind_label(stub);
            self.emit_branch(depth)?;
        }
        self.release_gpr(idx);
        self.set_unreachable();
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Calls.

    /// Store stack arguments before register shuffles can overwrite any sources.
    fn load_args(&mut self, base: usize, locs: &[ArgLoc]) -> CResult {
        let (mut gprs, mut fprs) = ([None; 8], [None; 8]);
        for (i, &loc) in locs.iter().enumerate() {
            let slot = self.vs.slot(base + i);
            match loc {
                ArgLoc::Stack(k) => {
                    let off = FrameLayout::out_stack_arg_sp_offset(k);
                    self.store_to(slot.ty, slot.loc, Gpr::SP, off.into())?;
                }
                ArgLoc::Gpr(n) => gprs[n as usize] = Some(slot),
                ArgLoc::Fpr(n) => fprs[n as usize] = Some(slot),
            }
        }
        self.shuffle_args(gprs, false)?;
        self.shuffle_args(fprs, true)
    }

    /// Parallel register moves for one argument bank. Each temporary register belongs to
    /// at most one stack slot, so removing a move releases its single source dependency.
    fn shuffle_args(&mut self, mut args: [Option<StackSlot>; 8], fp: bool) -> CResult {
        let source = |loc: ValLoc| if fp { loc.fpr() } else { loc.gpr() };
        let (mut pending, mut sources) = (0u32, 0u32);
        for (i, arg) in args.iter().enumerate() {
            if let Some(slot) = arg
                && source(slot.loc) != Some(i as u8)
            {
                pending |= 1 << i;
                if let Some(src) = source(slot.loc) {
                    sources |= 1 << src;
                }
            }
        }
        while pending != 0 {
            let ready = pending & !sources;
            if ready == 0 {
                let saved = pending.trailing_zeros() as u8;
                let scratch = if fp {
                    // The saved register's value can be a v128: copy all 128 bits.
                    self.buf.emit(enc::mov_16b(FP_SCRATCH0, d(saved)));
                    ValLoc::Fpr(30)
                } else {
                    self.e(enc::mov(Width::X, SCRATCH0, x(saved)))?;
                    ValLoc::Gpr(16)
                };
                for (i, arg) in args.iter_mut().enumerate() {
                    if pending & (1 << i) != 0
                        && let Some(slot) = arg
                        && source(slot.loc) == Some(saved)
                    {
                        slot.loc = scratch;
                        break;
                    }
                }
                sources &= !(1 << saved);
                continue;
            }
            let reg = ready.trailing_zeros() as u8;
            let slot = args[reg as usize].expect("pending call argument");
            if fp {
                self.load_fp(slot.ty, slot.loc, d(reg))?;
            } else {
                self.load_gpr(slot.loc, slot.ty, x(reg))?;
            }
            pending &= !(1 << reg);
            if let Some(src) = source(slot.loc) {
                sources &= !(1 << src);
            }
        }
        Ok(())
    }

    fn out_buf_addr(&mut self, rd: Gpr) -> CResult {
        add_const(self.buf, rd, Gpr::FP, self.layout.out_ret_buf_offset().into())
    }

    /// Stores the results of a returned call to the spill slots `base..`.
    fn results_to_slots(&mut self, ty: &FuncType, base: usize, from_buf: bool) -> CResult {
        let locs = if from_buf { None } else { ret_locs(&ty.results) };
        let out = i64::from(self.layout.out_ret_buf_offset());
        for (i, (&rty, word)) in ty.results.iter().zip(word_offsets(&ty.results)).enumerate() {
            let dst = i64::from(self.layout.stack_slot_offset(base + i));
            match locs.as_ref().map(|locs| locs[i]) {
                Some(ArgLoc::Gpr(n)) => ldst(self.buf, IntMem::StrX, x(n), Gpr::FP, dst)?,
                Some(ArgLoc::Fpr(n)) => ldst_fpr(self.buf, FpMem::Str, rty, d(n), Gpr::FP, dst)?,
                _ if rty == ValType::V128 => {
                    ldst_q(self.buf, FpMem::Ldr, FP_SCRATCH1, Gpr::FP, out + word)?;
                    ldst_q(self.buf, FpMem::Str, FP_SCRATCH1, Gpr::FP, dst)?;
                }
                _ => {
                    let op = if rty == ValType::I32 { IntMem::LdrW } else { IntMem::LdrX };
                    ldst(self.buf, op, SCRATCH0, Gpr::FP, out + word)?;
                    ldst(self.buf, IntMem::StrX, SCRATCH0, Gpr::FP, dst)?;
                }
            }
        }
        Ok(())
    }

    /// Calls `x12` using the foreign `VmCtx` in `x11`, then restores our context and memory.
    fn call_foreign_wasm(&mut self) -> CResult {
        let save = i64::from(self.save_slot);
        ldst(self.buf, IntMem::StrX, VMCTX, Gpr::FP, save)?;
        self.e(enc::mov(Width::X, VMCTX, x(11)))?;
        reload_mem(self.buf)?;
        self.e(enc::branch_reg(BranchReg::Blr, x(12)))?;
        ldst(self.buf, IntMem::LdrX, VMCTX, Gpr::FP, save)?;
        reload_mem(self.buf)
    }

    /// Host fallback copies the staged ABI arguments to its uniform outgoing buffer.
    fn store_host_args(&mut self, params: &[ValType], locs: &[ArgLoc]) -> CResult {
        let out = i64::from(self.layout.out_ret_buf_offset());
        for ((&loc, &ty), word) in locs.iter().zip(params).zip(word_offsets(params)) {
            let loc = match loc {
                ArgLoc::Gpr(r) => ValLoc::Gpr(r),
                ArgLoc::Fpr(r) => ValLoc::Fpr(r),
                ArgLoc::Stack(k) => {
                    let off = FrameLayout::out_stack_arg_sp_offset(k).into();
                    if ty == ValType::V128 {
                        ldst_q(self.buf, FpMem::Ldr, FP_SCRATCH1, Gpr::SP, off)?;
                        ValLoc::Fpr(31)
                    } else {
                        ldst(self.buf, IntMem::LdrX, SCRATCH0, Gpr::SP, off)?;
                        ValLoc::Gpr(16)
                    }
                }
            };
            self.store_to(ty, loc, Gpr::FP, out + word)?;
        }
        Ok(())
    }

    /// `call_host(x0, w1, buf)` with `x0`/`w1` set. A single result joins in its ABI register.
    fn call_host(&mut self, ty: &FuncType, base: usize) -> CResult {
        self.out_buf_addr(x(2))?;
        call_helper(self.buf, OFF_HELPER_CALL_HOST)?;
        reload_mem(self.buf)?;
        match ty.results.as_ref() {
            [ty] => {
                let out = ValLoc::Stack(self.layout.out_ret_buf_offset());
                if ty.in_fpr() {
                    self.load_fp(*ty, out, d(0))
                } else {
                    self.load_gpr(out, *ty, x(0))
                }
            }
            _ => self.results_to_slots(ty, base, true),
        }
    }

    fn reload_mem_after_wasm_call(&mut self) -> CResult {
        if self.wasm_call_may_change_memory {
            reload_mem(self.buf)?;
        }
        Ok(())
    }

    fn emit_call(&mut self, ty: &'a FuncType, target: CallTarget) -> CResult {
        let indir = usize::from(matches!(target, CallTarget::Indirect { .. }));
        let base = self.vs.len() - ty.params.len() - indir;
        self.spill_call_live(base)?;
        if indir != 0 {
            let idx = self.pop()?;
            // Argument shuffles can overwrite any argument register, but not the saved LR.
            self.load_gpr(idx.loc, ValType::I32, Gpr::LR)?;
            self.vs.release_loc(idx.loc);
        }
        let (locs, _) = arg_locs(&ty.params);
        self.load_args(base, &locs)?;
        let ret_buf = !fits_in_regs(&ty.results);
        if ret_buf {
            self.out_buf_addr(RET_BUF)?;
        }
        match target {
            CallTarget::Defined(def) => {
                self.buf.bl_func(def);
                self.reload_mem_after_wasm_call()?;
            }
            CallTarget::Import(import) => {
                let host = self.buf.new_label();
                let done = self.buf.new_label();
                let entry = x(9);
                ldst(self.buf, IntMem::LdrX, entry, VMCTX, OFF_IMPORTED_FUNCS.into())?;
                add_const(self.buf, entry, entry, i64::from(import) * IMPORT_FUNC_SIZE as i64)?;
                ldst(self.buf, IntMem::LdrW, x(14), entry, OFF_IMPORT_IS_HOST.into())?;
                self.buf.cbz(true, Width::W, x(14), host)?;
                ldst(self.buf, IntMem::LdrX, x(12), entry, OFF_IMPORT_CODE_PTR.into())?;
                ldst(self.buf, IntMem::LdrX, x(11), entry, OFF_IMPORT_CALLEE_CTX.into())?;
                self.call_foreign_wasm()?;
                if ty.results.len() > 1 {
                    self.results_to_slots(ty, base, ret_buf)?;
                }
                self.buf.b(done)?;
                self.buf.bind_label(host);
                self.store_host_args(&ty.params, &locs)?;
                self.e(enc::mov(Width::X, x(0), VMCTX))?;
                ldst(self.buf, IntMem::LdrW, x(1), entry, OFF_IMPORT_CALLEE_CTX.into())?;
                self.call_host(ty, base)?;
                self.buf.bind_label(done);
            }
            CallTarget::Indirect { type_idx, table_idx } => {
                let idx = Gpr::LR;
                let entry = x(10);
                ldst(self.buf, IntMem::LdrX, entry, VMCTX, OFF_TABLES.into())?;
                add_const(self.buf, entry, entry, i64::from(table_idx) * TABLE_DESC_SIZE as i64)?;
                ldst(self.buf, IntMem::LdrW, x(11), entry, OFF_TABLE_DESC_LEN.into())?;
                self.e(enc::cmp(Width::W, idx, x(11), Shift::Lsl, 0))?;
                let oob = self.trap(TrapCode::TableOutOfBounds);
                self.buf.b_cond(Cond::Hs, oob)?;
                ldst(self.buf, IntMem::LdrX, entry, entry, OFF_TABLE_DESC_BASE.into())?;
                self.e(enc::add_shifted(AddSub::Add, Width::X, entry, entry, idx, Shift::Lsl, TABLE_ENTRY_SHIFT))?;
                ldst(self.buf, IntMem::LdrX, x(12), entry, OFF_TABLE_ENTRY_CODE_PTR.into())?;
                let null = self.trap(TrapCode::IndirectCallNull);
                self.buf.cbz(false, Width::X, x(12), null)?;
                ldst(self.buf, IntMem::LdrW, x(11), entry, OFF_TABLE_ENTRY_TYPE_ID.into())?;
                ldst(self.buf, IntMem::LdrX, x(13), VMCTX, OFF_TYPE_IDS.into())?;
                ldst(self.buf, IntMem::LdrW, x(13), x(13), i64::from(type_idx) * 4)?;
                self.e(enc::cmp(Width::W, x(11), x(13), Shift::Lsl, 0))?;
                let mismatch = self.trap(TrapCode::IndirectCallTypeMismatch);
                self.buf.b_cond(Cond::Ne, mismatch)?;
                let host = self.buf.new_label();
                let foreign = self.buf.new_label();
                let wasm_done = self.buf.new_label();
                let done = self.buf.new_label();
                ldst(self.buf, IntMem::LdrW, x(14), entry, OFF_TABLE_ENTRY_IS_HOST.into())?;
                self.buf.cbz(true, Width::W, x(14), host)?;
                ldst(self.buf, IntMem::LdrX, x(11), entry, OFF_TABLE_ENTRY_VMCTX.into())?;
                self.e(enc::cmp(Width::X, x(11), VMCTX, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ne, foreign)?;
                self.e(enc::branch_reg(BranchReg::Blr, x(12)))?;
                self.reload_mem_after_wasm_call()?;
                self.buf.b(wasm_done)?;
                self.buf.bind_label(foreign);
                self.call_foreign_wasm()?;
                self.buf.bind_label(wasm_done);
                if ty.results.len() > 1 {
                    self.results_to_slots(ty, base, ret_buf)?;
                }
                self.buf.b(done)?;
                self.buf.bind_label(host);
                self.store_host_args(&ty.params, &locs)?;
                ldst(self.buf, IntMem::LdrX, x(0), entry, OFF_TABLE_ENTRY_VMCTX.into())?;
                self.e(enc::add_imm(AddSub::Sub, Width::W, x(1), x(14), 1, false))?;
                self.call_host(ty, base)?;
                self.buf.bind_label(done);
            }
        }
        self.vs.truncate(base);
        if matches!(target, CallTarget::Defined(_)) {
            if let Some(rets) = ret_locs(&ty.results) {
                for (&loc, &ty) in rets.iter().zip(ty.results.iter()) {
                    let loc = match loc {
                        ArgLoc::Gpr(n) => ValLoc::Gpr(n),
                        ArgLoc::Fpr(n) => ValLoc::Fpr(n),
                        ArgLoc::Stack(_) => return Err(self.internal("stack result")),
                    };
                    self.push_at(ty, loc)?;
                }
                return Ok(());
            }
            self.results_to_slots(ty, base, true)?;
        } else if let [ty] = ty.results.as_ref() {
            let loc = if ty.in_fpr() { ValLoc::Fpr(0) } else { ValLoc::Gpr(0) };
            return self.push_at(*ty, loc);
        }
        self.push_slots(ty, base)
    }

    /// Pushes the results of `ty` as living in the spill slots `base..`.
    fn push_slots(&mut self, ty: &FuncType, base: usize) -> CResult {
        for (i, &rty) in ty.results.iter().enumerate() {
            let loc = self.vs.stack_slot_loc(base + i);
            self.vs.push(rty, loc);
        }
        Ok(())
    }

    /// Calls a runtime helper with `x0 = vmctx` and `args` in `x1..`, popping `n_pop` operands.
    fn emit_helper(&mut self, off: i32, n_pop: usize, args: &[HArg], result: Option<ValType>) -> CResult {
        let base = self.vs.len() - n_pop;
        self.spill_call_live(base)?;
        let mut gprs = [None; 8];
        for (j, arg) in args.iter().enumerate() {
            gprs[j + 1] = Some(match *arg {
                HArg::Imm(n) => StackSlot { ty: ValType::I64, loc: ValLoc::ConstI64(n as i64) },
                HArg::Op(i) => self.vs.slot(base + i),
            });
        }
        // x0 itself can hold an operand. Install the context only after parallel moves.
        self.shuffle_args(gprs, false)?;
        self.vs.truncate(base);
        self.e(enc::mov(Width::X, x(0), VMCTX))?;
        call_helper(self.buf, off)?;
        if off == OFF_HELPER_MEMORY_GROW {
            reload_mem(self.buf)?;
        }
        if let Some(ty) = result {
            if ty == ValType::I32 {
                // C defines only the low 32 bits of an i32 result.
                self.e(enc::mov(Width::W, x(0), x(0)))?;
            }
            self.push_at(ty, ValLoc::Gpr(0))?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Integer arithmetic.

    /// Whether a following operation can fold a shift, directly or across one operand get.
    fn next_accepts_shift(&self, w: Width, shift: Shift) -> bool {
        let (next, lhs) = match self.ops.get(self.pc..) {
            Some([Op::LocalGet(_) | Op::I32Const(_) | Op::I64Const(_), next, ..]) => (next, true),
            Some([next, ..]) => (next, false),
            _ => return false,
        };
        let is_ror = matches!(shift, Shift::Ror);
        match (w, next) {
            (Width::W, Op::I32And | Op::I32Or | Op::I32Xor)
            | (Width::X, Op::I64And | Op::I64Or | Op::I64Xor) => true,
            (Width::W, Op::I32Sub) | (Width::X, Op::I64Sub) => !lhs && !is_ror,
            (
                Width::W,
                Op::I32Add
                | Op::I32Eq
                | Op::I32Ne
                | Op::I32LtS
                | Op::I32LtU
                | Op::I32GtS
                | Op::I32GtU
                | Op::I32LeS
                | Op::I32LeU
                | Op::I32GeS
                | Op::I32GeU,
            )
            | (
                Width::X,
                Op::I64Add
                | Op::I64Eq
                | Op::I64Ne
                | Op::I64LtS
                | Op::I64LtU
                | Op::I64GtS
                | Op::I64GtU
                | Op::I64LeS
                | Op::I64LeU
                | Op::I64GeS
                | Op::I64GeU,
            ) => !is_ror,
            _ => false,
        }
    }

    fn int_bin(&mut self, w: Width, op: IntBin) -> CResult {
        let ty = int_ty(w);
        let logic = matches!(op, IntBin::And | IntBin::Or | IntBin::Xor);
        let commutative = logic || matches!(op, IntBin::Add | IntBin::Mul);
        if (logic || matches!(op, IntBin::Add | IntBin::Sub))
            && let Some((ds, other, _)) = self.take_shift_operand(w, commutative, logic)?
        {
            let own = other.loc.gpr();
            let (rd, out) = self.int_dest(own.or(ds.own_gpr))?;
            let (rn, _) = self.read_gpr(other, SCRATCH1)?;
            let word = match op {
                IntBin::Add => enc::add_shifted(AddSub::Add, w, rd, rn, ds.src_reg, ds.shift, ds.amount),
                IntBin::Sub => enc::add_shifted(AddSub::Sub, w, rd, rn, ds.src_reg, ds.shift, ds.amount),
                IntBin::And => enc::logical_reg(Logic::And, w, rd, rn, ds.src_reg, ds.shift, ds.amount),
                IntBin::Or => enc::logical_reg(Logic::Orr, w, rd, rn, ds.src_reg, ds.shift, ds.amount),
                IntBin::Xor => enc::logical_reg(Logic::Eor, w, rd, rn, ds.src_reg, ds.shift, ds.amount),
                _ => unreachable!("non-shifted integer operation"),
            };
            self.e(word)?;
            self.finish_int(ty, out, own, ds.own_gpr);
            return Ok(());
        }

        let mut rhs = self.pop()?;
        let mut lhs = self.pop()?;
        if let (Some(a), Some(b)) = (lhs.loc.const_bits(), rhs.loc.const_bits()) {
            self.vs.push(ty, fold_int(w, op, a, b));
            return Ok(());
        }
        if commutative && lhs.loc.is_const() {
            core::mem::swap(&mut lhs, &mut rhs);
        }
        if let Some(c) = rhs.loc.const_bits() {
            let mask = u64::MAX >> (64 - w.bits());
            let identity = match op {
                IntBin::Add | IntBin::Sub | IntBin::Or | IntBin::Xor => c == 0,
                IntBin::And => c == mask,
                IntBin::Mul => c == 1,
                _ => c & u64::from(w.bits() - 1) == 0,
            };
            if identity {
                return self.push_survivor(lhs);
            }
            if c == 0 && matches!(op, IntBin::Mul | IntBin::And) {
                self.vs.release_loc(lhs.loc);
                self.vs.push(ty, fold_int(w, op, 0, 0));
                return Ok(());
            }
        }
        if op == IntBin::And
            && let Some(mask) = rhs.loc.const_bits()
            && mask.is_power_of_two()
            && self.branch_on_mask(lhs, w, mask.trailing_zeros())?
        {
            return Ok(());
        }

        // Defer an immediate shift when the immediately following op can consume it as a
        // shifted-register operand without materialising a separate shift instruction.
        if let Some(c) = rhs.loc.const_bits() {
            let bits = w.bits();
            let amount = (c & u64::from(bits - 1)) as u32;
            let shift_spec = match op {
                IntBin::Shl => Some((Shift::Lsl, amount)),
                IntBin::ShrU => Some((Shift::Lsr, amount)),
                IntBin::ShrS => Some((Shift::Asr, amount)),
                IntBin::Rotr => Some((Shift::Ror, amount)),
                IntBin::Rotl => Some((Shift::Ror, if amount == 0 { 0 } else { bits - amount })),
                _ => None,
            };
            if let Some((shift, amt)) = shift_spec
                && self.next_accepts_shift(w, shift)
            {
                let (src_reg, own_gpr, pinned_local) = match lhs.loc {
                    ValLoc::Gpr(r) => (x(r), Some(r), None),
                    ValLoc::Local(idx) if matches!(self.local_home(idx), LocalHome::Gpr(_)) => {
                        let (reg, _) = self.read_gpr(lhs, SCRATCH1)?;
                        (reg, None, Some(idx))
                    }
                    _ => {
                        let r = self.into_gpr(lhs)?;
                        (x(r), Some(r), None)
                    }
                };
                // Placeholder slot on VStack (never allocates a new register); `deferred_shift`
                // tracks its actual pending value and owned temporary.
                let slot_idx = self.vs.push(ty, ValLoc::ConstI64(0));
                self.deferred_shift = Some(DeferredShift {
                    slot_idx,
                    width: w,
                    shift,
                    amount: amt,
                    src_reg,
                    own_gpr,
                    pinned_local,
                });
                return Ok(());
            }
        }

        let own_lhs = lhs.loc.gpr();
        let (rd, out_gpr) = self.int_dest(own_lhs)?;
        let (rn, rb, own_rhs) = if let Some(c) = rhs.loc.const_bits() {
            let (rn, _) = self.read_gpr(lhs, SCRATCH1)?;
            if self.bin_imm(w, op, rd, rn, c)? {
                self.finish_int(ty, out_gpr, own_lhs, None);
                return Ok(());
            }
            let (rb, own_rhs) = self.rhs_reg(rhs)?;
            (rn, rb, own_rhs)
        } else {
            let (rb, own_rhs) = self.rhs_reg(rhs)?;
            let (rn, _) = self.read_gpr(lhs, SCRATCH1)?;
            (rn, rb, own_rhs)
        };
        let word = match op {
            IntBin::Add => enc::add_shifted(AddSub::Add, w, rd, rn, rb, Shift::Lsl, 0),
            IntBin::Sub => enc::add_shifted(AddSub::Sub, w, rd, rn, rb, Shift::Lsl, 0),
            IntBin::Mul => enc::mul(w, rd, rn, rb),
            IntBin::And => enc::logical_reg(Logic::And, w, rd, rn, rb, Shift::Lsl, 0),
            IntBin::Or => enc::logical_reg(Logic::Orr, w, rd, rn, rb, Shift::Lsl, 0),
            IntBin::Xor => enc::logical_reg(Logic::Eor, w, rd, rn, rb, Shift::Lsl, 0),
            IntBin::Shl => enc::data_reg(DataReg::Lsl, w, rd, rn, rb),
            IntBin::ShrS => enc::data_reg(DataReg::Asr, w, rd, rn, rb),
            IntBin::ShrU => enc::data_reg(DataReg::Lsr, w, rd, rn, rb),
            IntBin::Rotr => enc::data_reg(DataReg::Ror, w, rd, rn, rb),
            IntBin::Rotl => {
                self.e(enc::neg(w, false, SCRATCH0, rb, Shift::Lsl, 0))?;
                enc::data_reg(DataReg::Ror, w, rd, rn, SCRATCH0)
            }
        };
        self.e(word)?;
        self.finish_int(ty, out_gpr, own_lhs, own_rhs);
        Ok(())
    }

    fn int_dest(&mut self, reuse: Option<u8>) -> CResult<(Gpr, Option<ValLoc>)> {
        if let Some((dst, out)) = self.take_pinned_dest(false) {
            return Ok((x(dst), out));
        }
        if self.leaf_params.is_some() && let [ty] = self.results && !ty.in_fpr()
            && self.vs.control_depth() == 1 && matches!(self.peek_next_op(), Some(Op::End))
        {
            self.vs.regs_mut().take_specific_gpr(0, None);
            return Ok((x(0), Some(ValLoc::Gpr(0))));
        }
        let r = match reuse {
            Some(r) => r,
            None => self.alloc_gpr()?,
        };
        Ok((x(r), Some(ValLoc::Gpr(r))))
    }

    fn finish_int(&mut self, ty: ValType, dst: Option<ValLoc>, a: Option<u8>, b: Option<u8>) {
        for reg in [a, b].into_iter().flatten() {
            if dst != Some(ValLoc::Gpr(reg)) {
                self.release_gpr(reg);
            }
        }
        if let Some(loc) = dst {
            self.vs.push(ty, loc);
        }
    }

    /// Fuse a single-bit `and` test with a nearby backward `br_if`. Forward or distant
    /// targets retain the normal lowering; TBZ's displacement is only 14 bits.
    fn branch_on_mask(&mut self, value: StackSlot, w: Width, bit: u32) -> CResult<bool> {
        let (depth, nonzero, n) = match self.ops.get(self.pc..) {
            Some([Op::BrIf(depth), ..]) if w == Width::W => (*depth, true, 1),
            Some([Op::I32Eqz, Op::BrIf(depth), ..]) if w == Width::W => (*depth, false, 2),
            Some([Op::I64Eqz, Op::BrIf(depth), ..]) if w == Width::X => (*depth, false, 2),
            Some([Op::I32Const(0), cmp @ (Op::I32Eq | Op::I32Ne), Op::BrIf(depth), ..])
                if w == Width::W => (*depth, matches!(cmp, Op::I32Ne), 3),
            Some([Op::I64Const(0), cmp @ (Op::I64Eq | Op::I64Ne), Op::BrIf(depth), ..])
                if w == Width::X => (*depth, matches!(cmp, Op::I64Ne), 3),
            _ => return Ok(false),
        };
        let Some(target) = self.branch_direct(depth)? else { return Ok(false) };
        let Some(head) = self.buf.label_pos_words(target) else { return Ok(false) };
        // Allow for a large frame-offset materialisation before the branch.
        let back = (self.buf.pos_words() - head + 8) as i64 * 4;
        if back >= enc::TB_RANGE {
            return Ok(false);
        }
        self.pc += n;
        let (reg, own) = self.read_gpr(value, SCRATCH0)?;
        self.buf.tbz(nonzero, reg, bit, target)?;
        if let Some(r) = own {
            self.release_gpr(r);
        }
        Ok(true)
    }

    /// Emits `rd = rn op c` with an immediate form when one exists.
    fn bin_imm(&mut self, w: Width, op: IntBin, rd: Gpr, rn: Gpr, c: u64) -> CResult<bool> {
        let bits = w.bits();
        let c = if w == Width::W { c & 0xffff_ffff } else { c };
        let amount = (c & u64::from(bits - 1)) as u32;
        let mask = u64::MAX >> (64 - bits);
        let word = match op {
            IntBin::Add | IntBin::Sub => {
                let v = if w == Width::W { i64::from(c as u32 as i32) } else { c as i64 };
                let v = if op == IntBin::Sub { v.wrapping_neg() } else { v };
                let (aop, mag) = if v < 0 { (AddSub::Sub, v.unsigned_abs()) } else { (AddSub::Add, v as u64) };
                enc::add_imm_any(aop, w, rd, rn, mag)
            }
            IntBin::And => enc::logical_imm(Logic::And, w, rd, rn, c),
            IntBin::Or => enc::logical_imm(Logic::Orr, w, rd, rn, c),
            IntBin::Xor => enc::logical_imm(Logic::Eor, w, rd, rn, c),
            IntBin::Mul if c == mask => enc::neg(w, false, rd, rn, Shift::Lsl, 0),
            IntBin::Mul if c.is_power_of_two() => enc::shift_imm(Shift::Lsl, w, rd, rn, c.trailing_zeros()),
            IntBin::Shl => enc::shift_imm(Shift::Lsl, w, rd, rn, amount),
            IntBin::ShrS => enc::shift_imm(Shift::Asr, w, rd, rn, amount),
            IntBin::ShrU => enc::shift_imm(Shift::Lsr, w, rd, rn, amount),
            IntBin::Rotr => enc::shift_imm(Shift::Ror, w, rd, rn, amount),
            IntBin::Rotl => enc::shift_imm(Shift::Ror, w, rd, rn, bits - amount),
            IntBin::Mul => return Ok(false),
        };
        match word {
            Ok(word) => {
                self.buf.emit(word);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    fn int_cmp(&mut self, w: Width, mut cond: Cond) -> CResult {
        if let Some((ds, other, lhs)) = self.take_shift_operand(w, true, false)? {
            let (rn, own) = self.read_gpr(other, SCRATCH1)?;
            self.e(enc::cmp(w, rn, ds.src_reg, ds.shift, ds.amount))?;
            if let Some(r) = ds.own_gpr {
                self.release_gpr(r);
            }
            if lhs {
                cond = reverse_int_cond(cond);
            }
            return self.finish_compare(cond, own);
        }

        let mut rhs = self.pop()?;
        let mut lhs = self.pop()?;
        if let (Some(a), Some(b)) = (lhs.loc.const_bits(), rhs.loc.const_bits()) {
            self.vs.push(ValType::I32, ValLoc::ConstI32(i32::from(eval_int_cmp(w, cond, a, b))));
            return Ok(());
        }
        if lhs.loc.is_const() {
            core::mem::swap(&mut lhs, &mut rhs);
            cond = reverse_int_cond(cond);
        }

        // Load the primary operand last if a frame load could use x17 for its address.
        let rhs_imm = rhs.loc.const_bits().map(|c| {
            if w == Width::W { i64::from(c as i32) } else { c as i64 }
        });
        if rhs_imm == Some(0)
            && matches!(cond, Cond::Eq | Cond::Ne)
            && let Some(&Op::BrIf(depth)) = self.peek_next_op()
        {
            self.consume_next_op();
            let (reg, own) = self.read_gpr(lhs, SCRATCH0)?;
            self.emit_branch_on_zero(depth, w, reg, cond == Cond::Ne)?;
            if let Some(r) = own {
                self.release_gpr(r);
            }
            return Ok(());
        }
        if let Some(value) = rhs_imm {
            let mag = value.unsigned_abs();
            if mag <= 0xfff || (mag & 0xfff == 0 && mag >> 12 <= 0xfff) {
                let (rn, own) = self.read_gpr(lhs, SCRATCH1)?;
                let op = if value < 0 { AddSub::Adds } else { AddSub::Subs };
                self.e(enc::add_imm_any(op, w, Gpr::ZR, rn, mag))?;
                return self.finish_compare(cond, own);
            }
        }
        let (rb, own_rhs) = self.rhs_reg(rhs)?;
        let (rn, own_lhs) = self.read_gpr(lhs, SCRATCH1)?;
        self.e(enc::cmp(w, rn, rb, Shift::Lsl, 0))?;
        if let Some(r) = own_rhs {
            self.release_gpr(r);
        }
        self.finish_compare(cond, own_lhs)
    }

    fn int_eqz(&mut self, w: Width) -> CResult {
        let slot = self.pop()?;
        if let Some(bits) = slot.loc.const_bits() {
            let v = if w == Width::W { bits as u32 == 0 } else { bits == 0 };
            self.vs.push(ValType::I32, ValLoc::ConstI32(i32::from(v)));
            return Ok(());
        }
        // Fuse `i32.eqz; br_if` / `i64.eqz; br_if` directly into `cbz`.
        if let Some(&Op::BrIf(depth)) = self.peek_next_op() {
            self.consume_next_op();
            let (reg, own) = self.read_gpr(slot, SCRATCH0)?;
            self.emit_branch_on_zero(depth, w, reg, false)?;
            if let Some(r) = own {
                self.release_gpr(r);
            }
            return Ok(());
        }
        let (rn, own) = self.read_gpr(slot, SCRATCH0)?;
        self.e(enc::cmp_imm(w, rn, 0, false))?;
        self.finish_compare(Cond::Eq, own)
    }

    fn finish_compare(&mut self, cond: Cond, reuse: Option<u8>) -> CResult {
        let next = self.peek_next_op();
        if matches!(next, Some(Op::BrIf(_) | Op::If(_) | Op::Select | Op::SelectTyped(_))) {
            if let Some(r) = reuse {
                self.release_gpr(r);
            }
            return match self.consume_next_op().unwrap() {
                Op::BrIf(depth) => self.emit_branch_on_cond(*depth, cond),
                Op::If(bt) => self.op_if(*bt, Some(cond)),
                Op::Select | Op::SelectTyped(_) => self.select_on_cond(cond),
                _ => unreachable!("comparison consumer checked above"),
            };
        }
        let (dst, out) = self.int_dest(reuse)?;
        self.e(enc::cset(Width::W, dst, cond))?;
        self.finish_int(ValType::I32, out, reuse, None);
        Ok(())
    }

    /// Lower a unary operation with independent destination and read-only source registers.
    fn int_unary(&mut self, ty: ValType, f: impl FnOnce(&mut Self, Gpr, Gpr) -> CResult) -> CResult {
        let slot = self.pop()?;
        let own = slot.loc.gpr();
        let (dst, out) = self.int_dest(own)?;
        let (src, _) = self.read_gpr(slot, SCRATCH0)?;
        f(self, dst, src)?;
        self.finish_int(ty, out, own, None);
        Ok(())
    }

    fn int_div(&mut self, w: Width, signed: bool, rem: bool) -> CResult {
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        let ty = int_ty(w);
        let mask = u64::MAX >> (64 - w.bits());
        if let Some(divisor) = rhs.loc.const_bits() {
            let divisor = divisor & mask;
            if divisor == 0 {
                self.vs.release_loc(lhs.loc);
                let div0 = self.trap(TrapCode::IntDivideByZero);
                self.set_unreachable();
                return self.buf.b(div0);
            }
            let signed_val = |v: u64| if w == Width::W { i64::from(v as i32) } else { v as i64 };
            if let Some(a) = lhs.loc.const_bits() {
                let v = if signed {
                    let (a, b) = (signed_val(a), signed_val(divisor));
                    if !rem && b == -1 && a == i64::MIN >> (64 - w.bits()) {
                        let overflow = self.trap(TrapCode::IntOverflow);
                        self.set_unreachable();
                        return self.buf.b(overflow);
                    }
                    if rem { a.wrapping_rem(b) as u64 } else { (a / b) as u64 }
                } else if rem {
                    (a & mask) % divisor
                } else {
                    (a & mask) / divisor
                };
                let loc = if w == Width::W { ValLoc::ConstI32(v as i32) } else { ValLoc::ConstI64(v as i64) };
                self.vs.push(ty, loc);
                return Ok(());
            }
            if divisor == 1 || (signed && divisor == mask) {
                if rem {
                    self.vs.release_loc(lhs.loc);
                    self.vs.push(ty, if w == Width::W { ValLoc::ConstI32(0) } else { ValLoc::ConstI64(0) });
                } else if divisor == 1 {
                    self.vs.push(ty, lhs.loc);
                } else {
                    let own = lhs.loc.gpr();
                    let (dst, out) = self.int_dest(own)?;
                    let (rn, _) = self.read_gpr(lhs, SCRATCH0)?;
                    self.e(enc::cmp_imm(w, rn, 1, false))?;
                    let overflow = self.trap(TrapCode::IntOverflow);
                    self.buf.b_cond(Cond::Vs, overflow)?;
                    self.e(enc::neg(w, false, dst, rn, Shift::Lsl, 0))?;
                    self.finish_int(ty, out, own, None);
                }
                return Ok(());
            }
            let b = signed_val(divisor);
            let magnitude = if signed { b.unsigned_abs() } else { divisor };
            if magnitude.is_power_of_two() {
                let k = magnitude.trailing_zeros();
                let own = lhs.loc.gpr();
                let (dst, out) = self.int_dest(own)?;
                let (rn, _) = self.read_gpr(lhs, SCRATCH0)?;
                if signed {
                    // Add (2^k - 1) only to negative inputs, so ASR rounds toward zero.
                    self.e(enc::shift_imm(Shift::Asr, w, SCRATCH1, rn, w.bits() - 1))?;
                    self.e(enc::add_shifted(AddSub::Add, w, SCRATCH1, rn, SCRATCH1, Shift::Lsr, w.bits() - k))?;
                    if rem {
                        self.e(enc::shift_imm(Shift::Asr, w, SCRATCH1, SCRATCH1, k))?;
                        self.e(enc::add_shifted(AddSub::Sub, w, dst, rn, SCRATCH1, Shift::Lsl, k))?;
                    } else {
                        self.e(enc::shift_imm(Shift::Asr, w, dst, SCRATCH1, k))?;
                        if b < 0 {
                            self.e(enc::neg(w, false, dst, dst, Shift::Lsl, 0))?;
                        }
                    }
                } else if rem {
                    self.e(enc::logical_imm(Logic::And, w, dst, rn, magnitude - 1))?;
                } else {
                    self.e(enc::shift_imm(Shift::Lsr, w, dst, rn, k))?;
                }
                self.finish_int(ty, out, own, None);
                return Ok(());
            }
            let own = lhs.loc.gpr();
            let (dst, out) = self.int_dest(own)?;
            // Both scratch registers are needed by the quotient/remainder sequence.
            let (n, _) = self.read_gpr(lhs, dst)?;
            self.div_magic(w, signed, rem, magnitude, b < 0, dst, n)?;
            self.finish_int(ty, out, own, None);
            return Ok(());
        }

        let a = lhs.loc.gpr();
        let b = rhs.loc.gpr();
        let (dst, out) = self.int_dest(a.or(b))?;
        let (rb, _) = self.rhs_reg(rhs)?;
        let (ra, _) = self.read_gpr(lhs, SCRATCH1)?;
        let div0 = self.trap(TrapCode::IntDivideByZero);
        self.buf.cbz(false, w, rb, div0)?;
        if signed && !rem {
            let ok = self.buf.new_label();
            self.e(enc::cmn_imm(w, rb, 1, false))?;
            self.buf.b_cond(Cond::Ne, ok)?;
            self.e(enc::cmp_imm(w, ra, 1, false))?;
            let overflow = self.trap(TrapCode::IntOverflow);
            self.buf.b_cond(Cond::Vs, overflow)?;
            self.buf.bind_label(ok);
        }
        let op = if signed { DataReg::Sdiv } else { DataReg::Udiv };
        if rem {
            // The msub still needs both inputs, even when dst aliases one of them.
            let q = if ra != SCRATCH1 && rb != SCRATCH1 {
                SCRATCH1
            } else if ra != SCRATCH0 && rb != SCRATCH0 {
                SCRATCH0
            } else {
                dst
            };
            self.e(enc::data_reg(op, w, q, ra, rb))?;
            self.e(enc::mul3(MulOp::Msub, w, dst, q, rb, ra))?;
        } else {
            self.e(enc::data_reg(op, w, dst, ra, rb))?;
        }
        self.finish_int(ty, out, a, b);
        Ok(())
    }

    /// Divide by a non-power-of-two constant via the high half of a reciprocal product.
    /// Keep `n` intact through the sign correction and (for remainder) the final msub.
    fn div_magic(&mut self, w: Width, signed: bool, rem: bool, d: u64, negative: bool, dst: Gpr, n: Gpr) -> CResult {
        let bits = w.bits();
        let (magic, shift, add) = if signed {
            signed_magic(d, bits)
        } else {
            super::unsigned_magic(d, bits)
        };
        let mask = u64::MAX >> (64 - bits);
        let q = SCRATCH1;
        self.buf.load_imm64(q, magic & mask)?;
        let shift = u32::from(shift);
        let right = if signed { Shift::Asr } else { Shift::Lsr };
        // For a widening 32x32 product, fold extraction of the high word into the shift
        // whenever no add correction needs the high word on its own.
        let out = if rem { q } else { dst };
        let mut post = shift;
        if w == Width::W {
            let op = if signed { MulOp::Smaddl } else { MulOp::Umaddl };
            self.e(enc::mul3(op, Width::X, q, n, q, Gpr::ZR))?;
            let amount = 32 + if add { 0 } else { shift };
            let hi = if !signed && !add { out } else { q };
            self.e(enc::shift_imm(right, Width::X, hi, q, amount))?;
            if !add {
                post = 0;
            }
        } else {
            self.e(enc::mulh(signed, q, n, q))?;
        }
        if add {
            if signed {
                // A negative signed multiplier stands for magic - 2^bits.
                self.e(enc::add_shifted(AddSub::Add, w, q, q, n, Shift::Lsl, 0))?;
            } else {
                // Average the numerator and high product without overflow.
                self.e(enc::add_shifted(AddSub::Sub, w, SCRATCH0, n, q, Shift::Lsl, 0))?;
                self.e(enc::add_shifted(AddSub::Add, w, q, q, SCRATCH0, Shift::Lsr, 1))?;
            }
        }
        if post != 0 {
            let shifted = if signed { q } else { out };
            self.e(enc::shift_imm(right, w, shifted, q, post))?;
        }
        if signed {
            self.e(enc::add_shifted(AddSub::Add, w, out, q, n, Shift::Lsr, bits - 1))?;
            if negative && !rem {
                self.e(enc::neg(w, false, out, out, Shift::Lsl, 0))?;
            }
        }
        if rem {
            self.buf.load_imm64(SCRATCH0, d)?;
            self.e(enc::mul3(MulOp::Msub, w, dst, q, SCRATCH0, n))?;
        }
        Ok(())
    }

    fn popcnt(&mut self, w: Width) -> CResult {
        self.int_unary(int_ty(w), |fc, dst, src| {
            if w == Width::W {
                fc.e(enc::fmov_s_from_gpr(FP_SCRATCH0, src))?;
            } else {
                fc.e(enc::fmov_from_gpr(FP_SCRATCH0, src))?;
            }
            fc.buf.emit(enc::cnt_8b(FP_SCRATCH0, FP_SCRATCH0));
            fc.buf.emit(enc::addv_8b(FP_SCRATCH0, FP_SCRATCH0));
            fc.e(enc::umov_b0(dst, FP_SCRATCH0))
        })
    }

    // -----------------------------------------------------------------------------------------
    // Floats.

    fn f_bin(&mut self, single: bool, op: Fp2) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        let (b, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        let (a, own_a) = self.read_fpr(a, FP_SCRATCH0)?;
        let (dst, out) = self.float_dest(own_a.or(own_b))?;
        let word = if single { enc::fp2_s(op, dst, a, b) } else { enc::fp2(op, dst, a, b) };
        self.buf.emit(word);
        self.finish_float(single, out, own_a, own_b);
        Ok(())
    }

    fn f_un(&mut self, single: bool, op: Fp1) -> CResult {
        let a = self.pop()?;
        let (a, own) = self.read_fpr(a, FP_SCRATCH0)?;
        let (dst, out) = self.float_dest(own)?;
        let word = if single { enc::fp1_s(op, dst, a) } else { enc::fp1(op, dst, a) };
        self.buf.emit(word);
        self.finish_float(single, out, own, None);
        Ok(())
    }

    fn f_copysign(&mut self, single: bool) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        let (dst, out) = self.float_dest(a.loc.fpr().or(b.loc.fpr()))?;
        let (a, own_a) = self.read_fpr(a, FP_SCRATCH0)?;
        let (b, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        // BSL consumes its destination as the mask. When the output aliases an input,
        // at least one of the two read scratches is unused.
        let mask = if dst != a && dst != b { dst }
            else if a != FP_SCRATCH0 { FP_SCRATCH0 }
            else { FP_SCRATCH1 };
        let sign = if single { 0x8000_0000 } else { 0x8000_0000_0000_0000 };
        self.buf.load_f64_const(mask, sign)?;
        self.buf.emit(enc::bsl_8b(mask, b, a));
        if mask != dst {
            self.buf.emit(enc::fp1(Fp1::Fmov, dst, mask));
        }
        self.finish_float(single, out, own_a, own_b);
        Ok(())
    }

    fn f_cmp(&mut self, single: bool, cond: Cond) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        let (b, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        let (a, own_a) = self.read_fpr(a, FP_SCRATCH0)?;
        let word = if single { enc::fcmp_s(false, a, Some(b)) } else { enc::fcmp(false, a, Some(b)) };
        self.buf.emit(word);
        for reg in [own_a, own_b].into_iter().flatten() {
            self.release_fpr(reg);
        }
        self.finish_compare(cond, None)
    }

    /// Float to integer: trapping when `bounds` is `Some((lo, lo_inclusive, hi))` (valid
    /// inputs satisfy `lo <(=) v < hi`), saturating otherwise.
    fn f_to_int(&mut self, single: bool, w: Width, signed: bool, bounds: Option<(f64, bool, f64)>) -> CResult {
        let a = self.pop()?;
        let (r, out) = self.int_dest(None)?;
        let (fa, _) = self.read_fpr(a, FP_SCRATCH0)?;
        let cmp = |fc: &mut Self, rm: Fpr| {
            fc.buf.emit(if single { enc::fcmp_s(false, fa, Some(rm)) } else { enc::fcmp(false, fa, Some(rm)) });
        };
        if let Some((lo, lo_inclusive, hi)) = bounds {
            cmp(self, fa);
            let invalid = self.trap(TrapCode::InvalidConversionToInt);
            self.buf.b_cond(Cond::Vs, invalid)?;
            let overflow = self.trap(TrapCode::IntOverflow);
            for (bound, cond) in [(lo, if lo_inclusive { Cond::Mi } else { Cond::Ls }), (hi, Cond::Ge)] {
                if single {
                    self.buf.load_f32_const(FP_SCRATCH1, (bound as f32).to_bits())?;
                } else {
                    self.buf.load_f64_const(FP_SCRATCH1, bound.to_bits())?;
                }
                cmp(self, FP_SCRATCH1);
                self.buf.b_cond(cond, overflow)?;
            }
        }
        let op = if signed { FpInt::Fcvtzs } else { FpInt::Fcvtzu };
        let word = if single { enc::fp_s_to_int(op, w, r, fa) } else { enc::fp_to_int(op, w, r, fa) };
        self.e(word)?;
        self.vs.release_loc(a.loc);
        self.finish_int(int_ty(w), out, None, None);
        Ok(())
    }

    fn int_to_f(&mut self, single: bool, w: Width, signed: bool) -> CResult {
        let a = self.pop()?;
        let (f, out) = self.float_dest(None)?;
        let (r, _) = self.read_gpr(a, SCRATCH0)?;
        let word = if single { enc::int_to_fp_s(signed, w, f, r) } else { enc::int_to_fp(signed, w, f, r, 0) };
        self.e(word)?;
        self.vs.release_loc(a.loc);
        self.finish_float(single, out, None, None);
        Ok(())
    }

    fn reinterpret(&mut self, to: ValType) -> CResult {
        let slot = self.pop()?;
        if let Some(bits) = slot.loc.const_bits() {
            let loc = match to {
                ValType::I32 => ValLoc::ConstI32(bits as u32 as i32),
                ValType::F32 => ValLoc::ConstF32(bits as u32),
                ValType::F64 => ValLoc::ConstF64(bits),
                _ => ValLoc::ConstI64(bits as i64),
            };
            self.vs.push(to, loc);
            return Ok(());
        }
        if to.is_float() {
            let (f, out) = self.float_dest(None)?;
            let (r, _) = self.read_gpr(slot, SCRATCH0)?;
            let word = if to == ValType::F32 { enc::fmov_s_from_gpr(f, r) } else { enc::fmov_from_gpr(f, r) };
            self.e(word)?;
            self.vs.release_loc(slot.loc);
            self.finish_float(to == ValType::F32, out, None, None);
        } else {
            let (r, out) = self.int_dest(None)?;
            let (f, _) = self.read_fpr(slot, FP_SCRATCH0)?;
            let word = if to == ValType::I32 { enc::fmov_s_to_gpr(r, f) } else { enc::fmov_to_gpr(r, f) };
            self.e(word)?;
            self.vs.release_loc(slot.loc);
            self.finish_int(to, out, None, None);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Memory.

    /// Bounds-checks an access of `size` bytes at the popped `addr` plus `offset` and returns
    /// its address (plus the address register to release).
    fn mem_addr(&mut self, addr: StackSlot, offset: u32, size: u32) -> CResult<(Addr, Option<u8>)> {
        if let Some(bits) = addr.loc.const_bits() {
            let ea = u64::from(bits as u32) + u64::from(offset);
            // Until the host API guarantees a lifetime minimum, even addresses below the
            // declared minimum need a check: the embedder can replace the backing memory.
            self.buf.load_imm64(SCRATCH1, ea + u64::from(size))?;
            self.e(enc::cmp(Width::X, SCRATCH1, MEM_SIZE, Shift::Lsl, 0))?;
            let oob = self.trap(TrapCode::MemoryOutOfBounds);
            self.buf.b_cond(Cond::Hi, oob)?;
            return Ok((mem_off(self.buf, MEM_BASE, ea as i64, size)?, None));
        }

        let (ra, own) = self.read_gpr(addr, SCRATCH0)?;
        add_const(self.buf, SCRATCH1, ra, i64::from(offset) + i64::from(size))?;
        self.e(enc::cmp(Width::X, SCRATCH1, MEM_SIZE, Shift::Lsl, 0))?;
        let oob = self.trap(TrapCode::MemoryOutOfBounds);
        self.buf.b_cond(Cond::Hi, oob)?;
        if offset == 0 && ra != SCRATCH0 {
            return Ok((Addr::Index(MEM_BASE, ra, IndexExt::Uxtw, false), own));
        }
        add_const(self.buf, SCRATCH1, SCRATCH1, -i64::from(size))?;
        Ok((Addr::Index(MEM_BASE, SCRATCH1, IndexExt::Lsl, false), own))
    }

    fn mem_load(&mut self, memarg: MemArg, size: u32, kind: LoadKind) -> CResult {
        let addr = self.pop()?;
        match kind {
            LoadKind::Int(op, ty) => {
                let (r, out) = self.int_dest(addr.loc.gpr())?;
                let (address, own) = self.mem_addr(addr, memarg.offset, size)?;
                self.e(enc::ldst(op, r, address))?;
                self.finish_int(ty, out, own, None);
            }
            LoadKind::F32 | LoadKind::F64 => {
                let (f, out) = self.float_dest(None)?;
                let (address, _) = self.mem_addr(addr, memarg.offset, size)?;
                let single = matches!(kind, LoadKind::F32);
                let word = if single { enc::ldst_fp_s(FpMem::Ldr, f, address) } else { enc::ldst_fp(FpMem::Ldr, f, address) };
                self.e(word)?;
                self.vs.release_loc(addr.loc);
                self.finish_float(single, out, None, None);
            }
        }
        Ok(())
    }

    fn mem_store(&mut self, memarg: MemArg, size: u32, kind: StoreKind) -> CResult {
        enum Val {
            Gpr(Gpr, Option<u8>),
            Fpr(Fpr, Option<u8>),
            Const(u64),
        }
        let value = self.pop()?;
        let val = if let Some(bits) = value.loc.const_bits() {
            Val::Const(bits)
        } else if value.ty.is_float() {
            let (reg, own) = self.read_fpr(value, FP_SCRATCH0)?;
            Val::Fpr(reg, own)
        } else if let Some(reg) = self.resident_gpr(value.loc) {
            Val::Gpr(reg, value.loc.gpr())
        } else {
            // A frame value must survive mem_addr's two scratch GPRs.
            let reg = self.into_gpr(value)?;
            Val::Gpr(x(reg), Some(reg))
        };
        let addr = self.pop()?;
        let (address, own) = self.mem_addr(addr, memarg.offset, size)?;
        let int_op = match kind {
            StoreKind::Int(op) => op,
            StoreKind::F32 => IntMem::StrW,
            StoreKind::F64 => IntMem::StrX,
        };
        match val {
            Val::Const(bits) => {
                let rt = if bits == 0 {
                    Gpr::ZR
                } else {
                    self.buf.load_imm64(SCRATCH0, bits)?;
                    SCRATCH0
                };
                self.e(enc::ldst(int_op, rt, address))?;
            }
            Val::Gpr(r, reg) => {
                self.e(enc::ldst(int_op, r, address))?;
                if let Some(r) = reg {
                    self.release_gpr(r);
                }
            }
            Val::Fpr(f, reg) => {
                let word = if matches!(kind, StoreKind::F32) {
                    enc::ldst_fp_s(FpMem::Str, f, address)
                } else {
                    enc::ldst_fp(FpMem::Str, f, address)
                };
                self.e(word)?;
                if let Some(f) = reg {
                    self.release_fpr(f);
                }
            }
        }
        if let Some(a) = own {
            self.release_gpr(a);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Variables.

    fn global_cell(&mut self, idx: u32) -> CResult<ValType> {
        let ty = self.module.global_type(idx).ok_or_else(|| self.internal("global out of range"))?;
        ldst(self.buf, IntMem::LdrX, SCRATCH0, VMCTX, OFF_GLOBALS.into())?;
        ldst(self.buf, IntMem::LdrX, SCRATCH0, SCRATCH0, i64::from(idx) * 8)?;
        Ok(ty.val_type)
    }

    /// A private table has no host-held borrow or another instance's stale length.
    fn table_get(&mut self, table: u32) -> CResult {
        let ty = self.module.table_type(table).ok_or_else(|| self.internal("table out of range"))?.elem;
        if !super::is_private_table(self.module, table) {
            return self.emit_helper(OFF_HELPER_TABLE_GET, 1, &[HArg::Imm(u64::from(table)), HArg::Op(0)], Some(ty));
        }

        let idx = self.pop()?;
        let r = self.alloc_gpr()?;
        let desc = x(r);
        ldst(self.buf, IntMem::LdrX, desc, VMCTX, OFF_TABLES.into())?;
        add_const(self.buf, desc, desc, i64::from(table) * TABLE_DESC_SIZE as i64)?;
        let (idx, own) = self.read_gpr(idx, SCRATCH0)?;
        ldst(self.buf, IntMem::LdrW, SCRATCH1, desc, OFF_TABLE_DESC_LEN.into())?;
        self.e(enc::cmp(Width::W, idx, SCRATCH1, Shift::Lsl, 0))?;
        let oob = self.trap(TrapCode::TableOutOfBounds);
        self.buf.b_cond(Cond::Hs, oob)?;
        ldst(self.buf, IntMem::LdrX, desc, desc, OFF_TABLE_DESC_BASE.into())?;
        self.e(enc::add_shifted(AddSub::Add, Width::X, desc, desc, idx, Shift::Lsl, TABLE_ENTRY_SHIFT))?;
        ldst(self.buf, IntMem::LdrX, desc, desc, OFF_TABLE_ENTRY_EXTERN_VAL.into())?;
        if let Some(r) = own {
            self.release_gpr(r);
        }
        self.vs.push(ty, ValLoc::Gpr(r));
        Ok(())
    }

    fn local_get(&mut self, idx: u32) -> CResult {
        let ty = *self.local_types.get(idx as usize).ok_or_else(|| self.internal("local out of range"))?;
        if !matches!(self.local_home(idx), LocalHome::Stack(_)) {
            self.vs.push(ty, ValLoc::Local(idx));
            return Ok(());
        }
        let off = i64::from(self.layout.local_offset(idx));
        if ty.in_fpr() {
            let f = self.alloc_fpr()?;
            ldst_fpr(self.buf, FpMem::Ldr, ty, d(f), Gpr::FP, off)?;
            self.vs.push(ty, ValLoc::Fpr(f));
        } else {
            let r = self.alloc_gpr()?;
            let op = if ty == ValType::I32 { IntMem::LdrW } else { IntMem::LdrX };
            ldst(self.buf, op, x(r), Gpr::FP, off)?;
            self.vs.push(ty, ValLoc::Gpr(r));
        }
        Ok(())
    }

    fn local_set(&mut self, idx: u32, tee: bool) -> CResult {
        let ty = *self.local_types.get(idx as usize).ok_or_else(|| self.internal("local out of range"))?;
        if tee {
            self.materialize_deferred_shift()?;
            let slot = self.vs.peek(0).ok_or_else(|| self.internal("operand stack underflow"))?;
            // If setting the same pinned local to itself, nothing changes.
            if slot.loc == ValLoc::Local(idx) {
                return Ok(());
            }
            // The top value is not a reference to `idx`, so only older aliases can move.
            if !matches!(self.local_home(idx), LocalHome::Stack(_)) {
                self.detach_local(idx)?;
            }
            match self.local_home(idx) {
                LocalHome::Gpr(dst) => self.load_gpr(slot.loc, ty, x(dst))?,
                LocalHome::Fpr(dst) => self.load_fp(ty, slot.loc, d(dst))?,
                LocalHome::Stack(off) => return self.store_to(ty, slot.loc, Gpr::FP, off.into()),
            }
            if !slot.loc.is_const() {
                self.vs.set_loc(self.vs.len() - 1, ValLoc::Local(idx));
            }
            return Ok(());
        }

        let slot = self.pop()?;
        if slot.loc == ValLoc::Local(idx) {
            return Ok(());
        }
        if !matches!(self.local_home(idx), LocalHome::Stack(_)) {
            self.detach_local(idx)?;
        }
        match self.local_home(idx) {
            LocalHome::Gpr(dst) => self.load_gpr(slot.loc, ty, x(dst))?,
            LocalHome::Fpr(dst) => self.load_fp(ty, slot.loc, d(dst))?,
            LocalHome::Stack(off) => self.store_to(ty, slot.loc, Gpr::FP, off.into())?,
        }
        self.vs.release_loc(slot.loc);
        Ok(())
    }

    /// A discarded operand's frame slot cannot become the home of a lower stack value.
    fn push_survivor(&mut self, slot: StackSlot) -> CResult {
        let loc = if let ValLoc::Stack(off) = slot.loc
            && off != self.layout.stack_slot_offset(self.vs.len())
        {
            if slot.ty.in_fpr() {
                ValLoc::Fpr(self.into_fpr(slot)?)
            } else {
                ValLoc::Gpr(self.into_gpr(slot)?)
            }
        } else {
            slot.loc
        };
        self.vs.push(slot.ty, loc);
        Ok(())
    }

    fn select(&mut self) -> CResult {
        let cond = self.pop()?;
        if let Some(bits) = cond.loc.const_bits() {
            let b = self.pop()?;
            let a = self.pop()?;
            let (keep, discard) = if bits as u32 != 0 { (a, b) } else { (b, a) };
            self.vs.release_loc(discard.loc);
            return self.push_survivor(keep);
        }
        let (c, own) = self.read_gpr(cond, SCRATCH0)?;
        self.e(enc::cmp_imm(Width::W, c, 0, false))?;
        if let Some(r) = own {
            self.release_gpr(r);
        }
        self.select_on_cond(Cond::Ne)
    }

    fn select_on_cond(&mut self, cond: Cond) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        if a.ty == ValType::V128 {
            self.select_v128(cond, a, b)?;
        } else if a.ty.is_float() {
            let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
            let (ra, own_a) = self.read_fpr(a, FP_SCRATCH0)?;
            let (dst, out) = self.float_dest(own_a.or(own_b))?;
            let single = a.ty == ValType::F32;
            let word = if single { enc::fcsel_s(dst, ra, rb, cond) } else { enc::fcsel(dst, ra, rb, cond) };
            self.buf.emit(word);
            self.finish_float(single, out, own_a, own_b);
        } else {
            let own_a = a.loc.gpr();
            let own_b = b.loc.gpr();
            let (dst, out) = self.int_dest(own_a.or(own_b))?;
            let (rb, _) = self.read_gpr(b, SCRATCH0)?;
            let (ra, _) = self.read_gpr(a, SCRATCH1)?;
            self.e(enc::cond_select(CondSel::Csel, width(a.ty), dst, ra, rb, cond))?;
            self.finish_int(a.ty, out, own_a, own_b);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Dispatch.

    #[allow(clippy::too_many_lines, reason = "one arm per WebAssembly instruction")]
    fn op(&mut self, op: &'a Op) -> CResult {
        use ValType::{F32, F64, I32, I64};
        const W: Width = Width::W;
        const X: Width = Width::X;
        match op {
            // ── Control ──
            Op::Unreachable => {
                let label = self.trap(TrapCode::Unreachable);
                self.buf.b(label)?;
                self.set_unreachable();
            }
            Op::Nop => {}
            Op::Block(bt) => self.op_block(*bt)?,
            Op::Loop(bt) => self.op_loop(*bt)?,
            Op::If(bt) => self.op_if(*bt, None)?,
            Op::Else => self.op_else()?,
            Op::End => self.op_end()?,
            Op::Br(depth) => {
                self.emit_branch(*depth)?;
                self.set_unreachable();
            }
            Op::BrIf(depth) => self.op_br_if(*depth)?,
            Op::BrTable { targets, default } => self.op_br_table(targets, *default)?,
            Op::Return => {
                let end = self.function_end_label()?;
                self.emit_return_values()?;
                self.buf.b(end)?;
                self.set_unreachable();
            }
            Op::Call(f) => {
                let ty = self.module.func_type(*f).ok_or_else(|| self.internal("call to unknown function"))?;
                let target = if *f < self.num_imported {
                    CallTarget::Import(*f)
                } else {
                    CallTarget::Defined(*f - self.num_imported)
                };
                self.emit_call(ty, target)?;
            }
            Op::CallIndirect { type_idx, table_idx } => {
                let ty = self
                    .module
                    .types
                    .get(*type_idx as usize)
                    .ok_or_else(|| self.internal("call_indirect type out of range"))?;
                self.emit_call(ty, CallTarget::Indirect { type_idx: *type_idx, table_idx: *table_idx })?;
            }

            // ── Reference ──
            Op::RefNull(ty) => {
                self.vs.push(*ty, ValLoc::ConstI64(0));
            }
            Op::RefIsNull => self.int_eqz(X)?,
            Op::RefFunc(idx) => {
                self.emit_helper(OFF_HELPER_REF_FUNC, 0, &[HArg::Imm(u64::from(*idx))], Some(ValType::FuncRef))?;
            }

            // ── Parametric ──
            Op::Drop => {
                if let Some(ds) = self.take_top_deferred_shift()
                    && let Some(r) = ds.own_gpr
                {
                    self.release_gpr(r);
                }
                self.vs.drop_top(1);
            }
            Op::Select | Op::SelectTyped(_) => self.select()?,

            // ── Variables ──
            Op::LocalGet(idx) => self.local_get(*idx)?,
            Op::LocalSet(idx) => self.local_set(*idx, false)?,
            Op::LocalTee(idx) => self.local_set(*idx, true)?,
            Op::GlobalGet(idx) => {
                if let Some(global) = (*idx as usize).checked_sub(self.module.num_imported_globals())
                    .and_then(|i| self.module.globals.get(i))
                    && !global.ty.mutable
                {
                    let loc = match global.init {
                        InitExpr::I32Const(v) => Some(ValLoc::ConstI32(v)),
                        InitExpr::I64Const(v) => Some(ValLoc::ConstI64(v)),
                        InitExpr::F32Const(bits) => Some(ValLoc::ConstF32(bits)),
                        InitExpr::F64Const(bits) => Some(ValLoc::ConstF64(bits)),
                        InitExpr::RefNull(_) => Some(ValLoc::ConstI64(0)),
                        InitExpr::V128Const(bytes) => return self.v128_const(u128::from_le_bytes(bytes)),
                        InitExpr::RefFunc(_) | InitExpr::GlobalGet(_) => None,
                    };
                    if let Some(loc) = loc {
                        self.vs.push(global.ty.val_type, loc);
                        return Ok(());
                    }
                }
                let ty = self.global_cell(*idx)?;
                if ty == ValType::V128 {
                    let dst = self.alloc_fpr()?;
                    ldst_q(self.buf, FpMem::Ldr, d(dst), SCRATCH0, 0)?;
                    self.vs.push(ty, ValLoc::Fpr(dst));
                } else if ty.is_float() {
                    let (f, out) = self.float_dest(None)?;
                    ldst_fp(self.buf, FpMem::Ldr, f, SCRATCH0, 0, ty == F32)?;
                    self.finish_float(ty == F32, out, None, None);
                } else {
                    let (r, out) = self.int_dest(None)?;
                    let op = if ty == I32 { IntMem::LdrW } else { IntMem::LdrX };
                    ldst(self.buf, op, r, SCRATCH0, 0)?;
                    self.finish_int(ty, out, None, None);
                }
            }
            Op::GlobalSet(idx) => {
                let slot = self.pop()?;
                if slot.ty.in_fpr() {
                    // Loading an FP literal can use x16; do so before computing the cell.
                    let (f, _) = self.read_fpr(slot, FP_SCRATCH0)?;
                    self.global_cell(*idx)?;
                    ldst_fpr(self.buf, FpMem::Str, slot.ty, f, SCRATCH0, 0)?;
                } else {
                    self.global_cell(*idx)?;
                    let (r, _) = self.read_gpr(slot, SCRATCH1)?;
                    ldst(self.buf, IntMem::StrX, r, SCRATCH0, 0)?;
                }
                self.vs.release_loc(slot.loc);
            }

            // ── Table ──
            Op::TableGet(t) => self.table_get(*t)?,
            Op::TableSet(t) => {
                self.emit_helper(OFF_HELPER_TABLE_SET, 2, &[HArg::Imm(u64::from(*t)), HArg::Op(0), HArg::Op(1)], None)?;
            }
            Op::TableInit { elem_idx, table_idx } => self.emit_helper(
                OFF_HELPER_TABLE_INIT,
                3,
                &[HArg::Imm(u64::from(*elem_idx)), HArg::Imm(u64::from(*table_idx)), HArg::Op(0), HArg::Op(1), HArg::Op(2)],
                None,
            )?,
            Op::ElemDrop(e) => self.emit_helper(OFF_HELPER_ELEM_DROP, 0, &[HArg::Imm(u64::from(*e))], None)?,
            Op::TableCopy { dst, src } => self.emit_helper(
                OFF_HELPER_TABLE_COPY,
                3,
                &[HArg::Imm(u64::from(*dst)), HArg::Imm(u64::from(*src)), HArg::Op(0), HArg::Op(1), HArg::Op(2)],
                None,
            )?,
            Op::TableGrow(t) => {
                self.emit_helper(OFF_HELPER_TABLE_GROW, 2, &[HArg::Imm(u64::from(*t)), HArg::Op(0), HArg::Op(1)], Some(I32))?;
            }
            Op::TableSize(t) => {
                let (r, out) = self.int_dest(None)?;
                ldst(self.buf, IntMem::LdrX, SCRATCH0, VMCTX, OFF_TABLES.into())?;
                let off = i64::from(*t) * TABLE_DESC_SIZE as i64 + i64::from(OFF_TABLE_DESC_LEN);
                ldst(self.buf, IntMem::LdrW, r, SCRATCH0, off)?;
                self.finish_int(I32, out, None, None);
            }
            Op::TableFill(t) => self.emit_helper(
                OFF_HELPER_TABLE_FILL,
                3,
                &[HArg::Imm(u64::from(*t)), HArg::Op(0), HArg::Op(1), HArg::Op(2)],
                None,
            )?,

            // ── Memory ──
            Op::I32Load(m) => self.mem_load(*m, 4, LoadKind::Int(IntMem::LdrW, I32))?,
            Op::I64Load(m) => self.mem_load(*m, 8, LoadKind::Int(IntMem::LdrX, I64))?,
            Op::F32Load(m) => self.mem_load(*m, 4, LoadKind::F32)?,
            Op::F64Load(m) => self.mem_load(*m, 8, LoadKind::F64)?,
            Op::I32Load8S(m) => self.mem_load(*m, 1, LoadKind::Int(IntMem::LdrsbW, I32))?,
            Op::I32Load8U(m) => self.mem_load(*m, 1, LoadKind::Int(IntMem::Ldrb, I32))?,
            Op::I32Load16S(m) => self.mem_load(*m, 2, LoadKind::Int(IntMem::LdrshW, I32))?,
            Op::I32Load16U(m) => self.mem_load(*m, 2, LoadKind::Int(IntMem::Ldrh, I32))?,
            Op::I64Load8S(m) => self.mem_load(*m, 1, LoadKind::Int(IntMem::LdrsbX, I64))?,
            Op::I64Load8U(m) => self.mem_load(*m, 1, LoadKind::Int(IntMem::Ldrb, I64))?,
            Op::I64Load16S(m) => self.mem_load(*m, 2, LoadKind::Int(IntMem::LdrshX, I64))?,
            Op::I64Load16U(m) => self.mem_load(*m, 2, LoadKind::Int(IntMem::Ldrh, I64))?,
            Op::I64Load32S(m) => self.mem_load(*m, 4, LoadKind::Int(IntMem::Ldrsw, I64))?,
            Op::I64Load32U(m) => self.mem_load(*m, 4, LoadKind::Int(IntMem::LdrW, I64))?,
            Op::I32Store(m) => self.mem_store(*m, 4, StoreKind::Int(IntMem::StrW))?,
            Op::I64Store(m) => self.mem_store(*m, 8, StoreKind::Int(IntMem::StrX))?,
            Op::F32Store(m) => self.mem_store(*m, 4, StoreKind::F32)?,
            Op::F64Store(m) => self.mem_store(*m, 8, StoreKind::F64)?,
            Op::I32Store8(m) | Op::I64Store8(m) => self.mem_store(*m, 1, StoreKind::Int(IntMem::Strb))?,
            Op::I32Store16(m) | Op::I64Store16(m) => self.mem_store(*m, 2, StoreKind::Int(IntMem::Strh))?,
            Op::I64Store32(m) => self.mem_store(*m, 4, StoreKind::Int(IntMem::StrW))?,
            Op::MemorySize(_) => {
                let (r, out) = self.int_dest(None)?;
                self.e(enc::shift_imm(Shift::Lsr, X, r, MEM_SIZE, 16))?;
                self.finish_int(I32, out, None, None);
            }
            Op::MemoryGrow(mem) => {
                self.emit_helper(OFF_HELPER_MEMORY_GROW, 1, &[HArg::Imm(u64::from(*mem)), HArg::Op(0)], Some(I32))?;
            }
            Op::MemoryInit { data_idx, mem_idx } => self.emit_helper(
                OFF_HELPER_MEMORY_INIT,
                3,
                &[HArg::Imm(u64::from(*data_idx)), HArg::Imm(u64::from(*mem_idx)), HArg::Op(0), HArg::Op(1), HArg::Op(2)],
                None,
            )?,
            Op::DataDrop(idx) => self.emit_helper(OFF_HELPER_DATA_DROP, 0, &[HArg::Imm(u64::from(*idx))], None)?,
            Op::MemoryCopy { dst, src } => self.emit_helper(
                OFF_HELPER_MEMORY_COPY,
                3,
                &[HArg::Imm(u64::from(*dst)), HArg::Imm(u64::from(*src)), HArg::Op(0), HArg::Op(1), HArg::Op(2)],
                None,
            )?,
            Op::MemoryFill(mem) => self.emit_helper(
                OFF_HELPER_MEMORY_FILL,
                3,
                &[HArg::Imm(u64::from(*mem)), HArg::Op(0), HArg::Op(1), HArg::Op(2)],
                None,
            )?,

            // ── Constants ──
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

            // ── i32 / i64 comparison ──
            Op::I32Eqz => self.int_eqz(W)?,
            Op::I32Eq => self.int_cmp(W, Cond::Eq)?,
            Op::I32Ne => self.int_cmp(W, Cond::Ne)?,
            Op::I32LtS => self.int_cmp(W, Cond::Lt)?,
            Op::I32LtU => self.int_cmp(W, Cond::Lo)?,
            Op::I32GtS => self.int_cmp(W, Cond::Gt)?,
            Op::I32GtU => self.int_cmp(W, Cond::Hi)?,
            Op::I32LeS => self.int_cmp(W, Cond::Le)?,
            Op::I32LeU => self.int_cmp(W, Cond::Ls)?,
            Op::I32GeS => self.int_cmp(W, Cond::Ge)?,
            Op::I32GeU => self.int_cmp(W, Cond::Hs)?,
            Op::I64Eqz => self.int_eqz(X)?,
            Op::I64Eq => self.int_cmp(X, Cond::Eq)?,
            Op::I64Ne => self.int_cmp(X, Cond::Ne)?,
            Op::I64LtS => self.int_cmp(X, Cond::Lt)?,
            Op::I64LtU => self.int_cmp(X, Cond::Lo)?,
            Op::I64GtS => self.int_cmp(X, Cond::Gt)?,
            Op::I64GtU => self.int_cmp(X, Cond::Hi)?,
            Op::I64LeS => self.int_cmp(X, Cond::Le)?,
            Op::I64LeU => self.int_cmp(X, Cond::Ls)?,
            Op::I64GeS => self.int_cmp(X, Cond::Ge)?,
            Op::I64GeU => self.int_cmp(X, Cond::Hs)?,

            // ── Float comparison (NaN sets NZCV = 0011: every condition below is false) ──
            Op::F32Eq => self.f_cmp(true, Cond::Eq)?,
            Op::F32Ne => self.f_cmp(true, Cond::Ne)?,
            Op::F32Lt => self.f_cmp(true, Cond::Mi)?,
            Op::F32Gt => self.f_cmp(true, Cond::Gt)?,
            Op::F32Le => self.f_cmp(true, Cond::Ls)?,
            Op::F32Ge => self.f_cmp(true, Cond::Ge)?,
            Op::F64Eq => self.f_cmp(false, Cond::Eq)?,
            Op::F64Ne => self.f_cmp(false, Cond::Ne)?,
            Op::F64Lt => self.f_cmp(false, Cond::Mi)?,
            Op::F64Gt => self.f_cmp(false, Cond::Gt)?,
            Op::F64Le => self.f_cmp(false, Cond::Ls)?,
            Op::F64Ge => self.f_cmp(false, Cond::Ge)?,

            // ── i32 arithmetic ──
            Op::I32Clz => self.int_unary(I32, |fc, r, n| fc.e(enc::data_reg1(DataReg1::Clz, W, r, n)))?,
            Op::I32Ctz => self.int_unary(I32, |fc, r, n| {
                fc.e(enc::data_reg1(DataReg1::Rbit, W, r, n))?;
                fc.e(enc::data_reg1(DataReg1::Clz, W, r, r))
            })?,
            Op::I32Popcnt => self.popcnt(W)?,
            Op::I32Add => self.int_bin(W, IntBin::Add)?,
            Op::I32Sub => self.int_bin(W, IntBin::Sub)?,
            Op::I32Mul => self.int_bin(W, IntBin::Mul)?,
            Op::I32DivS => self.int_div(W, true, false)?,
            Op::I32DivU => self.int_div(W, false, false)?,
            Op::I32RemS => self.int_div(W, true, true)?,
            Op::I32RemU => self.int_div(W, false, true)?,
            Op::I32And => self.int_bin(W, IntBin::And)?,
            Op::I32Or => self.int_bin(W, IntBin::Or)?,
            Op::I32Xor => self.int_bin(W, IntBin::Xor)?,
            Op::I32Shl => self.int_bin(W, IntBin::Shl)?,
            Op::I32ShrS => self.int_bin(W, IntBin::ShrS)?,
            Op::I32ShrU => self.int_bin(W, IntBin::ShrU)?,
            Op::I32Rotl => self.int_bin(W, IntBin::Rotl)?,
            Op::I32Rotr => self.int_bin(W, IntBin::Rotr)?,

            // ── i64 arithmetic ──
            Op::I64Clz => self.int_unary(I64, |fc, r, n| fc.e(enc::data_reg1(DataReg1::Clz, X, r, n)))?,
            Op::I64Ctz => self.int_unary(I64, |fc, r, n| {
                fc.e(enc::data_reg1(DataReg1::Rbit, X, r, n))?;
                fc.e(enc::data_reg1(DataReg1::Clz, X, r, r))
            })?,
            Op::I64Popcnt => self.popcnt(X)?,
            Op::I64Add => self.int_bin(X, IntBin::Add)?,
            Op::I64Sub => self.int_bin(X, IntBin::Sub)?,
            Op::I64Mul => self.int_bin(X, IntBin::Mul)?,
            Op::I64DivS => self.int_div(X, true, false)?,
            Op::I64DivU => self.int_div(X, false, false)?,
            Op::I64RemS => self.int_div(X, true, true)?,
            Op::I64RemU => self.int_div(X, false, true)?,
            Op::I64And => self.int_bin(X, IntBin::And)?,
            Op::I64Or => self.int_bin(X, IntBin::Or)?,
            Op::I64Xor => self.int_bin(X, IntBin::Xor)?,
            Op::I64Shl => self.int_bin(X, IntBin::Shl)?,
            Op::I64ShrS => self.int_bin(X, IntBin::ShrS)?,
            Op::I64ShrU => self.int_bin(X, IntBin::ShrU)?,
            Op::I64Rotl => self.int_bin(X, IntBin::Rotl)?,
            Op::I64Rotr => self.int_bin(X, IntBin::Rotr)?,

            // ── f32 arithmetic ──
            Op::F32Abs => self.f_un(true, Fp1::Fabs)?,
            Op::F32Neg => self.f_un(true, Fp1::Fneg)?,
            Op::F32Ceil => self.f_un(true, Fp1::Frintp)?,
            Op::F32Floor => self.f_un(true, Fp1::Frintm)?,
            Op::F32Trunc => self.f_un(true, Fp1::Frintz)?,
            Op::F32Nearest => self.f_un(true, Fp1::Frintn)?,
            Op::F32Sqrt => self.f_un(true, Fp1::Fsqrt)?,
            Op::F32Add => self.f_bin(true, Fp2::Fadd)?,
            Op::F32Sub => self.f_bin(true, Fp2::Fsub)?,
            Op::F32Mul => self.f_bin(true, Fp2::Fmul)?,
            Op::F32Div => self.f_bin(true, Fp2::Fdiv)?,
            Op::F32Min => self.f_bin(true, Fp2::Fmin)?,
            Op::F32Max => self.f_bin(true, Fp2::Fmax)?,
            Op::F32Copysign => self.f_copysign(true)?,

            // ── f64 arithmetic ──
            Op::F64Abs => self.f_un(false, Fp1::Fabs)?,
            Op::F64Neg => self.f_un(false, Fp1::Fneg)?,
            Op::F64Ceil => self.f_un(false, Fp1::Frintp)?,
            Op::F64Floor => self.f_un(false, Fp1::Frintm)?,
            Op::F64Trunc => self.f_un(false, Fp1::Frintz)?,
            Op::F64Nearest => self.f_un(false, Fp1::Frintn)?,
            Op::F64Sqrt => self.f_un(false, Fp1::Fsqrt)?,
            Op::F64Add => self.f_bin(false, Fp2::Fadd)?,
            Op::F64Sub => self.f_bin(false, Fp2::Fsub)?,
            Op::F64Mul => self.f_bin(false, Fp2::Fmul)?,
            Op::F64Div => self.f_bin(false, Fp2::Fdiv)?,
            Op::F64Min => self.f_bin(false, Fp2::Fmin)?,
            Op::F64Max => self.f_bin(false, Fp2::Fmax)?,
            Op::F64Copysign => self.f_copysign(false)?,

            // ── Conversions ──
            Op::I32WrapI64 => {
                self.materialize_deferred_shift()?;
                if let Some(slot) = self.vs.peek(0)
                    && let Some(bits) = slot.loc.const_bits()
                {
                    self.vs.drop_top(1);
                    self.vs.push(I32, ValLoc::ConstI32(bits as u32 as i32));
                } else {
                    self.int_unary(I32, |fc, r, n| fc.e(enc::mov(W, r, n)))?;
                }
            }
            Op::I32TruncF32S => self.f_to_int(true, W, true, Some((-2_147_483_648.0, true, 2_147_483_648.0)))?,
            Op::I32TruncF32U => self.f_to_int(true, W, false, Some((-1.0, false, 4_294_967_296.0)))?,
            Op::I32TruncF64S => self.f_to_int(false, W, true, Some((-2_147_483_649.0, false, 2_147_483_648.0)))?,
            Op::I32TruncF64U => self.f_to_int(false, W, false, Some((-1.0, false, 4_294_967_296.0)))?,
            Op::I64ExtendI32S => self.int_unary(I64, |fc, r, n| fc.e(enc::extend(ExtendOp::Sxtw, X, r, n)))?,
            Op::I64ExtendI32U => {
                let slot = self.pop()?;
                let loc = if let Some(bits) = slot.loc.const_bits() {
                    ValLoc::ConstI64(bits as i64)
                } else {
                    slot.loc
                };
                self.vs.push(I64, loc);
            }
            Op::I64TruncF32S => {
                self.f_to_int(true, X, true, Some((-9_223_372_036_854_775_808.0, true, 9_223_372_036_854_775_808.0)))?;
            }
            Op::I64TruncF32U => self.f_to_int(true, X, false, Some((-1.0, false, 18_446_744_073_709_551_616.0)))?,
            Op::I64TruncF64S => {
                self.f_to_int(false, X, true, Some((-9_223_372_036_854_775_808.0, true, 9_223_372_036_854_775_808.0)))?;
            }
            Op::I64TruncF64U => self.f_to_int(false, X, false, Some((-1.0, false, 18_446_744_073_709_551_616.0)))?,
            Op::F32ConvertI32S => self.int_to_f(true, W, true)?,
            Op::F32ConvertI32U => self.int_to_f(true, W, false)?,
            Op::F32ConvertI64S => self.int_to_f(true, X, true)?,
            Op::F32ConvertI64U => self.int_to_f(true, X, false)?,
            Op::F32DemoteF64 | Op::F64PromoteF32 => {
                let single = matches!(op, Op::F32DemoteF64);
                let a = self.pop()?;
                let (dst, out) = self.float_dest(a.loc.fpr())?;
                let (src, own) = self.read_fpr(a, FP_SCRATCH0)?;
                self.buf.emit(if single { enc::fcvt_s_from_d(dst, src) } else { enc::fcvt_d_from_s(dst, src) });
                self.finish_float(single, out, own, None);
            }
            Op::F64ConvertI32S => self.int_to_f(false, W, true)?,
            Op::F64ConvertI32U => self.int_to_f(false, W, false)?,
            Op::F64ConvertI64S => self.int_to_f(false, X, true)?,
            Op::F64ConvertI64U => self.int_to_f(false, X, false)?,
            Op::I32ReinterpretF32 => self.reinterpret(I32)?,
            Op::I64ReinterpretF64 => self.reinterpret(I64)?,
            Op::F32ReinterpretI32 => self.reinterpret(F32)?,
            Op::F64ReinterpretI64 => self.reinterpret(F64)?,

            // ── Sign extension ──
            Op::I32Extend8S => self.int_unary(I32, |fc, r, n| fc.e(enc::extend(ExtendOp::Sxtb, W, r, n)))?,
            Op::I32Extend16S => self.int_unary(I32, |fc, r, n| fc.e(enc::extend(ExtendOp::Sxth, W, r, n)))?,
            Op::I64Extend8S => self.int_unary(I64, |fc, r, n| fc.e(enc::extend(ExtendOp::Sxtb, X, r, n)))?,
            Op::I64Extend16S => self.int_unary(I64, |fc, r, n| fc.e(enc::extend(ExtendOp::Sxth, X, r, n)))?,
            Op::I64Extend32S => self.int_unary(I64, |fc, r, n| fc.e(enc::extend(ExtendOp::Sxtw, X, r, n)))?,
            Op::Simd(op) => self.simd(op)?,

            // ── Saturating float-to-int: `fcvtz*` saturates and maps NaN to 0 ──
            Op::I32TruncSatF32S => self.f_to_int(true, W, true, None)?,
            Op::I32TruncSatF32U => self.f_to_int(true, W, false, None)?,
            Op::I32TruncSatF64S => self.f_to_int(false, W, true, None)?,
            Op::I32TruncSatF64U => self.f_to_int(false, W, false, None)?,
            Op::I64TruncSatF32S => self.f_to_int(true, X, true, None)?,
            Op::I64TruncSatF32U => self.f_to_int(true, X, false, None)?,
            Op::I64TruncSatF64S => self.f_to_int(false, X, true, None)?,
            Op::I64TruncSatF64U => self.f_to_int(false, X, false, None)?,
        }
        Ok(())
    }
}

/// Reciprocal for a positive, non-power-of-two signed divisor. Choose `m = ceil(S/d)`
/// with `S = 2^(bits+shift)`. The rounding error `(m*d - S) * abs(n) < S` ensures
/// floor(n*m/S) is the truncated quotient minus one for negatives, exact otherwise.
fn signed_magic(d: u64, bits: u32) -> (u64, u8, bool) {
    let mut shift = d.ilog2() - 1;
    let d = u128::from(d);
    let scale = 1u128 << (bits + shift);
    let (mut m, r) = (scale / d, scale % d);
    if d - r >= 1u128 << (shift + 1) {
        shift += 1;
        m = 2 * m + u128::from(2 * r >= d);
    }
    let m = (m + 1) as u64;
    (m, shift as u8, m >> (bits - 1) != 0)
}

fn reverse_int_cond(cond: Cond) -> Cond {
    match cond {
        Cond::Lt => Cond::Gt,
        Cond::Gt => Cond::Lt,
        Cond::Le => Cond::Ge,
        Cond::Ge => Cond::Le,
        Cond::Lo => Cond::Hi,
        Cond::Hi => Cond::Lo,
        Cond::Ls => Cond::Hs,
        Cond::Hs => Cond::Ls,
        _ => cond,
    }
}

/// Compile-time evaluation of an integer comparison on two constants.
fn eval_int_cmp(w: Width, cond: Cond, a: u64, b: u64) -> bool {
    if w == Width::W {
        let (ua, ub) = (a as u32, b as u32);
        let (sa, sb) = (ua as i32, ub as i32);
        match cond {
            Cond::Eq => ua == ub,
            Cond::Ne => ua != ub,
            Cond::Lt => sa < sb,
            Cond::Le => sa <= sb,
            Cond::Gt => sa > sb,
            Cond::Ge => sa >= sb,
            Cond::Lo => ua < ub,
            Cond::Ls => ua <= ub,
            Cond::Hi => ua > ub,
            Cond::Hs => ua >= ub,
            _ => unreachable!("unsupported integer comparison cond"),
        }
    } else {
        let (sa, sb) = (a as i64, b as i64);
        match cond {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => sa < sb,
            Cond::Le => sa <= sb,
            Cond::Gt => sa > sb,
            Cond::Ge => sa >= sb,
            Cond::Lo => a < b,
            Cond::Ls => a <= b,
            Cond::Hi => a > b,
            Cond::Hs => a >= b,
            _ => unreachable!("unsupported integer comparison cond"),
        }
    }
}

/// Compile-time evaluation of a non-trapping integer operation on two constants.
fn fold_int(w: Width, op: IntBin, a: u64, b: u64) -> ValLoc {
    if w == Width::W {
        let (a, b) = (a as u32, b as u32);
        let v = match op {
            IntBin::Add => a.wrapping_add(b),
            IntBin::Sub => a.wrapping_sub(b),
            IntBin::Mul => a.wrapping_mul(b),
            IntBin::And => a & b,
            IntBin::Or => a | b,
            IntBin::Xor => a ^ b,
            IntBin::Shl => a.wrapping_shl(b),
            IntBin::ShrS => (a as i32).wrapping_shr(b) as u32,
            IntBin::ShrU => a.wrapping_shr(b),
            IntBin::Rotl => a.rotate_left(b % 32),
            IntBin::Rotr => a.rotate_right(b % 32),
        };
        ValLoc::ConstI32(v as i32)
    } else {
        let v = match op {
            IntBin::Add => a.wrapping_add(b),
            IntBin::Sub => a.wrapping_sub(b),
            IntBin::Mul => a.wrapping_mul(b),
            IntBin::And => a & b,
            IntBin::Or => a | b,
            IntBin::Xor => a ^ b,
            IntBin::Shl => a.wrapping_shl(b as u32),
            IntBin::ShrS => (a as i64).wrapping_shr(b as u32) as u64,
            IntBin::ShrU => a.wrapping_shr(b as u32),
            IntBin::Rotl => a.rotate_left((b % 64) as u32),
            IntBin::Rotr => a.rotate_right((b % 64) as u32),
        };
        ValLoc::ConstI64(v as i64)
    }
}
