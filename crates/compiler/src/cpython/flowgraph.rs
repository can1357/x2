//! Control-flow graph, optimisation and pseudo-instruction lowering: a port of
//! `Python/flowgraph.c`.
//!
//! Blocks live in an arena ([`Cfg::blocks`]) and refer to each other by index; `b_next`
//! links give the layout order from [`Cfg::entry`], as in CPython, and every pass walks that
//! chain in the same order as its C counterpart so that the output matches byte for byte.

use std::borrow::Cow;

use super::consts::UnaryKind;
use super::opcode::{MIN_INSTRUMENTED_OPCODE, MIN_SPECIALIZED_OPCODE, Opcode, flag};
use super::seq::{HandlerInfo, Instr, Loc, Sequence, UnitMetadata, has_target, is_block_push};
use super::{Const, EmitError, Fold};
use crate::code::Int;

/// Index of a block in [`Cfg::blocks`].
type BlockId = usize;

/// `NO_LABEL`'s id.
const NO_LABEL: i32 = -1;

/// `_PY_STACK_USE_GUIDELINE` (`pycore_compile.h`).
const STACK_USE_GUIDELINE: i32 = 30;

/// `MAX_COPY_SIZE`: the largest exit block `inline_small_or_no_lineno_blocks` copies.
const MAX_COPY_SIZE: usize = 4;

/// `MIN_CONST_SEQUENCE_SIZE`: constant lists and sets at least this long become constants.
const MIN_CONST_SEQUENCE_SIZE: i32 = 3;

/// `MAX_INT_SIZE`: bits of the largest integer constant folding creates.
const MAX_INT_SIZE: u64 = 128;
/// `MAX_COLLECTION_SIZE`: items of the largest tuple constant folding creates.
const MAX_COLLECTION_SIZE: i64 = 256;
/// `MAX_STR_SIZE`: characters of the largest string constant folding creates.
const MAX_STR_SIZE: i64 = 4096;
/// `MAX_TOTAL_ITEMS`: items, nested collections included, of the largest folded constant.
const MAX_TOTAL_ITEMS: i64 = 1024;

/// `INTRINSIC_UNARY_POSITIVE` (`pycore_intrinsics.h`).
const INTRINSIC_UNARY_POSITIVE: i32 = 5;
/// `INTRINSIC_LIST_TO_TUPLE` (`pycore_intrinsics.h`).
const INTRINSIC_LIST_TO_TUPLE: i32 = 6;

/// `CONSTANT_NONE` (`LOAD_COMMON_CONSTANT` argument, `pycore_opcode_utils.h`).
const CONSTANT_NONE: i32 = 7;
/// `CONSTANT_EMPTY_STR`.
const CONSTANT_EMPTY_STR: i32 = 8;
/// `CONSTANT_TRUE`.
const CONSTANT_TRUE: i32 = 9;
/// `CONSTANT_FALSE`.
const CONSTANT_FALSE: i32 = 10;
/// `CONSTANT_MINUS_ONE`.
const CONSTANT_MINUS_ONE: i32 = 11;

/// `RESUME_AT_FUNC_START` (`RESUME` argument).
const RESUME_AT_FUNC_START: i32 = 0;
/// `RESUME_AT_GEN_EXPR_START`.
const RESUME_AT_GEN_EXPR_START: i32 = 4;
/// `RESUME_OPARG_DEPTH1_MASK`: the `RESUME` after a yield inside exactly one handler.
const RESUME_OPARG_DEPTH1_MASK: i32 = 0x8;

/// `NB_*` arguments of `BINARY_OP` (`Include/opcode.h`) that constant folding evaluates.
mod nb {
    /// `NB_ADD`.
    pub const ADD: i32 = 0;
    /// `NB_AND`.
    pub const AND: i32 = 1;
    /// `NB_FLOOR_DIVIDE`.
    pub const FLOOR_DIVIDE: i32 = 2;
    /// `NB_LSHIFT`.
    pub const LSHIFT: i32 = 3;
    /// `NB_MULTIPLY`.
    pub const MULTIPLY: i32 = 5;
    /// `NB_REMAINDER`.
    pub const REMAINDER: i32 = 6;
    /// `NB_OR`.
    pub const OR: i32 = 7;
    /// `NB_POWER`.
    pub const POWER: i32 = 8;
    /// `NB_RSHIFT`.
    pub const RSHIFT: i32 = 9;
    /// `NB_SUBTRACT`.
    pub const SUBTRACT: i32 = 10;
    /// `NB_TRUE_DIVIDE`.
    pub const TRUE_DIVIDE: i32 = 11;
    /// `NB_XOR`.
    pub const XOR: i32 = 12;
    /// `NB_SUBSCR`.
    pub const SUBSCR: i32 = 26;
}

/// `IS_SCOPE_EXIT_OPCODE`.
pub(super) const fn is_scope_exit(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::RETURN_VALUE | Opcode::RAISE_VARARGS | Opcode::RERAISE
    )
}

/// `IS_TERMINATOR_OPCODE`: opcodes that must end a basic block.
pub(super) const fn is_terminator(op: Opcode) -> bool {
    op.has(flag::JUMP) || is_scope_exit(op)
}

/// `IS_UNCONDITIONAL_JUMP_OPCODE`.
const fn is_unconditional_jump(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::JUMP
            | Opcode::JUMP_NO_INTERRUPT
            | Opcode::JUMP_FORWARD
            | Opcode::JUMP_BACKWARD
            | Opcode::JUMP_BACKWARD_NO_INTERRUPT
    )
}

/// `IS_CONDITIONAL_JUMP_OPCODE`.
const fn is_conditional_jump(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::POP_JUMP_IF_FALSE
            | Opcode::POP_JUMP_IF_TRUE
            | Opcode::POP_JUMP_IF_NONE
            | Opcode::POP_JUMP_IF_NOT_NONE
    )
}

/// `IS_ASSEMBLER_OPCODE`: opcodes only the assembler emits.
const fn is_assembler_opcode(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::JUMP_FORWARD | Opcode::JUMP_BACKWARD | Opcode::JUMP_BACKWARD_NO_INTERRUPT
    )
}

/// `is_jump`: `OPCODE_HAS_JUMP`.
const fn is_jump(op: Opcode) -> bool {
    op.has(flag::JUMP)
}

/// `loads_const`.
const fn loads_const(op: Opcode) -> bool {
    op.has(flag::CONST) || matches!(op, Opcode::LOAD_SMALL_INT | Opcode::LOAD_COMMON_CONSTANT)
}

/// `SWAPPABLE`: opcodes `apply_static_swaps` may reorder.
const fn swappable(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::STORE_FAST | Opcode::STORE_FAST_MAYBE_NULL | Opcode::POP_TOP
    )
}

/// `MAX_REAL_OPCODE` (`pycore_opcode_utils.h`).
const MAX_REAL_OPCODE: i32 = 254;

/// `get_stack_effects`: the net stack effect of `opcode oparg` when jumping
/// (`Some(true)`), not jumping (`Some(false)`) or the maximum of both (`None`, CPython's
/// `jump == -1`); `None` for an invalid opcode or argument.
fn get_stack_effects(opcode: i32, oparg: i32, jump: Option<bool>) -> Option<i32> {
    if opcode < 0 {
        return None;
    }
    let op = Opcode(u16::try_from(opcode).ok()?);
    // Specialized instructions are not supported (`_PyOpcode_Deopt[opcode] != opcode`).
    if opcode <= MAX_REAL_OPCODE
        && (op == Opcode::BINARY_OP_INPLACE_ADD_UNICODE
            || (MIN_SPECIALIZED_OPCODE..MIN_INSTRUMENTED_OPCODE).contains(&op.0))
    {
        return None;
    }
    let popped = op.popped(oparg)?;
    let pushed = op.pushed(oparg)?;
    if popped < 0 || pushed < 0 {
        return None;
    }
    if is_block_push(op) && jump == Some(false) {
        return Some(0);
    }
    Some(pushed - popped)
}

/// `PyCompile_OpcodeStackEffectWithJump`: the stack effect of `opcode` with `oparg`.
///
/// `jump` is `Some(true)`/`Some(false)` for the jump/fall-through effect, `None` for the
/// maximum of both. `None` when the opcode or argument is invalid.
pub fn stack_effect(opcode: i32, oparg: i32, jump: Option<bool>) -> Option<i32> {
    get_stack_effects(opcode, oparg, jump)
}

/// `get_stack_effects` of an instruction of the graph, jumping or not.
fn instr_stack_effect(op: Opcode, oparg: i32, jump: bool) -> Option<i32> {
    get_stack_effects(i32::from(op.0), oparg, Some(jump))
}

/// An internal inconsistency CPython reports as `SystemError`/`ValueError`: the port built a
/// graph CPython's compiler never would.
fn invalid(message: String, line: i32) -> EmitError {
    EmitError::Unsupported {
        what: message.into(),
        line: u32::try_from(line).unwrap_or(0),
    }
}

/// One instruction of a block (`cfg_instr`).
#[derive(Clone, Copy, Debug)]
struct CfgInstr {
    /// `i_opcode`.
    opcode: Opcode,
    /// `i_oparg`.
    oparg: i32,
    /// `i_loc`.
    loc: Loc,
    /// `i_target`: the target block of a jump or block push.
    target: Option<BlockId>,
    /// `i_except`: the handler block exceptions go to.
    except: Option<BlockId>,
}

impl CfgInstr {
    /// A located instruction without target or handler.
    const fn new(opcode: Opcode, oparg: i32, loc: Loc, except: Option<BlockId>) -> Self {
        Self {
            opcode,
            oparg,
            loc,
            target: None,
            except,
        }
    }

    /// `INSTR_SET_OP0`.
    fn set_op0(&mut self, opcode: Opcode) {
        debug_assert!(!opcode.has(flag::ARG));
        self.opcode = opcode;
        self.oparg = 0;
    }

    /// `INSTR_SET_OP1`.
    fn set_op1(&mut self, opcode: Opcode, oparg: i32) {
        debug_assert!(opcode.has(flag::ARG));
        self.opcode = opcode;
        self.oparg = oparg;
    }

    /// The target block of a jump or block push (set by `translate_jump_labels_to_targets`).
    const fn target(&self) -> BlockId {
        self.target.expect("jump targets are resolved")
    }
}

/// The handlers active at a point of the code (`_PyCfgExceptStack`); the bottom entry is
/// "no handler".
#[derive(Clone, Debug)]
struct ExceptStack {
    handlers: Vec<Option<BlockId>>,
}

impl ExceptStack {
    /// `make_except_stack`.
    fn new() -> Self {
        Self {
            handlers: vec![None],
        }
    }

    /// `depth`.
    const fn depth(&self) -> usize {
        self.handlers.len() - 1
    }

    /// `except_stack_top`.
    fn top(&self) -> Option<BlockId> {
        *self.handlers.last().expect("the bottom entry stays")
    }

    /// `pop_except_block`: drops the innermost handler and returns the new top.
    fn pop(&mut self) -> Option<BlockId> {
        debug_assert!(self.depth() > 0);
        if self.depth() > 0 {
            self.handlers.pop();
        }
        self.top()
    }
}

/// A basic block (`basicblock`).
#[derive(Debug)]
struct Block {
    /// `b_label`: the block's label id if it is a jump target, [`NO_LABEL`] otherwise.
    label: i32,
    /// `b_instr`.
    instrs: Vec<CfgInstr>,
    /// `b_next`: the block reached by normal control flow (and the next in layout).
    next: Option<BlockId>,
    /// `b_exceptstack`: scratch for `label_exception_targets`.
    exceptstack: Option<ExceptStack>,
    /// `b_unsafe_locals_mask`.
    unsafe_locals_mask: u64,
    /// `b_predecessors`.
    predecessors: i32,
    /// `b_startdepth`.
    startdepth: i32,
    /// `b_preserve_lasti`.
    preserve_lasti: bool,
    /// `b_visited`.
    visited: bool,
    /// `b_except_handler`.
    except_handler: bool,
    /// `b_cold`.
    cold: bool,
    /// `b_warm`.
    warm: bool,
}

impl Block {
    /// `cfg_builder_new_block`'s zeroed block.
    const fn new() -> Self {
        Self {
            label: NO_LABEL,
            instrs: Vec::new(),
            next: None,
            exceptstack: None,
            unsafe_locals_mask: 0,
            predecessors: 0,
            startdepth: 0,
            preserve_lasti: false,
            visited: false,
            except_handler: false,
            cold: false,
            warm: false,
        }
    }

    /// `basicblock_last_instr`.
    fn last(&self) -> Option<&CfgInstr> {
        self.instrs.last()
    }

    /// `basicblock_nofallthrough` (`BB_NO_FALLTHROUGH`).
    fn no_fallthrough(&self) -> bool {
        self.last()
            .is_some_and(|last| is_scope_exit(last.opcode) || is_unconditional_jump(last.opcode))
    }

    /// `BB_HAS_FALLTHROUGH`.
    fn has_fallthrough(&self) -> bool {
        !self.no_fallthrough()
    }

    /// `basicblock_exits_scope`.
    fn exits_scope(&self) -> bool {
        self.last().is_some_and(|last| is_scope_exit(last.opcode))
    }

    /// `basicblock_has_eval_break`.
    fn has_eval_break(&self) -> bool {
        self.instrs.iter().any(|i| i.opcode.has(flag::EVAL_BREAK))
    }

    /// `basicblock_has_no_lineno`.
    fn has_no_lineno(&self) -> bool {
        self.instrs.iter().all(|i| i.loc.line < 0)
    }

    /// `is_exit_or_eval_check_without_lineno`.
    fn is_exit_or_eval_check_without_lineno(&self) -> bool {
        (self.exits_scope() || self.has_eval_break()) && self.has_no_lineno()
    }

    /// `basicblock_addop`.
    fn addop(&mut self, opcode: Opcode, oparg: i32, loc: Loc, except: Option<BlockId>) {
        debug_assert!(!is_assembler_opcode(opcode));
        debug_assert!(opcode.has(flag::ARG) || has_target(opcode) || oparg == 0);
        self.instrs.push(CfgInstr::new(opcode, oparg, loc, except));
    }
}

/// A code unit's control-flow graph (`cfg_builder`).
pub(super) struct Cfg {
    /// Every block ever allocated (`g_block_list`), by [`BlockId`].
    blocks: Vec<Block>,
    /// `g_entryblock`.
    entry: BlockId,
    /// `g_curblock`: the block being built.
    cur: BlockId,
    /// `g_current_label`: the label for the next instruction.
    current_label: i32,
}

/// A constant an instruction loads (`get_const_value`'s result).
enum Value<'a> {
    /// A constant of the unit or one the opcode implies.
    Const(Cow<'a, Const>),
    /// A `LOAD_COMMON_CONSTANT` object that is not a [`Const`] (`AssertionError`, the builtin
    /// `tuple`, `all`, …): a type or builtin function, always true.
    Builtin,
}

impl Value<'_> {
    /// The constant, if the value is one.
    fn get(&self) -> Option<&Const> {
        match self {
            Self::Const(value) => Some(&**value),
            Self::Builtin => None,
        }
    }

    /// `PyObject_IsTrue`: types, builtins and code objects are true.
    fn is_true(&self) -> bool {
        self.get()
            .is_none_or(|value| value.is_true().unwrap_or(true))
    }

    /// The constant as an item of a folded collection.
    fn into_item(self, line: i32) -> Result<Const, EmitError> {
        match self {
            Self::Const(value) => Ok(value.into_owned()),
            Self::Builtin => Err(EmitError::Unsupported {
                what: "a constant collection of builtin objects".into(),
                line: u32::try_from(line).unwrap_or(0),
            }),
        }
    }
}

