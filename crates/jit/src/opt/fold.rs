//! The FOLD engine and CSE, a port of LuaJIT `lj_opt_fold.c`.
//!
//! It does constant folding, algebraic simplification, guard folding, array-bounds-check
//! elimination, commutative operand ordering, `BOX`/`UNBOX` pair and type-guard elimination,
//! then common-subexpression elimination over the per-opcode chains.
//!
//! # Rules
//!
//! [`RULES`] is a table of `(op, left, right) => handler` rows, written with the
//! `fold_rules!` macro, where `left`/`right` match the opcode of the instruction behind each
//! operand (constants included: `KINT`, `KFLT`, …) or `any`. As in LuaJIT the rows are tried
//! from the most to the least specific key: `(op, left, right)`, `(op, any, right)`,
//! `(op, left, any)`, `(op, any, any)`; rows with the same key in table order. A handler returns
//! [`Fx`]: `Next` (try the next row), `Retry` (it rewrote the instruction: start over), a
//! replacement reference, `Drop`, `Fail`, `Emit` (append without CSE) or `Cse`.
//!
//! Every rule keeps Python's semantics exactly, which is what the reference interpreter
//! (`ir::interp`) executes:
//!
//! - **int** values are shifted (jit-ir.md §2); constant folding evaluates every op with the
//!   interpreter's semantics, and an overflow, a zero divisor or a failed conversion of a
//!   guarded op turns into an always-failing guard (`Fail`). Arithmetic reassociation uses
//!   wrapping raw ops and never removes an overflow check.
//! - **flt** folding is bit-exact IEEE with `Value::from_f64` canonicalisation; simplifications
//!   are the ones that hold for every input incl. signed zeros and NaNs (`x * 1.0`, `x - 0.0`,
//!   `x + -0.0`, `x / 2^k` → `x * 2^-k`, `x * 2.0` → `x + x`), never `x + 0.0` or `x - x`.
//!   Rewrites changing an operand's sign must not change the sign of a propagated NaN.
//! - **Address operands stay addresses**: `AREF`/`FREF`/`IREF` are never folded into another
//!   instruction (`ALOAD`/`ISTORE`/… and the memory optimiser key on them); CSE still merges
//!   identical ones.
//! - **PHI barrier**: a rule that replaces a use of an instruction by one of that instruction's
//!   operands does not look through an instruction carrying the `PHI` flag (its value at a use
//!   in the loop body is the previous iteration's).
//!
//! # CSE
//!
//! After the rules, pure instructions, guards and address computations are looked up in
//! `chain[op]` above both operands (refs are SSA-ordered, so the walk stops early) and above
//! the op's *floor*: loads stop at the last store or call that may write memory (readonly
//! fields and `XLOAD_READONLY` only at calls), `SLOAD`s at the last `CALLG`/`CALLS` (which write
//! the frame), `OBAR` at the last allocation, `CALLA`/`CALLS`/`CALLG` or `LOOP` (a collection
//! may have run), `CARG` at `LOOP`. `POLL`, volatile loads and `th.poll` are never CSE'd.
//! Two instructions match with the same opcode, operands and base type (an earlier guarded
//! instance covers an unguarded one and vice versa).

use std::sync::LazyLock;

use abi::Value;

use super::{Folded, MemOpt, OptFlags, StoreAction, last_of};
use crate::ir::ops::{
    FPM_CEIL, FPM_F32, FPM_FLOOR, FPM_SQRT, FPM_TRUNC, UNBOX_INTS, XLOAD_READONLY, XLOAD_VALUE, XLOAD_VOLATILE,
    conv_dst,
    conv_mode, conv_src,
};
use crate::ir::types::{
    INT_LOW_MASK, INT_SHIFT, box_bits, canonical_f64, int_payload, int_raw, unbox_bits,
};
use crate::ir::{Field, IrBuf, IrError, IrIns, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS};

/// Rewrites of one instruction before CSE gives up and appends it.
const MAX_RETRIES: u32 = 32;

/// What a rule decided.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Fx {
    /// The rule does not apply: try the next one.
    Next,
    /// The rule rewrote the instruction: start the rules over.
    Retry,
    /// The instruction's value is this reference.
    Ref(IrRef),
    /// The instruction is redundant (a guard that always holds).
    Drop,
    /// The guard can never hold: append it as it is and report it.
    Fail,
    /// Append the instruction without CSE.
    Emit,
    /// Skip the remaining rules and go to CSE.
    Cse,
}

/// The operand part of a rule key.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Pat {
    /// Any operand.
    Any,
    /// A reference to an instruction or constant with this opcode.
    Op(IrOp),
    /// A literal operand with this value (also "no operand", value 0).
    Lit(u16),
}

/// A rule handler.
pub type RuleFn = fn(&mut Fold<'_>) -> Fx;

/// One row of the rule table.
#[derive(Clone, Copy)]
pub struct Rule {
    /// The opcode of the instruction being folded.
    pub op: IrOp,
    /// The pattern of operand 1.
    pub left: Pat,
    /// The pattern of operand 2.
    pub right: Pat,
    /// The handler's name (for tests and debugging).
    pub name: &'static str,
    /// The handler.
    pub f: RuleFn,
}

impl core::fmt::Debug for Rule {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "({}, {:?}, {:?}) => {}",
            self.op.name(),
            self.left,
            self.right,
            self.name
        )
    }
}

/// An operand pattern of `fold_rules!`.
macro_rules! pat {
    (any) => {
        Pat::Any
    };
    ($op:ident) => {
        Pat::Op(IrOp::$op)
    };
}

/// The rule table: `(OP | OP …, left, right) => handler;` rows, one [`Rule`] per opcode.
macro_rules! fold_rules {
    ($( ($($op:ident)|+, $l:tt, $r:tt) => $f:ident; )*) => {
        /// The FOLD rules, most specific keys are tried first (module docs).
        pub static RULES: &[Rule] = &[
            $( $( Rule {
                op: IrOp::$op,
                left: pat!($l),
                right: pat!($r),
                name: stringify!($f),
                f: $f,
            }, )+ )*
        ];
    };
}

/// The key and handler of one [`Rule`], as [`Fold::run_rules`] scans them.
#[derive(Clone, Copy)]
struct Keyed {
    left: Pat,
    right: Pat,
    f: RuleFn,
}

/// [`RULES`] by opcode, most specific key first (both operands, then the right one, then the
/// left one, then neither), each kind in table order: an instruction's rules are found
/// without scanning every other opcode's, and lie back to back.
static RULES_BY_OP: LazyLock<Box<[Box<[Keyed]>]>> = LazyLock::new(|| {
    let mut by_op: Vec<Vec<(usize, Keyed)>> = (0..IrOp::COUNT).map(|_| Vec::new()).collect();
    for rule in RULES {
        // Bit 0: the left key is `any`; bit 1: the right key is.
        let pass = usize::from(rule.left == Pat::Any) | (usize::from(rule.right == Pat::Any) << 1);
        by_op[rule.op as usize].push((pass, Keyed { left: rule.left, right: rule.right, f: rule.f }));
    }
    by_op
        .into_iter()
        .map(|mut rules| {
            rules.sort_by_key(|&(pass, _)| pass);
            rules.into_iter().map(|(_, keyed)| keyed).collect()
        })
        .collect()
});

fold_rules! {
    // ── constant folding ────────────────────────────────────────────────────────────
    (ADDOV | SUBOV | MULOV | FLOORDIV | MOD | ADD | SUB | MUL | BAND | BOR | BXOR | MIN | MAX, KINT, KINT) => kfold;
    (NEG | ABS | BNOT | CONV | BOX, KINT, any) => kfold;
    (PSHL | PSAR, KINT, KI64) => kfold;
    (ADD | SUB | MUL | DIV | MIN | MAX | MULERR, KFLT, KFLT) => kfold;
    (NEG | ABS | FPMATH | F32PACK | BSWAP | FTOI32 | CONV | BOX, KFLT, any) => kfold;
    (ADD | SUB | MUL | UMULH | BAND | BOR | BXOR | BSHL | BSHR | BSAR | MIN | MAX, KI64, KI64) => kfold;
    (NEG | ABS | BNOT | CLZ | CTZ | POPCNT | BSWAP | CONV, KI64, any) => kfold;
    (ADD | SUB | BAND | BOR | BXOR, K32, K32) => kfold;
    (CONV | F32UNPACK | BSWAP, K32, any) => kfold;
    (ADD | SUB | BSHL | BSHR, KPTR, KI64) => kfold;
    (BOX, KOBJ, any) => kfold;
    (BOX, KPRI, any) => kfold;
    (UNBOX, KVAL, any) => kfold;
    (ERRCHK, KVAL, any) => kfold_errchk;
    (ABC, KI64, KI64) => kfold_abc;

    // ── reassociation with constants ───────────────────────────────────────────────
    (ADD, ADD, KI64) => reassoc_k;
    (MUL, MUL, KI64) => reassoc_k;
    (MIN, MIN, KINT) => reassoc_minmax_k;
    (MIN, MIN, KI64) => reassoc_minmax_k;
    (MIN, MIN, KFLT) => reassoc_minmax_k;
    (MAX, MAX, KINT) => reassoc_minmax_k;
    (MAX, MAX, KI64) => reassoc_minmax_k;
    (MAX, MAX, KFLT) => reassoc_minmax_k;
    (MOD, MOD, KINT) => reassoc_mod_k;
    (MOD, MOD, KI64) => reassoc_mod_k;
    (BAND, BAND, KINT) => reassoc_k;
    (BAND, BAND, KI64) => reassoc_k;
    (BAND, BAND, K32) => reassoc_k;
    (BOR, BOR, KINT) => reassoc_k;
    (BOR, BOR, KI64) => reassoc_k;
    (BOR, BOR, K32) => reassoc_k;
    (BXOR, BXOR, KINT) => reassoc_k;
    (BXOR, BXOR, KI64) => reassoc_k;
    (BXOR, BXOR, K32) => reassoc_k;
    (BSHL, BSHL, KI64) => reassoc_shift;
    (BSHR, BSHR, KI64) => reassoc_shift;
    (BSAR, BSAR, KI64) => reassoc_shift;

    // ── identity compares of boxed values, int compares of converted ints ───────────
    (EQ | NE, BOX, BOX) => eq_box_box;
    (EQ | NE, BOX, KVAL) => eq_box_k;
    (EQ | NE, NEWLIST, NEWLIST) => eq_newlist;
    (LT | GE | LE | GT | ULT | UGE | ULE | UGT | EQ | NE, CONV, CONV) => cmp_conv;
    (LT | GE | LE | GT | ULT | UGE | ULE | UGT | EQ | NE, CONV, KFLT) => cmp_conv;

    // ── zero tests of a clamp, an exclusive or or a difference ──────────────────────
    (EQ | NE, MIN, any) => eq_min_zero;
    (EQ | NE, BXOR, any) => eq_difference_zero;
    (EQ | NE, SUB, any) => eq_difference_zero;

    // ── algebraic simplification with a constant operand ───────────────────────────
    (ADDOV | SUBOV, any, KINT) => simplify_addsub_k;
    (ADD | SUB, any, KINT) => simplify_addsub_k;
    (ADD | SUB, any, KI64) => simplify_addsub_k;
    (ADD | SUB, any, K32) => simplify_addsub_k;
    (ADD | SUB, any, KFLT) => simplify_addsub_k;
    (MULOV, any, KINT) => simplify_mul_k;
    (MUL, any, KI64) => simplify_mul_k;
    (MUL, any, KFLT) => simplify_mul_k;
    (DIV, any, KFLT) => simplify_div_k;
    (FLOORDIV, any, KINT) => simplify_floordiv_k;
    (FLOORDIV, any, KI64) => simplify_floordiv_k;
    (MOD, any, KINT) => simplify_mod_k;
    (MOD, any, KI64) => simplify_mod_k;
    (PSHL | PSAR, any, KI64) => simplify_pshift_k;
    (BAND | BOR | BXOR, any, KINT) => simplify_bit_k;
    (BAND | BOR | BXOR, any, KI64) => simplify_bit_k;
    (BAND | BOR | BXOR, any, K32) => simplify_bit_k;
    (BSHL | BSHR | BSAR, any, KI64) => simplify_shift_k;
    (BSHL | BSHR | BSAR, KI64, any) => simplify_shift_left_k;
    (BSHL | BSHR, KPTR, any) => simplify_shift_left_k;

    // ── array bounds checks ─────────────────────────────────────────────────────────
    (ABC, any, KI64) => abc_k;
    (ABC, any, ADD) => abc_fwd;
    (ABC, any, any) => abc_proven;
    (ABC, any, any) => abc_invar;
    (UGE, any, K32) => uge_k;
    (UGE, any, KI64) => uge_k;
    (UGE, any, KFLT) => uge_nonnegative;

    // ── shortcuts through an operand ────────────────────────────────────────────────
    (NEG, NEG, any) => shortcut_left;
    (BNOT, BNOT, any) => shortcut_left;
    (ABS, NEG, any) => shortcut_abs;
    (ABS, ABS, any) => shortcut_abs;
    (MUL | DIV, NEG, NEG) => shortcut_muldiv_neg;
    (ADD | SUB, any, NEG) => shortcut_addsub_neg;
    (ADD, NEG, any) => shortcut_addsub_neg;
    (ADD, SUB, any) => shortcut_addsub;
    (SUB, ADD, any) => shortcut_addsub;
    (SUB, any, ADD) => sub_offset;
    (BAND, BOR, any) => shortcut_bit_absorb;
    (BOR, BAND, any) => shortcut_bit_absorb;
    (FPMATH, CONV, any) => shortcut_fpmath;
    (FPMATH, FPMATH, any) => shortcut_fpmath;
    (FPMATH, F32UNPACK, any) => shortcut_fpmath;
    (FPMATH, ADD, any) => f32_narrow;
    (FPMATH, SUB, any) => f32_narrow;
    (FPMATH, MUL, any) => f32_narrow;
    (FPMATH, DIV, any) => f32_narrow;
    (FPMATH, FPMATH, any) => f32_narrow;
    (F32UNPACK, F32PACK, any) => f32_round_trip;
    (F32PACK, FPMATH, any) => f32_pack_rounded;
    (SELECT, any, any) => select_known;
    (SELECT, any, CARG) => select_minmax;
    (SELECT, any, CARG) => select_sign;
    (BAND, BAND, any) => reassoc_dup;
    (BOR, BOR, any) => reassoc_dup;
    (BXOR, BXOR, any) => reassoc_bxor;
    (MIN, MIN, any) => reassoc_dup_minmax;
    (MAX, MAX, any) => reassoc_dup_minmax;
    (CONV, CONV, any) => conv_conv;
    (CONV, any, any) => conv_width;

    // ── boxing and type guards ──────────────────────────────────────────────────────
    (UNBOX, BOX, any) => unbox_box;
    (BOX, UNBOX, any) => box_unbox;
    (UNBOX, any, any) => unbox_known;

    // ── write barriers ──────────────────────────────────────────────────────────────
    (OBAR, NEWTUPLE, any) => barrier_new;
    (OBAR, NEWCOMPACTDICT, any) => barrier_new;
    (OBAR, NEWLIST, any) => barrier_new;
    (OBAR, NEWOBJ, any) => barrier_new;
    (OBAR, NEWITER, any) => barrier_new;

    // ── compares and commutative operand order ──────────────────────────────────────
    (LT | GE | LE | GT | ULT | UGE | ULE | UGT | EQ | NE, any, any) => kfold_cmp;
    (LT | GE | LE | GT | ULT | UGE | ULE | UGT, any, any) => comm_comp;
    (EQ | NE, any, any) => comm_equal;
    (LT | GE | LE | GT | ULT | UGE | ULE | UGT | EQ | NE, any, any) => implied_constant_guard;
    (ADD | MUL | UMULH | ADDOV | MULOV, any, any) => comm_swap;
    (BAND | BOR, any, any) => comm_dup;
    (BXOR, any, any) => comm_bxor;
    (MIN | MAX, any, any) => comm_dup_minmax;
    (SUB | SUBOV, any, any) => sub_self;
}

