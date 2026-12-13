//! Expression descriptors: how a compiled expression's value is held until it is used.
//!
//! LuaJIT's `ExpDesc`, adapted to Python (report 07 §4.3). Lowering an expression performs
//! every load and operation at its Python evaluation point and returns an [`ExprDesc`]
//! saying where the value is: a literal not yet loaded, a register, an instruction whose
//! destination is still open, or a register reached by value-carrying jumps. The consumer
//! then places it, which removes most `MOVE`s:
//!
//! - [`Compiler::discharge`] finishes pending joins, so no jump is outstanding;
//! - [`Compiler::materialize_reg`] materialises into a given register;
//! - [`Compiler::materialize_any_reg`] materialises into any register, reusing a slot that already
//!   holds the value.
//!
//! `and`, `or` and conditional expressions carry their operand values through a
//! [`JoinBuilder`] and produce an `ExprDesc::Join`: the value sits in one temporary on
//! every path and the exit label is bound only when the consumer discharges it.
//!
//! Python's evaluation order and error behaviour come from two rules:
//!
//! - **Pin before compiling what follows.** A `Reloc` must be placed before any other code
//!   is emitted (the emitter panics otherwise), and a local read in place could be rebound
//!   by a later walrus. [`Compiler::pin`] freezes a left operand, an assignment's value or a
//!   container before the next sub-expression is compiled.
//! - **Assign a local last.** Placing a value into a local's slot happens through the single
//!   final instruction (a patched destination, `MOVE` or a load), and handlers write their
//!   destination only on success, so `x = f()` leaves `x` alone when `f` raises.

use abi::{BranchSense, CmpFlags, CmpOp as Comparison, Op};
use frontend::ast::{CmpOp, ConstId, Constant as Literal, Operator, PyString, UnaryOp};

use crate::code::{BranchHint, ConstIdx, Constant, Int, Location};
use crate::driver::Compiler;
use crate::emit::InsId;
use crate::folding;
use crate::operand::{Flags, Imm, Label, Reg};

/// Where the value of a compiled expression is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExprDesc {
    /// `None`, not loaded yet.
    None,
    /// `True` or `False`, not loaded yet.
    Bool(bool),
    /// An int that `LOAD_SMALLINT` loads without `WIDE`.
    SmallInt(i16),
    /// A pool constant, not loaded yet.
    Const(ConstIdx),
    /// A register this descriptor does not own.
    ///
    /// A local proven bound, or a slot owned by an enclosing construct (a loop iterator, a caught
    /// exception). Never released.
    Slot(Reg),
    /// A temporary this descriptor owns; consuming the descriptor releases it.
    Temp(Reg),
    /// The value of the last emitted instruction, whose destination is still pending.
    Reloc(InsId),
    /// A value reached by value-carrying jumps.
    ///
    /// It is in temporary `reg` on the fall-through path and on every jump to `exit`, which
    /// is still unbound.
    Join {
        /// Where the value is on every path.
        reg: Reg,
        /// The label the value-carrying jumps target.
        exit: Label,
    },
}

impl ExprDesc {
    /// The register of a `Slot` or `Temp`.
    pub fn reg(self) -> Reg {
        match self {
            Self::Slot(reg) | Self::Temp(reg) => reg,
            other => panic!("{other:?} is not in a register; use materialize_any_reg first"),
        }
    }
}

/// A value-carrying branch being built: `a or b`, `a and b`, `x if c else y`.
///
/// Every operand lands in one temporary and every early exit jumps to one label.
#[must_use = "a join must be ended"]
#[derive(Debug, PartialEq, Eq)]
pub struct JoinBuilder {
    reg: Reg,
    exit: Label,
}

/// Whether an arithmetic instruction is a plain binary operation or an augmented assignment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Form {
    Binary,
    InPlace,
}

/// Offset of `op` inside each arithmetic family (`ADD` = 0 … `OR` = 12).
const fn arithmetic_index(op: Operator) -> u8 {
    match op {
        Operator::Add => 0,
        Operator::Sub => 1,
        Operator::Mult => 2,
        Operator::MatMult => 3,
        Operator::Div => 4,
        Operator::FloorDiv => 5,
        Operator::Mod => 6,
        Operator::Pow => 7,
        Operator::LShift => 8,
        Operator::RShift => 9,
        Operator::BitAnd => 10,
        Operator::BitXor => 11,
        Operator::BitOr => 12,
    }
}