/// `get_const_value`: the constant `opcode oparg` loads.
fn get_const_value(opcode: Opcode, oparg: i32, consts: &[Const]) -> Result<Value<'_>, EmitError> {
    debug_assert!(loads_const(opcode));
    match opcode {
        Opcode::LOAD_SMALL_INT => Ok(Value::Const(Cow::Owned(Const::Int(Int::Small(i64::from(
            oparg,
        )))))),
        Opcode::LOAD_COMMON_CONSTANT => Ok(match oparg {
            CONSTANT_NONE => Value::Const(Cow::Owned(Const::None)),
            CONSTANT_EMPTY_STR => Value::Const(Cow::Owned(Const::str(""))),
            CONSTANT_TRUE => Value::Const(Cow::Owned(Const::Bool(true))),
            CONSTANT_FALSE => Value::Const(Cow::Owned(Const::Bool(false))),
            CONSTANT_MINUS_ONE => Value::Const(Cow::Owned(Const::Int(Int::Small(-1)))),
            _ => Value::Builtin,
        }),
        _ => usize::try_from(oparg)
            .ok()
            .and_then(|index| consts.get(index))
            .map(|value| Value::Const(Cow::Borrowed(value)))
            .ok_or_else(|| {
                invalid(
                    format!(
                        "LOAD_CONST index {oparg} is out of range for consts (len={})",
                        consts.len()
                    ),
                    -1,
                )
            }),
    }
}

/// `add_const`: the index of `newconst` in `consts`, appended if no entry has its constant
/// key (`_PyCompile_ConstCacheMergeOne` plus the unit's `consts_index`).
fn add_const(newconst: Const, consts: &mut Vec<Const>) -> i32 {
    if let Some(index) = consts.iter().position(|c| c.same_key(&newconst)) {
        return index as i32;
    }
    consts.push(newconst);
    (consts.len() - 1) as i32
}

/// The `LOAD_SMALL_INT` argument for `value` (`maybe_instr_make_load_smallint`).
fn small_int_arg(value: &Const) -> Option<i32> {
    match value {
        Const::Int(Int::Small(v)) if (0..=255).contains(v) => Some(*v as i32),
        _ => None,
    }
}

/// The `LOAD_COMMON_CONSTANT` argument for `value` (`maybe_instr_make_load_common_const`).
fn common_const_arg(value: &Const) -> Option<i32> {
    match value {
        Const::None => Some(CONSTANT_NONE),
        Const::Bool(true) => Some(CONSTANT_TRUE),
        Const::Bool(false) => Some(CONSTANT_FALSE),
        Const::Str(text) if text.as_py_str().is_empty() => Some(CONSTANT_EMPTY_STR),
        Const::Int(Int::Small(-1)) => Some(CONSTANT_MINUS_ONE),
        _ => None,
    }
}

/// `instr_make_load_const`: turns `instr` into the cheapest load of `newconst`.
fn instr_make_load_const(instr: &mut CfgInstr, newconst: Const, consts: &mut Vec<Const>) {
    if let Some(arg) = small_int_arg(&newconst) {
        instr.set_op1(Opcode::LOAD_SMALL_INT, arg);
    } else if let Some(arg) = common_const_arg(&newconst) {
        instr.set_op1(Opcode::LOAD_COMMON_CONSTANT, arg);
    } else {
        let index = add_const(newconst, consts);
        instr.set_op1(Opcode::LOAD_CONST, index);
    }
}

/// An `int` (or `bool`, which `PyLong_Check` accepts) as the size checks of constant folding
/// see it.
struct Long {
    /// The value, if it fits a C `long` (64 bits).
    value: Option<i64>,
    /// Whether it is negative.
    negative: bool,
    /// `_PyLong_NumBits`: bits of the absolute value.
    num_bits: u64,
}

impl Long {
    /// The constant as an integer, if `PyLong_Check` accepts it.
    fn of(value: &Const) -> Option<Self> {
        let small = |v: i64| Self {
            value: Some(v),
            negative: v < 0,
            num_bits: u64::from(64 - v.unsigned_abs().leading_zeros()),
        };
        match value {
            Const::Bool(v) => Some(small(i64::from(*v))),
            Const::Int(Int::Small(v)) => Some(small(*v)),
            Const::Int(Int::Big {
                negative,
                magnitude,
            }) => {
                let top = magnitude.last().copied().unwrap_or(0);
                Some(Self {
                    value: None,
                    negative: *negative,
                    num_bits: (magnitude.len() as u64 - 1) * 32
                        + u64::from(32 - top.leading_zeros()),
                })
            }
            _ => None,
        }
    }

    /// `_PyLong_IsZero`.
    fn is_zero(&self) -> bool {
        self.value == Some(0)
    }

    /// `_PyLong_IsPositive`.
    fn is_positive(&self) -> bool {
        !self.negative && !self.is_zero()
    }

    /// `PyLong_AsLong`, with `-1` on overflow as CPython returns it.
    fn as_long(&self) -> i64 {
        self.value.unwrap_or(-1)
    }

    /// `PyLong_AsSize_t`; `None` where CPython raises (negative or too large).
    fn as_size_t(&self) -> Option<u64> {
        self.value.and_then(|v| u64::try_from(v).ok())
    }
}

/// `PyUnicode_GET_LENGTH` or `PyBytes_GET_SIZE` of a string constant.
fn str_or_bytes_len(value: &Const) -> Option<i64> {
    match value {
        Const::Str(text) => Some(text.as_py_str().code_points().count() as i64),
        Const::Bytes(bytes) => Some(bytes.len() as i64),
        _ => None,
    }
}

/// `const_folding_check_complexity`: `limit` less the items of `value`, nested tuples
/// included; negative once over the limit.
fn const_folding_check_complexity(value: &Const, mut limit: i64) -> i64 {
    if let Const::Tuple(items) = value {
        limit -= items.len() as i64;
        let mut i = 0;
        while limit >= 0 && i < items.len() {
            limit = const_folding_check_complexity(&items[i], limit);
            if limit < 0 {
                return limit;
            }
            i += 1;
        }
    }
    limit
}

/// `const_folding_safe_multiply`.
fn const_folding_safe_multiply(fold: &mut dyn Fold, v: &Const, w: &Const) -> Option<Const> {
    let (lv, lw) = (Long::of(v), Long::of(w));
    if let (Some(a), Some(b)) = (&lv, &lw)
        && !a.is_zero()
        && !b.is_zero()
    {
        if a.num_bits + b.num_bits > MAX_INT_SIZE {
            return None;
        }
    } else if let Some(a) = &lv
        && let Const::Tuple(items) = w
    {
        let size = items.len() as i64;
        if size != 0 {
            let n = a.as_long();
            if n < 0 || n > MAX_COLLECTION_SIZE / size {
                return None;
            }
            if n != 0 && const_folding_check_complexity(w, MAX_TOTAL_ITEMS / n) < 0 {
                return None;
            }
        }
    } else if let Some(a) = &lv
        && let Some(size) = str_or_bytes_len(w)
    {
        if size != 0 {
            let n = a.as_long();
            if n < 0 || n > MAX_STR_SIZE / size {
                return None;
            }
        }
    } else if lw.is_some() && (matches!(v, Const::Tuple(_)) || str_or_bytes_len(v).is_some()) {
        return const_folding_safe_multiply(fold, w, v);
    }
    fold.binary(nb::MULTIPLY as u32, v, w)
}

/// `const_folding_safe_power`.
fn const_folding_safe_power(fold: &mut dyn Fold, v: &Const, w: &Const) -> Option<Const> {
    if let (Some(a), Some(b)) = (Long::of(v), Long::of(w))
        && !a.is_zero()
        && b.is_positive()
    {
        let wbits = b.as_size_t()?;
        if a.num_bits > MAX_INT_SIZE / wbits {
            return None;
        }
    }
    fold.binary(nb::POWER as u32, v, w)
}

/// `const_folding_safe_lshift`.
fn const_folding_safe_lshift(fold: &mut dyn Fold, v: &Const, w: &Const) -> Option<Const> {
    if let (Some(a), Some(b)) = (Long::of(v), Long::of(w))
        && !a.is_zero()
        && !b.is_zero()
    {
        let wbits = b.as_size_t()?;
        if wbits > MAX_INT_SIZE || a.num_bits > MAX_INT_SIZE - wbits {
            return None;
        }
    }
    fold.binary(nb::LSHIFT as u32, v, w)
}

/// `const_folding_safe_mod`: `%` on strings and bytes is formatting, never folded.
fn const_folding_safe_mod(fold: &mut dyn Fold, v: &Const, w: &Const) -> Option<Const> {
    if matches!(v, Const::Str(_) | Const::Bytes(_)) {
        return None;
    }
    fold.binary(nb::REMAINDER as u32, v, w)
}

/// `eval_const_binop`: `None` where CPython's evaluation fails (or the operation is not
/// folded).
fn eval_const_binop(fold: &mut dyn Fold, left: &Const, op: i32, right: &Const) -> Option<Const> {
    match op {
        nb::MULTIPLY => const_folding_safe_multiply(fold, left, right),
        nb::REMAINDER => const_folding_safe_mod(fold, left, right),
        nb::POWER => const_folding_safe_power(fold, left, right),
        nb::LSHIFT => const_folding_safe_lshift(fold, left, right),
        nb::ADD
        | nb::SUBTRACT
        | nb::TRUE_DIVIDE
        | nb::FLOOR_DIVIDE
        | nb::RSHIFT
        | nb::OR
        | nb::XOR
        | nb::AND
        | nb::SUBSCR => fold.binary(op as u32, left, right),
        // No builtin constants implement matrix multiplication; in-place operators never
        // follow two constants (CPython reaches `Py_UNREACHABLE` there).
        _ => None,
    }
}

/// `eval_const_unaryop`.
fn eval_const_unaryop(
    fold: &mut dyn Fold,
    operand: &Value<'_>,
    opcode: Opcode,
    oparg: i32,
) -> Option<Const> {
    match opcode {
        Opcode::UNARY_NOT => Some(Const::Bool(!operand.is_true())),
        Opcode::UNARY_NEGATIVE => fold.unary(UnaryKind::Negative, operand.get()?),
        // XXX (CPython): this should be removed once the ~bool deprecation expires.
        Opcode::UNARY_INVERT => match operand.get()? {
            Const::Bool(_) => None,
            value => fold.unary(UnaryKind::Invert, value),
        },
        Opcode::CALL_INTRINSIC_1 => {
            debug_assert_eq!(oparg, INTRINSIC_UNARY_POSITIVE);
            fold.unary(UnaryKind::Positive, operand.get()?)
        }
        _ => None,
    }
}

/// A real number for Python's `==` between numeric constants.
enum Real<'a> {
    /// An `int` (or `bool`).
    Int(Cow<'a, Int>),
    /// A `float`.
    Float(f64),
}

/// The real and imaginary parts of a numeric constant.
fn numeric_parts(value: &Const) -> Option<(Real<'_>, Real<'_>)> {
    let zero = || Real::Int(Cow::Owned(Int::Small(0)));
    match value {
        Const::Bool(v) => Some((Real::Int(Cow::Owned(Int::Small(i64::from(*v)))), zero())),
        Const::Int(v) => Some((Real::Int(Cow::Borrowed(v)), zero())),
        Const::Float(bits) => Some((Real::Float(f64::from_bits(*bits)), zero())),
        Const::Complex { real, imag } => Some((
            Real::Float(f64::from_bits(*real)),
            Real::Float(f64::from_bits(*imag)),
        )),
        _ => None,
    }
}

/// The integer equal to the integral, finite float `value`.
fn float_to_int(value: f64) -> Int {
    if value.abs() < 9.0e18 {
        return Int::Small(value as i64);
    }
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i64 - 1075;
    let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
    // |value| >= 2**63, so the exponent is positive.
    let exponent = exponent as usize;
    let (word, shift) = (exponent / 32, exponent % 32);
    let shifted = u128::from(mantissa) << shift;
    let mut limbs = vec![0u32; word + 3];
    limbs[word] = shifted as u32;
    limbs[word + 1] = (shifted >> 32) as u32;
    limbs[word + 2] = (shifted >> 64) as u32;
    let magnitude = Int::from_limbs(&limbs);
    if value < 0.0 {
        magnitude.negated()
    } else {
        magnitude
    }
}

/// `int == float` exactly, as Python compares them.
fn int_eq_float(int: &Int, value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && float_to_int(value) == *int
}

/// Python's `==` between two real numbers.
fn real_eq(a: &Real<'_>, b: &Real<'_>) -> bool {
    match (a, b) {
        (Real::Int(x), Real::Int(y)) => x == y,
        (Real::Float(x), Real::Float(y)) => x == y,
        (Real::Int(x), Real::Float(y)) | (Real::Float(y), Real::Int(x)) => int_eq_float(x, *y),
    }
}

/// Whether a set holding `a` treats `b` as the same element: identical (one constant) or
/// equal under Python's `==` (`1`, `1.0` and `True` are one element).
fn set_item_eq(a: &Const, b: &Const) -> bool {
    if a.same_key(b) {
        return true;
    }
    match (a, b) {
        (Const::Str(x), Const::Str(y)) => x == y,
        (Const::Bytes(x), Const::Bytes(y)) => x == y,
        (Const::Tuple(x), Const::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| set_item_eq(p, q))
        }
        (Const::Slice(x), Const::Slice(y)) => x.iter().zip(&**y).all(|(p, q)| set_item_eq(p, q)),
        (Const::FrozenSet(x), Const::FrozenSet(y)) => {
            x.len() == y.len() && x.iter().all(|p| y.iter().any(|q| set_item_eq(p, q)))
        }
        _ => match (numeric_parts(a), numeric_parts(b)) {
            (Some((ar, ai)), Some((br, bi))) => real_eq(&ar, &br) && real_eq(&ai, &bi),
            _ => false,
        },
    }
}

/// `PyFrozenSet_New` of the folded items: later items equal to an earlier one are dropped.
fn frozenset_new(items: Vec<Const>) -> Const {
    let mut unique: Vec<Const> = Vec::with_capacity(items.len());
    for item in items {
        if !unique.iter().any(|seen| set_item_eq(seen, &item)) {
            unique.push(item);
        }
    }
    Const::FrozenSet(unique.into())
}

/// `ref`: a stack entry of `optimize_load_fast`'s abstract interpretation.
#[derive(Clone, Copy)]
struct Ref {
    /// The producing instruction's index, or [`DUMMY_INSTR`].
    instr: i32,
    /// The local the reference refers to, or [`NOT_LOCAL`].
    local: i32,
}

/// `DUMMY_INSTR`.
const DUMMY_INSTR: i32 = -1;
/// `NOT_LOCAL`.
const NOT_LOCAL: i32 = -1;
/// `SUPPORT_KILLED`: the loaded reference is still on the stack when the local is killed.
const SUPPORT_KILLED: u8 = 1;
/// `STORED_AS_LOCAL`: the loaded reference is stored into a local.
const STORED_AS_LOCAL: u8 = 2;
/// `REF_UNCONSUMED`: the loaded reference is on the stack at the end of the block.
const REF_UNCONSUMED: u8 = 4;

/// `ref_stack_pop`.
fn ref_pop(refs: &mut Vec<Ref>) -> Ref {
    debug_assert!(!refs.is_empty());
    refs.pop().unwrap_or(Ref {
        instr: DUMMY_INSTR,
        local: NOT_LOCAL,
    })
}

/// `kill_local`.
fn kill_local(instr_flags: &mut [u8], refs: &[Ref], local: i32) {
    for r in refs {
        if r.local == local {
            debug_assert!(r.instr >= 0);
            instr_flags[r.instr as usize] |= SUPPORT_KILLED;
        }
    }
}

/// `store_local`.
fn store_local(instr_flags: &mut [u8], refs: &[Ref], local: i32, r: Ref) {
    kill_local(instr_flags, refs, local);
    if r.instr != DUMMY_INSTR {
        instr_flags[r.instr as usize] |= STORED_AS_LOCAL;
    }
}

impl Cfg {
    /// `_PyCfgBuilder_New`.
    fn new() -> Self {
        Self {
            blocks: vec![Block::new()],
            entry: 0,
            cur: 0,
            current_label: NO_LABEL,
        }
    }

    /// `cfg_builder_new_block`.
    fn new_block(&mut self) -> BlockId {
        self.blocks.push(Block::new());
        self.blocks.len() - 1
    }

    /// The blocks in layout order (the `b_next` chain from the entry block).
    fn chain(&self) -> Vec<BlockId> {
        let mut order = Vec::new();
        let mut b = Some(self.entry);
        while let Some(id) = b {
            order.push(id);
            b = self.blocks[id].next;
        }
        order
    }