/// The instruction being folded and the buffer it goes to.
pub struct Fold<'a> {
    /// The trace's IR.
    buf: &'a mut IrBuf,
    /// The passes that run.
    flags: OptFlags,
    /// The end of the recorded iteration while the loop optimisation copies it ([`fold`]).
    recorded: u16,
    /// The instruction (`prev` is 0); rules rewrite it before returning [`Fx::Retry`].
    ins: IrIns,
    /// The first error a rule met while interning a constant or expanding an instruction.
    error: Option<IrError>,
}

impl Fold<'_> {
    /// The opcode.
    const fn op(&self) -> IrOp {
        self.ins.op()
    }

    /// The result type without flags.
    const fn t(&self) -> IrType {
        self.ins.t.base()
    }

    /// Operand 1 as a reference.
    const fn a(&self) -> IrRef {
        self.ins.ref1()
    }

    /// Operand 2 as a reference.
    const fn b(&self) -> IrRef {
        self.ins.ref2()
    }

    /// The instruction behind operand 1.
    fn left(&self) -> IrIns {
        self.buf.ins(self.a())
    }

    /// The instruction behind operand 2.
    fn right(&self) -> IrIns {
        self.buf.ins(self.b())
    }

    /// The base type of `r`.
    fn ty_of(&self, r: IrRef) -> IrType {
        self.buf.ty(r).base()
    }

    /// The register contents of `r` when it is a constant.
    fn raw(&self, r: IrRef) -> Option<u64> {
        self.buf.const_raw(r)
    }

    /// True when `r` is an instruction carrying the `PHI` flag (the PHI barrier).
    fn is_phi(&self, r: IrRef) -> bool {
        !r.is_const() && self.buf.ty(r).is_phi()
    }

    /// The constant of type `t` with register contents `raw`; `None` for a type that has no
    /// constant form (`bool`, `nil`) or when the buffer is full (the error is kept and
    /// reported when the rule returns).
    fn kraw(&mut self, t: IrType, raw: u64) -> Option<IrRef> {
        let t = t.base();
        let buf = &mut *self.buf;
        let interned = match t.0 {
            1..=3 => Ok(IrBuf::kpri(t)),
            5 => buf.kint(int_payload(raw)),
            6 => buf.kflt(f64::from_bits(raw)),
            14 => buf.kval(raw),
            15 => buf.kptr(raw),
            16 => buf.ki64(raw as i64),
            17..=20 => buf.k32(t, normalize(t, raw) as u32),
            _ if t.is_heap() => buf.kobj(t, raw),
            _ => return None,
        };
        match interned {
            Ok(r) => Some(r),
            Err(error) => {
                if self.error.is_none() {
                    self.error = Some(error);
                }
                None
            }
        }
    }

    /// The `i64` constant `value` (see [`Fold::kraw`]).
    fn ki64(&mut self, value: i64) -> Option<IrRef> {
        self.kraw(IrType::I64, value as u64)
    }

    /// The `flt` constant `value` (see [`Fold::kraw`]).
    fn kflt(&mut self, value: f64) -> Option<IrRef> {
        self.kraw(IrType::FLT, value.to_bits())
    }

    /// [`Fx::Ref`] of the constant of type `t` holding `raw`, or [`Fx::Next`] when there is
    /// no such constant.
    fn konst(&mut self, t: IrType, raw: u64) -> Fx {
        self.kraw(t, raw).map_or(Fx::Next, Fx::Ref)
    }

    /// Rewrites the instruction to `op op1 op2` (same type) and asks for a retry.
    const fn set(&mut self, op: IrOp, op1: u16, op2: u16) -> Fx {
        self.ins.o = op as u8;
        self.ins.op1 = op1;
        self.ins.op2 = op2;
        Fx::Retry
    }

    /// Emits a primitive of a pure expansion through the same FOLD and CSE passes.
    fn emit_pure(&mut self, op: IrOp, t: IrType, a: IrRef, b: u16) -> Result<IrRef, IrError> {
        match fold(self.buf, self.flags, None, self.recorded, IrIns::new(op, t, a.0, b))? {
            Folded::Ref(r) => Ok(r),
            _ => unreachable!("unguarded arithmetic must yield a value"),
        }
    }

    /// The rule key of the instruction: the opcodes behind its reference operands, the
    /// literal values of the others.
    fn key(&self) -> (Pat, Pat) {
        let info = self.op().info();
        let pat = |mode: Operand, value: u16| {
            if mode == Operand::Ref && value != 0 {
                Pat::Op(self.buf.op(IrRef(value)))
            } else {
                Pat::Lit(value)
            }
        };
        (pat(info.op1, self.ins.op1), pat(info.op2, self.ins.op2))
    }

    /// Runs the rules once, from the most to the least specific key.
    fn run_rules(&mut self) -> Fx {
        let rules = &RULES_BY_OP[self.op() as usize];
        if rules.is_empty() {
            return Fx::Next;
        }
        let (left, right) = self.key();
        for rule in rules {
            if (rule.left == Pat::Any || rule.left == left)
                && (rule.right == Pat::Any || rule.right == right)
            {
                let fx = (rule.f)(self);
                if fx != Fx::Next || self.error.is_some() {
                    return fx;
                }
            }
        }
        Fx::Next
    }
}