/// The positions `container[start:stop:step]` selects in a sequence of `length` items
/// (`PySlice_Unpack` + `PySlice_AdjustIndices`), for constant parts: `None` or an int (ints
/// beyond `i64` clamp, as `_PyEval_SliceIndex` does). `None` for a zero step or a part of
/// another type (a lookup that raises at run time).
fn slice_indices(
    length: usize,
    start: &Constant,
    stop: &Constant,
    step: &Constant,
) -> Option<Vec<usize>> {
    let part = |value: &Constant| -> Option<Option<i64>> {
        match value {
            Constant::None => Some(None),
            Constant::Bool(value) => Some(Some(i64::from(*value))),
            Constant::Int(Int::Small(value)) => Some(Some(*value)),
            Constant::Int(Int::Big { negative, .. }) => {
                Some(Some(if *negative { i64::MIN } else { i64::MAX }))
            }
            _ => None,
        }
    };
    let step = part(step)?.unwrap_or(1);
    if step == 0 {
        return None;
    }
    let length = i64::try_from(length).ok()?;
    // `PySlice_AdjustIndices`.
    let adjust = |value: Option<i64>, default: i64| -> i64 {
        let Some(value) = value else {
            return default;
        };
        if value < 0 {
            let value = value.saturating_add(length);
            if value < 0 {
                if step < 0 { -1 } else { 0 }
            } else {
                value
            }
        } else if value >= length {
            if step < 0 { length - 1 } else { length }
        } else {
            value
        }
    };
    let (default_start, default_stop) = if step < 0 {
        (length - 1, -1)
    } else {
        (0, length)
    };
    let start = adjust(part(start)?, default_start);
    let stop = adjust(part(stop)?, default_stop);
    let mut indices = Vec::new();
    let mut index = start;
    while (step > 0 && index < stop) || (step < 0 && index > stop) {
        indices.push(usize::try_from(index).ok()?);
        let Some(next) = index.checked_add(step) else {
            break;
        };
        index = next;
    }
    Some(indices)
}

/// The `BR_CMP` comparison id of a source comparison.
const fn comparison(op: CmpOp) -> Comparison {
    match op {
        CmpOp::Eq => Comparison::Eq,
        CmpOp::NotEq => Comparison::Ne,
        CmpOp::Lt => Comparison::Lt,
        CmpOp::LtE => Comparison::Le,
        CmpOp::Gt => Comparison::Gt,
        CmpOp::GtE => Comparison::Ge,
        CmpOp::Is => Comparison::Is,
        CmpOp::IsNot => Comparison::IsNot,
        CmpOp::In => Comparison::In,
        CmpOp::NotIn => Comparison::NotIn,
    }
}

/// The standalone comparison opcode, which keeps the rich-comparison result.
const fn compare_opcode(op: CmpOp) -> Op {
    match op {
        CmpOp::Eq => Op::CMP_EQ,
        CmpOp::NotEq => Op::CMP_NE,
        CmpOp::Lt => Op::CMP_LT,
        CmpOp::LtE => Op::CMP_LE,
        CmpOp::Gt => Op::CMP_GT,
        CmpOp::GtE => Op::CMP_GE,
        CmpOp::Is => Op::CMP_IS,
        CmpOp::IsNot => Op::CMP_IS_NOT,
        CmpOp::In => Op::CMP_IN,
        CmpOp::NotIn => Op::CMP_NOT_IN,
    }
}