    /// `make_cfg_traversal_stack`: clears `b_visited` along the chain and returns an empty
    /// work stack.
    fn traversal_stack(&mut self) -> Vec<BlockId> {
        let order = self.chain();
        for &b in &order {
            self.blocks[b].visited = false;
        }
        Vec::with_capacity(order.len())
    }

    /// `next_nonempty_block`.
    fn next_nonempty_block(&self, mut b: Option<BlockId>) -> Option<BlockId> {
        while let Some(id) = b
            && self.blocks[id].instrs.is_empty()
        {
            b = self.blocks[id].next;
        }
        b
    }

    /// `cfg_builder_current_block_is_terminated`.
    fn current_block_is_terminated(&mut self) -> bool {
        let cur = &mut self.blocks[self.cur];
        if cur.last().is_some_and(|last| is_terminator(last.opcode)) {
            return true;
        }
        if self.current_label != NO_LABEL {
            if cur.last().is_some() || cur.label != NO_LABEL {
                return true;
            }
            // The current block is empty: label it.
            cur.label = self.current_label;
            self.current_label = NO_LABEL;
        }
        false
    }

    /// `cfg_builder_maybe_start_new_block`.
    fn maybe_start_new_block(&mut self) {
        if self.current_block_is_terminated() {
            let b = self.new_block();
            self.blocks[b].label = self.current_label;
            self.current_label = NO_LABEL;
            self.blocks[self.cur].next = Some(b);
            self.cur = b;
        }
    }

    /// `_PyCfgBuilder_UseLabel`.
    fn use_label(&mut self, label: i32) {
        self.current_label = label;
        self.maybe_start_new_block();
    }

    /// `_PyCfgBuilder_Addop`.
    fn addop(&mut self, opcode: Opcode, oparg: i32, loc: Loc) {
        self.maybe_start_new_block();
        self.blocks[self.cur].addop(opcode, oparg, loc, None);
    }

    /// `basicblock_add_jump`.
    fn add_jump(
        &mut self,
        b: BlockId,
        opcode: Opcode,
        target: BlockId,
        loc: Loc,
        except: Option<BlockId>,
    ) {
        debug_assert!(
            self.blocks[b]
                .last()
                .is_none_or(|last| !is_jump(last.opcode))
        );
        let label = self.blocks[target].label;
        self.blocks[b].addop(opcode, label, loc, except);
        if let Some(last) = self.blocks[b].instrs.last_mut() {
            last.target = Some(target);
        }
    }

    /// `_PyCfg_FromInstructionSequence`.
    pub(super) fn from_sequence(mut seq: Sequence) -> Result<Self, EmitError> {
        seq.apply_label_map();
        let mut is_target = vec![false; seq.instrs.len()];
        for instr in &seq.instrs {
            if has_target(instr.opcode) {
                let slot = usize::try_from(instr.oparg)
                    .ok()
                    .and_then(|index| is_target.get_mut(index));
                let Some(slot) = slot else {
                    return Err(invalid(
                        format!("{:?} to an unplaced label", instr.opcode),
                        instr.loc.line,
                    ));
                };
                *slot = true;
            }
        }
        let mut g = Self::new();
        let mut offset = 0;
        for (i, instr) in seq.instrs.iter().enumerate() {
            if instr.opcode == Opcode::ANNOTATIONS_PLACEHOLDER {
                // Function-like scopes have no deferred annotations code
                // (`s_annotations_code`): the placeholder disappears.
                offset -= 1;
                continue;
            }
            if is_target[i] {
                g.use_label(i as i32 + offset);
            }
            let mut oparg = instr.oparg;
            if has_target(instr.opcode) {
                oparg += offset;
            }
            g.addop(instr.opcode, oparg, instr.loc);
        }
        Ok(g)
    }

    /// `_PyCfg_OptimizeCodeUnit`: `consts` is the unit's constant list, which folding extends
    /// and `remove_unused_consts` compacts.
    pub(super) fn optimize_code_unit(
        &mut self,
        consts: &mut Vec<Const>,
        fold: &mut dyn Fold,
        nlocals: u32,
        nparams: u32,
        firstlineno: i32,
    ) -> Result<(), EmitError> {
        debug_assert!(!self.blocks[self.entry].instrs.is_empty());
        // Preprocessing: map labels to targets and mark exception handlers.
        self.translate_jump_labels_to_targets()?;
        self.mark_except_handlers();
        self.label_exception_targets();
        // Optimization.
        self.optimize_cfg(consts, fold, firstlineno)?;
        self.remove_unused_consts(consts);
        self.add_checks_for_loads_of_uninitialized_variables(nlocals as usize, nparams as usize);
        self.insert_superinstructions();
        self.push_cold_blocks_to_end()?;
        self.resolve_line_numbers(firstlineno);
        Ok(())
    }

    /// `_PyCfg_OptimizedCfgToInstructionSequence`: the final instructions (labels resolved to
    /// instruction indices), the maximum stack depth and `nlocalsplus`.
    pub(super) fn into_instruction_sequence(
        mut self,
        metadata: &UnitMetadata,
    ) -> Result<(Sequence, u32, u32), EmitError> {
        self.convert_pseudo_conditional_jumps();
        let stackdepth = self.calculate_stackdepth()?;
        let nlocalsplus = self.prepare_localsplus(metadata);
        self.convert_pseudo_ops()?;
        // The order of the basic blocks is final now.
        self.normalize_jumps();
        // No bytecode changes after inserting instructions that produce borrowed references.
        self.optimize_load_fast();
        let seq = self.to_instruction_sequence();
        Ok((seq, stackdepth as u32, nlocalsplus as u32))
    }

    // ----- CFG preprocessing (jump targets and exceptions) -----

    /// `get_max_label`.
    fn get_max_label(&self) -> i32 {
        self.chain()
            .into_iter()
            .map(|b| self.blocks[b].label)
            .fold(-1, i32::max)
    }

    /// `translate_jump_labels_to_targets`.
    fn translate_jump_labels_to_targets(&mut self) -> Result<(), EmitError> {
        let max_label = self.get_max_label();
        let mut label2block = vec![None; (max_label + 1) as usize];
        let order = self.chain();
        for &b in &order {
            if let Ok(label) = usize::try_from(self.blocks[b].label) {
                label2block[label] = Some(b);
            }
        }
        for &b in &order {
            for instr in &mut self.blocks[b].instrs {
                debug_assert!(instr.target.is_none());
                if has_target(instr.opcode) {
                    let target = usize::try_from(instr.oparg)
                        .ok()
                        .and_then(|label| label2block.get(label).copied().flatten());
                    let Some(target) = target else {
                        return Err(invalid(
                            format!("{:?} to an unknown label", instr.opcode),
                            instr.loc.line,
                        ));
                    };
                    instr.target = Some(target);
                }
            }
        }
        Ok(())
    }