/// Folds `ins` into `buf` with the passes `flags`, then CSEs or appends what remains.
/// `recorded` is the end of the recorded iteration while the loop optimisation copies it
/// after `LOOP`, else 0 ([`super::Opt`]'s `recorded`, [`carried_target`]).
///
/// # Errors
/// The buffer is full.
pub fn fold(
    buf: &mut IrBuf,
    flags: OptFlags,
    mem: Option<&mut (dyn MemOpt + 'static)>,
    recorded: u16,
    ins: IrIns,
) -> Result<Folded, IrError> {
    let mut cx = Fold {
        buf,
        flags,
        recorded,
        ins: IrIns { prev: 0, ..ins },
        error: None,
    };
    if flags.contains(OptFlags::FOLD) {
        let mut retries = 0;
        loop {
            let fx = cx.run_rules();
            if let Some(error) = cx.error {
                return Err(error);
            }
            match fx {
                Fx::Next | Fx::Cse => break,
                Fx::Retry => {
                    retries += 1;
                    if retries >= MAX_RETRIES {
                        break;
                    }
                }
                Fx::Ref(r) => return Ok(Folded::Ref(r)),
                Fx::Drop => return Ok(Folded::Drop),
                Fx::Fail => return append(cx.buf, cx.ins).map(Folded::Fail),
                Fx::Emit => return append(cx.buf, cx.ins).map(Folded::Ref),
            }
        }
    }
    finish(cx.buf, flags, mem, recorded, cx.ins)
}

/// Appends `ins` without CSE.
fn append(buf: &mut IrBuf, ins: IrIns) -> Result<IrRef, IrError> {
    buf.emit(ins.op(), ins.t, ins.op1, ins.op2)
}

/// The memory optimiser, CSE or a plain append for an instruction no rule folded.
fn finish(
    buf: &mut IrBuf,
    flags: OptFlags,
    mut mem: Option<&mut (dyn MemOpt + 'static)>,
    recorded: u16,
    ins: IrIns,
) -> Result<Folded, IrError> {
    let op = ins.op();
    let class = op.info().class;
    if op.is_memory_store() && flags.contains(OptFlags::DSE)
        && let Some(mem) = mem.as_deref_mut()
        && mem.store(buf, ins)? == StoreAction::Drop
    {
        return Ok(Folded::Drop);
    }
    // Neither forwarding nor CSE may replace a volatile read.
    if op == IrOp::POLL
        || (op == IrOp::XLOAD && ins.op2 & XLOAD_VOLATILE != 0)
        || (op == IrOp::FLOAD && ins.op2 == Field::ThPoll as u16)
    {
        return append(buf, ins).map(Folded::Ref);
    }
    if class == OpClass::Load
        && op != IrOp::SLOAD
        && flags.contains(OptFlags::FWD)
        && let Some(mem) = mem
        && let Some(r) = mem.load(buf, ins)?
    {
        return Ok(Folded::Ref(r));
    }
    if op == IrOp::OBAR
        && flags.contains(OptFlags::DSE)
        && !crate::opt::mem::barrier_needed(buf, ins.ref1())
    {
        return Ok(Folded::Drop);
    }
    if op == IrOp::ABAR && flags.contains(OptFlags::DSE) {
        let slot = buf.ins(ins.ref2());
        let header = buf.chain(IrOp::LOOP);
        // A checked barrier may have started with an untyped input. If loop replay
        // now supplies a freshly boxed immediate, it cannot add a GC edge. Do not
        // use a pre-roll box: its value may be replaced by a loop-carried PHI.
        if slot.op() == IrOp::CARG
            && header != IrRef::NONE_OPERAND
            && slot.ref2() > header
            && crate::opt::mem::immediate_value(buf, slot.ref2())
        {
            return Ok(Folded::Drop);
        }
    }
    let cse_able = matches!(
        class,
        OpClass::Guard | OpClass::Pure | OpClass::Addr | OpClass::Load
    ) || op == IrOp::OBAR;
    if cse_able
        && flags.contains(OptFlags::CSE)
        && let Some(r) = cse_find(buf, ins, by_kind_floor(buf, ins), |r| {
            !carries(buf, ins) || carried_target(buf, recorded, r)
        })
    {
        // An earlier identical barrier or guard covers this one; every other instruction
        // (`CARG` included, nil-typed but referenced by its call) yields the earlier ref.
        return Ok(if class == OpClass::Guard || op == IrOp::OBAR {
            Folded::Drop
        } else {
            Folded::Ref(r)
        });
    }
    append(buf, ins).map(Folded::Ref)
}

const COLLECTING: &[IrOp] = opcodes_where!(op => op.may_collect());
/// Collecting ops that can run code: a sinkable allocation's collection queues finalizers for
/// the next poll and frees nothing the trace can still reach.
const RUNS_CODE: &[IrOp] = opcodes_where!(op => op.may_collect() && !op.is_sinkable());
const CLOBBERS: &[IrOp] =
    opcodes_where!(op => op.may_collect() || op.is_memory_store() || op.is_atomic() || matches!(op, IrOp::LREV));

/// A write barrier cannot cover a later iteration or survive a collection.
fn last_gc_step(buf: &IrBuf) -> u16 {
    buf.chain(IrOp::LOOP).0.max(last_of(buf, COLLECTING))
}

/// Ops other than helpers and raw stores after which a dict-only load
/// ([`crate::ir::Effects::reads_only_dicts`]) must be repeated. A sinkable allocation's
/// collection changes no dict.
const DICT_CLOBBERS: &[IrOp] = opcodes_where!(op => !matches!(op, IrOp::CALLA | IrOp::CALLS | IrOp::XSTORE)
    && (op.is_memory_store() || matches!(op, IrOp::LREV | IrOp::CALLG) || (op.may_collect() && !op.is_sinkable())));

/// The CSE floor of a helper call that reads only dict memory: the last [`DICT_CLOBBERS`] op,
/// raw store, or helper call that may write a dict ([`crate::ir::Effects::may_write_dicts`]).
/// A raw store of the realm's xorshift state, or a call confined to unrelated memory, leaves it valid.
fn dict_load_floor(buf: &IrBuf) -> u16 {
    let mut floor = last_of(buf, DICT_CLOBBERS);
    let mut r = buf.chain(IrOp::XSTORE).0;
    while r > floor && r >= REF_BIAS {
        let store = buf.ins(IrRef(r));
        if !super::mem::realm_random_addr(buf, store.ref1()) {
            floor = r;
            break;
        }
        r = store.prev;
    }
    for op in [IrOp::CALLA, IrOp::CALLS] {
        let mut r = buf.chain(op).0;
        while r > floor && r >= REF_BIAS {
            let call = buf.ins(IrRef(r));
            let writes = crate::helpers::table()
                .get(usize::from(call.op2))
                .is_none_or(|info| info.effects.may_write_dicts());
            if writes {
                floor = r;
                break;
            }
            r = call.prev;
        }
    }
    floor
}

fn reads_only_dicts(ins: IrIns) -> bool {
    ins.op() == IrOp::CALLL
        && crate::helpers::table().get(usize::from(ins.op2)).is_some_and(|info| info.effects.reads_only_dicts())
}

fn buffer_layout_query(ins: IrIns) -> bool {
    ins.op() == IrOp::CALLL && matches!(crate::ir::CallId(ins.op2), crate::helpers::BUFFER_AT | crate::helpers::BUFFER_LEN)
}

/// The lowest ref an earlier copy of nonvolatile `ins` may have to replace it (module docs).
fn cse_floor(buf: &IrBuf, ins: IrIns) -> u16 {
    by_kind_floor(buf, ins).max(carried_floor(buf, ins))
}

/// In the loop body, `LOOP` when an operand of `ins` is a loop-carried value (a `PHI`
/// candidate), else 0: the floor above every pre-`LOOP` instruction, whose copies of `ins`
/// may not all stand in for it ([`carried_target`]).
fn carried_floor(buf: &IrBuf, ins: IrIns) -> u16 {
    if carries(buf, ins) { buf.chain(IrOp::LOOP).0 } else { 0 }
}

/// Whether an operand of `ins` is a loop-carried value (a `PHI` candidate): in the body it is
/// the value of the current iteration, while a pre-`LOOP` instruction over it read the first.
fn carries(buf: &IrBuf, ins: IrIns) -> bool {
    let info = ins.op().info();
    let carried =
        |mode: Operand, r: u16| mode == Operand::Ref && r >= REF_BIAS && buf.ty(IrRef(r)).is_phi();
    carried(info.op1, ins.op1) || carried(info.op2, ins.op2)
}

/// Whether `r`, an earlier copy of an instruction over a loop-carried value, computes what the
/// body's copy does. One in the body does. A pre-`LOOP` one does only when it is carried as
/// well: an instruction of the recorded iteration (below `recorded`, during the loop
/// optimisation's copy, which then gives it a `PHI` of its own body copy, LuaJIT's way to find
/// loop-carried values), or one already flagged as a `PHI`. The loop-entry proofs between the
/// recorded iteration and `LOOP` run once: a proof's `CONV` of a range iterator's first
/// `current` once stood in for the body's conversion of the item, which then indexed the
/// first item on every pass.
fn carried_target(buf: &IrBuf, recorded: u16, r: u16) -> bool {
    r > buf.chain(IrOp::LOOP).0 || r < recorded || buf.ty(IrRef(r)).is_phi()
}

/// [`cse_floor`] by the kind of access `ins` makes.
fn by_kind_floor(buf: &IrBuf, ins: IrIns) -> u16 {
    let readonly_field = || Field::from_u16(ins.op2).is_some_and(Field::readonly);
    match ins.op() {
        IrOp::SLOAD => last_of(buf, &[IrOp::CALLG, IrOp::CALLS]),
        // Neither an element store, a pure CALLN (e.g. fma) nor an allocation can resize
        // or release the owner, which each access keeps alive (`USE`). An unrelated
        // borrowing helper still ends reuse below.
        IrOp::CALLL if buffer_layout_query(ins) => last_of(buf, RUNS_CODE),
        IrOp::CALLL if reads_only_dicts(ins) => dict_load_floor(buf),
        IrOp::FLOAD if readonly_field() => last_of(buf, COLLECTING),
        IrOp::XLOAD if ins.op2 & XLOAD_READONLY != 0 => last_of(buf, COLLECTING),
        IrOp::FLOAD
        | IrOp::ALOAD
        | IrOp::ILOAD
        | IrOp::XLOAD
        | IrOp::DPROBE
        | IrOp::TPROBE
        | IrOp::LPRESENT
        | IrOp::CALLL => last_of(buf, CLOBBERS),
        IrOp::OBAR => last_gc_step(buf),
        IrOp::CARG => buf.chain(IrOp::LOOP).0,
        _ => 0,
    }
}

/// An earlier instruction identical to `ins` (opcode, operands, base type) above both
/// operands and `floor` whose ref `admits`.
fn cse_find(buf: &IrBuf, ins: IrIns, floor: u16, admits: impl Fn(u16) -> bool) -> Option<IrRef> {
    let limit = ins.op1.max(ins.op2).max(floor);
    let layout = buffer_layout_query(ins);
    let mut r = buf.chain(ins.op()).0;
    while r > limit && r >= REF_BIAS {
        let old = buf.ins(IrRef(r));
        if layout && !buffer_layout_query(old) && old.op2 != crate::helpers::natives::BUFFER_INDEX_I32.0 {
            // Another provider can borrow the storage. Reacquire the transient pointer.
            return None;
        }
        if old.op1 == ins.op1 && old.op2 == ins.op2 && old.t.base() == ins.t.base() && admits(r) {
            return Some(IrRef(r));
        }
        r = old.prev;
    }
    None
}

// ── evaluation (the reference interpreter's semantics, jit-ir.md §3.3) ──────────────────

/// The outcome of evaluating an instruction on constants.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Eval {
    /// The result's register contents.
    Val(u64),
    /// The guard fails.
    Fails,
    /// Not folded.
    Unknown,
}

/// Keeps the meaningful bits of a raw narrow type.
const fn normalize(t: IrType, bits: u64) -> u64 {
    match t.base().0 {
        17 => bits as i32 as i64 as u64,
        18 => bits & 0xffff_ffff,
        19 => bits & 0xffff,
        20 => bits & 0xff,
        _ => bits,
    }
}

/// f64 of raw bits.
const fn f(bits: u64) -> f64 {
    f64::from_bits(bits)
}

/// Canonical bits of an f64 result.
const fn fr(value: f64) -> u64 {
    canonical_f64(value.to_bits())
}

/// Python floor division of payloads; `None` for a zero divisor.
const fn floor_div(p: i64, q: i64) -> Option<i64> {
    if q == 0 {
        return None;
    }
    let quotient = p / q;
    if p % q != 0 && ((p < 0) != (q < 0)) {
        Some(quotient - 1)
    } else {
        Some(quotient)
    }
}

/// Python modulo of payloads (sign of the divisor); `None` for a zero divisor.
const fn py_mod(p: i64, q: i64) -> Option<i64> {
    if q == 0 {
        return None;
    }
    let rem = p % q;
    if rem != 0 && ((rem < 0) != (q < 0)) {
        Some(rem + q)
    } else {
        Some(rem)
    }
}

/// Python `p << count` on payloads; `None` for a negative count or a result outside the
/// immediate range.
fn py_shl(p: i64, count: i64) -> Option<u64> {
    if count < 0 {
        return None;
    }
    if p == 0 {
        return Some(0);
    }
    if count >= 64 {
        return None;
    }
    let payload = i64::try_from(i128::from(p) << count).ok()?;
    int_raw(payload)
}

/// `Some(v)` as a value, `None` as a failing guard.
const fn checked(value: Option<u64>) -> Eval {
    match value {
        Some(v) => Eval::Val(v),
        None => Eval::Fails,
    }
}

/// Evaluates `op` with result type `t` (flags included) on the register contents `a` (of
/// type `a_t`) and `b` (operand 2's contents, or its literal).
fn eval(op: IrOp, t: IrType, a_t: IrType, a: u64, b: u64) -> Eval {
    let base = t.base();
    if base == IrType::F32 || a_t.base() == IrType::F32 {
        // No `f32` constants: a narrowed constant stays a `CONV flt.f32` of its `KFLT`.
        return Eval::Unknown;
    }
    let int = base == IrType::INT;
    let flt = base == IrType::FLT;
    let wide = |value: Option<i64>| checked(value.map(|v| v as u64));
    match op {
        IrOp::ADD if flt => Eval::Val(fr(f(a) + f(b))),
        IrOp::SUB if flt => Eval::Val(fr(f(a) - f(b))),
        IrOp::MUL if flt => Eval::Val(fr(f(a) * f(b))),
        IrOp::DIV => Eval::Val(fr(f(a) / f(b))),
        IrOp::MULERR => Eval::Val(fr(f(a).mul_add(f(b), -(f(a) * f(b))))),
        IrOp::ADD => Eval::Val(normalize(base, a.wrapping_add(b))),
        IrOp::SUB => Eval::Val(normalize(base, a.wrapping_sub(b))),
        IrOp::MUL if int => Eval::Val(a.wrapping_mul(int_payload(b) as u64)),
        IrOp::MUL => Eval::Val(normalize(base, a.wrapping_mul(b))),
        IrOp::UMULH => Eval::Val(crate::ir::types::umulh(a, b)),
        IrOp::NEG if flt => Eval::Val(fr(-f(a))),
        IrOp::NEG if int => wide((a as i64).checked_neg()),
        IrOp::NEG => Eval::Val(normalize(base, a.wrapping_neg())),
        IrOp::ABS if flt => Eval::Val(fr(f(a).abs())),
        IrOp::ABS if int => wide((a as i64).checked_abs()),
        IrOp::ABS => Eval::Val((a as i64).wrapping_abs() as u64),
        IrOp::MIN if flt => Eval::Val(if f(b) < f(a) { b } else { a }),
        IrOp::MAX if flt => Eval::Val(if f(b) > f(a) { b } else { a }),
        IrOp::MIN => Eval::Val(if (b as i64) < (a as i64) { b } else { a }),
        IrOp::MAX => Eval::Val(if (b as i64) > (a as i64) { b } else { a }),
        IrOp::F32PACK => Eval::Val(u64::from((f(a) as f32).to_bits())),
        IrOp::F32UNPACK => Eval::Val(fr(f64::from(f32::from_bits(a as u32)))),
        IrOp::BSWAP => {
            let bits = crate::ir::types::byte_swap(base, a);
            // KFLT cannot represent arbitrary NaN payloads, and an endian store may read them.
            if flt && Value::from_f64(f(bits)).to_bits() != bits { Eval::Unknown } else { Eval::Val(bits) }
        }
        IrOp::FTOI32 => Eval::Val(u64::from(vm::js_runtime::js_to_int32_f64(f(a)) as u32)),
        IrOp::FPMATH => {
            let x = f(a);
            let y = match b as u16 {
                FPM_FLOOR => x.floor(),
                FPM_CEIL => x.ceil(),
                FPM_TRUNC => x.trunc(),
                FPM_SQRT => x.sqrt(),
                FPM_F32 => f64::from(x as f32),
                _ => return Eval::Unknown,
            };
            Eval::Val(fr(y))
        }
        IrOp::ADDOV => wide((a as i64).checked_add(b as i64)),
        IrOp::SUBOV => wide((a as i64).checked_sub(b as i64)),
        IrOp::MULOV => wide((a as i64).checked_mul(int_payload(b))),
        IrOp::FLOORDIV => checked(floor_div(int_payload(a), int_payload(b)).and_then(int_raw)),
        IrOp::MOD => checked(py_mod(int_payload(a), int_payload(b)).and_then(int_raw)),
        IrOp::BAND => Eval::Val(normalize(base, a & b)),
        IrOp::BOR => Eval::Val(normalize(base, a | b)),
        IrOp::BXOR => Eval::Val(normalize(base, a ^ b)),
        IrOp::BNOT if int => Eval::Val(a ^ !INT_LOW_MASK),
        IrOp::BNOT => Eval::Val(normalize(base, !a)),
        IrOp::CLZ if b == 32 => Eval::Val(u64::from((a as u32).leading_zeros())),
        IrOp::CLZ => Eval::Val(u64::from(a.leading_zeros())),
        IrOp::CTZ if b == 32 => Eval::Val(u64::from((a as u32).trailing_zeros())),
        IrOp::CTZ => Eval::Val(u64::from(a.trailing_zeros())),
        IrOp::BSHL => Eval::Val(normalize(base, a << (b & 63))),
        IrOp::BSHR => Eval::Val(normalize(base, a >> (b & 63))),
        IrOp::BSAR => Eval::Val(normalize(base, ((a as i64) >> (b & 63)) as u64)),
        IrOp::PSHL => checked(py_shl(int_payload(a), b as i64)),
        IrOp::PSAR => {
            let count = b as i64;
            if count < 0 {
                Eval::Fails
            } else {
                checked(int_raw(int_payload(a) >> count.min(63)))
            }
        }
        IrOp::CONV => eval_conv(b as u16, a),
        IrOp::BOX => box_bits(a_t, a).map_or(Eval::Unknown, Eval::Val),
        IrOp::UNBOX => match unbox_bits(base, a, b as u16 == UNBOX_INTS) {
            Some(raw) => Eval::Val(raw),
            None if t.is_guard() => Eval::Fails,
            None => Eval::Unknown,
        },
        _ => Eval::Unknown,
    }
}

/// `CONV` by mode.
fn eval_conv(mode: u16, a: u64) -> Eval {
    match (conv_src(mode).0, conv_dst(mode).0) {
        (5, 6) => Eval::Val(fr(int_payload(a) as f64)),
        (4, 5) => checked(int_raw(i64::from(a & 1 == 1))),
        (6, 5) => {
            let x = f(a);
            if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.3e18 {
                checked(int_raw(x as i64))
            } else {
                Eval::Fails
            }
        }
        (5, 16) => Eval::Val(int_payload(a) as u64),
        (16..=20, 5) => checked(int_raw(a as i64)),
        (16, 6) => Eval::Val(fr(a as i64 as f64)),
        (14 | 17..=20, 16) => Eval::Val(a),
        (16, 17) => Eval::Val(a as i32 as i64 as u64),
        (16, 18) => Eval::Val(a & 0xffff_ffff),
        (16, 19) => Eval::Val(a & 0xffff),
        (16, 20) => Eval::Val(a & 0xff),
        _ => Eval::Unknown,
    }
}

/// Whether the compare `op` holds for operands of type `t` with contents `a` and `b`.
fn eval_cmp(op: IrOp, t: IrType, a: u64, b: u64) -> bool {
    if t.base() == IrType::FLT {
        use core::cmp::Ordering::{Equal, Greater, Less};
        let order = f(a).partial_cmp(&f(b));
        return match op {
            IrOp::LT => order == Some(Less),
            IrOp::GE => matches!(order, Some(Greater | Equal)),
            IrOp::LE => matches!(order, Some(Less | Equal)),
            IrOp::GT => order == Some(Greater),
            IrOp::ULT => matches!(order, None | Some(Less)),
            IrOp::UGE => matches!(order, None | Some(Greater | Equal)),
            IrOp::ULE => matches!(order, None | Some(Less | Equal)),
            IrOp::UGT => matches!(order, None | Some(Greater)),
            IrOp::EQ => order == Some(Equal),
            _ => order != Some(Equal),
        };
    }
    let unsigned_order = t.base() == IrType::PTR;
    let (sa, sb) = (a as i64, b as i64);
    match op {
        IrOp::LT if !unsigned_order => sa < sb,
        IrOp::GE if !unsigned_order => sa >= sb,
        IrOp::LE if !unsigned_order => sa <= sb,
        IrOp::GT if !unsigned_order => sa > sb,
        IrOp::LT | IrOp::ULT => a < b,
        IrOp::GE | IrOp::UGE => a >= b,
        IrOp::LE | IrOp::ULE => a <= b,
        IrOp::GT | IrOp::UGT => a > b,
        IrOp::EQ => a == b,
        _ => a != b,
    }
}

/// Whether the ordering compare `op` holds when both operands are the same non-NaN value
/// (`GE LE UGE ULE`; LuaJIT's `(o ^ (o >> 1)) & 1`).
const fn holds_on_equal(op: IrOp) -> bool {
    let o = op as u8;
    (o ^ (o >> 1)) & 1 == 1
}

/// The bit of every `Value` class (none, false, true, int, flt, then the heap kinds) a value
/// of type `t` may be; with `ints`, an int also accepts the two bools.
const fn accept(t: IrType, ints: bool) -> u16 {
    const NONE: u16 = 1;
    const FALSE: u16 = 2;
    const TRUE: u16 = 4;
    const INT: u16 = 8;
    const FLT: u16 = 16;
    match t.base().0 {
        1 => NONE,
        2 => FALSE,
        3 => TRUE,
        4 => FALSE | TRUE,
        5 if ints => INT | FALSE | TRUE,
        5 => INT,
        6 => FLT,
        n @ 7..=13 => 1 << (n - 2),
        _ => u16::MAX,
    }
}

/// All-ones register contents of a bitwise type (`int` keeps its low 17 bits clear).
const fn all_ones(t: IrType) -> u64 {
    if t.base().0 == IrType::INT.0 {
        !INT_LOW_MASK
    } else {
        normalize(t, u64::MAX)
    }
}

// ── rules ───────────────────────────────────────────────────────────────────────────────

/// Evaluates an instruction whose reference operands are all constants.
fn kfold(cx: &mut Fold<'_>) -> Fx {
    let ins = cx.ins;
    let b = if ins.op().info().op2 == Operand::Ref {
        cx.raw(cx.b())
    } else {
        Some(u64::from(ins.op2))
    };
    let (Some(a), Some(b)) = (cx.raw(cx.a()), b) else {
        return Fx::Next;
    };
    let a_t = cx.ty_of(cx.a());
    match eval(ins.op(), ins.t, a_t, a, b) {
        Eval::Val(raw) => cx.konst(ins.t, raw),
        Eval::Fails => Fx::Fail,
        Eval::Unknown => Fx::Next,
    }
}

/// `ERRCHK` of a constant: dropped unless it is `Value::ERR`.
fn kfold_errchk(cx: &mut Fold<'_>) -> Fx {
    match cx.raw(cx.a()) {
        Some(bits) if bits == Value::ERR.to_bits() => Fx::Fail,
        Some(_) => Fx::Drop,
        None => Fx::Next,
    }
}

/// `ABC` of a constant length and index.
fn kfold_abc(cx: &mut Fold<'_>) -> Fx {
    match (cx.raw(cx.a()), cx.raw(cx.b())) {
        (Some(len), Some(index)) if index < len => Fx::Drop,
        (Some(_), Some(_)) => Fx::Fail,
        _ => Fx::Next,
    }
}

/// A compare of two constants of the same type: dropped or always failing.
fn kfold_cmp(cx: &mut Fold<'_>) -> Fx {
    let (a, b) = (cx.a(), cx.b());
    let (Some(x), Some(y)) = (cx.raw(a), cx.raw(b)) else {
        return Fx::Next;
    };
    let t = cx.ty_of(a);
    if t != cx.ty_of(b) {
        return Fx::Next;
    }
    if eval_cmp(cx.op(), t, x, y) {
        Fx::Drop
    } else {
        Fx::Fail
    }
}

/// `(x o k1) o k2 ==> x o (k1 o k2)` for wrapping `ADD`/`MUL` and the bit operations.
fn reassoc_k(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    let t = cx.t();
    if cx.is_phi(cx.a()) || left.t.base() != t {
        return Fx::Next;
    }
    match cx.op() {
        IrOp::ADD if t != IrType::I64 && t != IrType::PTR => return Fx::Next,
        IrOp::MUL if t != IrType::I64 => return Fx::Next,
        _ => {}
    }
    let (Some(k1), Some(k2)) = (cx.raw(left.ref2()), cx.raw(cx.b())) else {
        return Fx::Next;
    };
    let (k, kt) = match cx.op() {
        IrOp::ADD => (k1.wrapping_add(k2), IrType::I64),
        IrOp::MUL => (k1.wrapping_mul(k2), IrType::I64),
        IrOp::BAND => (k1 & k2, t),
        IrOp::BOR => (k1 | k2, t),
        _ => (k1 ^ k2, t),
    };
    cx.kraw(kt, k)
        .map_or(Fx::Next, |k| cx.set(cx.op(), left.op1, k.0))
}

/// A nested min/max needs only the better constant. For floats, retain the first constant
/// on ties (including opposite signed zeros), and ignore NaNs as the second operand does.
fn reassoc_minmax_k(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    if cx.is_phi(cx.a()) || left.t.base() != cx.t() {
        return Fx::Next;
    }
    let (Some(k1), Some(k2)) = (cx.raw(left.ref2()), cx.raw(cx.b())) else {
        return Fx::Next;
    };
    let t = cx.t();
    let test = if cx.op() == IrOp::MIN { IrOp::LT } else { IrOp::GT };
    let k = if (t == IrType::FLT && f(k1).is_nan()) || eval_cmp(test, t, k2, k1) {
        cx.b()
    } else {
        left.ref2()
    };
    cx.set(cx.op(), left.op1, k.0)
}

/// A successful Python remainder is already between zero and the divisor, excluding the
/// divisor, so taking the remainder by that same nonzero divisor again is the identity.
fn reassoc_mod_k(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    if !cx.is_phi(cx.a()) && left.op2 == cx.ins.op2 && divisor_k(cx).is_some_and(|k| k != 0) {
        Fx::Ref(cx.a())
    } else {
        Fx::Next
    }
}

/// `(x o k1) o k2 ==> x o (k1 + k2)` for raw shifts of `i64`/`ptr`; a combined left or
/// logical shift past 63 is 0, an arithmetic one saturates at 63.
fn reassoc_shift(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    let t = cx.t();
    if cx.is_phi(cx.a()) || !(t == IrType::I64 || t == IrType::PTR) || left.t.base() != t {
        return Fx::Next;
    }
    let (Some(k1), Some(k2)) = (cx.raw(left.ref2()), cx.raw(cx.b())) else {
        return Fx::Next;
    };
    let mut k = (k1 & 63) + (k2 & 63);
    if k > 63 {
        if cx.op() == IrOp::BSAR {
            k = 63;
        } else {
            return cx.konst(t, 0);
        }
    }
    cx.ki64(k as i64)
        .map_or(Fx::Next, |k| cx.set(cx.op(), left.op1, k.0))
}

/// `EQ/NE (BOX a) (BOX b) ==> EQ/NE a b` for the same non-float type (boxing is injective
/// per type; a float compare would be IEEE instead of bitwise).
fn eq_box_box(cx: &mut Fold<'_>) -> Fx {
    let (left, right) = (cx.left(), cx.right());
    if cx.is_phi(cx.a()) || cx.is_phi(cx.b()) {
        return Fx::Next;
    }
    let t = cx.ty_of(left.ref1());
    if t != cx.ty_of(right.ref1()) || t == IrType::FLT {
        return Fx::Next;
    }
    cx.set(cx.op(), left.op1, right.op1)
}

/// Like [`super::mem::obj_alias`], distinct fresh allocations cannot alias. Only look
/// through allocations in this iteration, never a loop-carried reference.
fn eq_newlist(cx: &mut Fold<'_>) -> Fx {
    let (a, b) = (cx.a(), cx.b());
    if a == b || a.min(b) <= cx.buf.chain(IrOp::LOOP) || cx.is_phi(a) || cx.is_phi(b) {
        return Fx::Next;
    }
    if cx.op() == IrOp::NE {
        Fx::Drop
    } else {
        Fx::Fail
    }
}

/// `EQ/NE (BOX a) K ==> EQ/NE a K'` when the constant is of `a`'s type; a fixed outcome when
/// it is of another type.
fn eq_box_k(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let x = cx.left().ref1();
    let t = cx.ty_of(x);
    let Some(bits) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    if !t.is_value() || t == IrType::VAL {
        return Fx::Next;
    }
    match unbox_bits(t, bits, false) {
        // Identity of two floats is a bit compare, not the float compare `EQ flt` would be.
        Some(_) if t == IrType::FLT => Fx::Next,
        Some(raw) => cx
            .kraw(t, raw)
            .map_or(Fx::Next, |k| cx.set(cx.op(), x.0, k.0)),
        None if cx.op() == IrOp::EQ => Fx::Fail,
        None => Fx::Drop,
    }
}

/// Whether `r` is the integer constant 0 (`int` or a raw integer type).
fn int_zero(cx: &Fold<'_>, r: IrRef) -> bool {
    let t = cx.ty_of(r);
    (t == IrType::INT || t.is_raw_int()) && cx.raw(r) == Some(0)
}

/// `MIN(v, c) == 0` for a constant `c >= 1` is `v == 0` (`NE` alike): below 0 the minimum is
/// `v`, from 1 on at least 1. A char of the Latin-1 table compared with a one-character
/// constant in a loop body is `MIN(unit ^ point, 1) != 0` (`record::access`).
fn eq_min_zero(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) || !int_zero(cx, cx.b()) {
        return Fx::Next;
    }
    let min = cx.left();
    let at_least_one = cx.raw(min.ref2()).is_some_and(|c| c.cast_signed() >= 1);
    if !at_least_one {
        return Fx::Next;
    }
    cx.set(cx.op(), min.op1, cx.ins.op2)
}