impl Compiler<'_> {
    // ── literals ─────────────────────────────────────────────────────────────────

    /// The descriptor of a source literal.
    pub fn literal(&mut self, id: ConstId) -> ExprDesc {
        let ast = self.ast;
        match ast.constant(id) {
            Literal::None => ExprDesc::None,
            Literal::Bool(value) => ExprDesc::Bool(value),
            Literal::Ellipsis => self.constant(Constant::Ellipsis),
            Literal::Int(value) => self.int(Int::from_literal(value)),
            Literal::Float(value) => self.constant(Constant::float(value)),
            Literal::Complex(imag) => self.constant(Constant::complex(0.0, imag)),
            Literal::Str(text) => self.constant(Constant::str(text)),
            Literal::Bytes(bytes) => self.constant(Constant::Bytes(bytes.into())),
        }
    }

    /// The descriptor of an exact int: `SmallInt` when `LOAD_SMALLINT` fits it.
    pub fn int(&mut self, value: Int) -> ExprDesc {
        if let Int::Small(small) = value
            && let Ok(small) = i16::try_from(small)
        {
            return ExprDesc::SmallInt(small);
        }
        self.constant(Constant::Int(value))
    }

    /// The descriptor of a pool constant.
    pub fn constant(&mut self, constant: Constant) -> ExprDesc {
        ExprDesc::Const(self.emit().constant(constant))
    }

    /// The pool index of a literal descriptor, for the `K` operand of `VK`/`KV` forms.
    pub fn konst(&mut self, e: ExprDesc) -> Option<ConstIdx> {
        let constant = match e {
            ExprDesc::None => Constant::None,
            ExprDesc::Bool(value) => Constant::Bool(value),
            ExprDesc::SmallInt(value) => Constant::Int(Int::Small(value.into())),
            ExprDesc::Const(index) => return Some(index),
            _ => return None,
        };
        Some(self.emit().constant(constant))
    }

    /// `obj[key]` of two constants, folded as CPython's flowgraph folds `BINARY_OP
    /// NB_SUBSCR` (`PyObject_GetItem` at compile time; a lookup that would raise is left for
    /// run time): a tuple, `str` or `bytes` indexed by an int or `bool`, or sliced by a
    /// constant slice. `None` when the operands are not such constants.
    pub fn fold_subscript(&mut self, obj: ExprDesc, key: ExprDesc) -> Option<ExprDesc> {
        let container = self.constant_value(obj)?;
        let key = self.constant_value(key)?;
        let points: Vec<u32> = match &container {
            Constant::Str(text) => text.as_py_str().code_points().collect(),
            Constant::Tuple(_) | Constant::Bytes(_) => Vec::new(),
            _ => return None,
        };
        let length = match &container {
            Constant::Tuple(items) => items.len(),
            Constant::Bytes(bytes) => bytes.len(),
            _ => points.len(),
        };
        if let Constant::Slice { start, stop, step } = key {
            let part = |index: ConstIdx| self.unit().emit.constant_at(index).clone();
            let indices = slice_indices(length, &part(start), &part(stop), &part(step))?;
            return Some(match container {
                Constant::Tuple(items) => {
                    self.constant(Constant::Tuple(indices.iter().map(|&i| items[i]).collect()))
                }
                Constant::Bytes(bytes) => {
                    self.constant(Constant::Bytes(indices.iter().map(|&i| bytes[i]).collect()))
                }
                _ => {
                    let mut text = PyString::new();
                    for &i in &indices {
                        text.push_code_point(points[i]);
                    }
                    self.constant(Constant::Str(text))
                }
            });
        }
        let index = match key {
            Constant::Int(Int::Small(index)) => index,
            Constant::Bool(value) => i64::from(value),
            _ => return None,
        };
        let index = if index < 0 {
            index.checked_add(i64::try_from(length).ok()?)?
        } else {
            index
        };
        let index = usize::try_from(index)
            .ok()
            .filter(|&index| index < length)?;
        Some(match container {
            Constant::Tuple(items) => match self.unit().emit.constant_at(items[index]).clone() {
                Constant::None => ExprDesc::None,
                Constant::Bool(value) => ExprDesc::Bool(value),
                Constant::Int(value) => self.int(value),
                _ => ExprDesc::Const(items[index]),
            },
            Constant::Bytes(bytes) => self.int(Int::Small(i64::from(bytes[index]))),
            _ => {
                let mut text = PyString::new();
                text.push_code_point(points[index]);
                self.constant(Constant::Str(text))
            }
        })
    }

    /// The value of a literal descriptor, without adding anything to the pool.
    fn constant_value(&self, e: ExprDesc) -> Option<Constant> {
        match e {
            ExprDesc::None => Some(Constant::None),
            ExprDesc::Bool(value) => Some(Constant::Bool(value)),
            ExprDesc::SmallInt(value) => Some(Constant::Int(Int::Small(value.into()))),
            ExprDesc::Const(index) => Some(self.unit().emit.constant_at(index).clone()),
            ExprDesc::Slot(_) | ExprDesc::Temp(_) | ExprDesc::Reloc(_) | ExprDesc::Join { .. } => {
                None
            }
        }
    }

    /// The truth value of a literal, which costs nothing to know; `None` for anything else.
    pub fn truth(&self, e: ExprDesc) -> Option<bool> {
        match e {
            ExprDesc::None => Some(false),
            ExprDesc::Bool(value) => Some(value),
            ExprDesc::SmallInt(value) => Some(value != 0),
            ExprDesc::Const(index) => match self.unit().emit.constant_at(index) {
                Constant::None | Constant::Undefined => Some(false),
                Constant::Ellipsis => Some(true),
                Constant::Bool(value) => Some(*value),
                Constant::Int(Int::Small(value)) | Constant::BigInt(Int::Small(value)) => Some(*value != 0),
                Constant::Int(Int::Big { .. }) | Constant::BigInt(Int::Big { .. }) => Some(true),
                Constant::Float(bits) => Some(f64::from_bits(*bits) != 0.0),
                Constant::Complex { real, imag } => {
                    Some(f64::from_bits(*real) != 0.0 || f64::from_bits(*imag) != 0.0)
                }
                Constant::Str(text) => Some(!text.as_py_str().is_empty()),
                Constant::Bytes(bytes) => Some(!bytes.is_empty()),
                Constant::Tuple(items) | Constant::FrozenSet(items) => Some(!items.is_empty()),
                Constant::Slice { .. } => Some(true),
                Constant::Code(_)
                | Constant::Function(_)
                | Constant::KwNames(_)
                | Constant::DictShape(_)
                | Constant::ClassPattern(_)
                | Constant::Template(_)
                | Constant::Filename
                | Constant::Intrinsic(_) => None,
            },
            ExprDesc::Slot(_) | ExprDesc::Temp(_) | ExprDesc::Reloc(_) | ExprDesc::Join { .. } => {
                None
            }
        }
    }

    // ── the three operations ─────────────────────────────────────────────────────

    /// Finishes pending value-carrying jumps: binds a `Join`'s exit, leaving a `Temp`.
    pub fn discharge(&mut self, e: ExprDesc) -> ExprDesc {
        match e {
            ExprDesc::Join { reg, exit } => {
                self.bind(exit);
                ExprDesc::Temp(reg)
            }
            other => other,
        }
    }

    /// Materialises `e` into `dst`, releasing what `e` owns.
    ///
    /// Only the final, writing instruction is emitted here, so `dst` may be a live local.
    /// A `Temp` source must be the newest temporary (anything allocated after it, `dst`
    /// included, would break LIFO release); use [`Compiler::materialize_next_reg`] to get a fresh
    /// destination instead.
    pub fn materialize_reg(&mut self, e: ExprDesc, dst: Reg) {
        match e {
            ExprDesc::None => {
                self.emit().ad(Op::LOAD_NONE, dst, ());
            }
            ExprDesc::Bool(value) => {
                self.emit().ad(Op::LOAD_BOOL, dst, Flags(u32::from(value)));
            }
            ExprDesc::SmallInt(value) => {
                self.emit().ad(Op::LOAD_SMALLINT, dst, Imm(value.into()));
            }
            ExprDesc::Const(index) => {
                self.emit().ad(Op::LOAD_CONST, dst, index);
            }
            ExprDesc::Slot(reg) => {
                if reg != dst {
                    self.emit().ad(Op::MOVE, dst, reg);
                }
            }
            ExprDesc::Temp(reg) => {
                if reg != dst {
                    if !self.emit().retarget(reg, dst) {
                        self.emit().ad(Op::MOVE, dst, reg);
                    }
                    self.regs().free(reg);
                }
            }
            ExprDesc::Reloc(ins) => self.emit().set_dest(ins, dst),
            ExprDesc::Join { .. } => {
                let e = self.discharge(e);
                self.materialize_reg(e, dst);
            }
        }
    }

    /// Materialises `e` into a new temporary at the watermark and returns it.
    ///
    /// A `Temp` is released first, so its own register is reused when it is the newest.
    pub fn materialize_next_reg(&mut self, e: ExprDesc) -> Reg {
        let e = self.discharge(e);
        self.release(e);
        let dst = self.regs().alloc();
        self.materialize_reg(e, dst);
        dst
    }

    /// Puts `e` in a register: a `Slot` or `Temp` as it is, anything else in a new temporary.
    ///
    /// The result is always `Slot` or `Temp`.
    pub fn materialize_any_reg(&mut self, e: ExprDesc) -> ExprDesc {
        match self.discharge(e) {
            held @ (ExprDesc::Slot(_) | ExprDesc::Temp(_)) => held,
            other => ExprDesc::Temp(self.materialize_next_reg(other)),
        }
    }

    /// Freezes `e` before more code is compiled.
    ///
    /// Literals stay literals, registers stay registers, a pending result moves into a temporary,
    /// and a local that a walrus in this unit may rebind is copied, so `x + (x := 2)` adds the old
    /// `x`.
    ///
    /// Frame writes through `frame.f_locals` (PEP 667) are not considered: a local operand
    /// read in place sees them.
    pub fn pin(&mut self, e: ExprDesc) -> ExprDesc {
        match self.discharge(e) {
            ExprDesc::Slot(reg) if self.unit().walrus.contains(reg.index()) => {
                ExprDesc::Temp(self.materialize_next_reg(ExprDesc::Slot(reg)))
            }
            pending @ ExprDesc::Reloc(_) => ExprDesc::Temp(self.materialize_next_reg(pending)),
            other => other,
        }
    }

    /// Releases the temporary `e` owns, if any.
    pub fn release(&mut self, e: ExprDesc) {
        if let ExprDesc::Temp(reg) = self.discharge(e) {
            self.regs().free(reg);
        }
    }

    /// Releases the temporaries of several operands, newest first.
    pub fn release_all(&mut self, operands: &[ExprDesc]) {
        let mut temps: Vec<Reg> = operands
            .iter()
            .filter_map(|e| match *e {
                ExprDesc::Temp(reg) => Some(reg),
                _ => None,
            })
            .collect();
        temps.sort_unstable_by(|a, b| b.cmp(a));
        for reg in temps {
            self.regs().free(reg);
        }
    }

    /// Evaluates `e` for its side effects only and drops the value.
    pub fn discard(&mut self, e: ExprDesc) {
        match self.discharge(e) {
            ExprDesc::Reloc(ins) => {
                let scratch = self.regs().alloc();
                self.emit().set_dest(ins, scratch);
                self.regs().free(scratch);
            }
            other => self.release(other),
        }
    }

    /// Puts two operands in registers: `right`, which may be the pending last instruction, first.
    ///
    /// `left` must have been pinned before `right` was compiled.
    pub fn both_in_regs(&mut self, left: ExprDesc, right: ExprDesc) -> (ExprDesc, ExprDesc) {
        let right = self.materialize_any_reg(right);
        let left = self.materialize_any_reg(left);
        (left, right)
    }

    // ── operations on descriptors ────────────────────────────────────────────────

    /// `left op right`, choosing the `VK` or `KV` form when an operand is a literal.
    ///
    /// Pin `left` before compiling `right`.
    pub fn binary(&mut self, op: Operator, left: ExprDesc, right: ExprDesc) -> ExprDesc {
        self.arithmetic(op, Form::Binary, left, right)
    }

    /// `target op= right` with the in-place protocol; `target` is the target's current value.
    ///
    /// The result still has to be stored back.
    pub fn inplace(&mut self, op: Operator, target: ExprDesc, right: ExprDesc) -> ExprDesc {
        self.arithmetic(op, Form::InPlace, target, right)
    }

    fn arithmetic(
        &mut self,
        op: Operator,
        form: Form,
        left: ExprDesc,
        right: ExprDesc,
    ) -> ExprDesc {
        let right = self.discharge(right);
        if form == Form::Binary
            && let Some(right_value) = self.constant_value(right)
            && let Some(left_value) = self.constant_value(left)
            && let Some(folded) = folding::binary(op, &left_value, &right_value)
        {
            return match folded {
                Constant::Int(value) => self.int(value),
                other => self.constant(other),
            };
        }
        let index = arithmetic_index(op);
        let family =
            |first: Op| Op::from_u8(first as u8 + index).expect("arithmetic families are complete");
        if let Some(k) = self.konst(right) {
            let left = self.materialize_any_reg(left);
            self.release(left);
            let first = if form == Form::InPlace {
                Op::IADDVK
            } else {
                Op::ADDVK
            };
            return ExprDesc::Reloc(self.emit().abc(family(first), Reg::PENDING, left.reg(), k));
        }
        let left = self.discharge(left);
        if form == Form::Binary
            && let Some(k) = self.konst(left)
        {
            let right = self.materialize_any_reg(right);
            self.release(right);
            return ExprDesc::Reloc(self.emit().abc(
                family(Op::ADDKV),
                Reg::PENDING,
                right.reg(),
                k,
            ));
        }
        let (left, right) = self.both_in_regs(left, right);
        self.release_all(&[left, right]);
        let first = if form == Form::InPlace {
            Op::IADDVV
        } else {
            Op::ADDVV
        };
        ExprDesc::Reloc(
            self.emit()
                .abc(family(first), Reg::PENDING, left.reg(), right.reg()),
        )
    }

    /// `op operand` for `+`, `-`, `~` and `not`.
    pub fn unary(&mut self, op: UnaryOp, operand: ExprDesc) -> ExprDesc {
        // A constant operand (a literal, or a folded operation) folds as CPython folds it.
        if op == UnaryOp::Not
            && let Some(truth) = self.truth(operand)
        {
            return ExprDesc::Bool(!truth);
        }
        if let Some(value) = self.constant_value(operand) {
            match (op, value) {
                (UnaryOp::UAdd, Constant::Int(_) | Constant::Float(_)) => return operand,
                (UnaryOp::USub, Constant::Int(value)) => return self.int(value.negated()),
                (UnaryOp::USub, Constant::Float(bits)) => {
                    return self.constant(Constant::float(-f64::from_bits(bits)));
                }
                (UnaryOp::Invert, Constant::Int(Int::Small(value))) => {
                    return self.int(Int::Small(!value));
                }
                _ => {}
            }
        }
        let opcode = match op {
            UnaryOp::UAdd => Op::POS,
            UnaryOp::USub => Op::NEG,
            UnaryOp::Invert => Op::INVERT,
            UnaryOp::Not => Op::NOT,
        };
        let operand = self.materialize_any_reg(operand);
        self.release(operand);
        ExprDesc::Reloc(self.emit().ad(opcode, Reg::PENDING, operand.reg()))
    }

    /// `bool(operand)` (`BOOL`), a constant's truth folded: what `not not operand` computes.
    pub fn coerce_bool(&mut self, operand: ExprDesc) -> ExprDesc {
        if let Some(truth) = self.truth(operand) {
            return ExprDesc::Bool(truth);
        }
        let operand = self.materialize_any_reg(operand);
        self.release(operand);
        ExprDesc::Reloc(self.emit().ad(Op::BOOL, Reg::PENDING, operand.reg()))
    }

    /// Select a literal operand without exchanging Python's comparison methods.
    fn comparison_constant(
        &mut self,
        left: ExprDesc,
        right: ExprDesc,
        flags: CmpFlags,
    ) -> Option<(ExprDesc, ConstIdx, Flags)> {
        let (operand, k, flags) = if let Some(k) = self.konst(right) {
            (left, k, flags)
        } else {
            (right, self.konst(left)?, flags.with_constant_left())
        };
        Some((operand, k, Flags(flags.to_u8().into())))
    }

    /// `left op right` as a value: the rich-comparison result is kept. Pin `left` first.
    pub fn compare(&mut self, op: CmpOp, left: ExprDesc, right: ExprDesc) -> ExprDesc {
        let right = self.discharge(right);
        let flags = CmpFlags::new(comparison(op), BranchSense::IfTrue);
        if let Some((operand, k, flags)) = self.comparison_constant(left, right, flags) {
            let value = self.materialize_any_reg(operand);
            self.release(value);
            return ExprDesc::Reloc(
                self.emit()
                    .abcx(Op::CMP_K, Reg::PENDING, value.reg(), k, flags),
            );
        }
        let (left, right) = self.both_in_regs(left, right);
        self.release_all(&[left, right]);
        ExprDesc::Reloc(
            self.emit()
                .abc(compare_opcode(op), Reg::PENDING, left.reg(), right.reg()),
        )
    }

    /// Compares and branches in one instruction: jumps to `target` when the truth of `left op right` matches `sense`.
    ///
    /// Pin `left` first.
    pub fn branch_compare(
        &mut self,
        op: CmpOp,
        left: ExprDesc,
        right: ExprDesc,
        sense: BranchSense,
        target: Label,
    ) {
        self.branch_compare_hint(op, left, right, sense, target, BranchHint::Neutral);
    }

    /// Like [`Self::branch_compare`], attaching a static [`BranchHint`] to the emitted branch.
    pub fn branch_compare_hint(
        &mut self,
        op: CmpOp,
        left: ExprDesc,
        right: ExprDesc,
        sense: BranchSense,
        target: Label,
        hint: BranchHint,
    ) {
        let flags = CmpFlags::new(comparison(op), sense);
        let right = self.discharge(right);
        let ins = if let Some((operand, k, flags)) = self.comparison_constant(left, right, flags) {
            let value = self.materialize_any_reg(operand);
            self.release(value);
            self.emit()
                .abcx(Op::BR_CMP_VK, value.reg(), k, flags, target)
        } else {
            let (left, right) = self.both_in_regs(left, right);
            self.release_all(&[left, right]);
            self.emit().abcx(
                Op::BR_CMP_VV,
                left.reg(),
                right.reg(),
                Flags(flags.to_u8().into()),
                target,
            )
        };
        if hint != BranchHint::Neutral {
            self.emit().set_branch_hint(ins, hint);
        }
    }

    /// Jumps to `target` when the truth of `e` matches `sense`.
    ///
    /// A literal's truth is known, so it becomes a `JMP` or nothing.
    pub fn branch_truth(&mut self, e: ExprDesc, sense: BranchSense, target: Label) {
        self.branch_truth_hint(e, sense, target, BranchHint::Neutral);
    }

    /// Like [`Self::branch_truth`], attaching a static [`BranchHint`] (`Likely`/`Unlikely`)
    /// to the emitted `BR_TRUE`/`BR_FALSE` instruction.
    pub fn branch_truth_hint(
        &mut self,
        e: ExprDesc,
        sense: BranchSense,
        target: Label,
        hint: BranchHint,
    ) {
        if let Some(truth) = self.truth(e) {
            if truth == (sense == BranchSense::IfTrue) {
                self.jump(target);
            }
            return;
        }
        let value = self.materialize_any_reg(e);
        self.release(value);
        let opcode = match sense {
            BranchSense::IfTrue => Op::BR_TRUE,
            BranchSense::IfFalse => Op::BR_FALSE,
        };
        let ins = self.emit().ad(opcode, value.reg(), target);
        if hint != BranchHint::Neutral {
            self.emit().set_branch_hint(ins, hint);
        }
    }

    // ── value-carrying branches ──────────────────────────────────────────────────

    /// Starts a value-carrying branch in a new temporary. Begin it before compiling the
    /// first operand.
    pub fn begin_join(&mut self) -> JoinBuilder {
        let reg = self.regs().alloc();
        let exit = self.label();
        JoinBuilder { reg, exit }
    }

    /// Places operand `e` and leaves with it when its truth matches `sense`: `IfTrue` for
    /// `or`, `IfFalse` for `and`. The operand itself is the result, never a bool.
    pub fn join_if(&mut self, join: &JoinBuilder, e: ExprDesc, sense: BranchSense) {
        self.materialize_reg(e, join.reg);
        self.branch_truth(ExprDesc::Slot(join.reg), sense, join.exit);
    }

    /// Places operand `e` and leaves with it unconditionally, optionally overriding the jump's location.
    pub fn join_exit(&mut self, join: &JoinBuilder, e: ExprDesc, jump_location: Option<Location>) {
        self.materialize_reg(e, join.reg);
        let location = jump_location.map(|location| self.emit().set_location(location));
        self.jump(join.exit);
        if let Some(location) = location {
            self.emit().set_location(location);
        }
    }

    /// Places the last operand; the result is a `Join` the consumer discharges.
    pub fn end_join(&mut self, join: JoinBuilder, e: ExprDesc) -> ExprDesc {
        self.materialize_reg(e, join.reg);
        ExprDesc::Join {
            reg: join.reg,
            exit: join.exit,
        }
    }

    /// `return e`.
    pub fn return_value(&mut self, e: ExprDesc) {
        if e == ExprDesc::None {
            self.emit().ad(Op::RETURN_NONE, (), ());
            return;
        }
        let value = self.materialize_any_reg(e);
        self.release(value);
        self.emit().ad(Op::RETURN, value.reg(), ());
    }
}