    /// `mark_except_handlers`.
    fn mark_except_handlers(&mut self) {
        for b in self.chain() {
            for i in 0..self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                if is_block_push(instr.opcode) {
                    self.blocks[instr.target()].except_handler = true;
                }
            }
        }
    }

    /// `push_except_block`: pushes the handler of `setup` and returns it.
    fn push_except_block(&mut self, stack: &mut ExceptStack, setup: &CfgInstr) -> BlockId {
        debug_assert!(is_block_push(setup.opcode));
        let target = setup.target();
        if matches!(setup.opcode, Opcode::SETUP_WITH | Opcode::SETUP_CLEANUP) {
            self.blocks[target].preserve_lasti = true;
        }
        stack.handlers.push(Some(target));
        target
    }

    /// `label_exception_targets`: gives every instruction its handler, turns `POP_BLOCK` into
    /// `NOP` and marks `RESUME`s after yields inside one handler.
    fn label_exception_targets(&mut self) {
        let mut todo = self.traversal_stack();
        let entry = self.entry;
        todo.push(entry);
        self.blocks[entry].visited = true;
        self.blocks[entry].exceptstack = Some(ExceptStack::new());
        while let Some(b) = todo.pop() {
            debug_assert!(self.blocks[b].visited);
            let mut except_stack = self.blocks[b].exceptstack.take();
            let mut handler = except_stack.as_ref().and_then(ExceptStack::top);
            let mut last_yield_except_depth: isize = -1;
            for i in 0..self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                let stack = except_stack.as_mut().expect("the block's exception stack");
                if is_block_push(instr.opcode) {
                    let target = instr.target();
                    if !self.blocks[target].visited {
                        self.blocks[target].exceptstack = Some(stack.clone());
                        todo.push(target);
                        self.blocks[target].visited = true;
                    }
                    handler = Some(self.push_except_block(stack, &instr));
                } else if instr.opcode == Opcode::POP_BLOCK {
                    handler = stack.pop();
                    self.blocks[b].instrs[i].set_op0(Opcode::NOP);
                } else if is_jump(instr.opcode) {
                    self.blocks[b].instrs[i].except = handler;
                    debug_assert_eq!(i, self.blocks[b].instrs.len() - 1);
                    let target = instr.target();
                    if !self.blocks[target].visited {
                        self.blocks[target].exceptstack = if self.blocks[b].has_fallthrough() {
                            Some(stack.clone())
                        } else {
                            except_stack.take()
                        };
                        todo.push(target);
                        self.blocks[target].visited = true;
                    }
                } else if instr.opcode == Opcode::YIELD_VALUE {
                    self.blocks[b].instrs[i].except = handler;
                    last_yield_except_depth = stack.depth() as isize;
                } else if instr.opcode == Opcode::RESUME {
                    let resume = &mut self.blocks[b].instrs[i];
                    resume.except = handler;
                    if instr.oparg != RESUME_AT_FUNC_START
                        && instr.oparg != RESUME_AT_GEN_EXPR_START
                    {
                        debug_assert!(last_yield_except_depth >= 0);
                        if last_yield_except_depth == 1 {
                            resume.oparg |= RESUME_OPARG_DEPTH1_MASK;
                        }
                        last_yield_except_depth = -1;
                    }
                } else if instr.opcode == Opcode::RETURN_GENERATOR {
                    self.blocks[b].instrs[i].except = None;
                } else {
                    self.blocks[b].instrs[i].except = handler;
                }
            }
            if self.blocks[b].has_fallthrough()
                && let Some(next) = self.blocks[b].next
                && !self.blocks[next].visited
            {
                debug_assert!(except_stack.is_some());
                self.blocks[next].exceptstack = except_stack;
                todo.push(next);
                self.blocks[next].visited = true;
            }
        }
    }

    // ----- CFG optimizations -----

    /// `check_cfg`: jumps and exits end their block.
    fn check_cfg(&self) -> Result<(), EmitError> {
        for b in self.chain() {
            let instrs = &self.blocks[b].instrs;
            for (i, instr) in instrs.iter().enumerate() {
                debug_assert!(!is_assembler_opcode(instr.opcode));
                if is_terminator(instr.opcode) && i != instrs.len() - 1 {
                    return Err(invalid(
                        "malformed control flow graph.".into(),
                        instr.loc.line,
                    ));
                }
            }
        }
        Ok(())
    }

    /// `remove_unreachable`: counts predecessors and empties blocks without any.
    fn remove_unreachable(&mut self) {
        let order = self.chain();
        for &b in &order {
            self.blocks[b].predecessors = 0;
        }
        let mut stack = self.traversal_stack();
        let entry = self.entry;
        self.blocks[entry].predecessors = 1;
        stack.push(entry);
        self.blocks[entry].visited = true;
        while let Some(b) = stack.pop() {
            if let Some(next) = self.blocks[b].next
                && self.blocks[b].has_fallthrough()
            {
                if !self.blocks[next].visited {
                    debug_assert_eq!(self.blocks[next].predecessors, 0);
                    stack.push(next);
                    self.blocks[next].visited = true;
                }
                self.blocks[next].predecessors += 1;
            }
            for i in 0..self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                if is_jump(instr.opcode) || is_block_push(instr.opcode) {
                    let target = instr.target();
                    if !self.blocks[target].visited {
                        stack.push(target);
                        self.blocks[target].visited = true;
                    }
                    self.blocks[target].predecessors += 1;
                }
            }
        }
        // Delete unreachable instructions.
        for &b in &order {
            if self.blocks[b].predecessors == 0 {
                self.blocks[b].instrs.clear();
                self.blocks[b].except_handler = false;
            }
        }
    }

    /// `basicblock_remove_redundant_nops`: removes `NOP`s that carry no line information;
    /// returns how many.
    fn basicblock_remove_redundant_nops(&mut self, bb: BlockId) -> usize {
        let n = self.blocks[bb].instrs.len();
        let mut dest = 0;
        let mut prev_lineno = -1;
        for src in 0..n {
            let instr = self.blocks[bb].instrs[src];
            let lineno = instr.loc.line;
            if instr.opcode == Opcode::NOP {
                // Eliminate a no-op without a line number,
                if lineno < 0 {
                    continue;
                }
                // or if the previous instruction had the same line number,
                if prev_lineno == lineno {
                    continue;
                }
                // or if the next instruction has the same line number or none.
                if src < n - 1 {
                    let next_lineno = self.blocks[bb].instrs[src + 1].loc.line;
                    if next_lineno == lineno {
                        continue;
                    }
                    if next_lineno < 0 {
                        self.blocks[bb].instrs[src + 1].loc = instr.loc;
                        continue;
                    }
                } else if let Some(next) = self.next_nonempty_block(self.blocks[bb].next) {
                    // Or if the last instruction of the block and the next block has the same
                    // line number.
                    let next_loc = self.blocks[next]
                        .instrs
                        .iter()
                        // Skip over NOPs without a location, they will be removed.
                        .find(|i| !(i.opcode == Opcode::NOP && i.loc.line < 0))
                        .map_or(Loc::NONE, |i| i.loc);
                    if lineno == next_loc.line {
                        continue;
                    }
                }
            }
            if dest != src {
                self.blocks[bb].instrs[dest] = instr;
            }
            dest += 1;
            prev_lineno = lineno;
        }
        self.blocks[bb].instrs.truncate(dest);
        n - dest
    }

    /// `remove_redundant_nops`.
    fn remove_redundant_nops(&mut self) -> usize {
        let mut changes = 0;
        let mut b = Some(self.entry);
        while let Some(id) = b {
            changes += self.basicblock_remove_redundant_nops(id);
            b = self.blocks[id].next;
        }
        changes
    }

    /// `remove_redundant_nops_and_pairs`: also removes a constant load (or `COPY 1`) followed
    /// by `POP_TOP`, across fallthrough edges.
    fn remove_redundant_nops_and_pairs(&mut self) {
        let mut done = false;
        while !done {
            done = true;
            let mut instr: Option<(BlockId, usize)> = None;
            let mut b = Some(self.entry);
            while let Some(id) = b {
                self.basicblock_remove_redundant_nops(id);
                if self.blocks[id].label != NO_LABEL {
                    // This block is a jump target: forget instr.
                    instr = None;
                }
                for i in 0..self.blocks[id].instrs.len() {
                    let prev_instr = instr;
                    instr = Some((id, i));
                    let (prev_opcode, prev_oparg) =
                        prev_instr.map_or((Opcode(0), 0), |(pb, pi)| {
                            let prev = &self.blocks[pb].instrs[pi];
                            (prev.opcode, prev.oparg)
                        });
                    let opcode = self.blocks[id].instrs[i].opcode;
                    let is_redundant_pair = opcode == Opcode::POP_TOP
                        && (loads_const(prev_opcode)
                            || (prev_opcode == Opcode::COPY && prev_oparg == 1));
                    if is_redundant_pair && let Some((pb, pi)) = prev_instr {
                        self.blocks[pb].instrs[pi].set_op0(Opcode::NOP);
                        self.blocks[id].instrs[i].set_op0(Opcode::NOP);
                        done = false;
                    }
                }
                let ends_in_jump =
                    instr.is_some_and(|(ib, ii)| is_jump(self.blocks[ib].instrs[ii].opcode));
                if ends_in_jump || !self.blocks[id].has_fallthrough() {
                    instr = None;
                }
                b = self.blocks[id].next;
            }
        }
    }

    /// `remove_redundant_jumps`: turns unconditional jumps to the next non-empty block into
    /// `NOP`s; returns how many.
    fn remove_redundant_jumps(&mut self) -> Result<usize, EmitError> {
        let mut changes = 0;
        let mut b = Some(self.entry);
        while let Some(id) = b {
            if let Some(&last) = self.blocks[id].last() {
                debug_assert!(!is_assembler_opcode(last.opcode));
                if is_unconditional_jump(last.opcode) {
                    let Some(jump_target) = self.next_nonempty_block(Some(last.target())) else {
                        return Err(invalid("jump with NULL target".into(), last.loc.line));
                    };
                    if Some(jump_target) == self.next_nonempty_block(self.blocks[id].next) {
                        changes += 1;
                        if let Some(last) = self.blocks[id].instrs.last_mut() {
                            last.set_op0(Opcode::NOP);
                        }
                    }
                }
            }
            b = self.blocks[id].next;
        }
        Ok(changes)
    }

    /// `remove_redundant_nops_and_jumps`.
    fn remove_redundant_nops_and_jumps(&mut self) -> Result<(), EmitError> {
        loop {
            // Convergence is guaranteed: redundant jumps and nops only decrease.
            let removed_nops = self.remove_redundant_nops();
            let removed_jumps = self.remove_redundant_jumps()?;
            if removed_nops + removed_jumps == 0 {
                return Ok(());
            }
        }
    }

    /// `basicblock_inline_small_or_no_lineno_blocks`: if `bb` ends with an unconditional jump
    /// to a small exit block or a block without line numbers (and no fallthrough), replaces
    /// the jump by a copy of the target.
    fn basicblock_inline_small_or_no_lineno_blocks(&mut self, bb: BlockId) -> bool {
        let Some(&last) = self.blocks[bb].last() else {
            return false;
        };
        if !is_unconditional_jump(last.opcode) {
            return false;
        }
        let target = last.target();
        let small_exit_block =
            self.blocks[target].exits_scope() && self.blocks[target].instrs.len() <= MAX_COPY_SIZE;
        let no_lineno_no_fallthrough =
            self.blocks[target].has_no_lineno() && !self.blocks[target].has_fallthrough();
        if !(small_exit_block || no_lineno_no_fallthrough) {
            return false;
        }
        debug_assert!(is_jump(last.opcode));
        let removed_jump_opcode = last.opcode;
        if let Some(last) = self.blocks[bb].instrs.last_mut() {
            last.set_op0(Opcode::NOP);
        }
        let copied = self.blocks[target].instrs.clone();
        self.blocks[bb].instrs.extend(copied);
        if no_lineno_no_fallthrough
            && let Some(last) = self.blocks[bb].instrs.last_mut()
            && is_unconditional_jump(last.opcode)
            && removed_jump_opcode == Opcode::JUMP
        {
            // Make sure we don't lose eval breaker checks.
            last.opcode = Opcode::JUMP;
        }
        self.blocks[target].predecessors -= 1;
        true
    }

    /// `inline_small_or_no_lineno_blocks`.
    fn inline_small_or_no_lineno_blocks(&mut self) {
        loop {
            let mut changes = false;
            let mut b = Some(self.entry);
            while let Some(id) = b {
                changes |= self.basicblock_inline_small_or_no_lineno_blocks(id);
                b = self.blocks[id].next;
            }
            // Every change removes a jump, ensuring convergence.
            if !changes {
                return;
            }
        }
    }

    /// `jump_thread`: retargets the jump ending `bb` (at `i`) to the target of the jump
    /// `target` it lands on, with `opcode`; 1 if it did.
    fn jump_thread(&mut self, bb: BlockId, i: usize, target: CfgInstr, opcode: Opcode) -> isize {
        let inst = self.blocks[bb].instrs[i];
        debug_assert!(is_jump(inst.opcode) && is_jump(target.opcode));
        debug_assert_eq!(i, self.blocks[bb].instrs.len() - 1);
        // bpo-45773: if the targets agree nothing changes (and we would loop forever).
        if inst.target != target.target {
            // Change inst to NOP and append a jump to target's target; the NOP is removed
            // later if it is not needed for the line number.
            self.blocks[bb].instrs[i].set_op0(Opcode::NOP);
            self.add_jump(bb, opcode, target.target(), target.loc, target.except);
            return 1;
        }
        0
    }

    /// `get_const_loading_instrs`: walking back from `start` over `NOP`s, the indices of the
    /// `size` constant loads that precede, in order; `None` if something else comes first.
    fn get_const_loading_instrs(
        &self,
        bb: BlockId,
        start: isize,
        size: usize,
    ) -> Option<Vec<usize>> {
        debug_assert!(size <= STACK_USE_GUIDELINE as usize);
        let instrs = &self.blocks[bb].instrs;
        let mut found = vec![0; size];
        let mut remaining = size;
        let mut pos = start;
        while pos >= 0 && remaining > 0 {
            let instr = &instrs[pos as usize];
            if instr.opcode != Opcode::NOP {
                if !loads_const(instr.opcode) {
                    return None;
                }
                remaining -= 1;
                found[remaining] = pos as usize;
            }
            pos -= 1;
        }
        (remaining == 0).then_some(found)
    }

    /// `nop_out`: turns the instructions at `positions` into location-less `NOP`s.
    fn nop_out(&mut self, bb: BlockId, positions: &[usize]) {
        for &pos in positions {
            let instr = &mut self.blocks[bb].instrs[pos];
            debug_assert_ne!(instr.opcode, Opcode::NOP);
            instr.set_op0(Opcode::NOP);
            instr.loc = Loc::NONE;
        }
    }

    /// The constants loaded at `positions` of `bb`, as items of a folded collection.
    fn const_items(
        &self,
        bb: BlockId,
        positions: &[usize],
        consts: &[Const],
    ) -> Result<Vec<Const>, EmitError> {
        positions
            .iter()
            .map(|&pos| {
                let instr = &self.blocks[bb].instrs[pos];
                get_const_value(instr.opcode, instr.oparg, consts)?.into_item(instr.loc.line)
            })
            .collect()
    }

    /// `fold_tuple_of_constants`: `LOAD_CONST c1 … LOAD_CONST cn BUILD_TUPLE n` becomes
    /// `LOAD_CONST (c1, …, cn)`.
    fn fold_tuple_of_constants(
        &mut self,
        bb: BlockId,
        i: usize,
        consts: &mut Vec<Const>,
    ) -> Result<(), EmitError> {
        let instr = self.blocks[bb].instrs[i];
        debug_assert_eq!(instr.opcode, Opcode::BUILD_TUPLE);
        let seq_size = instr.oparg;
        if seq_size > STACK_USE_GUIDELINE {
            return Ok(());
        }
        let Some(const_instrs) =
            self.get_const_loading_instrs(bb, i as isize - 1, seq_size as usize)
        else {
            // Not a constant sequence.
            return Ok(());
        };
        let items = self.const_items(bb, &const_instrs, consts)?;
        self.nop_out(bb, &const_instrs);
        instr_make_load_const(
            &mut self.blocks[bb].instrs[i],
            Const::Tuple(items.into()),
            consts,
        );
        Ok(())
    }

    /// `fold_constant_seq_into_load_const`: a list or set built from constants by appends
    /// (optionally turned into a tuple) becomes one constant tuple or frozenset. `i` is the
    /// `LIST_TO_TUPLE` intrinsic or the last `LIST_APPEND`/`SET_ADD`.
    fn fold_constant_seq_into_load_const(
        &mut self,
        bb: BlockId,
        i: usize,
        consts: &mut Vec<Const>,
    ) -> Result<(), EmitError> {
        let target = self.blocks[bb].instrs[i];
        debug_assert!(
            matches!(target.opcode, Opcode::LIST_APPEND | Opcode::SET_ADD)
                || (target.opcode == Opcode::CALL_INTRINSIC_1
                    && target.oparg == INTRINSIC_LIST_TO_TUPLE)
        );
        let expected_append = target.opcode == Opcode::CALL_INTRINSIC_1;
        let append_op = if expected_append {
            Opcode::LIST_APPEND
        } else {
            target.opcode
        };
        let build_op = if append_op == Opcode::LIST_APPEND {
            Opcode::BUILD_LIST
        } else {
            Opcode::BUILD_SET
        };
        let mut consts_found = 0;
        // Walking backward from `i`, appends and constant loads alternate.
        let mut expect_append = expected_append;
        for pos in (0..i).rev() {
            let instr = self.blocks[bb].instrs[pos];
            if instr.opcode == Opcode::NOP {
                continue;
            }
            if instr.opcode == build_op && instr.oparg == 0 {
                if !expect_append {
                    // Not a sequence start.
                    return Ok(());
                }
                // Sequence start: we are done.
                let mut items = vec![Const::None; consts_found];
                let newpos_start = if expected_append { i - 1 } else { i };
                for newpos in (pos..=newpos_start).rev() {
                    let instr = self.blocks[bb].instrs[newpos];
                    if instr.opcode == Opcode::NOP {
                        continue;
                    }
                    if loads_const(instr.opcode) {
                        debug_assert!(consts_found > 0);
                        consts_found -= 1;
                        items[consts_found] = get_const_value(instr.opcode, instr.oparg, consts)?
                            .into_item(instr.loc.line)?;
                    }
                    self.nop_out(bb, &[newpos]);
                }
                debug_assert_eq!(consts_found, 0);
                let newconst = if build_op == Opcode::BUILD_SET {
                    frozenset_new(items)
                } else {
                    Const::Tuple(items.into())
                };
                instr_make_load_const(&mut self.blocks[bb].instrs[i], newconst, consts);
                return Ok(());
            }
            if expect_append {
                if instr.opcode != append_op || instr.oparg != 1 {
                    return Ok(());
                }
            } else {
                if !loads_const(instr.opcode) {
                    return Ok(());
                }
                consts_found += 1;
            }
            expect_append = !expect_append;
        }
        // Did not find the sequence start.
        Ok(())
    }

    /// `optimize_lists_and_sets`: constant lists and sets iterated or tested for membership
    /// become constant tuples and frozensets (other such lists become tuples); longer
    /// constant literals become `BUILD_LIST 0, LOAD_CONST (…), LIST_EXTEND 1` (or the set
    /// equivalent).
    fn optimize_lists_and_sets(
        &mut self,
        bb: BlockId,
        i: usize,
        nextop: Opcode,
        consts: &mut Vec<Const>,
    ) -> Result<(), EmitError> {
        let instr = self.blocks[bb].instrs[i];
        debug_assert!(matches!(
            instr.opcode,
            Opcode::BUILD_LIST | Opcode::BUILD_SET
        ));
        let contains_or_iter = matches!(nextop, Opcode::GET_ITER | Opcode::CONTAINS_OP);
        let seq_size = instr.oparg;
        if seq_size > STACK_USE_GUIDELINE
            || (seq_size < MIN_CONST_SEQUENCE_SIZE && !contains_or_iter)
        {
            return Ok(());
        }
        let Some(const_instrs) =
            self.get_const_loading_instrs(bb, i as isize - 1, seq_size as usize)
        else {
            // Not a constant sequence.
            if contains_or_iter && instr.opcode == Opcode::BUILD_LIST {
                // Iterate over a tuple instead of a list.
                self.blocks[bb].instrs[i].set_op1(Opcode::BUILD_TUPLE, instr.oparg);
            }
            return Ok(());
        };
        let items = self.const_items(bb, &const_instrs, consts)?;
        let const_result = if instr.opcode == Opcode::BUILD_SET {
            frozenset_new(items)
        } else {
            Const::Tuple(items.into())
        };
        let index = add_const(const_result, consts);
        self.nop_out(bb, &const_instrs);
        let instrs = &mut self.blocks[bb].instrs;
        if contains_or_iter {
            instrs[i].set_op1(Opcode::LOAD_CONST, index);
        } else {
            debug_assert!(i >= 2);
            instrs[i - 2].loc = instr.loc;
            instrs[i - 2].set_op1(instr.opcode, 0);
            instrs[i - 1].set_op1(Opcode::LOAD_CONST, index);
            let extend = if instr.opcode == Opcode::BUILD_LIST {
                Opcode::LIST_EXTEND
            } else {
                Opcode::SET_UPDATE
            };
            instrs[i].set_op1(extend, 1);
        }
        Ok(())
    }

    /// `fold_const_binop`: a `BINARY_OP` on two constant loads becomes a load of the result.
    fn fold_const_binop(
        &mut self,
        bb: BlockId,
        i: usize,
        consts: &mut Vec<Const>,
        fold: &mut dyn Fold,
    ) -> Result<(), EmitError> {
        let binop = self.blocks[bb].instrs[i];
        debug_assert_eq!(binop.opcode, Opcode::BINARY_OP);
        let Some(operands) = self.get_const_loading_instrs(bb, i as isize - 1, 2) else {
            // Not a constant sequence.
            return Ok(());
        };
        let (lhs_instr, rhs_instr) = (
            self.blocks[bb].instrs[operands[0]],
            self.blocks[bb].instrs[operands[1]],
        );
        let newconst = {
            let lhs = get_const_value(lhs_instr.opcode, lhs_instr.oparg, consts)?;
            let rhs = get_const_value(rhs_instr.opcode, rhs_instr.oparg, consts)?;
            match (lhs.get(), rhs.get()) {
                (Some(lhs), Some(rhs)) => eval_const_binop(fold, lhs, binop.oparg, rhs),
                _ => None,
            }
        };
        let Some(newconst) = newconst else {
            return Ok(());
        };
        self.nop_out(bb, &operands);
        instr_make_load_const(&mut self.blocks[bb].instrs[i], newconst, consts);
        Ok(())
    }

    /// `fold_const_unaryop`: a unary operation on a constant load becomes a load of the
    /// result.
    fn fold_const_unaryop(
        &mut self,
        bb: BlockId,
        i: usize,
        consts: &mut Vec<Const>,
        fold: &mut dyn Fold,
    ) -> Result<(), EmitError> {
        let unaryop = self.blocks[bb].instrs[i];
        let Some(operand) = self.get_const_loading_instrs(bb, i as isize - 1, 1) else {
            // Not a constant.
            return Ok(());
        };
        let operand_instr = self.blocks[bb].instrs[operand[0]];
        let newconst = {
            let value = get_const_value(operand_instr.opcode, operand_instr.oparg, consts)?;
            eval_const_unaryop(fold, &value, unaryop.opcode, unaryop.oparg)
        };
        let Some(newconst) = newconst else {
            return Ok(());
        };
        debug_assert!(unaryop.opcode != Opcode::UNARY_NOT || matches!(newconst, Const::Bool(_)));
        self.nop_out(bb, &operand);
        instr_make_load_const(&mut self.blocks[bb].instrs[i], newconst, consts);
        Ok(())
    }

    /// `swaptimize`: replaces the run of `SWAP`s and `NOP`s at `*ix` by an optimal one with
    /// the same effect, leaving `*ix` at its last instruction.
    fn swaptimize(&mut self, bb: BlockId, ix: &mut usize) {
        /// `VISITED`: a stack slot whose cycle is already handled.
        const VISITED: i32 = -1;
        let start = *ix;
        let instrs = &mut self.blocks[bb].instrs;
        debug_assert_eq!(instrs[start].opcode, Opcode::SWAP);
        // The length of the run and the maximum depth of its stack manipulations.
        let mut depth = instrs[start].oparg as usize;
        let mut len = 0;
        let mut more = false;
        let limit = instrs.len() - start;
        loop {
            len += 1;
            if len >= limit {
                break;
            }
            let instr = &instrs[start + len];
            if instr.opcode == Opcode::SWAP {
                depth = depth.max(instr.oparg as usize);
                more = true;
            } else if instr.opcode != Opcode::NOP {
                break;
            }
        }
        // Already optimal with only one SWAP.
        if !more {
            return;
        }
        // Simulate the combined effect of the run on a stack {0, 1, …, depth - 1}.
        let mut stack: Vec<i32> = (0..depth as i32).collect();
        for instr in &instrs[start..start + len] {
            if instr.opcode == Opcode::SWAP {
                // SWAPs are 1-indexed.
                stack.swap(0, instr.oparg as usize - 1);
            }
        }
        // Un-shuffle cycle by cycle (https://cs.stackexchange.com/a/13938), writing the
        // moves backwards from the end of the run, which shuffles instead.
        let mut current = len as isize - 1;
        for i in 0..depth {
            // Skip visited items and items already in place.
            if stack[i] == VISITED || stack[i] == i as i32 {
                continue;
            }
            // Traverse the cycle, swapping each item with the next; the loop-and-a-half
            // puts 0 into every cycle, since we can only swap from there.
            let mut j = i;
            loop {
                // Swapping the top with itself is pointless.
                if j != 0 {
                    debug_assert!(current >= 0);
                    let instr = &mut instrs[start + current as usize];
                    instr.opcode = Opcode::SWAP;
                    instr.oparg = j as i32 + 1;
                    current -= 1;
                }
                if stack[j] == VISITED {
                    // Completed the cycle.
                    debug_assert_eq!(j, i);
                    break;
                }
                let next_j = stack[j];
                stack[j] = VISITED;
                j = next_j as usize;
            }
        }
        // NOP out the unused instructions.
        while current >= 0 {
            instrs[start + current as usize].set_op0(Opcode::NOP);
            current -= 1;
        }
        *ix += len - 1;
    }

    /// `next_swappable_instruction`: the next swappable instruction after `i`, skipping
    /// `NOP`s, without crossing to another line when `lineno` is known.
    fn next_swappable_instruction(&self, bb: BlockId, i: usize, lineno: i32) -> Option<usize> {
        let instrs = &self.blocks[bb].instrs;
        for (k, instr) in instrs.iter().enumerate().skip(i + 1) {
            if lineno >= 0 && instr.loc.line != lineno {
                // Optimizing across this instruction could change which names are bound
                // between line tracing events.
                return None;
            }
            if instr.opcode == Opcode::NOP {
                continue;
            }
            return swappable(instr.opcode).then_some(k);
        }
        None
    }

    /// `apply_static_swaps`: applies `SWAP`s at or before `i` by reordering the swappable
    /// instructions after them (`SWAP 2, POP_TOP, STORE_FAST x` → `NOP, STORE_FAST x,
    /// POP_TOP`).
    fn apply_static_swaps(&mut self, bb: BlockId, i: usize) {
        // `STORES_TO`.
        let stores_to = |instr: &CfgInstr| match instr.opcode {
            Opcode::STORE_FAST | Opcode::STORE_FAST_MAYBE_NULL => instr.oparg,
            _ => -1,
        };
        // SWAPs are to our left, and potential swaperands are to our right.
        for i in (0..=i).rev() {
            let swap = self.blocks[bb].instrs[i];
            if swap.opcode != Opcode::SWAP {
                if swap.opcode == Opcode::NOP || swappable(swap.opcode) {
                    // Nope, but we know how to handle these. Keep looking.
                    continue;
                }
                // We can't reason about what this instruction does. Bail.
                return;
            }
            let Some(j) = self.next_swappable_instruction(bb, i, -1) else {
                return;
            };
            let mut k = j;
            let lineno = self.blocks[bb].instrs[j].loc.line;
            for _ in 1..swap.oparg {
                let Some(next) = self.next_swappable_instruction(bb, k, lineno) else {
                    return;
                };
                k = next;
            }
            // Not safe if the two instructions store to the same local, or if any
            // instruction between them stores to the local of either.
            let instrs = &self.blocks[bb].instrs;
            let store_j = stores_to(&instrs[j]);
            let store_k = stores_to(&instrs[k]);
            if store_j >= 0 || store_k >= 0 {
                if store_j == store_k {
                    return;
                }
                if instrs[j + 1..k].iter().any(|instr| {
                    let store = stores_to(instr);
                    store >= 0 && (store == store_j || store == store_k)
                }) {
                    return;
                }
            }
            // Success!
            let instrs = &mut self.blocks[bb].instrs;
            instrs[i].set_op0(Opcode::NOP);
            instrs.swap(j, k);
        }
    }

    /// `basicblock_optimize_load_const`: small-int and common-constant loads, constant
    /// conditions, `is None` jumps and `TO_BOOL` of constants.
    fn basicblock_optimize_load_const(
        &mut self,
        bb: BlockId,
        consts: &mut Vec<Const>,
    ) -> Result<(), EmitError> {
        let mut opcode = Opcode(0);
        let mut oparg = 0;
        for i in 0..self.blocks[bb].instrs.len() {
            let inst = self.blocks[bb].instrs[i];
            if inst.opcode == Opcode::LOAD_CONST {
                let value = get_const_value(inst.opcode, inst.oparg, consts)?;
                if let Some(arg) = value.get().and_then(small_int_arg) {
                    self.blocks[bb].instrs[i].set_op1(Opcode::LOAD_SMALL_INT, arg);
                }
            }
            let inst = self.blocks[bb].instrs[i];
            let is_copy_of_load_const =
                opcode == Opcode::LOAD_CONST && inst.opcode == Opcode::COPY && inst.oparg == 1;
            if !is_copy_of_load_const {
                opcode = inst.opcode;
                oparg = inst.oparg;
            }
            debug_assert!(!is_assembler_opcode(opcode));
            if !loads_const(opcode) {
                continue;
            }
            let len = self.blocks[bb].instrs.len();
            let nextop = if i + 1 < len {
                self.blocks[bb].instrs[i + 1].opcode
            } else {
                Opcode(0)
            };
            match nextop {
                Opcode::POP_JUMP_IF_FALSE
                | Opcode::POP_JUMP_IF_TRUE
                | Opcode::JUMP_IF_FALSE
                | Opcode::JUMP_IF_TRUE => {
                    // Remove LOAD_CONST const; conditional jump.
                    let is_true = get_const_value(opcode, oparg, consts)?.is_true();
                    let instrs = &mut self.blocks[bb].instrs;
                    if get_stack_effects(i32::from(nextop.0), 0, None) == Some(-1) {
                        // POP_JUMP_IF_FALSE or POP_JUMP_IF_TRUE.
                        instrs[i].set_op0(Opcode::NOP);
                    }
                    let jump_if_true =
                        matches!(nextop, Opcode::POP_JUMP_IF_TRUE | Opcode::JUMP_IF_TRUE);
                    if is_true == jump_if_true {
                        instrs[i + 1].opcode = Opcode::JUMP;
                    } else {
                        instrs[i + 1].set_op0(Opcode::NOP);
                    }
                }
                Opcode::IS_OP => {
                    // `LOAD_CONST None; IS_OP; [TO_BOOL;] POP_JUMP_IF_{TRUE,FALSE}` becomes
                    // `POP_JUMP_IF_NONE` or `POP_JUMP_IF_NOT_NONE`.
                    let is_none = matches!(
                        get_const_value(opcode, oparg, consts)?.get(),
                        Some(Const::None)
                    );
                    if is_none && len > i + 2 {
                        let instrs = &mut self.blocks[bb].instrs;
                        let mut jump = i + 2;
                        // Get rid of TO_BOOL regardless.
                        let mut fits = true;
                        if instrs[jump].opcode == Opcode::TO_BOOL {
                            instrs[jump].set_op0(Opcode::NOP);
                            fits = len > i + 3;
                            jump = i + 3;
                        }
                        if fits {
                            let mut invert = instrs[i + 1].oparg != 0;
                            let jump_op = instrs[jump].opcode;
                            if jump_op == Opcode::POP_JUMP_IF_FALSE {
                                invert = !invert;
                            }
                            if matches!(
                                jump_op,
                                Opcode::POP_JUMP_IF_FALSE | Opcode::POP_JUMP_IF_TRUE
                            ) {
                                instrs[i].set_op0(Opcode::NOP);
                                instrs[i + 1].set_op0(Opcode::NOP);
                                instrs[jump].opcode = if invert {
                                    Opcode::POP_JUMP_IF_NOT_NONE
                                } else {
                                    Opcode::POP_JUMP_IF_NONE
                                };
                            }
                        }
                    }
                }
                Opcode::TO_BOOL => {
                    let is_true = get_const_value(opcode, oparg, consts)?.is_true();
                    let index = add_const(Const::Bool(is_true), consts);
                    let instrs = &mut self.blocks[bb].instrs;
                    instrs[i].set_op0(Opcode::NOP);
                    instrs[i + 1].set_op1(Opcode::LOAD_CONST, index);
                }
                _ => {}
            }
            let inst = self.blocks[bb].instrs[i];
            if inst.opcode == Opcode::LOAD_CONST {
                let value = get_const_value(inst.opcode, inst.oparg, consts)?;
                if let Some(arg) = value.get().and_then(common_const_arg) {
                    self.blocks[bb].instrs[i].set_op1(Opcode::LOAD_COMMON_CONSTANT, arg);
                }
            }
        }
        Ok(())
    }

    /// `optimize_load_const`.
    fn optimize_load_const(&mut self, consts: &mut Vec<Const>) -> Result<(), EmitError> {
        let mut b = Some(self.entry);
        while let Some(id) = b {
            self.basicblock_optimize_load_const(id, consts)?;
            b = self.blocks[id].next;
        }
        Ok(())
    }

    /// `optimize_basic_block`: the peephole optimizer and constant folder for one block.
    fn optimize_basic_block(
        &mut self,
        bb: BlockId,
        consts: &mut Vec<Const>,
        fold: &mut dyn Fold,
    ) -> Result<(), EmitError> {
        let nop = CfgInstr::new(Opcode::NOP, 0, Loc::NONE, None);
        let mut i: isize = 0;
        while (i as usize) < self.blocks[bb].instrs.len() {
            let iu = i as usize;
            let inst = self.blocks[bb].instrs[iu];
            let (opcode, oparg) = (inst.opcode, inst.oparg);
            let target = if has_target(opcode) {
                let block = &self.blocks[inst.target()];
                debug_assert!(!block.instrs.is_empty());
                let target = block.instrs.first().copied().unwrap_or(nop);
                debug_assert!(!is_assembler_opcode(target.opcode));
                target
            } else {
                nop
            };
            let len = self.blocks[bb].instrs.len();
            let next = (iu + 1 < len).then(|| self.blocks[bb].instrs[iu + 1]);
            let nextop = next.map_or(Opcode(0), |n| n.opcode);
            debug_assert!(!is_assembler_opcode(opcode));
            match opcode {
                // Fold tuples of constants; skip BUILD_TUPLE(1) UNPACK_SEQUENCE(1); replace
                // BUILD_TUPLE(n) UNPACK_SEQUENCE(n) with SWAP(n) for n = 2, 3.
                Opcode::BUILD_TUPLE => {
                    if nextop == Opcode::UNPACK_SEQUENCE
                        && next.is_some_and(|n| n.oparg == oparg)
                        && matches!(oparg, 1..=3)
                    {
                        let instrs = &mut self.blocks[bb].instrs;
                        instrs[iu].set_op0(Opcode::NOP);
                        if oparg == 1 {
                            instrs[iu + 1].set_op0(Opcode::NOP);
                        } else {
                            instrs[iu + 1].opcode = Opcode::SWAP;
                        }
                    } else {
                        self.fold_tuple_of_constants(bb, iu, consts)?;
                    }
                }
                Opcode::BUILD_LIST | Opcode::BUILD_SET => {
                    self.optimize_lists_and_sets(bb, iu, nextop, consts)?;
                }
                Opcode::POP_JUMP_IF_NOT_NONE
                | Opcode::POP_JUMP_IF_NONE
                | Opcode::POP_JUMP_IF_FALSE
                | Opcode::POP_JUMP_IF_TRUE => {
                    if target.opcode == Opcode::JUMP {
                        i -= self.jump_thread(bb, iu, target, opcode);
                    }
                }
                Opcode::JUMP_IF_FALSE | Opcode::JUMP_IF_TRUE => {
                    let (same, other) = if opcode == Opcode::JUMP_IF_FALSE {
                        (Opcode::JUMP_IF_FALSE, Opcode::JUMP_IF_TRUE)
                    } else {
                        (Opcode::JUMP_IF_TRUE, Opcode::JUMP_IF_FALSE)
                    };
                    if target.opcode == Opcode::JUMP || target.opcode == same {
                        i -= self.jump_thread(bb, iu, target, same);
                    } else if target.opcode == other {
                        // No need to check for loops here: a block's b_next cannot point to
                        // itself.
                        let target_block = inst.target();
                        debug_assert_ne!(self.blocks[target_block].next, Some(target_block));
                        self.blocks[bb].instrs[iu].target = self.blocks[target_block].next;
                        i -= 1;
                    }
                }
                Opcode::JUMP | Opcode::JUMP_NO_INTERRUPT => match target.opcode {
                    Opcode::JUMP => i -= self.jump_thread(bb, iu, target, Opcode::JUMP),
                    Opcode::JUMP_NO_INTERRUPT => i -= self.jump_thread(bb, iu, target, opcode),
                    _ => {}
                },
                // FOR_ITER only jumps forward, but the JUMP at its target could go either way,
                // so it is not threaded.
                Opcode::FOR_ITER => {}
                Opcode::STORE_FAST => {
                    if let Some(next) = next
                        && next.opcode == opcode
                        && next.oparg == oparg
                        && inst.loc.line == next.loc.line
                    {
                        let instr = &mut self.blocks[bb].instrs[iu];
                        instr.opcode = Opcode::POP_TOP;
                        instr.oparg = 0;
                    }
                }
                Opcode::SWAP => {
                    if oparg == 1 {
                        self.blocks[bb].instrs[iu].set_op0(Opcode::NOP);
                    }
                }
                Opcode::LOAD_GLOBAL => {
                    if nextop == Opcode::PUSH_NULL && (oparg & 1) == 0 {
                        let instrs = &mut self.blocks[bb].instrs;
                        instrs[iu].set_op1(Opcode::LOAD_GLOBAL, oparg | 1);
                        instrs[iu + 1].set_op0(Opcode::NOP);
                    }
                }
                Opcode::COMPARE_OP => {
                    if nextop == Opcode::TO_BOOL {
                        let instrs = &mut self.blocks[bb].instrs;
                        instrs[iu].set_op0(Opcode::NOP);
                        instrs[iu + 1].set_op1(Opcode::COMPARE_OP, oparg | 16);
                    }
                }
                Opcode::CONTAINS_OP | Opcode::IS_OP => {
                    let instrs = &mut self.blocks[bb].instrs;
                    if nextop == Opcode::TO_BOOL {
                        instrs[iu].set_op0(Opcode::NOP);
                        instrs[iu + 1].set_op1(opcode, oparg);
                    } else if nextop == Opcode::UNARY_NOT {
                        instrs[iu].set_op0(Opcode::NOP);
                        let inverted = oparg ^ 1;
                        debug_assert!(inverted == 0 || inverted == 1);
                        instrs[iu + 1].set_op1(opcode, inverted);
                    }
                }
                Opcode::TO_BOOL => {
                    if nextop == Opcode::TO_BOOL {
                        self.blocks[bb].instrs[iu].set_op0(Opcode::NOP);
                    }
                }
                Opcode::UNARY_NOT => {
                    let instrs = &mut self.blocks[bb].instrs;
                    if nextop == Opcode::TO_BOOL {
                        instrs[iu].set_op0(Opcode::NOP);
                        instrs[iu + 1].set_op0(Opcode::UNARY_NOT);
                    } else if nextop == Opcode::UNARY_NOT {
                        instrs[iu].set_op0(Opcode::NOP);
                        instrs[iu + 1].set_op0(Opcode::NOP);
                    } else {
                        self.fold_const_unaryop(bb, iu, consts, fold)?;
                    }
                }
                Opcode::UNARY_INVERT | Opcode::UNARY_NEGATIVE => {
                    self.fold_const_unaryop(bb, iu, consts, fold)?;
                }
                Opcode::CALL_INTRINSIC_1 => {
                    if oparg == INTRINSIC_LIST_TO_TUPLE {
                        self.fold_constant_seq_into_load_const(bb, iu, consts)?;
                        let instr = &mut self.blocks[bb].instrs[iu];
                        if instr.opcode == Opcode::CALL_INTRINSIC_1 && nextop == Opcode::GET_ITER {
                            instr.set_op0(Opcode::NOP);
                        }
                    } else if oparg == INTRINSIC_UNARY_POSITIVE {
                        self.fold_const_unaryop(bb, iu, consts, fold)?;
                    }
                }
                Opcode::LIST_APPEND | Opcode::SET_ADD => {
                    if oparg == 1 && matches!(nextop, Opcode::GET_ITER | Opcode::CONTAINS_OP) {
                        self.fold_constant_seq_into_load_const(bb, iu, consts)?;
                    }
                }
                Opcode::BINARY_OP => self.fold_const_binop(bb, iu, consts, fold)?,
                _ => {}
            }
            i += 1;
        }

        let mut i = 0;
        while i < self.blocks[bb].instrs.len() {
            if self.blocks[bb].instrs[i].opcode == Opcode::SWAP {
                self.swaptimize(bb, &mut i);
                self.apply_static_swaps(bb, i);
            }
            i += 1;
        }
        Ok(())
    }

    /// `optimize_cfg`: transformations that shrink the code leave `NOP`s, removed at the end.
    fn optimize_cfg(
        &mut self,
        consts: &mut Vec<Const>,
        fold: &mut dyn Fold,
        firstlineno: i32,
    ) -> Result<(), EmitError> {
        self.check_cfg()?;
        self.inline_small_or_no_lineno_blocks();
        self.remove_unreachable();
        self.resolve_line_numbers(firstlineno);
        self.optimize_load_const(consts)?;
        let mut b = Some(self.entry);
        while let Some(id) = b {
            self.optimize_basic_block(id, consts, fold)?;
            b = self.blocks[id].next;
        }
        self.remove_redundant_nops_and_pairs();
        self.remove_unreachable();
        self.remove_redundant_nops_and_jumps()
    }

    /// `make_super_instruction`: fuses the instructions at `i` and `i + 1` into `super_op`
    /// when they share a line and both arguments fit four bits.
    fn make_super_instruction(&mut self, bb: BlockId, i: usize, super_op: Opcode) {
        let instrs = &mut self.blocks[bb].instrs;
        let (inst1, inst2) = (instrs[i], instrs[i + 1]);
        let (line1, line2) = (inst1.loc.line, inst2.loc.line);
        // Skip if the instructions are on different lines.
        if line1 >= 0 && line2 >= 0 && line1 != line2 {
            return;
        }
        if inst1.oparg >= 16 || inst2.oparg >= 16 {
            return;
        }
        instrs[i].set_op1(super_op, (inst1.oparg << 4) | inst2.oparg);
        instrs[i + 1].set_op0(Opcode::NOP);
    }

    /// `insert_superinstructions`.
    fn insert_superinstructions(&mut self) {
        for b in self.chain() {
            for i in 0..self.blocks[b].instrs.len() {
                let instrs = &self.blocks[b].instrs;
                let nextop = instrs.get(i + 1).map_or(Opcode(0), |n| n.opcode);
                match (instrs[i].opcode, nextop) {
                    (Opcode::LOAD_FAST, Opcode::LOAD_FAST) => {
                        self.make_super_instruction(b, i, Opcode::LOAD_FAST_LOAD_FAST);
                    }
                    (Opcode::STORE_FAST, Opcode::LOAD_FAST) => {
                        self.make_super_instruction(b, i, Opcode::STORE_FAST_LOAD_FAST);
                    }
                    (Opcode::STORE_FAST, Opcode::STORE_FAST) => {
                        self.make_super_instruction(b, i, Opcode::STORE_FAST_STORE_FAST);
                    }
                    _ => {}
                }
            }
        }
        self.remove_redundant_nops();
    }

    /// `optimize_load_fast`: turns `LOAD_FAST{_LOAD_FAST}` into the borrowing variants where
    /// the abstract interpretation of each block proves the frame's reference outlives the
    /// loaded one (consumed before the local is killed, never stored as a local).
    fn optimize_load_fast(&mut self) {
        let mut refs: Vec<Ref> = Vec::new();
        let max_instrs = self
            .chain()
            .into_iter()
            .map(|b| self.blocks[b].instrs.len())
            .max()
            .unwrap_or(0);
        let mut instr_flags = vec![0u8; max_instrs];
        let mut blocks = self.traversal_stack();
        let entry = self.entry;
        blocks.push(entry);
        self.blocks[entry].startdepth = 0;
        self.blocks[entry].visited = true;
        let push_block = Self::load_fast_push_block;
        let push = |refs: &mut Vec<Ref>, instr: i32, local: i32| refs.push(Ref { instr, local });

        while let Some(block) = blocks.pop() {
            debug_assert!(self.blocks[block].startdepth > -1);
            let n = self.blocks[block].instrs.len();
            // Reset the per-block state; values on the stack at entry are dummies.
            instr_flags[..n].fill(0);
            refs.clear();
            for _ in 0..self.blocks[block].startdepth {
                push(&mut refs, DUMMY_INSTR, NOT_LOCAL);
            }
            for i in 0..n {
                let instr = self.blocks[block].instrs[i];
                let (opcode, oparg) = (instr.opcode, instr.oparg);
                let ii = i as i32;
                debug_assert_ne!(opcode, Opcode::EXTENDED_ARG);
                match opcode {
                    // Opcodes that load and store locals.
                    Opcode::DELETE_FAST => kill_local(&mut instr_flags, &refs, oparg),
                    Opcode::LOAD_FAST => push(&mut refs, ii, oparg),
                    Opcode::LOAD_FAST_AND_CLEAR => {
                        kill_local(&mut instr_flags, &refs, oparg);
                        push(&mut refs, ii, oparg);
                    }
                    Opcode::LOAD_FAST_LOAD_FAST => {
                        push(&mut refs, ii, oparg >> 4);
                        push(&mut refs, ii, oparg & 15);
                    }
                    Opcode::STORE_FAST => {
                        let r = ref_pop(&mut refs);
                        store_local(&mut instr_flags, &refs, oparg, r);
                    }
                    Opcode::STORE_FAST_LOAD_FAST => {
                        let r = ref_pop(&mut refs);
                        store_local(&mut instr_flags, &refs, oparg >> 4, r);
                        push(&mut refs, ii, oparg & 15);
                    }
                    Opcode::STORE_FAST_STORE_FAST => {
                        let r = ref_pop(&mut refs);
                        store_local(&mut instr_flags, &refs, oparg >> 4, r);
                        let r = ref_pop(&mut refs);
                        store_local(&mut instr_flags, &refs, oparg & 15, r);
                    }
                    // Opcodes that shuffle values on the stack.
                    Opcode::COPY => {
                        debug_assert!(oparg > 0);
                        let r = refs[refs.len() - oparg as usize];
                        refs.push(r);
                    }
                    Opcode::SWAP => {
                        debug_assert!(oparg >= 2);
                        let top = refs.len() - 1;
                        refs.swap(top + 1 - oparg as usize, top);
                    }
                    // Opcodes that consume no inputs.
                    Opcode::FORMAT_SIMPLE
                    | Opcode::GET_ANEXT
                    | Opcode::GET_ITER
                    | Opcode::GET_LEN
                    | Opcode::IMPORT_FROM
                    | Opcode::MATCH_KEYS
                    | Opcode::MATCH_MAPPING
                    | Opcode::MATCH_SEQUENCE
                    | Opcode::WITH_EXCEPT_START => {
                        let net_pushed =
                            opcode.pushed(oparg).unwrap_or(0) - opcode.popped(oparg).unwrap_or(0);
                        debug_assert!(net_pushed >= 0);
                        for _ in 0..net_pushed {
                            push(&mut refs, ii, NOT_LOCAL);
                        }
                    }
                    // Opcodes that consume some inputs and push no new values.
                    Opcode::DICT_MERGE
                    | Opcode::DICT_UPDATE
                    | Opcode::LIST_APPEND
                    | Opcode::LIST_EXTEND
                    | Opcode::MAP_ADD
                    | Opcode::RERAISE
                    | Opcode::SET_ADD
                    | Opcode::SET_UPDATE => {
                        let net_popped =
                            opcode.popped(oparg).unwrap_or(0) - opcode.pushed(oparg).unwrap_or(0);
                        debug_assert!(net_popped > 0);
                        for _ in 0..net_popped {
                            ref_pop(&mut refs);
                        }
                    }
                    Opcode::END_SEND => {
                        let tos = ref_pop(&mut refs);
                        ref_pop(&mut refs);
                        ref_pop(&mut refs);
                        refs.push(tos);
                    }
                    Opcode::SET_FUNCTION_ATTRIBUTE => {
                        let tos = ref_pop(&mut refs);
                        ref_pop(&mut refs);
                        refs.push(tos);
                    }
                    // Opcodes that consume some inputs and push new values.
                    Opcode::CHECK_EXC_MATCH => {
                        ref_pop(&mut refs);
                        push(&mut refs, ii, NOT_LOCAL);
                    }
                    Opcode::FOR_ITER => {
                        push_block(self, &mut blocks, instr.target(), refs.len() + 1);
                        push(&mut refs, ii, NOT_LOCAL);
                    }
                    Opcode::LOAD_ATTR | Opcode::LOAD_SUPER_ATTR => {
                        let self_ref = ref_pop(&mut refs);
                        if opcode == Opcode::LOAD_SUPER_ATTR {
                            ref_pop(&mut refs);
                            ref_pop(&mut refs);
                        }
                        push(&mut refs, ii, NOT_LOCAL);
                        if oparg & 1 != 0 {
                            // A method call: conservatively assume self is pushed back.
                            refs.push(self_ref);
                        }
                    }
                    Opcode::LOAD_SPECIAL | Opcode::PUSH_EXC_INFO => {
                        let tos = ref_pop(&mut refs);
                        push(&mut refs, ii, NOT_LOCAL);
                        refs.push(tos);
                    }
                    Opcode::SEND => {
                        push_block(self, &mut blocks, instr.target(), refs.len());
                        ref_pop(&mut refs);
                        push(&mut refs, ii, NOT_LOCAL);
                    }
                    // Opcodes that consume all of their inputs.
                    _ => {
                        let num_popped = opcode.popped(oparg).unwrap_or(0);
                        let num_pushed = opcode.pushed(oparg).unwrap_or(0);
                        if has_target(opcode) {
                            let depth = refs.len() as i32 - num_popped + num_pushed;
                            push_block(self, &mut blocks, instr.target(), depth as usize);
                        }
                        if !is_block_push(opcode) {
                            // Block pushes only affect the stack when jumping to the target.
                            for _ in 0..num_popped {
                                ref_pop(&mut refs);
                            }
                            for _ in 0..num_pushed {
                                push(&mut refs, ii, NOT_LOCAL);
                            }
                        }
                    }
                }
            }
            // Push the fallthrough block.
            if self.blocks[block].has_fallthrough() {
                let next = self.blocks[block].next.expect("a fallthrough block");
                push_block(self, &mut blocks, next, refs.len());
            }
            // Mark instructions whose values are on the stack at the end of the block.
            for r in &refs {
                if r.instr != -1 {
                    instr_flags[r.instr as usize] |= REF_UNCONSUMED;
                }
            }
            // Optimize instructions.
            for (instr, &flags) in self.blocks[block].instrs.iter_mut().zip(&instr_flags) {
                if flags == 0 {
                    match instr.opcode {
                        Opcode::LOAD_FAST => instr.opcode = Opcode::LOAD_FAST_BORROW,
                        Opcode::LOAD_FAST_LOAD_FAST => {
                            instr.opcode = Opcode::LOAD_FAST_BORROW_LOAD_FAST_BORROW;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// `load_fast_push_block`: queues `target` for `optimize_load_fast` once.
    fn load_fast_push_block(&mut self, sp: &mut Vec<BlockId>, target: BlockId, start_depth: usize) {
        debug_assert!(
            self.blocks[target].startdepth >= 0
                && self.blocks[target].startdepth as usize == start_depth
        );
        let _ = start_depth;
        if !self.blocks[target].visited {
            self.blocks[target].visited = true;
            sp.push(target);
        }
    }

    /// `maybe_push` (for `add_checks_for_loads_of_uninitialized_variables`): queues `b` if
    /// `unsafe_mask` adds to what is known about it; each block is on the stack at most once.
    fn maybe_push(&mut self, b: BlockId, unsafe_mask: u64, sp: &mut Vec<BlockId>) {
        let both = self.blocks[b].unsafe_locals_mask | unsafe_mask;
        if self.blocks[b].unsafe_locals_mask != both {
            self.blocks[b].unsafe_locals_mask = both;
            if !self.blocks[b].visited {
                sp.push(b);
                self.blocks[b].visited = true;
            }
        }
    }

    /// `scan_block_for_locals`: `LOAD_FAST` of a possibly unbound local becomes
    /// `LOAD_FAST_CHECK`.
    fn scan_block_for_locals(&mut self, b: BlockId, sp: &mut Vec<BlockId>) {
        // Bit i is set if local i is potentially uninitialized.
        let mut unsafe_mask = self.blocks[b].unsafe_locals_mask;
        for i in 0..self.blocks[b].instrs.len() {
            let instr = self.blocks[b].instrs[i];
            debug_assert_ne!(instr.opcode, Opcode::EXTENDED_ARG);
            if let Some(except) = instr.except {
                self.maybe_push(except, unsafe_mask, sp);
            }
            if instr.oparg >= 64 {
                continue;
            }
            debug_assert!(instr.oparg >= 0);
            let bit = 1u64 << instr.oparg;
            match instr.opcode {
                Opcode::DELETE_FAST
                | Opcode::LOAD_FAST_AND_CLEAR
                | Opcode::STORE_FAST_MAYBE_NULL => {
                    unsafe_mask |= bit;
                }
                // LOAD_FAST_CHECK: if it doesn't raise, the local is defined.
                Opcode::STORE_FAST | Opcode::LOAD_FAST_CHECK => unsafe_mask &= !bit,
                Opcode::LOAD_FAST => {
                    if unsafe_mask & bit != 0 {
                        self.blocks[b].instrs[i].opcode = Opcode::LOAD_FAST_CHECK;
                    }
                    unsafe_mask &= !bit;
                }
                _ => {}
            }
        }
        if let Some(next) = self.blocks[b].next
            && self.blocks[b].has_fallthrough()
        {
            self.maybe_push(next, unsafe_mask, sp);
        }
        if let Some(&last) = self.blocks[b].last()
            && is_jump(last.opcode)
        {
            self.maybe_push(last.target(), unsafe_mask, sp);
        }
    }

    /// `fast_scan_many_locals`: locals beyond the first 64 are checked one block at a time.
    fn fast_scan_many_locals(&mut self, nlocals: usize) {
        debug_assert!(nlocals > 64);
        // states[i - 64] == blocknum if local i is guaranteed to be initialized: it had a
        // LOAD_FAST or STORE_FAST earlier in the block (not followed by a deletion).
        let mut states = vec![0usize; nlocals - 64];
        let mut blocknum = 0;
        for b in self.chain() {
            blocknum += 1;
            for instr in &mut self.blocks[b].instrs {
                debug_assert_ne!(instr.opcode, Opcode::EXTENDED_ARG);
                let Ok(arg) = usize::try_from(instr.oparg) else {
                    continue;
                };
                if arg < 64 {
                    continue;
                }
                match instr.opcode {
                    Opcode::DELETE_FAST
                    | Opcode::LOAD_FAST_AND_CLEAR
                    | Opcode::STORE_FAST_MAYBE_NULL => states[arg - 64] = blocknum - 1,
                    Opcode::STORE_FAST => states[arg - 64] = blocknum,
                    Opcode::LOAD_FAST => {
                        if states[arg - 64] != blocknum {
                            instr.opcode = Opcode::LOAD_FAST_CHECK;
                        }
                        states[arg - 64] = blocknum;
                    }
                    _ => {}
                }
            }
        }
    }

    /// `remove_unused_consts`: drops constants no instruction loads (except the first, which
    /// may be the docstring) and renumbers the loads.
    fn remove_unused_consts(&mut self, consts: &mut Vec<Const>) {
        let nconsts = consts.len();
        if nconsts == 0 {
            return;
        }
        let mut used = vec![false; nconsts];
        // The first constant may be the docstring; keep it always.
        used[0] = true;
        let order = self.chain();
        for &b in &order {
            for instr in &self.blocks[b].instrs {
                if instr.opcode.has(flag::CONST) {
                    used[instr.oparg as usize] = true;
                }
            }
        }
        let n_used = used.iter().filter(|&&u| u).count();
        if n_used == nconsts {
            return;
        }
        let mut reverse_index_map = vec![-1; nconsts];
        let mut next = 0;
        for (old, &is_used) in used.iter().enumerate() {
            if is_used {
                reverse_index_map[old] = next;
                next += 1;
            }
        }
        let mut index = 0;
        consts.retain(|_| {
            index += 1;
            used[index - 1]
        });
        for &b in &order {
            for instr in &mut self.blocks[b].instrs {
                if instr.opcode.has(flag::CONST) {
                    let new = reverse_index_map[instr.oparg as usize];
                    debug_assert!((0..n_used as i32).contains(&new));
                    instr.oparg = new;
                }
            }
        }
    }

    /// `add_checks_for_loads_of_uninitialized_variables`.
    fn add_checks_for_loads_of_uninitialized_variables(&mut self, nlocals: usize, nparams: usize) {
        if nlocals == 0 {
            return;
        }
        let mut nlocals = nlocals;
        if nlocals > 64 {
            // To avoid O(nlocals**2) compilation, locals beyond the first 64 are only
            // analyzed one block at a time.
            self.fast_scan_many_locals(nlocals);
            nlocals = 64;
        }
        let mut sp = self.traversal_stack();
        // First origin of being uninitialized: the non-parameter locals at entry.
        let start_mask = (nparams..nlocals).fold(0u64, |mask, i| mask | 1 << i);
        let entry = self.entry;
        self.maybe_push(entry, start_mask, &mut sp);
        // Second origin: DELETE_FAST and the like anywhere, so scan every block once.
        let mut b = Some(self.entry);
        while let Some(id) = b {
            self.scan_block_for_locals(id, &mut sp);
            b = self.blocks[id].next;
        }
        // Propagate the uncertainty from the origins.
        while let Some(b) = sp.pop() {
            // No longer on the stack.
            self.blocks[b].visited = false;
            self.scan_block_for_locals(b, &mut sp);
        }
    }

    /// `mark_warm`: blocks reachable from the entry without exceptions.
    fn mark_warm(&mut self) {
        let mut stack = self.traversal_stack();
        let entry = self.entry;
        stack.push(entry);
        self.blocks[entry].visited = true;
        while let Some(b) = stack.pop() {
            debug_assert!(!self.blocks[b].except_handler);
            self.blocks[b].warm = true;
            if let Some(next) = self.blocks[b].next
                && self.blocks[b].has_fallthrough()
                && !self.blocks[next].visited
            {
                stack.push(next);
                self.blocks[next].visited = true;
            }
            for i in 0..self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                if is_jump(instr.opcode) && !self.blocks[instr.target()].visited {
                    stack.push(instr.target());
                    self.blocks[instr.target()].visited = true;
                }
            }
        }
    }

    /// `mark_cold`: blocks only reachable from exception handlers.
    fn mark_cold(&mut self) {
        self.mark_warm();
        let mut stack = self.traversal_stack();
        for b in self.chain() {
            if self.blocks[b].except_handler {
                debug_assert!(!self.blocks[b].warm);
                stack.push(b);
                self.blocks[b].visited = true;
            }
        }
        while let Some(b) = stack.pop() {
            self.blocks[b].cold = true;
            if let Some(next) = self.blocks[b].next
                && self.blocks[b].has_fallthrough()
                && !self.blocks[next].warm
                && !self.blocks[next].visited
            {
                stack.push(next);
                self.blocks[next].visited = true;
            }
            for i in 0..self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                if is_jump(instr.opcode) {
                    debug_assert_eq!(i, self.blocks[b].instrs.len() - 1);
                    let target = instr.target();
                    if !self.blocks[target].warm && !self.blocks[target].visited {
                        stack.push(target);
                        self.blocks[target].visited = true;
                    }
                }
            }
        }
    }

    /// `push_cold_blocks_to_end`: moves the cold blocks after the warm ones.
    fn push_cold_blocks_to_end(&mut self) -> Result<(), EmitError> {
        let entry = self.entry;
        if self.blocks[entry].next.is_none() {
            // A single block: nothing to reorder.
            return Ok(());
        }
        self.mark_cold();
        let mut next_lbl = self.get_max_label() + 1;

        // A cold block falling through to a warm block gets an explicit jump instead.
        let mut b = Some(entry);
        while let Some(id) = b {
            if self.blocks[id].cold
                && self.blocks[id].has_fallthrough()
                && let Some(next) = self.blocks[id].next
                && self.blocks[next].warm
            {
                let explicit_jump = self.new_block();
                if self.blocks[next].label == NO_LABEL {
                    self.blocks[next].label = next_lbl;
                    next_lbl += 1;
                }
                let label = self.blocks[next].label;
                let block = &mut self.blocks[explicit_jump];
                block.addop(Opcode::JUMP_NO_INTERRUPT, label, Loc::NONE, None);
                block.cold = true;
                block.next = Some(next);
                block.predecessors = 1;
                if let Some(last) = block.instrs.last_mut() {
                    last.target = Some(next);
                }
                self.blocks[id].next = Some(explicit_jump);
            }
            b = self.blocks[id].next;
        }

        // The first block can't be cold.
        debug_assert!(!self.blocks[entry].cold);
        let mut cold_blocks: Option<BlockId> = None;
        let mut cold_blocks_tail: Option<BlockId> = None;
        let mut b = entry;
        while self.blocks[b].next.is_some() {
            debug_assert!(!self.blocks[b].cold);
            while let Some(next) = self.blocks[b].next
                && !self.blocks[next].cold
            {
                b = next;
            }
            // b's next is the beginning of a cold streak, if any.
            let Some(streak) = self.blocks[b].next else {
                break;
            };
            let mut b_end = streak;
            while let Some(next) = self.blocks[b_end].next
                && self.blocks[next].cold
            {
                b_end = next;
            }
            // b_end is the end of the cold streak.
            match cold_blocks_tail {
                None => cold_blocks = Some(streak),
                Some(tail) => self.blocks[tail].next = Some(streak),
            }
            cold_blocks_tail = Some(b_end);
            self.blocks[b].next = self.blocks[b_end].next;
            self.blocks[b_end].next = None;
        }
        debug_assert!(self.blocks[b].next.is_none());
        self.blocks[b].next = cold_blocks;
        if cold_blocks.is_some() {
            self.remove_redundant_nops_and_jumps()?;
        }
        Ok(())
    }

    /// `convert_pseudo_conditional_jumps`: `JUMP_IF_FALSE`/`JUMP_IF_TRUE` become
    /// `COPY 1; TO_BOOL; POP_JUMP_IF_*`.
    fn convert_pseudo_conditional_jumps(&mut self) {
        for b in self.chain() {
            let mut i = 0;
            while i < self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                if matches!(instr.opcode, Opcode::JUMP_IF_FALSE | Opcode::JUMP_IF_TRUE) {
                    debug_assert_eq!(i, self.blocks[b].instrs.len() - 1);
                    self.blocks[b].instrs[i].opcode = if instr.opcode == Opcode::JUMP_IF_FALSE {
                        Opcode::POP_JUMP_IF_FALSE
                    } else {
                        Opcode::POP_JUMP_IF_TRUE
                    };
                    let instrs = &mut self.blocks[b].instrs;
                    instrs.insert(i, CfgInstr::new(Opcode::COPY, 1, instr.loc, instr.except));
                    i += 1;
                    instrs.insert(
                        i,
                        CfgInstr::new(Opcode::TO_BOOL, 0, instr.loc, instr.except),
                    );
                    i += 1;
                }
                i += 1;
            }
        }
    }

    /// `convert_pseudo_ops`: block pushes become `NOP`s, `LOAD_CLOSURE` and
    /// `STORE_FAST_MAYBE_NULL` their real opcodes.
    fn convert_pseudo_ops(&mut self) -> Result<(), EmitError> {
        for b in self.chain() {
            for instr in &mut self.blocks[b].instrs {
                if is_block_push(instr.opcode) {
                    instr.set_op0(Opcode::NOP);
                } else if instr.opcode == Opcode::LOAD_CLOSURE {
                    instr.opcode = Opcode::LOAD_FAST;
                } else if instr.opcode == Opcode::STORE_FAST_MAYBE_NULL {
                    instr.opcode = Opcode::STORE_FAST;
                }
            }
        }
        self.remove_redundant_nops_and_jumps()
    }

    /// `duplicate_exits_without_lineno`: PEP 626 wants every exit to have a line number, so
    /// exit blocks without one that several jumps reach are copied, one per jump, taking
    /// the jump's location.
    fn duplicate_exits_without_lineno(&mut self) {
        let mut next_lbl = self.get_max_label() + 1;
        // Copy all exit blocks without line number that are targets of a jump.
        let mut b = Some(self.entry);
        while let Some(id) = b {
            if let Some(&last) = self.blocks[id].last()
                && is_jump(last.opcode)
                && let Some(target) = self.next_nonempty_block(Some(last.target()))
                && self.blocks[target].is_exit_or_eval_check_without_lineno()
                && self.blocks[target].predecessors > 1
            {
                // `copy_basicblock`: only blocks without fallthrough are copied.
                debug_assert!(self.blocks[target].no_fallthrough());
                let new_target = self.new_block();
                let mut instrs = self.blocks[target].instrs.clone();
                instrs[0].loc = last.loc;
                let target_next = self.blocks[target].next;
                let block = &mut self.blocks[new_target];
                block.instrs = instrs;
                block.predecessors = 1;
                block.next = target_next;
                block.label = next_lbl;
                next_lbl += 1;
                if let Some(last) = self.blocks[id].instrs.last_mut() {
                    last.target = Some(new_target);
                }
                self.blocks[target].predecessors -= 1;
                self.blocks[target].next = Some(new_target);
            }
            b = self.blocks[id].next;
        }
        // Any remaining reachable exit blocks without line number can only be reached by
        // fallthrough, and thus have a single predecessor.
        let mut b = Some(self.entry);
        while let Some(id) = b {
            if self.blocks[id].has_fallthrough()
                && let Some(next) = self.blocks[id].next
                && let Some(&last) = self.blocks[id].last()
                && self.blocks[next].is_exit_or_eval_check_without_lineno()
            {
                self.blocks[next].instrs[0].loc = last.loc;
            }
            b = self.blocks[id].next;
        }
    }

    /// `maybe_propagate_location`.
    fn maybe_propagate_location(&mut self, b: BlockId, i: usize, loc: Loc) {
        let instr = &mut self.blocks[b].instrs[i];
        if instr.loc.line == Loc::NONE.line {
            instr.loc = loc;
        }
    }

    /// `propagate_line_numbers`: instructions without a line take their predecessor's in the
    /// block, and single-predecessor successors take the block's last.
    fn propagate_line_numbers(&mut self) {
        for b in self.chain() {
            let Some(&last) = self.blocks[b].last() else {
                continue;
            };
            let mut prev_location = Loc::NONE;
            for i in 0..self.blocks[b].instrs.len() {
                self.maybe_propagate_location(b, i, prev_location);
                prev_location = self.blocks[b].instrs[i].loc;
            }
            if self.blocks[b].has_fallthrough()
                && let Some(next) = self.blocks[b].next
                && self.blocks[next].predecessors == 1
                && !self.blocks[next].instrs.is_empty()
            {
                self.maybe_propagate_location(next, 0, prev_location);
            }
            if is_jump(last.opcode) {
                let mut target = last.target();
                while self.blocks[target].instrs.is_empty()
                    && self.blocks[target].predecessors == 1
                    && let Some(next) = self.blocks[target].next
                {
                    target = next;
                }
                if self.blocks[target].predecessors == 1 && !self.blocks[target].instrs.is_empty() {
                    self.maybe_propagate_location(target, 0, prev_location);
                }
            }
        }
    }

    /// `resolve_line_numbers`.
    fn resolve_line_numbers(&mut self, firstlineno: i32) {
        let _ = firstlineno;
        self.duplicate_exits_without_lineno();
        self.propagate_line_numbers();
    }

    /// `build_cellfixedoffsets`: each cell's offset in `localsplus` before dropping the
    /// cells of arguments (which reuse the argument's slot).
    fn build_cellfixedoffsets(metadata: &UnitMetadata) -> Vec<i32> {
        let nlocals = metadata.varnames.len() as i32;
        let noffsets = metadata.cellvars.len() + metadata.freevars.len();
        let mut fixed: Vec<i32> = (0..noffsets as i32).map(|i| nlocals + i).collect();
        for (cellindex, name) in metadata.cellvars.names().iter().enumerate() {
            if let Some(argoffset) = metadata.varnames.get(name) {
                fixed[cellindex] = argoffset as i32;
            }
        }
        fixed
    }

    /// `insert_prefix_instructions`: `MAKE_CELL`s (in `localsplus` order) and
    /// `COPY_FREE_VARS` at the start of the code.
    fn insert_prefix_instructions(
        &mut self,
        metadata: &UnitMetadata,
        fixed: &[i32],
        nfreevars: usize,
    ) {
        debug_assert!(metadata.firstlineno > 0);
        let entry = self.entry;
        // Set up cells for any variable that escapes, to be put in a closure.
        let ncellvars = metadata.cellvars.len();
        if ncellvars != 0 {
            // The cells are out of order, so sort them, adjusting for argument cells, which
            // come first.
            let nvars = ncellvars + metadata.varnames.len();
            let mut sorted = vec![0i32; nvars];
            for (i, &offset) in fixed.iter().enumerate().take(ncellvars) {
                sorted[offset as usize] = i as i32 + 1;
            }
            let mut ncellsused = 0;
            let mut i = 0;
            while ncellsused < ncellvars {
                let oldindex = sorted[i] - 1;
                i += 1;
                if oldindex == -1 {
                    continue;
                }
                // The argument is fixed by fix_cell_offsets.
                self.blocks[entry].instrs.insert(
                    ncellsused,
                    CfgInstr::new(Opcode::MAKE_CELL, oldindex, Loc::NONE, None),
                );
                ncellsused += 1;
            }
        }
        if nfreevars != 0 {
            self.blocks[entry].instrs.insert(
                0,
                CfgInstr::new(Opcode::COPY_FREE_VARS, nfreevars as i32, Loc::NONE, None),
            );
        }
    }

    /// `fix_cell_offsets`: renumbers cell and free variable arguments into `localsplus`
    /// offsets; returns how many cells were dropped (argument cells).
    fn fix_cell_offsets(&mut self, metadata: &UnitMetadata, fixedmap: &mut [i32]) -> usize {
        let nlocals = metadata.varnames.len() as i32;
        // First deal with duplicates (argument cells).
        let mut numdropped = 0;
        for (i, offset) in fixedmap.iter_mut().enumerate() {
            if *offset == i as i32 + nlocals {
                *offset -= numdropped as i32;
            } else {
                // A duplicate (cell and argument).
                numdropped += 1;
            }
        }
        // Then update the offsets, relative to the locals or by cell2arg.
        for b in self.chain() {
            for inst in &mut self.blocks[b].instrs {
                // This runs before extended arguments exist.
                debug_assert_ne!(inst.opcode, Opcode::EXTENDED_ARG);
                if matches!(
                    inst.opcode,
                    Opcode::MAKE_CELL
                        | Opcode::LOAD_CLOSURE
                        | Opcode::LOAD_DEREF
                        | Opcode::STORE_DEREF
                        | Opcode::DELETE_DEREF
                        | Opcode::LOAD_FROM_DICT_OR_DEREF
                ) {
                    let oldoffset = inst.oparg as usize;
                    debug_assert!(oldoffset < fixedmap.len() && fixedmap[oldoffset] >= 0);
                    inst.oparg = fixedmap[oldoffset];
                }
            }
        }
        numdropped
    }

    /// `prepare_localsplus`: inserts the prefix instructions, fixes cell offsets and returns
    /// `nlocalsplus`.
    fn prepare_localsplus(&mut self, metadata: &UnitMetadata) -> usize {
        let nlocals = metadata.varnames.len();
        let ncellvars = metadata.cellvars.len();
        let nfreevars = metadata.freevars.len();
        let nlocalsplus = nlocals + ncellvars + nfreevars;
        let mut cellfixedoffsets = Self::build_cellfixedoffsets(metadata);
        // This must be called before fix_cell_offsets().
        self.insert_prefix_instructions(metadata, &cellfixedoffsets, nfreevars);
        let numdropped = self.fix_cell_offsets(metadata, &mut cellfixedoffsets);
        nlocalsplus - numdropped
    }

    /// `stackdepth_push`.
    fn stackdepth_push(
        &mut self,
        sp: &mut Vec<BlockId>,
        b: BlockId,
        depth: i32,
        line: i32,
    ) -> Result<(), EmitError> {
        let startdepth = self.blocks[b].startdepth;
        if !(startdepth < 0 || startdepth == depth) {
            return Err(invalid("Invalid CFG, inconsistent stackdepth".into(), line));
        }
        if startdepth < depth && startdepth < 100 {
            debug_assert!(startdepth < 0);
            self.blocks[b].startdepth = depth;
            sp.push(b);
        }
        Ok(())
    }

    /// `calculate_stackdepth`: the depth of the flow path that needs the largest stack;
    /// cycles in the graph are assumed to have no net effect.
    fn calculate_stackdepth(&mut self) -> Result<i32, EmitError> {
        for b in self.chain() {
            self.blocks[b].startdepth = i32::MIN;
        }
        let mut stack = self.traversal_stack();
        let mut maxdepth = 0;
        let entry = self.entry;
        self.stackdepth_push(&mut stack, entry, 0, -1)?;
        while let Some(b) = stack.pop() {
            let mut depth = self.blocks[b].startdepth;
            debug_assert!(depth >= 0);
            let mut next = self.blocks[b].next;
            for i in 0..self.blocks[b].instrs.len() {
                let instr = self.blocks[b].instrs[i];
                let bad_effect = || {
                    invalid(
                        format!(
                            "Invalid stack effect for opcode={}, arg={}",
                            instr.opcode.0, instr.oparg
                        ),
                        instr.loc.line,
                    )
                };
                let effect =
                    instr_stack_effect(instr.opcode, instr.oparg, false).ok_or_else(bad_effect)?;
                let new_depth = depth + effect;
                if new_depth < 0 {
                    return Err(invalid(
                        format!("Invalid CFG, stack underflow at line {}", instr.loc.line),
                        instr.loc.line,
                    ));
                }
                maxdepth = maxdepth.max(depth);
                if has_target(instr.opcode) && instr.opcode != Opcode::END_ASYNC_FOR {
                    let effect = instr_stack_effect(instr.opcode, instr.oparg, true)
                        .ok_or_else(bad_effect)?;
                    let target_depth = depth + effect;
                    debug_assert!(target_depth >= 0);
                    maxdepth = maxdepth.max(depth);
                    self.stackdepth_push(&mut stack, instr.target(), target_depth, instr.loc.line)?;
                }
                depth = new_depth;
                debug_assert!(!is_assembler_opcode(instr.opcode));
                if is_unconditional_jump(instr.opcode) || is_scope_exit(instr.opcode) {
                    // The remaining code is dead.
                    next = None;
                    break;
                }
            }
            if let Some(next) = next {
                debug_assert!(self.blocks[b].has_fallthrough());
                self.stackdepth_push(&mut stack, next, depth, -1)?;
            }
        }
        Ok(maxdepth)
    }

    /// `normalize_jumps_in_block`: forward conditional jumps get a `NOT_TAKEN`; backward ones
    /// become a reversed forward jump over `NOT_TAKEN; JUMP target`.
    fn normalize_jumps_in_block(&mut self, b: BlockId) {
        let Some(&last) = self.blocks[b].last() else {
            return;
        };
        if !is_conditional_jump(last.opcode) {
            return;
        }
        debug_assert!(!is_assembler_opcode(last.opcode));
        let target = last.target();
        let is_forward = !self.blocks[target].visited;
        if is_forward {
            self.blocks[b].addop(Opcode::NOT_TAKEN, 0, last.loc, last.except);
            return;
        }
        let reversed_opcode = match last.opcode {
            Opcode::POP_JUMP_IF_NOT_NONE => Opcode::POP_JUMP_IF_NONE,
            Opcode::POP_JUMP_IF_NONE => Opcode::POP_JUMP_IF_NOT_NONE,
            Opcode::POP_JUMP_IF_FALSE => Opcode::POP_JUMP_IF_TRUE,
            _ => Opcode::POP_JUMP_IF_FALSE,
        };
        // 'conditional jump T' becomes 'reversed_jump b_next' then 'jump_backwards T'.
        let backwards_jump = self.new_block();
        self.blocks[backwards_jump].addop(Opcode::NOT_TAKEN, 0, last.loc, last.except);
        self.add_jump(backwards_jump, Opcode::JUMP, target, last.loc, last.except);
        self.blocks[backwards_jump].startdepth = self.blocks[target].startdepth;
        let b_next = self.blocks[b].next;
        if let Some(last) = self.blocks[b].instrs.last_mut() {
            last.opcode = reversed_opcode;
            last.target = b_next;
        }
        self.blocks[backwards_jump].cold = self.blocks[b].cold;
        self.blocks[backwards_jump].next = b_next;
        self.blocks[b].next = Some(backwards_jump);
    }

    /// `normalize_jumps`.
    fn normalize_jumps(&mut self) {
        for b in self.chain() {
            self.blocks[b].visited = false;
        }
        let mut b = Some(self.entry);
        while let Some(id) = b {
            self.blocks[id].visited = true;
            self.normalize_jumps_in_block(id);
            b = self.blocks[id].next;
        }
    }

    /// `_PyCfg_ToInstructionSequence`: the blocks in layout order, with jump arguments and
    /// handler labels resolved to instruction indices (`_PyInstructionSequence_ApplyLabelMap`
    /// of the block labels).
    fn to_instruction_sequence(&self) -> Sequence {
        let order = self.chain();
        let mut start = vec![0i32; self.blocks.len()];
        let mut n = 0;
        for &b in &order {
            start[b] = n as i32;
            n += self.blocks[b].instrs.len();
        }
        let mut instrs = Vec::with_capacity(n);
        for &b in &order {
            for instr in &self.blocks[b].instrs {
                let oparg = if has_target(instr.opcode) {
                    start[instr.target()]
                } else {
                    instr.oparg
                };
                let handler = instr.except.map_or(HandlerInfo::NONE, |h| HandlerInfo {
                    label: start[h],
                    startdepth: self.blocks[h].startdepth,
                    preserve_lasti: self.blocks[h].preserve_lasti,
                });
                instrs.push(Instr {
                    opcode: instr.opcode,
                    oparg,
                    loc: instr.loc,
                    handler,
                    target: 0,
                    offset: 0,
                });
            }
        }
        Sequence::resolved(instrs)
    }
}

/// `stack_effect` against CPython 3.15.2.
#[cfg(test)]
mod tests {
    use super::stack_effect;

    /// `dis.stack_effect(op, arg)` / `(…, jump=True)` / `(…, jump=False)` of CPython 3.15.2 for
    /// every opcode with a valid effect: `op` then, per argument of [`ARGS`], the effect (`-`
    /// for `ValueError`) or `max/jump/no_jump` where they differ.
    const ORACLE: &str = "\
0 0 0 0 0 0 0\n\
1 -2 -2 -2 -2 -2 -2\n\
2 -1 -1 -1 -1 -1 -1\n\
4 -3 -3 -3 -3 -3 -3\n\
5 0 0 0 0 0 0\n\
6 0 0 0 0 0 0\n\
7 -1 -1 -1 -1 -1 -1\n\
8 -2 -2 -2 -2 -2 -2\n\
9 -1 -1 -1 -1 -1 -1\n\
10 -2 -2 -2 -2 -2 -2\n\
11 -1 -1 -1 -1 -1 -1\n\
12 0 0 0 0 0 0\n\
13 -1 -1 -1 -1 -1 -1\n\
14 0 0 0 0 0 0\n\
15 1 1 1 1 1 1\n\
16 1 1 1 1 1 1\n\
17 0 0 0 0 0 0\n\
18 -1 -1 -1 -1 -1 -1\n\
19 1 1 1 1 1 1\n\
20 1 1 1 1 1 1\n\
21 0 0 0 0 0 0\n\
22 1 1 1 1 1 1\n\
23 1 1 1 1 1 1\n\
24 1 1 1 1 1 1\n\
25 0 0 0 0 0 0\n\
26 0 0 0 0 0 0\n\
27 -1 -1 -1 -1 -1 -1\n\
28 -2 -2 -2 -2 -2 -2\n\
29 -1 -1 -1 -1 -1 -1\n\
30 1 1 1 1 1 1\n\
31 1 1 1 1 1 1\n\
32 1 1 1 1 1 1\n\
33 0 0 0 0 0 0\n\
34 0 0 0 0 0 0\n\
35 -4 -4 -4 -4 -4 -4\n\
36 -3 -3 -3 -3 -3 -3\n\
37 0 0 0 0 0 0\n\
38 0 0 0 0 0 0\n\
39 0 0 0 0 0 0\n\
40 0 0 0 0 0 0\n\
41 1 1 1 1 1 1\n\
42 -1 -1 -1 -1 -1 -1\n\
43 -1 -2 -1 -2 -2 -1\n\
44 1 0 -1 -2 -4 -255\n\
45 1 -1 -3 -5 -9 -511\n\
46 1 0 -1 -2 -4 -255\n\
47 1 0 -1 -2 -4 -255\n\
48 1 0 -1 -2 -4 -255\n\
49 1 0 -1 -2 -4 -255\n\
50 -1 -2 -3 -4 -6 -257\n\
51 0 0 0 0 0 0\n\
52 -1 -1 -1 -1 -1 -1\n\
53 -2 -3 -4 -5 -7 -258\n\
54 -1 -1 -1 -1 -1 -1\n\
55 -1 -1 -1 -1 -1 -1\n\
56 0 0 0 0 0 0\n\
57 1 1 1 1 1 1\n\
58 0 0 0 0 0 0\n\
59 -1 -1 -1 -1 -1 -1\n\
60 0 0 0 0 0 0\n\
61 0 0 0 0 0 0\n\
62 0 0 0 0 0 0\n\
63 0 0 0 0 0 0\n\
64 -1 -1 -1 -1 -1 -1\n\
65 -1 -1 -1 -1 -1 -1\n\
66 -2 -2 -2 -2 -2 -2\n\
67 0 0 0 0 0 0\n\
68 1 1 1 1 1 1\n\
69 0 0 0 0 0 0\n\
70 1 1 1 1 1 1\n\
71 1 1 1 1 1 1\n\
72 -1 -1 -1 -1 -1 -1\n\
73 -1 -1 -1 -1 -1 -1\n\
74 0 0 0 0 0 0\n\
75 0 0 0 0 0 0\n\
76 0 0 0 0 0 0\n\
77 -1 -1 -1 -1 -1 -1\n\
78 -1 -1 -1 -1 -1 -1\n\
79 0 1 0 1 1 0\n\
80 1 1 1 1 1 1\n\
81 1 1 1 1 1 1\n\
82 1 1 1 1 1 1\n\
83 1 1 1 1 1 1\n\
84 1 1 1 1 1 1\n\
85 1 1 1 1 1 1\n\
86 2 2 2 2 2 2\n\
87 1 1 1 1 1 1\n\
88 2 2 2 2 2 2\n\
89 0 0 0 0 0 0\n\
90 0 0 0 0 0 0\n\
91 1 2 1 2 2 1\n\
92 1 1 1 1 1 1\n\
93 1 1 1 1 1 1\n\
94 1 1 1 1 1 1\n\
95 -2 -1 -2 -1 -1 -2\n\
96 0 0 0 0 0 0\n\
97 -2 -2 -2 -2 -2 -2\n\
98 -2 -2 -2 -2 -2 -2\n\
99 -1 -1 -1 -1 -1 -1\n\
100 -1 -1 -1 -1 -1 -1\n\
101 -1 -1 -1 -1 -1 -1\n\
102 -1 -1 -1 -1 -1 -1\n\
103 0 -1 -2 -3 -5 -256\n\
104 -1 -1 -1 -1 -1 -1\n\
105 0 0 0 0 0 0\n\
106 -1 -1 -1 -1 -1 -1\n\
107 -1 -1 -1 -1 -1 -1\n\
108 -1 -1 -1 -1 -1 -1\n\
109 -2 -2 -2 -2 -2 -2\n\
110 -1 -1 -1 -1 -1 -1\n\
111 -1 -1 -1 -1 -1 -1\n\
112 0 0 0 0 0 0\n\
113 -2 -2 -2 -2 -2 -2\n\
114 -1 -1 -1 -1 -1 -1\n\
115 -1 -1 -1 -1 -1 -1\n\
116 0 0 0 0 0 0\n\
117 0 1 2 3 5 1\n\
118 -1 0 1 2 4 255\n\
119 0 0 0 0 0 0\n\
128 0 0 0 0 0 0\n\
233 -1 -1 -1 -1 -1 -1\n\
234 -2 -2 -2 -2 -2 -2\n\
235 -2 -2 -2 -2 -2 -2\n\
236 1 1 1 1 1 1\n\
237 0 0 0 0 0 0\n\
238 0 0 0 0 0 0\n\
239 0 0 0 0 0 0\n\
240 -1 -1 -1 -1 -1 -1\n\
241 -1 -1 -1 -1 -1 -1\n\
242 -1 -1 -1 -1 -1 -1\n\
243 -1 -1 -1 -1 -1 -1\n\
244 0 0 0 0 0 0\n\
245 0 0 0 0 0 0\n\
246 0 0 0 0 0 0\n\
247 -2 -2 -2 -2 -2 -2\n\
248 -2 -1 -2 -1 -1 -2\n\
249 -1 -2 -3 -4 -6 -257\n\
250 -2 -3 -4 -5 -7 -258\n\
251 -3 -3 -3 -3 -3 -3\n\
252 0 0 0 0 0 0\n\
253 0 0 0 0 0 0\n\
254 0 0 0 0 0 0\n\
255 0 0 0 0 0 0\n\
256 0 0 0 0 0 0\n\
257 0 0 0 0 0 0\n\
258 0 0 0 0 0 0\n\
259 0 0 0 0 0 0\n\
260 0 0 0 0 0 0\n\
261 1 1 1 1 1 1\n\
262 0 0 0 0 0 0\n\
263 2/2/0 2/2/0 2/2/0 2/2/0 2/2/0 2/2/0\n\
264 1/1/0 1/1/0 1/1/0 1/1/0 1/1/0 1/1/0\n\
265 1/1/0 1/1/0 1/1/0 1/1/0 1/1/0 1/1/0\n\
266 -1 -1 -1 -1 -1 -1";

    /// The arguments [`ORACLE`] lists.
    const ARGS: [i32; 6] = [0, 1, 2, 3, 5, 256];

    /// Opcodes for which CPython raises whatever the argument.
    const INVALID: [core::ops::RangeInclusive<i32>; 5] =
        [-1..=-1, 3..=3, 120..=127, 129..=232, 267..=299];

    /// `stack_effect` agrees with `dis.stack_effect` of CPython 3.15.2.
    #[test]
    fn stack_effect_matches_cpython() {
        let parse = |text: &str| (text != "-").then(|| text.parse::<i32>().expect("effect"));
        let mut listed = 0;
        for line in ORACLE.lines() {
            let mut fields = line.split(' ');
            let op: i32 = fields.next().expect("op").parse().expect("op");
            for (arg, field) in ARGS.into_iter().zip(fields) {
                let expected: Vec<_> = field.split('/').map(parse).collect();
                let (max, jump, no_jump) = match expected[..] {
                    [all] => (all, all, all),
                    [max, jump, no_jump] => (max, jump, no_jump),
                    _ => panic!("bad oracle line {line}"),
                };
                assert_eq!(stack_effect(op, arg, None), max, "{op} {arg}");
                assert_eq!(stack_effect(op, arg, Some(true)), jump, "{op} {arg} jump");
                assert_eq!(
                    stack_effect(op, arg, Some(false)),
                    no_jump,
                    "{op} {arg} no jump"
                );
            }
            listed += 1;
        }
        assert_eq!(listed, 154);
        for op in INVALID.into_iter().flatten() {
            for arg in ARGS {
                for jump in [None, Some(true), Some(false)] {
                    assert_eq!(stack_effect(op, arg, jump), None, "{op} {arg}");
                }
            }
        }
    }
}