/// An integer XOR or wrapping difference is zero exactly when the two operands are equal.
fn eq_difference_zero(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) || !int_zero(cx, cx.b()) {
        return Fx::Next;
    }
    let x = cx.left();
    cx.set(cx.op(), x.op1, x.op2)
}

/// Compare through exact, injective conversions. Only the float compare's unordered
/// variants must change opcode: neither converted int nor an exact int constant is NaN.
fn cmp_conv(cx: &mut Fold<'_>) -> Fx {
    let (left, right) = (cx.left(), cx.right());
    if cx.is_phi(cx.a()) || cx.is_phi(cx.b()) {
        return Fx::Next;
    }
    let op = cx.op();
    match (conv_src(left.op2), conv_dst(left.op2)) {
        (IrType::INT, IrType::FLT) => {
            let b = if right.op() == IrOp::KFLT {
                let Some(bits) = cx.raw(cx.b()) else {
                    return Fx::Next;
                };
                let k = f(bits);
                let n = k as i64;
                let Some(b) = int_raw(n)
                    .filter(|_| n as f64 == k)
                    .and_then(|raw| cx.kraw(IrType::INT, raw))
                else {
                    return Fx::Next;
                };
                b.0
            } else if right.op2 == left.op2 {
                right.op1
            } else {
                return Fx::Next;
            };
            let signed = match op {
                IrOp::ULT => IrOp::LT,
                IrOp::UGE => IrOp::GE,
                IrOp::ULE => IrOp::LE,
                IrOp::UGT => IrOp::GT,
                op => op,
            };
            cx.set(signed, left.op1, b)
        }
        (IrType::INT, IrType::I64) if right.op() == IrOp::CONV && right.op2 == left.op2 => {
            // The shift preserves both signed and unsigned order on representable ints.
            cx.set(op, left.op1, right.op1)
        }
        (IrType::I64, IrType::INT)
            if right.op() == IrOp::CONV && right.op2 == left.op2
                && matches!(op, IrOp::EQ | IrOp::NE) =>
        {
            cx.set(op, left.op1, right.op1)
        }
        _ => Fx::Next,
    }
}

/// `x + 0`, `x - 0` (ints and raw), `x + -0.0`, `x - 0.0` (floats) are `x`; a subtraction of a
/// constant becomes an addition of its negation (also for `SUBOV`, unless the negation
/// leaves the int range, and for floats unless the constant is NaN).
fn simplify_addsub_k(cx: &mut Fold<'_>) -> Fx {
    let t = cx.t();
    let op = cx.op();
    let Some(k) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    let sub = matches!(op, IrOp::SUB | IrOp::SUBOV);
    let add = if op == IrOp::SUBOV {
        IrOp::ADDOV
    } else {
        IrOp::ADD
    };
    let a = cx.ins.op1;
    if t == IrType::FLT {
        let x = f(k);
        if (sub && k == 0.0_f64.to_bits()) || (!sub && k == (-0.0_f64).to_bits()) {
            return Fx::Ref(cx.a());
        }
        if sub && !x.is_nan() {
            return cx
                .kflt(-x)
                .map_or(Fx::Next, |negated| cx.set(IrOp::ADD, a, negated.0));
        }
        return Fx::Next;
    }
    if k == 0 {
        return Fx::Ref(cx.a());
    }
    if !sub {
        return Fx::Next;
    }
    let negated = match cx.ty_of(cx.b()).0 {
        5 => int_raw(int_payload(k).wrapping_neg()).and_then(|raw| cx.kraw(IrType::INT, raw)),
        16 => cx.ki64((k as i64).wrapping_neg()),
        _ => None,
    };
    negated.map_or(Fx::Next, |negated| cx.set(add, a, negated.0))
}

/// Multiplications by 0, ±1, 2 and raw signed powers of two; float negation only when
/// multiplying cannot propagate a NaN with its sign intact.
fn simplify_mul_k(cx: &mut Fold<'_>) -> Fx {
    let t = cx.t();
    let Some(k) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    let a = cx.ins.op1;
    if t == IrType::FLT {
        let x = f(k);
        return if x == 1.0 {
            Fx::Ref(cx.a())
        } else if x == -1.0 && !cx.is_phi(cx.a()) && non_nan(cx, cx.a()) {
            cx.set(IrOp::NEG, a, 0)
        } else if x == 2.0 {
            cx.set(IrOp::ADD, a, a)
        } else {
            Fx::Next
        };
    }
    let (value, add) = if cx.op() == IrOp::MULOV {
        (int_payload(k), IrOp::ADDOV)
    } else {
        (k as i64, IrOp::ADD)
    };
    match value {
        0 => cx.konst(t, 0),
        1 => Fx::Ref(cx.a()),
        -1 => cx.set(IrOp::NEG, a, 0),
        2 => cx.set(add, a, a),
        // Raw shifts and negation wrap just like multiplication. MULOV needs an overflow check.
        _ if cx.op() == IrOp::MUL && value.unsigned_abs().is_power_of_two() => {
            let shift = value.trailing_zeros();
            let Some(count) = cx.ki64(i64::from(shift)) else {
                return Fx::Next;
            };
            if value > 0 || shift == 63 {
                return cx.set(IrOp::BSHL, a, count.0);
            }
            match cx.emit_pure(IrOp::BSHL, t, IrRef(a), count.0) {
                Ok(left) => cx.set(IrOp::NEG, left.0, 0),
                Err(error) => {
                    cx.error = Some(error);
                    Fx::Next
                }
            }
        }
        _ => Fx::Next,
    }
}

/// `x / 1.0 ==> x`, `x / -1.0 ==> -x` for non-NaNs, and `x / 2^k ==> x * 2^-k` when the
/// reciprocal is an exact normal number (both round the same real value).
fn simplify_div_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    let x = f(k);
    if x == 1.0 {
        return Fx::Ref(cx.a());
    }
    if x == -1.0 && !cx.is_phi(cx.a()) && non_nan(cx, cx.a()) {
        return cx.set(IrOp::NEG, cx.ins.op1, 0);
    }
    let mantissa = k & 0x000f_ffff_ffff_ffff;
    let exponent = (k >> 52) & 0x7ff;
    let recip = 1.0 / x;
    if mantissa == 0 && exponent != 0 && exponent != 0x7ff && recip.is_normal() {
        let a = cx.ins.op1;
        return cx
            .kflt(recip)
            .map_or(Fx::Next, |recip| cx.set(IrOp::MUL, a, recip.0));
    }
    Fx::Next
}

/// The constant divisor of a `FLOORDIV`/`MOD` (operand 2): an `int` payload or an `i64`.
fn divisor_k(cx: &Fold<'_>) -> Option<i64> {
    let k = cx.raw(cx.b())?;
    Some(if cx.t() == IrType::I64 {
        k.cast_signed()
    } else {
        int_payload(k)
    })
}

/// `log2(k)` for a power of two `k >= 2`.
const fn power_of_two(k: i64) -> Option<u32> {
    if k >= 2 && k & (k - 1) == 0 {
        Some(k.trailing_zeros())
    } else {
        None
    }
}

/// `x // 0` always fails, `x // 1 ==> x`, `x // -1 ==> -x` on `int` (failing on the same
/// overflow), `x // 2^n ==> x >> n`: Python's shift rounds toward minus infinity like its
/// floor division. Other constant divisors with magnitude at least two use a raw shift or
/// reciprocal multiply and round down.
fn simplify_floordiv_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = divisor_k(cx) else {
        return Fx::Next;
    };
    match k {
        0 => Fx::Fail,
        1 => Fx::Ref(cx.a()),
        -1 if cx.t() == IrType::INT => cx.set(IrOp::NEG, cx.ins.op1, 0),
        2.. => {
            let Some(shift) = power_of_two(k) else {
                return lower_divmod(cx, k);
            };
            let a = cx.ins.op1;
            cx.ki64(i64::from(shift))
                .map_or(Fx::Next, |count| cx.set(IrOp::PSAR, a, count.0))
        }
        ..=-2 => lower_divmod(cx, k),
        _ => Fx::Next,
    }
}

/// `x % 0` always fails, `x % 1` and `x % -1` are 0, `x % 2^n ==> x & (2^n - 1)`: in two's
/// complement the low bits are the remainder of the floor division for either sign of `x`
/// (on a shifted `int` the mask is shifted too, so the tag bits stay clear). The mask cannot
/// fail, so the guard bit goes. Other divisors share the floor-divided quotient.
fn simplify_mod_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = divisor_k(cx) else {
        return Fx::Next;
    };
    let t = cx.t();
    match k {
        0 => Fx::Fail,
        1 | -1 => cx.konst(t, 0),
        2.. => {
            if power_of_two(k).is_none() {
                return lower_divmod(cx, k);
            }
            let mask = if t == IrType::I64 {
                Some((k - 1).cast_unsigned())
            } else {
                int_raw(k - 1)
            };
            let Some(mask) = mask.and_then(|raw| cx.kraw(t, raw)) else {
                return Fx::Next;
            };
            cx.ins.t = cx.ins.t.without(IrType::GUARD);
            cx.set(IrOp::BAND, cx.ins.op1, mask.0)
        }
        ..=-2 => lower_divmod(cx, k),
    }
}

/// Lowers division by a constant of magnitude at least two. An expansion that runs out of
/// space fails the enclosing fold, rather than falling back after emitting a partial result.
fn lower_divmod(cx: &mut Fold<'_>, d: i64) -> Fx {
    match emit_divmod(cx, d) {
        Ok(r) => Fx::Ref(r),
        Err(error) => {
            cx.error = Some(error);
            Fx::Next
        }
    }
}

/// For `s = floor(log2(d))` and `m = ceil(2**(64+s) / d)`, the reciprocal error at any
/// `0 <= n <= 2**63` is strictly less than `1/d`: `n * (m*d - 2**(64+s)) < 2**(64+s)`.
/// Thus `(n*m) >> (64+s)` is exactly `n // d` for the positive divisor magnitude `d`.
/// Complement a negative numerator and the resulting quotient to round down. Both operations
/// use the same unboxed quotient so CSE can share it, independent of their order.
fn emit_divmod(cx: &mut Fold<'_>, d: i64) -> Result<IrRef, IrError> {
    use IrOp::{BAND, BNOT, BSAR, BSHR, BXOR, CONV, MUL, NEG, SUB, UMULH};
    let (wide, shifted) = (IrType::I64, IrType::INT);
    let magnitude = d.unsigned_abs();
    let s = magnitude.ilog2();
    let int = cx.t() == shifted;
    let mut x = cx.a();
    // JS's integer remainder guards the dividend's sign to preserve negative zero.
    let nonnegative = d > 0 && has_bound(cx, x, cx.t(), IrOp::GE, 0);
    if int {
        x = cx.emit_pure(CONV, wide, x, conv_mode(shifted, wide))?;
    }
    let (numerator, sign) = if nonnegative {
        (x, None)
    } else {
        let shift = cx.buf.ki64(63)?;
        let (numerator, sign_source) = if d > 0 {
            (x, x)
        } else {
            let neg = cx.emit_pure(NEG, wide, x, 0)?;
            // For a negative divisor the numerator is -x. Only wide MIN wraps on
            // negation; keep its 2^63 as an unsigned magnitude, not a negative numerator.
            let sign_source = if int {
                neg
            } else {
                let not_x = cx.emit_pure(BNOT, wide, x, 0)?;
                cx.emit_pure(BAND, wide, neg, not_x.0)?
            };
            (neg, sign_source)
        };
        (numerator, Some(cx.emit_pure(BSAR, wide, sign_source, shift.0)?))
    };
    let n = if let Some(sign) = sign {
        cx.emit_pure(BXOR, wide, numerator, sign.0)?
    } else {
        numerator
    };
    let shift = cx.buf.ki64(i64::from(s))?;
    let hi = if magnitude.is_power_of_two() {
        n
    } else {
        let magic = (1_u128 << (64 + s)).div_ceil(u128::from(magnitude)) as u64;
        let magic = cx.buf.ki64(magic.cast_signed())?;
        cx.emit_pure(UMULH, wide, n, magic.0)?
    };
    let abs_q = cx.emit_pure(BSHR, wide, hi, shift.0)?;
    let mut result = if let Some(sign) = sign {
        cx.emit_pure(BXOR, wide, abs_q, sign.0)?
    } else {
        abs_q
    };
    if cx.op() == IrOp::MOD {
        // The product can overflow; wrapping both operations yields the exact remainder.
        let divisor = cx.buf.ki64(d)?;
        let product = cx.emit_pure(MUL, wide, result, divisor.0)?;
        result = cx.emit_pure(SUB, wide, x, product.0)?;
    }
    if int {
        // Both results have magnitude below the immediate-int overflow boundary.
        result = cx.emit_pure(CONV, shifted, result, conv_mode(wide, shifted))?;
    }
    Ok(result)
}

/// Python shifts by a constant: a negative count always fails and zero is the identity. A
/// positive right shift on a wide `i64` is a raw arithmetic shift, capped at 63 (for any i64,
/// `>> 63` equals Python's shift by any larger count).
fn simplify_pshift_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = cx.raw(cx.b()).map(u64::cast_signed) else {
        return Fx::Next;
    };
    match k {
        ..0 => Fx::Fail,
        0 => Fx::Ref(cx.a()),
        // `int` keeps its `PSAR`: the op carries a mandatory guard (the negative-count exit),
        // so clearing it would produce IR the verifier rejects.
        _ if cx.op() == IrOp::PSAR && cx.t() == IrType::I64 => {
            let Some(count) = cx.ki64(k.min(63)) else {
                return Fx::Next;
            };
            cx.ins.t = cx.ins.t.without(IrType::GUARD);
            cx.set(IrOp::BSAR, cx.ins.op1, count.0)
        }
        _ => Fx::Next,
    }
}

/// Bit operations with 0 or all ones; `x ^ -1 ==> ~x`.
fn simplify_bit_k(cx: &mut Fold<'_>) -> Fx {
    let t = cx.t();
    let Some(k) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    let ones = all_ones(t);
    match cx.op() {
        IrOp::BAND if k == 0 => cx.konst(t, 0),
        // The width and prefix bits of a one-character str of the Latin-1 table are 0 (a
        // one-byte compact str; only its ASCII and interned bits vary).
        IrOp::BAND
            if k & !u64::from(6 | objects::string::Str::PREFIX_FLAG) == 0
                && table_char_state(cx.buf, cx.a()) =>
        {
            cx.konst(t, 0)
        }
        IrOp::BAND | IrOp::BOR | IrOp::BXOR
            if (k == ones && cx.op() == IrOp::BAND) || (k == 0 && cx.op() != IrOp::BAND) =>
        {
            Fx::Ref(cx.a())
        }
        IrOp::BOR if k == ones => cx.konst(t, ones),
        IrOp::BXOR if k == ones && (t == IrType::INT || t == IrType::I64) => {
            cx.set(IrOp::BNOT, cx.ins.op1, 0)
        }
        _ => Fx::Next,
    }
}

/// Whether `r` is `CONV u32.i64 (FLOAD c str.state)` of a Latin-1 table str `c`.
fn table_char_state(buf: &IrBuf, r: IrRef) -> bool {
    if r.is_const() || r < IrRef::FIRST || buf.op(r) != IrOp::CONV {
        return false;
    }
    let load = buf.ins(buf.ins(r).ref1());
    load.op() == IrOp::FLOAD
        && load.op2 == crate::ir::Field::StrState as u16
        && crate::opt::mem::table_char(buf, load.ref1()).is_some()
}

/// Raw shifts by a constant: a count of 0 (mod 64) is the identity, larger counts are masked.
fn simplify_shift_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    let masked = k & 63;
    if masked == 0 {
        return Fx::Ref(cx.a());
    }
    if masked != k {
        let a = cx.ins.op1;
        return cx
            .ki64(masked as i64)
            .map_or(Fx::Next, |masked| cx.set(cx.op(), a, masked.0));
    }
    Fx::Next
}

/// Shifting 0 gives 0; arithmetically shifting -1 gives -1.
fn simplify_shift_left_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = cx.raw(cx.a()) else {
        return Fx::Next;
    };
    if k == 0 || (cx.op() == IrOp::BSAR && k == u64::MAX) {
        Fx::Ref(cx.a())
    } else {
        Fx::Next
    }
}

/// `ABC len, k` against an earlier `ABC len, k2` (unsigned constants); see [`widen_k`].
fn abc_k(cx: &mut Fold<'_>) -> Fx {
    if !cx.flags.contains(OptFlags::ABC) || cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    widen_k(cx)
}

/// The guard `UGE x, k` against an earlier `UGE x, k2` (unsigned constants, such as the
/// inline-slot count checks of consecutive attribute loads); see [`widen_k`].
fn uge_k(cx: &mut Fold<'_>) -> Fx {
    if !cx.ins.t.is_guard() || cx.is_phi(cx.a()) || cx.raw(cx.a()).is_some() {
        return Fx::Next;
    }
    widen_k(cx)
}

/// A check `op x, k` that holds when `x >= k` (unsigned; `ABC` and the `UGE` guard) after an
/// earlier `op x, k2` with a constant of the same type: dropped when `k <= k2`, otherwise the
/// earlier check is widened to `k` and this one dropped (LuaJIT `abc_k`). Widening moves an
/// exit earlier, which is always correct; it costs only on paths with `k2 <= x < k`, which now
/// leave at the earlier check instead of the later one. Checks on different sides of `LOOP`
/// are never widened: the loop optimiser may roll the body back to a copy that would miss the
/// change. The widened check keeps its snapshot.
fn widen_k(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = cx.raw(cx.b()) else {
        return Fx::Next;
    };
    let (x, kt) = (cx.ins.op1, cx.ty_of(cx.b()));
    let loop_ref = cx.buf.chain(IrOp::LOOP).0;
    let mut r = cx.buf.chain(cx.op()).0;
    while r > x && r >= REF_BIAS {
        let old = cx.buf.ins(IrRef(r));
        if old.op1 == x
            && old.t.is_guard()
            && cx.ty_of(old.ref2()) == kt
            && let Some(k2) = cx.raw(old.ref2())
        {
            if k <= k2 {
                return Fx::Drop;
            }
            if (loop_ref < REF_BIAS || r > loop_ref)
                && let Some(ins) = cx.buf.ins_mut(IrRef(r))
            {
                ins.op2 = cx.ins.op2;
                return Fx::Drop;
            }
        }
        r = old.prev;
    }
    Fx::Next
}

/// `ABC len, (i + k) + (-k)` is dropped when `ABC len, i` was checked (LuaJIT `abc_fwd`, the
/// `t[i-1]` forwarding case across PHIs).
fn abc_fwd(cx: &mut Fold<'_>) -> Fx {
    if !cx.flags.contains(OptFlags::ABC) {
        return Fx::Next;
    }
    let index = cx.right();
    if index.ref1().is_const() {
        return Fx::Next;
    }
    let inner = cx.buf.ins(index.ref1());
    if inner.op() != IrOp::ADD {
        return Fx::Next;
    }
    let (Some(k2), Some(k1)) = (cx.raw(index.ref2()), cx.raw(inner.ref2())) else {
        return Fx::Next;
    };
    if k1.wrapping_add(k2) != 0 {
        return Fx::Next;
    }
    let (len, i) = (cx.ins.op1, inner.op1);
    let limit = len.max(i);
    let mut r = cx.buf.chain(IrOp::ABC).0;
    while r > limit && r >= REF_BIAS {
        let old = cx.buf.ins(IrRef(r));
        if old.op1 == len && old.op2 == i {
            return Fx::Drop;
        }
        r = old.prev;
    }
    Fx::Next
}

/// Split a widened payload into its base and a constant offset, modulo the int
/// payload width. Don't look through pre-roll definitions when folding the body.
fn index_offset(buf: &IrBuf, index: IrRef, lp: IrRef) -> Option<(IrRef, i64)> {
    if index <= lp || index.is_const() {
        return None;
    }
    let conv = buf.ins(index);
    if conv.op() != IrOp::CONV || conv.op2 != conv_mode(IrType::INT, IrType::I64) {
        return None;
    }
    let key = conv.ref1();
    if key > lp {
        let ins = buf.ins(key);
        let k = |r| super::narrow::integer_constant(buf, r);
        let pair = match ins.op() {
            IrOp::ADD | IrOp::ADDOV => k(ins.ref2()).map(|d| (ins.ref1(), d))
                .or_else(|| k(ins.ref1()).map(|d| (ins.ref2(), d))),
            IrOp::SUB | IrOp::SUBOV => k(ins.ref2()).map(|d| (ins.ref1(), -d)),
            _ => None,
        };
        if let Some(pair) = pair {
            return Some(pair);
        }
    }
    Some((key, 0))
}

/// A nonnegative widened int index also fits if a higher offset from the same
/// base passed the *same length*. The offset distance is at most INT_MAX:
/// starting at the nonnegative index and adding that distance cannot wrap
/// through an entire payload. Crossing the sign bit only makes the earlier
/// index larger in the unsigned order used by ABC.
fn earlier_offset_covers(cx: &Fold<'_>, len: IrRef, index: IrRef) -> bool {
    let lp = cx.buf.chain(IrOp::LOOP);
    let Some((base, offset)) = index_offset(cx.buf, index, lp) else { return false };
    let floor = lp.max(len).max(base);
    let mut r = cx.buf.chain(IrOp::ABC);
    while r > floor {
        let ins = cx.buf.ins(r);
        if ins.ref1() == len
            && let Some((other, d)) = index_offset(cx.buf, ins.ref2(), lp)
            && other == base && (0..=Value::INT_MAX).contains(&(d - offset))
        {
            return true;
        }
        r = IrRef(ins.prev);
    }
    false
}

/// Prove an index is below the unsigned length from its producer or from dominating
/// signed guards. The latter must prove both nonnegativity and the strict upper bound.
fn abc_proven(cx: &mut Fold<'_>) -> Fx {
    if !cx.flags.contains(OptFlags::ABC) {
        return Fx::Next;
    }
    let (len, index) = (cx.a(), cx.b());
    let limit = cx.raw(len);
    if let Some(limit) = limit
        && !cx.is_phi(index)
    {
        let ins = cx.right();
        let bounded = match ins.op() {
            IrOp::BAND => cx
                .raw(ins.ref1())
                .or_else(|| cx.raw(ins.ref2()))
                .is_some_and(|mask| mask < limit),
            IrOp::MOD => cx
                .raw(ins.ref2())
                .is_some_and(|k| k.cast_signed() > 0 && k <= limit),
            IrOp::CONV => ins.op2 == conv_mode(IrType::U8, IrType::I64) && limit >= 256,
            _ => false,
        };
        if bounded {
            return Fx::Drop;
        }
    }
    let wide = IrType::I64;
    if !has_bound(cx, index, wide, IrOp::GE, 0) {
        return Fx::Next;
    }
    if earlier_offset_covers(cx, len, index) {
        return Fx::Drop;
    }
    if let Some(limit) = limit {
        return if has_bound(cx, index, wide, IrOp::LT, limit) {
            Fx::Drop
        } else {
            Fx::Next
        };
    }
    let floor = len.max(index).max(cx.buf.chain(IrOp::LOOP));
    for (op, a, b) in [(IrOp::LT, index, len), (IrOp::GT, len, index)] {
        let mut r = cx.buf.chain(op);
        while r > floor {
            let old = cx.buf.ins(r);
            if old.t.is_guard() && old.ref1() == a && old.ref2() == b {
                return Fx::Drop;
            }
            r = IrRef(old.prev);
        }
    }
    Fx::Next
}

/// An `ABC` in the loop body whose length and index are both loop-invariant (defined before
/// `LOOP`, not PHI operands) repeats a check the pre-roll already passed.
fn abc_invar(cx: &mut Fold<'_>) -> Fx {
    let loop_ref = cx.buf.chain(IrOp::LOOP).0;
    if !cx.flags.contains(OptFlags::ABC) || loop_ref < REF_BIAS {
        return Fx::Next;
    }
    let (a, b) = (cx.a(), cx.b());
    if a.0 < loop_ref && b.0 < loop_ref && !cx.is_phi(a) && !cx.is_phi(b) {
        Fx::Drop
    } else {
        Fx::Next
    }
}

/// `-(-x) ==> x`, `~~x ==> x`.
fn shortcut_left(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    Fx::Ref(cx.left().ref1())
}

/// `abs(-x) ==> abs(x)`, `abs(abs(x)) ==> abs(x)`.
fn shortcut_abs(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let left = cx.left();
    if left.op() == IrOp::ABS {
        return Fx::Ref(cx.a());
    }
    cx.set(IrOp::ABS, left.op1, 0)
}

/// Two negations cancel in a product or quotient. Floats need finite operands to avoid
/// changing propagated NaN signs, and division also needs to rule out `0 / 0`.
fn shortcut_muldiv_neg(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) || cx.is_phi(cx.b()) {
        return Fx::Next;
    }
    let (a, b) = (cx.left().ref1(), cx.right().ref1());
    if cx.t().is_fp()
        && (!finite_float(cx, a) || !finite_float(cx, b)
            || (cx.op() == IrOp::DIV && !nonzero_float(cx, a) && !nonzero_float(cx, b)))
    {
        return Fx::Next;
    }
    cx.set(cx.op(), a.0, b.0)
}

/// Swap addition and subtraction through a negation. A float form needs finite operands
/// to avoid a propagated or generated NaN; signed zeros follow the same arithmetic.
fn shortcut_addsub_neg(cx: &mut Fold<'_>) -> Fx {
    let (a, b) = (cx.a(), cx.b());
    let (op, x, y) = if cx.right().op() == IrOp::NEG && !cx.is_phi(b) {
        let op = if cx.op() == IrOp::ADD { IrOp::SUB } else { IrOp::ADD };
        (op, a, cx.right().ref1())
    } else if cx.op() == IrOp::ADD && cx.left().op() == IrOp::NEG && !cx.is_phi(a) {
        (IrOp::SUB, b, cx.left().ref1())
    } else {
        return Fx::Next;
    };
    if cx.t().is_fp() && !(finite_float(cx, x) && finite_float(cx, y)) {
        return Fx::Next;
    }
    cx.set(op, x.0, y.0)
}

/// `(x - y) + y` and `(x + y) - y` are `x` under wrapping arithmetic.
fn shortcut_addsub(cx: &mut Fold<'_>) -> Fx {
    if cx.t().is_fp() || cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let left = cx.left();
    if left.ref2() == cx.b() {
        Fx::Ref(left.ref1())
    } else if cx.op() == IrOp::SUB && cx.t() != IrType::PTR && left.ref1() == cx.b() {
        Fx::Ref(left.ref2())
    } else {
        Fx::Next
    }
}

/// `x - (y + k) ==> (x - y) + -k` for raw `i64`s whose `x - y` is already computed: an
/// unrolled loop's iterations index from one counter (`last - (i + 1)` next to `last - i`).
fn sub_offset(cx: &mut Fold<'_>) -> Fx {
    let right = cx.right();
    if cx.t() != IrType::I64 || right.t.base() != IrType::I64 || cx.is_phi(cx.b()) || !cx.flags.contains(OptFlags::CSE) {
        return Fx::Next;
    }
    let Some(k) = cx.raw(right.ref2()) else { return Fx::Next };
    let probe = IrIns::new(IrOp::SUB, IrType::I64, cx.ins.op1, right.op1);
    let buf: &IrBuf = cx.buf;
    let recorded = cx.recorded;
    let Some(difference) = cse_find(buf, probe, 0, |r| {
        !carries(buf, probe) || carried_target(buf, recorded, r)
    }) else {
        return Fx::Next;
    };
    match cx.ki64((k as i64).wrapping_neg()) {
        Some(negated) => cx.set(IrOp::ADD, difference.0, negated.0),
        None => Fx::Next,
    }
}

/// `(x | y) & x ==> x`, `(x & y) | x ==> x` (likewise for `y`).
fn shortcut_bit_absorb(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    let b = cx.b();
    if !cx.is_phi(cx.a()) && (left.ref1() == b || left.ref2() == b) {
        Fx::Ref(b)
    } else {
        Fx::Next
    }
}

/// Floor, ceil, trunc and f32 rounding are idempotent; an exactly converted int already has
/// no fraction; a widened binary32 value (`F32UNPACK`, `CONV f32.flt`) is already rounded to
/// binary32 (a NaN among them keeps its bits through `fcvt` both ways).
fn shortcut_fpmath(cx: &mut Fold<'_>) -> Fx {
    if !matches!(cx.ins.op2, FPM_FLOOR | FPM_CEIL | FPM_TRUNC | FPM_F32) || cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let left = cx.left();
    match left.op() {
        IrOp::CONV if left.op2 == conv_mode(IrType::INT, IrType::FLT) && cx.ins.op2 != FPM_F32 => {
            Fx::Ref(cx.a())
        }
        IrOp::CONV | IrOp::F32UNPACK
            if cx.ins.op2 == FPM_F32
                && (left.op() == IrOp::F32UNPACK || left.op2 == conv_mode(IrType::F32, IrType::FLT)) =>
        {
            Fx::Ref(cx.a())
        }
        IrOp::FPMATH if left.op2 == cx.ins.op2 => Fx::Ref(cx.a()),
        _ => Fx::Next,
    }
}

/// Where the binary32 form of a `flt` operand of [`f32_narrow`] comes from, without adding
/// work to the trace.
#[derive(Clone, Copy)]
enum Narrow {
    /// The `f32` value a `CONV f32.flt` widened.
    Ready(IrRef),
    /// The `u32` `XLOAD` an `F32UNPACK` widened, read again as `f32` (`ldr s`); nothing
    /// may have written memory since it.
    Load(IrIns),
    /// A `KFLT` exact in binary32: `CONV flt.f32` of it, loop-invariant.
    Const(IrRef),
}

/// The binary32 form of `r`, if it is exactly a binary32 value and has one for free.
fn narrowable(cx: &Fold<'_>, r: IrRef) -> Option<Narrow> {
    if let Some(bits) = cx.raw(r) {
        let x = f(bits);
        return (cx.ty_of(r) == IrType::FLT && !x.is_nan() && f64::from(x as f32).to_bits() == bits)
            .then_some(Narrow::Const(r));
    }
    if cx.is_phi(r) {
        return None;
    }
    let ins = cx.buf.ins(r);
    match ins.op() {
        IrOp::CONV if ins.op2 == conv_mode(IrType::F32, IrType::FLT) => Some(Narrow::Ready(ins.ref1())),
        IrOp::F32UNPACK => {
            let u = ins.ref1();
            if u.is_const() || cx.is_phi(u) {
                return None;
            }
            let load = cx.buf.ins(u);
            (load.op() == IrOp::XLOAD
                && load.op2 & (XLOAD_VOLATILE | XLOAD_VALUE) == 0
                && cse_floor(cx.buf, load) < u.0)
                .then_some(Narrow::Load(load))
        }
        _ => None,
    }
}

/// `FPMATH (op a b) f32 ==> CONV f32.flt (op.f32 a' b')` for `op` in `ADD SUB MUL DIV` and
/// `FPMATH sqrt` when `a` and `b` are binary32 values whose `f32` forms are free
/// ([`narrowable`]): rounding the double result of one of these operations on binary32
/// operands to binary32 is the binary32 operation (53 ≥ 2·24 + 2 bits), overflow,
/// subnormals and signed zeros included, and the NaN it propagates is the same operand's
/// (the operand order is kept: `comm_swap` leaves `f32` alone). Snapshots keep the `flt`
/// value: the `CONV`.
fn f32_narrow(cx: &mut Fold<'_>) -> Fx {
    if cx.ins.op2 != FPM_F32 || cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let x = cx.left();
    let unary = x.op() == IrOp::FPMATH;
    if x.t.base() != IrType::FLT || (unary && x.op2 != FPM_SQRT) {
        return Fx::Next;
    }
    let Some(a) = narrowable(cx, x.ref1()) else {
        return Fx::Next;
    };
    let b = if unary {
        None
    } else {
        match narrowable(cx, x.ref2()) {
            Some(b) => Some(b),
            None => return Fx::Next,
        }
    };
    let narrow = |cx: &mut Fold<'_>, how: Narrow| -> Result<IrRef, IrError> {
        match how {
            Narrow::Ready(r) => Ok(r),
            Narrow::Load(load) => cx.emit_pure(IrOp::XLOAD, IrType::F32, load.ref1(), load.op2),
            Narrow::Const(k) => cx.emit_pure(IrOp::CONV, IrType::F32, k, conv_mode(IrType::FLT, IrType::F32)),
        }
    };
    let narrowed = (|| {
        let a = narrow(cx, a)?;
        let op2 = match b {
            Some(b) => narrow(cx, b)?.0,
            None => FPM_SQRT,
        };
        cx.emit_pure(x.op(), IrType::F32, a, op2)
    })();
    match narrowed {
        Ok(r) => cx.set(IrOp::CONV, r.0, conv_mode(IrType::F32, IrType::FLT)),
        Err(error) => {
            cx.error.get_or_insert(error);
            Fx::Next
        }
    }
}

/// `F32UNPACK (F32PACK x) ==> FPMATH x f32`: binary32 rounding without the trip through raw
/// bits (the pack's other uses keep it). No NaN canonicalization is lost: `x` is canonical
/// (`FPM_F32`).
fn f32_round_trip(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let x = cx.left().op1;
    cx.set(IrOp::FPMATH, x, FPM_F32)
}

/// `F32PACK (FPMATH x f32) ==> F32PACK x`: rounding to binary32 twice rounds once.
fn f32_pack_rounded(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    if cx.is_phi(cx.a()) || left.op2 != FPM_F32 {
        return Fx::Next;
    }
    cx.set(IrOp::F32PACK, left.op1, 0)
}

/// `SELECT c (CARG x x) ==> x`; a condition that compares two constants, or one non-float
/// value with itself, picks its value.
fn select_known(cx: &mut Fold<'_>) -> Fx {
    let pair = cx.right();
    if pair.op1 == pair.op2 {
        return Fx::Ref(pair.ref1());
    }
    let cond = cx.left();
    let Some(predicate) = cond.op().predicate() else {
        return Fx::Next;
    };
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let (x, y) = (cond.ref1(), cond.ref2());
    let t = cx.ty_of(x);
    let holds = if x == y && t != IrType::FLT {
        matches!(predicate, IrOp::EQ | IrOp::LE)
    } else if let (Some(a), Some(b)) = (cx.raw(x), cx.raw(y))
        && t == cx.ty_of(y)
    {
        eval_cmp(predicate, t, a, b)
    } else {
        return Fx::Next;
    };
    Fx::Ref(if holds { pair.ref1() } else { pair.ref2() })
}

/// `SELECT (CMPLT/CMPLE x y) (CARG x y) ==> MIN x y` and with swapped arms `==> MAX x y`,
/// for signed integer types (`int`, `i64`; never `flt`, where NaN and `-0.0` differ).
fn select_minmax(cx: &mut Fold<'_>) -> Fx {
    let t = cx.t();
    if !matches!(t, IrType::INT | IrType::I64) || cx.is_phi(cx.a()) || cx.is_phi(cx.b()) {
        return Fx::Next;
    }
    let cond = cx.left();
    if !matches!(cond.op(), IrOp::CMPLT | IrOp::CMPLE) {
        return Fx::Next;
    }
    let (x, y) = (cond.ref1(), cond.ref2());
    if cx.ty_of(x) != t || cx.ty_of(y) != t {
        return Fx::Next;
    }
    let pair = cx.right();
    let (a, b) = (pair.ref1(), pair.ref2());
    if a == x && b == y {
        cx.set(IrOp::MIN, x.0, y.0)
    } else if a == y && b == x {
        cx.set(IrOp::MAX, x.0, y.0)
    } else {
        Fx::Next
    }
}

/// `SELECT c (CARG (x <= 0) (0 <= x)) ==> 0 <= SELECT c (CARG -x x)` for a float `x`, also
/// with the arms swapped and with `<` for both: `x <= 0` is `0 <= -x` (NaN fails both, both
/// zeros pass both), so one compare of the selected sign replaces a compare per arm and the
/// select of their results.
fn select_sign(cx: &mut Fold<'_>) -> Fx {
    if cx.t() != IrType::BOOL || cx.is_phi(cx.b()) {
        return Fx::Next;
    }
    let pair = cx.right();
    // `(op, x, zero, negated)`: arm `r` is `x op 0` (negated) or `0 op x`.
    let sign_test = |cx: &Fold<'_>, r: IrRef| {
        if r.is_const() || cx.is_phi(r) {
            return None;
        }
        let ins = cx.buf.ins(r);
        if !matches!(ins.op(), IrOp::CMPLE | IrOp::CMPLT) {
            return None;
        }
        let zero = |k: IrRef| cx.ty_of(k) == IrType::FLT && cx.raw(k).is_some_and(|raw| raw << 1 == 0);
        let (x, y) = (ins.ref1(), ins.ref2());
        if zero(y) && !x.is_const() {
            Some((ins.op(), x, y, true))
        } else if zero(x) && !y.is_const() {
            Some((ins.op(), y, x, false))
        } else {
            None
        }
    };
    let (Some(left), Some(right)) = (sign_test(cx, pair.ref1()), sign_test(cx, pair.ref2())) else {
        return Fx::Next;
    };
    if left.0 != right.0 || left.1 != right.1 || left.3 == right.3 || cx.ty_of(left.1) != IrType::FLT {
        return Fx::Next;
    }
    let (op, x, zero) = (left.0, left.1, left.2);
    let selected = cx.emit_pure(IrOp::NEG, IrType::FLT, x, 0).and_then(|neg| {
        let (a, b) = if left.3 { (neg, x) } else { (x, neg) };
        let arms = cx.emit_pure(IrOp::CARG, IrType::NIL, a, b.0)?;
        cx.emit_pure(IrOp::SELECT, IrType::FLT, cx.a(), arms.0)
    });
    match selected {
        Ok(selected) => cx.set(op, zero.0, selected.0),
        Err(error) => {
            cx.error = Some(error);
            Fx::Next
        }
    }
}

/// `(a o b) o a ==> a o b`, `(a o b) o b ==> a o b` for `BAND`/`BOR`.
fn reassoc_dup(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    let b = cx.ins.op2;
    if !cx.is_phi(cx.a()) && (b == left.op1 || b == left.op2) {
        Fx::Ref(cx.a())
    } else {
        Fx::Next
    }
}

/// `(a ^ b) ^ a ==> b`, `(a ^ b) ^ b ==> a`.
fn reassoc_bxor(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let left = cx.left();
    let b = cx.ins.op2;
    if b == left.op1 {
        Fx::Ref(left.ref2())
    } else if b == left.op2 {
        Fx::Ref(left.ref1())
    } else {
        Fx::Next
    }
}

/// `min(min(a, b), b) ==> min(a, b)` (also `max`).
fn reassoc_dup_minmax(cx: &mut Fold<'_>) -> Fx {
    if !cx.is_phi(cx.a()) && cx.ins.op2 == cx.left().op2 {
        Fx::Ref(cx.a())
    } else {
        Fx::Next
    }
}

/// Signed and unsigned width facts known about an `i64` IR value without crossing `PHI`s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WidthFact {
    /// No width bound known.
    None,
    /// Value is already sign-extended from 32 bits (`i32::MIN..=i32::MAX`).
    I32,
    /// Value is already zero-extended from 32 bits (`0..=u32::MAX`).
    U32,
    /// Value is in `0..=i32::MAX` (fits both signed and unsigned 32-bit without changing bits).
    U31,
}

impl WidthFact {
    /// True when the value already fits in an immediate 47-bit signed `int`.
    const fn fits_int(self) -> bool {
        !matches!(self, Self::None)
    }

    /// True when sign-extending the low 32 bits is an identity.
    const fn is_i32(self) -> bool {
        matches!(self, Self::I32 | Self::U31)
    }

    /// True when zero-extending the low 32 bits is an identity.
    const fn is_u32(self) -> bool {
        matches!(self, Self::U32 | Self::U31)
    }

    /// Meet for bitwise `&`/`|`/`^` of two values with facts `a` and `b`.
    const fn bitwise(op: IrOp, a: Self, b: Self) -> Self {
        match (op, a, b) {
            // Bitwise AND with a u31 clears bit 31 and all upper bits.
            (IrOp::BAND, Self::U31, _) | (IrOp::BAND, _, Self::U31) => Self::U31,
            // Bitwise AND with a u32 clears bits 32..63; with two u32s it stays u32.
            (IrOp::BAND, Self::U32, _) | (IrOp::BAND, _, Self::U32) => Self::U32,
            // Closed on u31 and u32 for OR/XOR; closed on i32 for AND/OR/XOR.
            (_, Self::U31, Self::U31) => Self::U31,
            (IrOp::BOR | IrOp::BXOR, Self::U32 | Self::U31, Self::U32 | Self::U31) => Self::U32,
            (_, Self::I32 | Self::U31, Self::I32 | Self::U31) => Self::I32,
            _ => Self::None,
        }
    }
}

/// Computes a conservative width fact for an `i64` ref `r` (bounded recursion; never looks
/// through a `PHI`-flagged instruction).
fn i64_width(buf: &IrBuf, r: IrRef, depth: u8) -> WidthFact {
    if let Some(raw) = buf.const_raw(r) {
        let v = raw as i64;
        if (0..=i64::from(i32::MAX)).contains(&v) {
            return WidthFact::U31;
        }
        if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&v) {
            return WidthFact::I32;
        }
        if (0..=i64::from(u32::MAX)).contains(&v) {
            return WidthFact::U32;
        }
        return WidthFact::None;
    }
    if depth == 0 || r < IrRef::FIRST {
        return WidthFact::None;
    }
    let ins = buf.ins(r);
    if ins.t.is_phi() || ins.t.base() != IrType::I64 {
        return WidthFact::None;
    }
    match ins.op() {
        IrOp::CONV => match conv_src(ins.op2).base() {
            IrType::I32 => WidthFact::I32,
            IrType::U32 => WidthFact::U32,
            IrType::U16 | IrType::U8 => WidthFact::U31,
            _ => WidthFact::None,
        },
        IrOp::CLZ | IrOp::CTZ => WidthFact::U31,
        IrOp::BNOT => match i64_width(buf, ins.ref1(), depth - 1) {
            WidthFact::I32 | WidthFact::U31 => WidthFact::I32,
            _ => WidthFact::None,
        },
        IrOp::BAND | IrOp::BOR | IrOp::BXOR => {
            let a = i64_width(buf, ins.ref1(), depth - 1);
            let b = i64_width(buf, ins.ref2(), depth - 1);
            WidthFact::bitwise(ins.op(), a, b)
        }
        IrOp::BSHR => {
            let a = i64_width(buf, ins.ref1(), depth - 1);
            let k = buf.const_raw(ins.ref2()).map(|k| k & 63);
            match (a, k) {
                (WidthFact::U31, _) => WidthFact::U31,
                (WidthFact::U32, Some(k)) if k >= 1 => WidthFact::U31,
                (WidthFact::U32, _) => WidthFact::U32,
                (_, Some(k)) if k >= 33 => WidthFact::U31,
                (_, Some(32)) => WidthFact::U32,
                _ => WidthFact::None,
            }
        }
        IrOp::BSAR => {
            let a = i64_width(buf, ins.ref1(), depth - 1);
            let k = buf.const_raw(ins.ref2()).map(|k| k & 63);
            match (a, k) {
                (WidthFact::U31, _) => WidthFact::U31,
                (WidthFact::I32, _) => WidthFact::I32,
                (WidthFact::U32, Some(k)) if k >= 1 => WidthFact::U31,
                (WidthFact::U32, _) => WidthFact::U32,
                (_, Some(k)) if k >= 32 => WidthFact::I32,
                _ => WidthFact::None,
            }
        }
        _ => WidthFact::None,
    }
}

/// Chains of conversions that give back the value or a single conversion.
fn conv_conv(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let left = cx.left();
    let (inner, outer) = (left.op2, cx.ins.op2);
    let x = left.ref1();
    let identity = [
        (IrType::I64, IrType::INT, IrType::I64),
        (IrType::INT, IrType::I64, IrType::INT),
        (IrType::INT, IrType::FLT, IrType::INT),
        (IrType::I32, IrType::I64, IrType::I32),
        (IrType::U32, IrType::I64, IrType::U32),
        (IrType::U16, IrType::I64, IrType::U16),
        (IrType::U8, IrType::I64, IrType::U8),
    ];
    for (src, mid, dst) in identity {
        if inner == conv_mode(src, mid) && outer == conv_mode(mid, dst) {
            return Fx::Ref(x);
        }
    }
    // `CONV narrow.i64 x` followed by `CONV i64.int`: every `i32`/`u32`/`u16`/`u8` fits
    // the 47-bit signed `int`, so `CONV narrow.int` is unguarded and skips the `i64` roundtrip.
    if matches!(
        conv_src(inner).base(),
        IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8
    ) && conv_dst(inner).base() == IrType::I64
        && outer == conv_mode(IrType::I64, IrType::INT)
    {
        let src = conv_src(inner).base();
        cx.ins.t = IrType::INT;
        return cx.set(IrOp::CONV, x.0, conv_mode(src, IrType::INT));
    }
    // `CONV int.i64 (CONV narrow.int x) ==> CONV narrow.i64 x`: every narrow int fits in `int`
    // without loss, so the intermediate shifted-`int` representation is redundant.
    if matches!(
        conv_src(inner).base(),
        IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8
    ) && conv_dst(inner).base() == IrType::INT
        && outer == conv_mode(IrType::INT, IrType::I64)
    {
        let src = conv_src(inner).base();
        cx.ins.t = IrType::I64;
        return cx.set(IrOp::CONV, x.0, conv_mode(src, IrType::I64));
    }
    // Truncating an `i64` widened from `i32`/`u32` to the opposite 32-bit type only depends on
    // the low 32 bits, so bypass an earlier `i64 -> i32/u32 -> i64` extension if `x` came from
    // `CONV i64 -> i32/u32`.
    if inner == conv_mode(IrType::I32, IrType::I64) && outer == conv_mode(IrType::I64, IrType::U32)
        && !cx.is_phi(x)
        && !x.is_const()
        && cx.buf.op(x) == IrOp::CONV
        && cx.buf.ins(x).op2 == conv_mode(IrType::I64, IrType::I32)
    {
        return cx.set(IrOp::CONV, cx.buf.ins(x).op1, outer);
    }
    if inner == conv_mode(IrType::U32, IrType::I64) && outer == conv_mode(IrType::I64, IrType::I32)
        && !cx.is_phi(x)
        && !x.is_const()
        && cx.buf.op(x) == IrOp::CONV
        && cx.buf.ins(x).op2 == conv_mode(IrType::I64, IrType::U32)
    {
        return cx.set(IrOp::CONV, cx.buf.ins(x).op1, outer);
    }
    let shortened = [
        (IrType::INT, IrType::I64, IrType::FLT),
        (IrType::I64, IrType::INT, IrType::FLT),
    ];
    for (src, mid, dst) in shortened {
        if inner == conv_mode(src, mid) && outer == conv_mode(mid, dst) {
            return cx.set(IrOp::CONV, x.0, conv_mode(src, dst));
        }
    }
    Fx::Next
}

/// Width-based `CONV` folds:
/// - Drop the range guard on `CONV i64.int` when the operand is provably within 32-bit signed
///   or unsigned range (every such value fits the 47-bit signed immediate `int`).
/// - Drop redundant `CONV i32.i64 (CONV i64.i32 x)` / `CONV u32.i64 (CONV i64.u32 x)` when `x`
///   is already known to be sign-/zero-extended from 32 bits.
fn conv_width(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let mode = cx.ins.op2;
    if mode == conv_mode(IrType::I64, IrType::INT) && cx.ins.t.is_guard() {
        if i64_width(cx.buf, cx.a(), 4).fits_int() {
            cx.ins.t = cx.ins.t.without(IrType::GUARD);
            return Fx::Retry;
        }
    }
    if mode == conv_mode(IrType::I32, IrType::I64) {
        let inner = cx.left();
        if inner.op() == IrOp::CONV
            && inner.op2 == conv_mode(IrType::I64, IrType::I32)
            && !cx.is_phi(inner.ref1())
            && i64_width(cx.buf, inner.ref1(), 4).is_i32()
        {
            return Fx::Ref(inner.ref1());
        }
    }
    if mode == conv_mode(IrType::U32, IrType::I64) {
        let inner = cx.left();
        if inner.op() == IrOp::CONV
            && inner.op2 == conv_mode(IrType::I64, IrType::U32)
            && !cx.is_phi(inner.ref1())
            && i64_width(cx.buf, inner.ref1(), 4).is_u32()
        {
            return Fx::Ref(inner.ref1());
        }
    }
    Fx::Next
}

/// `UNBOX t (BOX x)`: `x` when `x` has type `t`; a bool unboxed as an int (`ints`) is
/// `CONV bool→int`; a guard against a type `x` cannot have always fails.
fn unbox_box(cx: &mut Fold<'_>) -> Fx {
    if cx.is_phi(cx.a()) {
        return Fx::Next;
    }
    let x = cx.left().ref1();
    let tx = cx.ty_of(x);
    let t = cx.t();
    let ints = cx.ins.op2 == UNBOX_INTS;
    if tx == t {
        return Fx::Ref(x);
    }
    if t == IrType::INT && ints && tx == IrType::BOOL {
        cx.ins.t = IrType::INT;
        return cx.set(IrOp::CONV, x.0, conv_mode(IrType::BOOL, IrType::INT));
    }
    if accept(tx, false) & accept(t, ints) == 0 && cx.ins.t.is_guard() {
        return Fx::Fail;
    }
    Fx::Next
}

/// `BOX (UNBOX y) ==> y` (the unboxed value was a `Value` of that type, which boxing
/// rebuilds bit for bit), except for an int accepted from a bool.
fn box_unbox(cx: &mut Fold<'_>) -> Fx {
    let left = cx.left();
    if !cx.is_phi(cx.a()) && left.op2 != UNBOX_INTS {
        Fx::Ref(left.ref1())
    } else {
        Fx::Next
    }
}

/// An `UNBOX` of a value an earlier `UNBOX` already checked: the earlier result when it has
/// the same type and every value it accepted is accepted again, an always-failing guard when
/// no accepted value is.
fn unbox_known(cx: &mut Fold<'_>) -> Fx {
    let a = cx.ins.op1;
    if IrRef(a).is_const() {
        return Fx::Next;
    }
    let t = cx.t();
    let want = accept(t, cx.ins.op2 == UNBOX_INTS);
    let mut r = cx.buf.chain(IrOp::UNBOX).0;
    while r > a && r >= REF_BIAS {
        let old = cx.buf.ins(IrRef(r));
        if old.op1 == a {
            let have = accept(old.t, old.op2 == UNBOX_INTS);
            if old.t.base() == t && have & !want == 0 {
                return Fx::Ref(IrRef(r));
            }
            if have & want == 0 && cx.ins.t.is_guard() {
                return Fx::Fail;
            }
        }
        r = old.prev;
    }
    // If an earlier dominating guard proved `a == KVAL(c)`, unbox the constant directly
    // (respecting the PHI barrier across `LOOP`).
    let loop_ref = cx.buf.chain(IrOp::LOOP).0;
    let floor = if cx.is_phi(IrRef(a)) && loop_ref >= REF_BIAS {
        a.max(loop_ref)
    } else {
        a
    };
    let mut eq_r = cx.buf.chain(IrOp::EQ).0;
    while eq_r > floor && eq_r >= REF_BIAS {
        let old = cx.buf.ins(IrRef(eq_r));
        if old.t.is_guard() {
            let kval = if old.op1 == a && cx.buf.op(old.ref2()) == IrOp::KVAL {
                Some(old.ref2())
            } else if old.op2 == a && cx.buf.op(old.ref1()) == IrOp::KVAL {
                Some(old.ref1())
            } else {
                None
            };
            if let Some(kval) = kval {
                return cx.set(IrOp::UNBOX, kval.0, cx.ins.op2);
            }
        }
        eq_r = old.prev;
    }
    Fx::Next
}

/// A barrier on an object this trace allocated, with no allocation, call or `LOOP` since,
/// is not needed (a new object is young).
fn barrier_new(cx: &mut Fold<'_>) -> Fx {
    if last_gc_step(cx.buf) == cx.ins.op1 {
        Fx::Drop
    } else {
        Fx::Next
    }
}

/// `UGE x, k` (float: unordered or `x >= k`) with `k <= 0` holds when `x` is never below
/// zero (NaN included): a square, a sum of such, a square root or absolute value, as a
/// `math.sqrt` domain check of `dx*dx + dy*dy` finds it.
fn uge_nonnegative(cx: &mut Fold<'_>) -> Fx {
    let Some(k) = cx.raw(cx.b()) else { return Fx::Next };
    if cx.ty_of(cx.a()) != IrType::FLT || !(f(k) <= 0.0) || !nonnegative_or_nan(cx, cx.a(), 8) {
        return Fx::Next;
    }
    Fx::Drop
}

/// Whether the float `r` is `>= 0` or NaN, by its definition to `depth` levels.
fn nonnegative_or_nan(cx: &Fold<'_>, r: IrRef, depth: u8) -> bool {
    if let Some(bits) = cx.raw(r) {
        let x = f(bits);
        return x.is_nan() || x >= 0.0;
    }
    if depth == 0 || cx.is_phi(r) || cx.ty_of(r) != IrType::FLT {
        return false;
    }
    let ins = cx.buf.ins(r);
    match ins.op() {
        IrOp::MUL => ins.op1 == ins.op2
            || (nonnegative_or_nan(cx, ins.ref1(), depth - 1) && nonnegative_or_nan(cx, ins.ref2(), depth - 1)),
        // Not `DIV`: `x / -0.0` is `-inf`.
        IrOp::ADD | IrOp::MAX => {
            nonnegative_or_nan(cx, ins.ref1(), depth - 1) && nonnegative_or_nan(cx, ins.ref2(), depth - 1)
        }
        IrOp::ABS => true,
        IrOp::FPMATH => ins.op2 == FPM_SQRT,
        _ => false,
    }
}

/// Whether `r` is a float that cannot be NaN (a converted integer or a non-NaN constant).
fn non_nan(cx: &Fold<'_>, r: IrRef) -> bool {
    cx.raw(r).map_or_else(|| int_to_float(cx, r), |bits| !f(bits).is_nan())
}

/// Whether `r` is a conversion of an integer to float.
fn int_to_float(cx: &Fold<'_>, r: IrRef) -> bool {
    let ins = cx.buf.ins(r);
    ins.op() == IrOp::CONV && matches!(conv_src(ins.op2), IrType::INT | IrType::I64)
}

/// Float integer conversions always produce finite numbers, even when the conversion rounds.
fn finite_float(cx: &Fold<'_>, r: IrRef) -> bool {
    !cx.is_phi(r) && cx.raw(r).map_or_else(|| int_to_float(cx, r), |bits| f(bits).is_finite())
}

/// A finite float (`finite_float` already checked it) is nonzero when its source integer
/// is nonzero, even if the conversion rounded.
fn nonzero_float(cx: &Fold<'_>, r: IrRef) -> bool {
    if let Some(bits) = cx.raw(r) {
        return f(bits) != 0.0;
    }
    let x = cx.buf.ins(r).ref1();
    let t = cx.ty_of(x);
    implies_constant_cmp(cx, x, t, IrOp::NE, 0)
}

/// `x <=> x` for a non-float or a non-NaN float has a fixed outcome; otherwise the lower ref
/// moves to the right with the compare swapped.
fn comm_comp(cx: &mut Fold<'_>) -> Fx {
    let (a, b) = (cx.a(), cx.b());
    if a == b && (cx.ty_of(a) != IrType::FLT || non_nan(cx, a)) {
        return if holds_on_equal(cx.op()) {
            Fx::Drop
        } else {
            Fx::Fail
        };
    }
    if a < b
        && let Some(swapped) = cx.op().swapped()
    {
        return cx.set(swapped, b.0, a.0);
    }
    Fx::Next
}

/// Drop an integer compare proved by an earlier guard in this trace section. Unlike
/// widening, neither that guard nor its exit moves.
fn implied_constant_guard(cx: &mut Fold<'_>) -> Fx {
    let (x, k) = (cx.a(), cx.b());
    let t = cx.ty_of(k);
    if !(t == IrType::INT || t.is_raw_int()) || t != cx.ty_of(x) {
        return Fx::Next;
    }
    let Some(raw) = cx.raw(k) else {
        return Fx::Next;
    };
    if implies_constant_cmp(cx, x, t, cx.op(), raw) {
        Fx::Drop
    } else {
        Fx::Next
    }
}

/// Equality needs coincident lower and upper bounds. Inequality needs either bound to
/// exclude the candidate; signed and unsigned proofs both work for these tests.
fn implies_constant_cmp(cx: &Fold<'_>, x: IrRef, t: IrType, op: IrOp, raw: u64) -> bool {
    let ordered = |op| has_bound_ops(cx, x, t, op, raw, false);
    match op {
        IrOp::EQ => {
            // Walk the `EQ` chain once instead of once per bound check.
            let is_int = t == IrType::INT;
            let raw_s = if is_int { int_payload(raw) } else { raw.cast_signed() };
            let raw_u = if is_int { raw >> INT_SHIFT } else { raw };
            let (mut eq_ge_s, mut eq_le_s, mut eq_ge_u, mut eq_le_u) = (false, false, false, false);
            let floor = x.max(cx.buf.chain(IrOp::LOOP)).0;
            let mut r = cx.buf.chain(IrOp::EQ).0;
            while r > floor {
                let old = cx.buf.ins(IrRef(r));
                if old.ref1() == x
                    && old.t.is_guard()
                    && old.ref2().is_const()
                    && cx.ty_of(old.ref2()) == t
                    && let Some(k) = cx.raw(old.ref2())
                {
                    let ks = if is_int { int_payload(k) } else { k.cast_signed() };
                    let ku = if is_int { k >> INT_SHIFT } else { k };
                    if ks == raw_s && ku == raw_u {
                        return true;
                    }
                    eq_ge_s |= ks >= raw_s;
                    eq_le_s |= ks <= raw_s;
                    eq_ge_u |= ku >= raw_u;
                    eq_le_u |= ku <= raw_u;
                }
                r = old.prev;
            }
            ((eq_ge_s || ordered(IrOp::GE)) && (eq_le_s || ordered(IrOp::LE)))
                || ((eq_ge_u || ordered(IrOp::UGE)) && (eq_le_u || ordered(IrOp::ULE)))
        }
        IrOp::NE => {
            let is_int = t == IrType::INT;
            let raw_key = if is_int { raw >> INT_SHIFT } else { raw };
            has_constant_guard(cx, x, t, IrOp::NE, |k| k == raw)
                || has_constant_guard(cx, x, t, IrOp::EQ, |k| {
                    let key = if is_int { k >> INT_SHIFT } else { k };
                    key != raw_key
                })
                || [IrOp::GT, IrOp::LT, IrOp::UGT, IrOp::ULT]
                    .into_iter()
                    .any(ordered)
        }
        _ => has_bound_ops(cx, x, t, op, raw, true),
    }
}

/// Whether a same-section guard proves a bound in the desired signed or unsigned order.
fn has_bound(cx: &Fold<'_>, x: IrRef, t: IrType, wanted_op: IrOp, raw: u64) -> bool {
    has_bound_ops(cx, x, t, wanted_op, raw, true)
}

/// Like [`has_bound`], optionally skipping the `EQ` chain when the caller already scanned it.
fn has_bound_ops(
    cx: &Fold<'_>,
    x: IrRef,
    t: IrType,
    wanted_op: IrOp,
    raw: u64,
    check_eq: bool,
) -> bool {
    let (strict, inclusive, upper, unsigned) = match wanted_op {
        IrOp::LT | IrOp::LE => (IrOp::LT, IrOp::LE, true, false),
        IrOp::GT | IrOp::GE => (IrOp::GT, IrOp::GE, false, false),
        IrOp::ULT | IrOp::ULE => (IrOp::ULT, IrOp::ULE, true, true),
        IrOp::UGT | IrOp::UGE => (IrOp::UGT, IrOp::UGE, false, true),
        _ => unreachable!("not an ordered bound"),
    };
    // Express each guard as a lower bound on x (or -x for an upper bound). Strip the
    // immediate-int tag bits so strict and inclusive forms one payload apart agree.
    let cutoff = |raw: u64, op| {
        let k = match (t == IrType::INT, unsigned) {
            (true, true) => i128::from(raw >> INT_SHIFT),
            (true, false) => i128::from(int_payload(raw)),
            (false, true) => i128::from(raw),
            (false, false) => i128::from(raw.cast_signed()),
        };
        (if upper { -k } else { k }) + i128::from(op == strict)
    };
    let wanted = cutoff(raw, wanted_op);
    has_constant_guard(cx, x, t, strict, |raw| cutoff(raw, strict) >= wanted)
        || has_constant_guard(cx, x, t, inclusive, |raw| cutoff(raw, inclusive) >= wanted)
        || (check_eq
            && has_constant_guard(cx, x, t, IrOp::EQ, |raw| cutoff(raw, IrOp::EQ) >= wanted))
}

/// Whether a dominating constant compare of `x` has a right operand satisfying `matches`.
fn has_constant_guard(
    cx: &Fold<'_>,
    x: IrRef,
    t: IrType,
    op: IrOp,
    matches: impl Fn(u64) -> bool,
) -> bool {
    let floor = x.max(cx.buf.chain(IrOp::LOOP)).0;
    let mut r = cx.buf.chain(op).0;
    while r > floor {
        let old = cx.buf.ins(IrRef(r));
        if old.ref1() == x
            && old.t.is_guard()
            && old.ref2().is_const()
            && cx.ty_of(old.ref2()) == t
            && cx.raw(old.ref2()).is_some_and(&matches)
        {
            return true;
        }
        r = old.prev;
    }
    false
}

/// `x == x` / `x != x` for a non-float or a non-NaN float has a fixed outcome; otherwise the
/// operands are ordered.
fn comm_equal(cx: &mut Fold<'_>) -> Fx {
    let a = cx.a();
    if a == cx.b() && (cx.ty_of(a) != IrType::FLT || non_nan(cx, a)) {
        return if cx.op() == IrOp::EQ {
            Fx::Drop
        } else {
            Fx::Fail
        };
    }
    comm_swap(cx)
}

/// Commutative operands are ordered with the lower ref on the right (constants go right;
/// CSE finds more matches). `ADD ptr, i64` keeps its operand roles.
fn comm_swap(cx: &mut Fold<'_>) -> Fx {
    let (a, b) = (cx.ins.op1, cx.ins.op2);
    // `f32` arithmetic keeps the operand order of the `flt` operation it narrows (which NaN
    // propagates, `f32_narrow`).
    if a < b && !(cx.op() == IrOp::ADD && cx.t() == IrType::PTR) && cx.t() != IrType::F32 {
        return cx.set(cx.op(), b, a);
    }
    Fx::Next
}

/// `x & x ==> x`, `x | x ==> x`, then operand order.
fn comm_dup(cx: &mut Fold<'_>) -> Fx {
    if cx.ins.op1 == cx.ins.op2 {
        return Fx::Ref(cx.a());
    }
    comm_swap(cx)
}

/// `x ^ x ==> 0`, then operand order.
fn comm_bxor(cx: &mut Fold<'_>) -> Fx {
    if cx.ins.op1 == cx.ins.op2 {
        let t = cx.t();
        return cx.konst(t, 0);
    }
    comm_swap(cx)
}

/// `min(x, x) ==> x`, `max(x, x) ==> x`.
const fn comm_dup_minmax(cx: &mut Fold<'_>) -> Fx {
    if cx.ins.op1 == cx.ins.op2 {
        Fx::Ref(cx.a())
    } else {
        Fx::Next
    }
}

/// `x - x ==> 0` for ints and raw integers (never for floats: NaN and infinities).
fn sub_self(cx: &mut Fold<'_>) -> Fx {
    let t = cx.t();
    if cx.ins.op1 == cx.ins.op2 && matches!(t.0, 5 | 16 | 17) {
        return cx.konst(t, 0);
    }
    Fx::Next
}
