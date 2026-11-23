//! Expressions: `codegen_visit_expr` and its helpers in `Python/codegen.c` (names, operators,
//! comparisons, conditional jumps, displays, subscripts, attributes, f- and t-strings, `yield`
//! and `await`), with the `%`-format rewrite of `Python/ast_preprocess.c`.

use frontend::ast::{
    BoolOp, CmpOp, Conversion, Expr, ExprContext, ExprId, List, Operator, PyStr, PyString, UnaryOp,
};
use frontend::scope::{ScopeFlags, ScopeKind};

use super::comprehension::CompKind;
use super::unit::{ScopeType, function_like};
use super::{Codegen, Dict, NameOp, R, oparg};
use crate::cpython::Const;
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::{Label, Loc};

/// `F_LJUST` of `simple_format_arg_parse`.
const F_LJUST: u32 = 1 << 0;
/// `F_SIGN`.
const F_SIGN: u32 = 1 << 1;
/// `F_BLANK`.
const F_BLANK: u32 = 1 << 2;
/// `F_ALT`.
const F_ALT: u32 = 1 << 3;
/// `F_ZERO`.
const F_ZERO: u32 = 1 << 4;
/// `MAXDIGITS` of `ast_preprocess.c`.
const MAXDIGITS: u32 = 3;

/// A piece of the f-string `optimize_format` builds from `'...' % (...)`.
pub(super) enum FormatPart {
    /// A literal run, `%%` already replaced (a location-less `Constant`).
    Literal(PyString),
    /// A `FormattedValue` of the tuple item `value`.
    Value {
        /// The formatted item.
        value: ExprId,
        /// `FVC_STR`, `FVC_REPR` or `FVC_ASCII`.
        conversion: i32,
        /// The format spec (a location-less `Constant`), if any.
        spec: Option<String>,
    },
}

/// The values of a `JoinedStr`: from the tree, or built by `optimize_format`.
#[derive(Clone, Copy)]
enum JoinedValues<'p> {
    /// A parsed f-string's values.
    Ast(List<ExprId>),
    /// The pieces of a rewritten `%` format.
    Format(&'p [FormatPart]),
}

/// `compare_masks`, indexed by `Py_LT` … `Py_GE`.
const COMPARE_MASKS: [i32; 6] = [2, 2 | 8, 8, 1 | 2 | 4, 4, 4 | 8];

impl Codegen<'_> {
    /// `codegen_visit_expr`.
    pub(super) fn visit_expr(&mut self, e: ExprId) -> R {
        let ast = self.ast;
        let loc = self.eloc(e);
        match ast[e] {
            Expr::NamedExpr { target, value } => {
                self.visit_expr(value)?;
                self.addop_i(Opcode::COPY, 1, loc);
                self.visit_expr(target)?;
            }
            Expr::BoolOp { op, values } => return self.boolop(loc, op, values),
            Expr::BinOp { left, op, right } => {
                if op == Operator::Mod
                    && let Some(parts) = self.optimize_format(left, right)
                {
                    return self.joined_str(loc, JoinedValues::Format(&parts));
                }
                self.visit_expr(left)?;
                self.visit_expr(right)?;
                self.addop_binary(loc, op, false);
            }
            Expr::UnaryOp { op, operand } => {
                self.visit_expr(operand)?;
                match op {
                    UnaryOp::UAdd => self.addop_i(
                        Opcode::CALL_INTRINSIC_1,
                        oparg::INTRINSIC_UNARY_POSITIVE,
                        loc,
                    ),
                    UnaryOp::Not => {
                        self.addop(Opcode::TO_BOOL, loc);
                        self.addop(Opcode::UNARY_NOT, loc);
                    }
                    UnaryOp::Invert => self.addop(Opcode::UNARY_INVERT, loc),
                    UnaryOp::USub => self.addop(Opcode::UNARY_NEGATIVE, loc),
                }
            }
            Expr::Lambda { .. } => return self.lambda(e),
            Expr::IfExp { test, body, orelse } => {
                let end = self.new_label();
                let next = self.new_label();
                self.jump_if(test, next, false)?;
                self.visit_expr(body)?;
                self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
                self.use_label(next);
                self.visit_expr(orelse)?;
                self.use_label(end);
            }
            Expr::Dict { keys, values } => return self.dict(loc, keys, values),
            Expr::Set { elts } => {
                return self.starunpack_helper(
                    loc,
                    elts,
                    None,
                    0,
                    [Opcode::BUILD_SET, Opcode::SET_ADD, Opcode::SET_UPDATE],
                    false,
                );
            }
            Expr::GeneratorExp { .. } => return self.comprehension(e, CompKind::GenExp),
            Expr::ListComp { .. } => return self.comprehension(e, CompKind::ListComp),
            Expr::SetComp { .. } => return self.comprehension(e, CompKind::SetComp),
            Expr::DictComp { .. } => return self.comprehension(e, CompKind::DictComp),
            Expr::Yield { value } => {
                if !function_like(self.ste().kind) {
                    return Err(Self::error(loc, "'yield' outside function"));
                }
                match value {
                    Some(value) => self.visit_expr(value)?,
                    None => self.load_const(Const::None, loc),
                }
                self.addop_yield(loc);
            }
            Expr::YieldFrom { value } => {
                if !function_like(self.ste().kind) {
                    return Err(Self::error(loc, "'yield from' outside function"));
                }
                if self.u().scope_type == ScopeType::AsyncFunction {
                    return Err(Self::error(loc, "'yield from' inside async function"));
                }
                self.visit_expr(value)?;
                self.addop_i(Opcode::GET_ITER, oparg::GET_ITER_YIELD_FROM, loc);
                self.load_const(Const::None, loc);
                self.add_yield_from(loc, false);
            }
            Expr::Await { value } => {
                self.visit_expr(value)?;
                self.addop_i(Opcode::GET_AWAITABLE, 0, loc);
                self.addop(Opcode::PUSH_NULL, loc);
                self.load_const(Const::None, loc);
                self.add_yield_from(loc, true);
            }
            Expr::Compare {
                left,
                ops,
                comparators,
            } => return self.compare(loc, left, ops, comparators),
            Expr::Call { .. } => return self.call(e),
            Expr::Constant { value, .. } => {
                let value = self.constant(value);
                self.load_const(value, loc);
            }
            Expr::JoinedStr { values } => return self.joined_str(loc, JoinedValues::Ast(values)),
            Expr::TemplateStr { values } => return self.template_str(loc, values),
            Expr::FormattedValue {
                value,
                conversion,
                format_spec,
            } => {
                self.visit_expr(value)?;
                if let Some(conversion) = conversion_oparg(conversion) {
                    self.addop_i(Opcode::CONVERT_VALUE, conversion, loc);
                }
                match format_spec {
                    Some(spec) => {
                        self.visit_expr(spec)?;
                        self.addop(Opcode::FORMAT_WITH_SPEC, loc);
                    }
                    None => self.addop(Opcode::FORMAT_SIMPLE, loc),
                }
            }
            Expr::Interpolation {
                value,
                str,
                conversion,
                format_spec,
            } => {
                self.visit_expr(value)?;
                let text = self.constant(str);
                self.load_const(text, loc);
                let mut arg = 2;
                if let Some(spec) = format_spec {
                    arg += 1;
                    self.visit_expr(spec)?;
                }
                if let Some(conversion) = conversion_oparg(conversion) {
                    arg |= conversion << 2;
                }
                self.addop_i(Opcode::BUILD_INTERPOLATION, arg, loc);
            }
            Expr::Attribute { value, attr, ctx } => {
                if ctx == ExprContext::Load && self.can_optimize_super_call(e) {
                    self.load_args_for_super(value)?;
                    let op = if self.call_arg_count(value) > 0 {
                        NameOp::Op(Opcode::LOAD_SUPER_ATTR)
                    } else {
                        NameOp::LoadZeroSuperAttr
                    };
                    self.addop_name(op, Dict::Names, &ast[attr], loc);
                    let loc = self.update_start_location_to_match_attr(loc, e);
                    self.addop(Opcode::NOP, loc);
                    return Ok(());
                }
                // `_PyCompile_MaybeAddStaticAttributeToClass` only feeds the enclosing class's
                // `__static_attributes__`, whose code object is not built here.
                self.visit_expr(value)?;
                let loc = self.update_start_location_to_match_attr(loc, e);
                let op = match ctx {
                    ExprContext::Load => Opcode::LOAD_ATTR,
                    ExprContext::Store => Opcode::STORE_ATTR,
                    ExprContext::Del => Opcode::DELETE_ATTR,
                };
                self.addop_name(NameOp::Op(op), Dict::Names, &ast[attr], loc);
            }
            Expr::Subscript { value, slice, ctx } => return self.subscript(loc, value, slice, ctx),
            Expr::Starred { ctx, .. } => {
                let message = if ctx == ExprContext::Store {
                    "starred assignment target must be in a list or tuple"
                } else {
                    "can't use starred expression here"
                };
                return Err(Self::error(loc, message));
            }
            Expr::Slice { .. } => self.slice(e)?,
            Expr::Name { id, ctx } => {
                if self.is_debug_name(e) {
                    self.load_const(Const::Bool(self.options.optimize == 0), loc);
                    return Ok(());
                }
                self.nameop(loc, &ast[id], ctx);
            }
            Expr::List { elts, ctx } | Expr::Tuple { elts, ctx } => {
                let tuple = matches!(ast[e], Expr::Tuple { .. });
                return match ctx {
                    ExprContext::Store => self.assignment_helper(loc, elts),
                    ExprContext::Load => self.starunpack_helper(
                        loc,
                        elts,
                        None,
                        0,
                        [Opcode::BUILD_LIST, Opcode::LIST_APPEND, Opcode::LIST_EXTEND],
                        tuple,
                    ),
                    ExprContext::Del => self.visit_exprs(elts),
                };
            }
        }
        Ok(())
    }

    /// `VISIT_SEQ(c, expr, ...)`.
    pub(super) fn visit_exprs(&mut self, list: List<ExprId>) -> R {
        let ast = self.ast;
        for &e in &ast[list] {
            self.visit_expr(e)?;
        }
        Ok(())
    }

    /// `addop_binary`: `BINARY_OP` for `op`, in place for augmented assignment.
    pub(super) fn addop_binary(&mut self, loc: Loc, op: Operator, inplace: bool) {
        let nb = match op {
            Operator::Add => 0,
            Operator::BitAnd => 1,
            Operator::FloorDiv => 2,
            Operator::LShift => 3,
            Operator::MatMult => 4,
            Operator::Mult => 5,
            Operator::Mod => 6,
            Operator::BitOr => 7,
            Operator::Pow => 8,
            Operator::RShift => 9,
            Operator::Sub => 10,
            Operator::Div => 11,
            Operator::BitXor => 12,
        };
        self.addop_i(Opcode::BINARY_OP, if inplace { nb + 13 } else { nb }, loc);
    }

    /// `codegen_addop_yield`.
    pub(super) fn addop_yield(&mut self, loc: Loc) {
        if self.ste_has(ScopeFlags::GENERATOR) && self.ste_has(ScopeFlags::COROUTINE) {
            self.addop_i(
                Opcode::CALL_INTRINSIC_1,
                oparg::INTRINSIC_ASYNC_GEN_WRAP,
                loc,
            );
        }
        self.addop_i(Opcode::YIELD_VALUE, 0, loc);
        self.addop_i(Opcode::RESUME, oparg::RESUME_AFTER_YIELD, loc);
    }

    /// `codegen_add_yield_from`: the `SEND` loop of `yield from` and `await`.
    pub(super) fn add_yield_from(&mut self, loc: Loc, is_await: bool) {
        let send = self.new_label();
        let fail = self.new_label();
        let exit = self.new_label();
        self.use_label(send);
        self.addop_j(Opcode::SEND, exit, loc);
        self.addop_j(Opcode::SETUP_FINALLY, fail, loc);
        self.addop_i(Opcode::YIELD_VALUE, 1, loc);
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        let resume = if is_await {
            oparg::RESUME_AFTER_AWAIT
        } else {
            oparg::RESUME_AFTER_YIELD_FROM
        };
        self.addop_i(Opcode::RESUME, resume, loc);
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, send, loc);
        self.use_label(fail);
        self.addop(Opcode::CLEANUP_THROW, loc);
        self.use_label(exit);
        self.addop(Opcode::END_SEND, loc);
    }

    /// `codegen_boolop`.
    fn boolop(&mut self, loc: Loc, op: BoolOp, values: List<ExprId>) -> R {
        let ast = self.ast;
        let jump = if op == BoolOp::And {
            Opcode::JUMP_IF_FALSE
        } else {
            Opcode::JUMP_IF_TRUE
        };
        let end = self.new_label();
        let values = &ast[values];
        let (&last, rest) = values.split_last().expect("a BoolOp has operands");
        for &value in rest {
            self.visit_expr(value)?;
            self.addop_j(jump, end, loc);
            self.addop(Opcode::POP_TOP, loc);
        }
        self.visit_expr(last)?;
        self.use_label(end);
        Ok(())
    }

    /// `codegen_addcompare`.
    pub(super) fn addcompare(&mut self, loc: Loc, op: CmpOp) {
        let cmp = match op {
            CmpOp::Lt => 0,
            CmpOp::LtE => 1,
            CmpOp::Eq => 2,
            CmpOp::NotEq => 3,
            CmpOp::Gt => 4,
            CmpOp::GtE => 5,
            CmpOp::Is | CmpOp::IsNot => {
                self.addop_i(Opcode::IS_OP, i32::from(op == CmpOp::IsNot), loc);
                return;
            }
            CmpOp::In | CmpOp::NotIn => {
                self.addop_i(Opcode::CONTAINS_OP, i32::from(op == CmpOp::NotIn), loc);
                return;
            }
        };
        self.addop_i(
            Opcode::COMPARE_OP,
            (cmp << 5) | COMPARE_MASKS[cmp as usize],
            loc,
        );
    }

    /// `codegen_compare`.
    fn compare(
        &mut self,
        loc: Loc,
        left: ExprId,
        ops: List<CmpOp>,
        comparators: List<ExprId>,
    ) -> R {
        let ast = self.ast;
        let (ops, comparators) = (&ast[ops], &ast[comparators]);
        self.visit_expr(left)?;
        let n = ops.len() - 1;
        if n == 0 {
            self.visit_expr(comparators[0])?;
            self.addcompare(loc, ops[0]);
            return Ok(());
        }
        let cleanup = self.new_label();
        for i in 0..n {
            self.visit_expr(comparators[i])?;
            self.addop_i(Opcode::SWAP, 2, loc);
            self.addop_i(Opcode::COPY, 2, loc);
            self.addcompare(loc, ops[i]);
            self.addop_i(Opcode::COPY, 1, loc);
            self.addop(Opcode::TO_BOOL, loc);
            self.addop_j(Opcode::POP_JUMP_IF_FALSE, cleanup, loc);
            self.addop(Opcode::POP_TOP, loc);
        }
        self.visit_expr(comparators[n])?;
        self.addcompare(loc, ops[n]);
        let end = self.new_label();
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
        self.use_label(cleanup);
        self.addop_i(Opcode::SWAP, 2, loc);
        self.addop(Opcode::POP_TOP, loc);
        self.use_label(end);
        Ok(())
    }

    /// `codegen_jump_if`: jumps to `next` if `e` is `cond`, falling through otherwise.
    pub(super) fn jump_if(&mut self, e: ExprId, next: Label, cond: bool) -> R {
        let ast = self.ast;
        match ast[e] {
            Expr::UnaryOp {
                op: UnaryOp::Not,
                operand,
            } => return self.jump_if(operand, next, !cond),
            Expr::BoolOp { op, values } => {
                let values = &ast[values];
                let (&last, rest) = values.split_last().expect("a BoolOp has operands");
                let cond2 = op == BoolOp::Or;
                let next2 = if cond2 == cond {
                    next
                } else {
                    self.new_label()
                };
                for &value in rest {
                    self.jump_if(value, next2, cond2)?;
                }
                self.jump_if(last, next, cond)?;
                if next2 != next {
                    self.use_label(next2);
                }
                return Ok(());
            }
            Expr::IfExp { test, body, orelse } => {
                let end = self.new_label();
                let next2 = self.new_label();
                self.jump_if(test, next2, false)?;
                self.jump_if(body, next, cond)?;
                self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
                self.use_label(next2);
                self.jump_if(orelse, next, cond)?;
                self.use_label(end);
                return Ok(());
            }
            Expr::Compare {
                left,
                ops,
                comparators,
            } if ops.len() > 1 => {
                let eloc = self.eloc(e);
                let (ops, comparators) = (&ast[ops], &ast[comparators]);
                let n = ops.len() - 1;
                let cleanup = self.new_label();
                self.visit_expr(left)?;
                for i in 0..n {
                    self.visit_expr(comparators[i])?;
                    self.addop_i(Opcode::SWAP, 2, eloc);
                    self.addop_i(Opcode::COPY, 2, eloc);
                    self.addcompare(eloc, ops[i]);
                    self.addop(Opcode::TO_BOOL, eloc);
                    self.addop_j(Opcode::POP_JUMP_IF_FALSE, cleanup, eloc);
                }
                self.visit_expr(comparators[n])?;
                self.addcompare(eloc, ops[n]);
                self.addop(Opcode::TO_BOOL, eloc);
                let jump = if cond {
                    Opcode::POP_JUMP_IF_TRUE
                } else {
                    Opcode::POP_JUMP_IF_FALSE
                };
                self.addop_j(jump, next, eloc);
                let end = self.new_label();
                self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
                self.use_label(cleanup);
                self.addop(Opcode::POP_TOP, eloc);
                if !cond {
                    self.addop_j(Opcode::JUMP_NO_INTERRUPT, next, Loc::NONE);
                }
                self.use_label(end);
                return Ok(());
            }
            _ => {}
        }
        self.visit_expr(e)?;
        let eloc = self.eloc(e);
        self.addop(Opcode::TO_BOOL, eloc);
        let jump = if cond {
            Opcode::POP_JUMP_IF_TRUE
        } else {
            Opcode::POP_JUMP_IF_FALSE
        };
        self.addop_j(jump, next, eloc);
        Ok(())
    }

    /// `starunpack_helper_impl`: builds a list, tuple or set from `elts` (with `pushed` items
    /// already on the stack and an optional extra name loaded last); `ops` are the build, add
    /// and extend opcodes.
    pub(super) fn starunpack_helper(
        &mut self,
        loc: Loc,
        elts: List<ExprId>,
        injected_arg: Option<&str>,
        pushed: usize,
        ops: [Opcode; 3],
        tuple: bool,
    ) -> R {
        let ast = self.ast;
        let [build, add, extend] = ops;
        let elts = &ast[elts];
        let n = elts.len();
        let big = n + pushed + usize::from(injected_arg.is_some()) > oparg::STACK_USE_GUIDELINE;
        let seen_star = elts
            .iter()
            .any(|&elt| matches!(ast[elt], Expr::Starred { .. }));
        if !seen_star && !big {
            for &elt in elts {
                self.visit_expr(elt)?;
            }
            let mut count = n;
            if let Some(name) = injected_arg {
                self.nameop(loc, name, ExprContext::Load);
                count += 1;
            }
            let op = if tuple { Opcode::BUILD_TUPLE } else { build };
            self.addop_i(op, (count + pushed) as i32, loc);
            return Ok(());
        }
        let mut sequence_built = big;
        if big {
            self.addop_i(build, pushed as i32, loc);
        }
        for (i, &elt) in elts.iter().enumerate() {
            if let Expr::Starred { value, .. } = ast[elt] {
                if !sequence_built {
                    self.addop_i(build, (i + pushed) as i32, loc);
                    sequence_built = true;
                }
                self.visit_expr(value)?;
                self.addop_i(extend, 1, loc);
            } else {
                self.visit_expr(elt)?;
                if sequence_built {
                    self.addop_i(add, 1, loc);
                }
            }
        }
        debug_assert!(sequence_built);
        if let Some(name) = injected_arg {
            self.nameop(loc, name, ExprContext::Load);
            self.addop_i(add, 1, loc);
        }
        if tuple {
            self.addop_i(
                Opcode::CALL_INTRINSIC_1,
                oparg::INTRINSIC_LIST_TO_TUPLE,
                loc,
            );
        }
        Ok(())
    }

    /// `unpack_helper`: `UNPACK_SEQUENCE` or `UNPACK_EX` for an assignment target list.
    fn unpack_helper(&mut self, loc: Loc, elts: &[ExprId]) -> R {
        let ast = self.ast;
        let n = elts.len();
        let mut seen_star = false;
        for (i, &elt) in elts.iter().enumerate() {
            if matches!(ast[elt], Expr::Starred { .. }) {
                if seen_star {
                    return Err(Self::error(
                        loc,
                        "multiple starred expressions in assignment",
                    ));
                }
                if i >= 1 << 8 || n - i > (i32::MAX >> 8) as usize {
                    return Err(Self::error(
                        loc,
                        "too many expressions in star-unpacking assignment",
                    ));
                }
                self.addop_i(Opcode::UNPACK_EX, (i + ((n - i - 1) << 8)) as i32, loc);
                seen_star = true;
            }
        }
        if !seen_star {
            self.addop_i(Opcode::UNPACK_SEQUENCE, n as i32, loc);
        }
        Ok(())
    }

    /// `assignment_helper`: unpacks into a tuple or list target.
    fn assignment_helper(&mut self, loc: Loc, elts: List<ExprId>) -> R {
        let ast = self.ast;
        let elts = &ast[elts];
        self.unpack_helper(loc, elts)?;
        for &elt in elts {
            match ast[elt] {
                Expr::Starred { value, .. } => self.visit_expr(value)?,
                _ => self.visit_expr(elt)?,
            }
        }
        Ok(())
    }

    /// `codegen_subdict`: a `BUILD_MAP` of the items `begin..end`.
    fn subdict(
        &mut self,
        loc: Loc,
        keys: &[Option<ExprId>],
        values: &[ExprId],
        begin: usize,
        end: usize,
    ) -> R {
        let n = end - begin;
        let big = n * 2 > oparg::STACK_USE_GUIDELINE;
        if big {
            self.addop_i(Opcode::BUILD_MAP, 0, loc);
        }
        for i in begin..end {
            let key = keys[i].expect("a key of a dict item");
            self.visit_expr(key)?;
            self.visit_expr(values[i])?;
            if big {
                self.addop_i(Opcode::MAP_ADD, 1, loc);
            }
        }
        if !big {
            self.addop_i(Opcode::BUILD_MAP, n as i32, loc);
        }
        Ok(())
    }

    /// `codegen_dict`.
    fn dict(&mut self, loc: Loc, keys: List<Option<ExprId>>, values: List<ExprId>) -> R {
        let ast = self.ast;
        let (keys, values) = (&ast[keys], &ast[values]);
        let n = values.len();
        let mut have_dict = false;
        let mut elements = 0;
        for i in 0..n {
            if keys[i].is_none() {
                if elements > 0 {
                    self.subdict(loc, keys, values, i - elements, i)?;
                    if have_dict {
                        self.addop_i(Opcode::DICT_UPDATE, 1, loc);
                    }
                    have_dict = true;
                    elements = 0;
                }
                if !have_dict {
                    self.addop_i(Opcode::BUILD_MAP, 0, loc);
                    have_dict = true;
                }
                self.visit_expr(values[i])?;
                self.addop_i(Opcode::DICT_UPDATE, 1, loc);
            } else if elements * 2 > oparg::STACK_USE_GUIDELINE {
                self.subdict(loc, keys, values, i - elements, i + 1)?;
                if have_dict {
                    self.addop_i(Opcode::DICT_UPDATE, 1, loc);
                }
                have_dict = true;
                elements = 0;
            } else {
                elements += 1;
            }
        }
        if elements > 0 {
            self.subdict(loc, keys, values, n - elements, n)?;
            if have_dict {
                self.addop_i(Opcode::DICT_UPDATE, 1, loc);
            }
            have_dict = true;
        }
        if !have_dict {
            self.addop_i(Opcode::BUILD_MAP, 0, loc);
        }
        Ok(())
    }

    /// `is_constant_slice`.
    fn is_constant_slice(&self, s: ExprId) -> bool {
        let Expr::Slice { lower, upper, step } = self.ast[s] else {
            return false;
        };
        [lower, upper, step]
            .into_iter()
            .all(|part| part.is_none_or(|part| self.is_constant(part)))
    }

    /// `should_apply_two_element_slice_optimization`.
    pub(super) fn is_two_element_slice(&self, s: ExprId) -> bool {
        !self.is_constant_slice(s) && matches!(self.ast[s], Expr::Slice { step: None, .. })
    }

    /// `codegen_slice_two_parts`: the start and stop of a slice, `None` where absent.
    pub(super) fn slice_two_parts(&mut self, s: ExprId) -> R {
        let Expr::Slice { lower, upper, .. } = self.ast[s] else {
            unreachable!("a slice")
        };
        let loc = self.eloc(s);
        for part in [lower, upper] {
            match part {
                Some(part) => self.visit_expr(part)?,
                None => self.load_const(Const::None, loc),
            }
        }
        Ok(())
    }

    /// `codegen_slice`.
    fn slice(&mut self, s: ExprId) -> R {
        let Expr::Slice { lower, upper, step } = self.ast[s] else {
            unreachable!("a slice")
        };
        let loc = self.eloc(s);
        if self.is_constant_slice(s) {
            let part = |part: Option<ExprId>| {
                part.and_then(|part| self.constant_of(part))
                    .unwrap_or(Const::None)
            };
            let value = Const::Slice(Box::new([part(lower), part(upper), part(step)]));
            self.load_const(value, loc);
            return Ok(());
        }
        self.slice_two_parts(s)?;
        let mut n = 2;
        if let Some(step) = step {
            n += 1;
            self.visit_expr(step)?;
        }
        self.addop_i(Opcode::BUILD_SLICE, n, loc);
        Ok(())
    }

    /// `codegen_subscript`.
    fn subscript(&mut self, loc: Loc, value: ExprId, slice: ExprId, ctx: ExprContext) -> R {
        self.visit_expr(value)?;
        if self.is_two_element_slice(slice) && ctx != ExprContext::Del {
            self.slice_two_parts(slice)?;
            let op = if ctx == ExprContext::Load {
                Opcode::BINARY_SLICE
            } else {
                Opcode::STORE_SLICE
            };
            self.addop(op, loc);
        } else {
            self.visit_expr(slice)?;
            match ctx {
                ExprContext::Load => self.addop_i(Opcode::BINARY_OP, oparg::NB_SUBSCR, loc),
                ExprContext::Store => self.addop(Opcode::STORE_SUBSCR, loc),
                ExprContext::Del => self.addop(Opcode::DELETE_SUBSCR, loc),
            }
        }
        Ok(())
    }

    /// `update_start_location_to_match_attr`: for an attribute access spanning lines, start
    /// at the attribute name.
    pub(super) fn update_start_location_to_match_attr(&self, mut loc: Loc, attr: ExprId) -> Loc {
        let Expr::Attribute { attr: name, .. } = self.ast[attr] else {
            unreachable!("an attribute")
        };
        let end = self.eloc(attr);
        if loc.line != end.end_line {
            loc.line = end.end_line;
            let len = self.ast[name].chars().count() as i32;
            if len <= end.end_col {
                loc.col = end.end_col - len;
            } else {
                loc.col = -1;
                loc.end_col = -1;
            }
            loc.end_line = loc.end_line.max(loc.line);
            if loc.line == loc.end_line {
                loc.end_col = loc.end_col.max(loc.col);
            }
        }
        loc
    }

    /// `codegen_joined_str`.
    fn joined_str(&mut self, loc: Loc, values: JoinedValues<'_>) -> R {
        let count = match values {
            JoinedValues::Ast(list) => list.len(),
            JoinedValues::Format(parts) => parts.len(),
        };
        if count > oparg::STACK_USE_GUIDELINE {
            self.load_const(Const::str(""), loc);
            self.addop_name(NameOp::LoadMethod, Dict::Names, "join", loc);
            self.addop_i(Opcode::BUILD_LIST, 0, loc);
            for i in 0..count {
                self.joined_value(values, i)?;
                self.addop_i(Opcode::LIST_APPEND, 1, loc);
            }
            self.addop_i(Opcode::CALL, 1, loc);
        } else {
            for i in 0..count {
                self.joined_value(values, i)?;
            }
            if count > 1 {
                self.addop_i(Opcode::BUILD_STRING, count as i32, loc);
            } else if count == 0 {
                self.load_const(Const::str(""), loc);
            }
        }
        Ok(())
    }

    /// Visits value `i` of a `JoinedStr`.
    fn joined_value(&mut self, values: JoinedValues<'_>, i: usize) -> R {
        match values {
            JoinedValues::Ast(list) => self.visit_expr(self.ast[list][i]),
            JoinedValues::Format(parts) => match &parts[i] {
                FormatPart::Literal(text) => {
                    self.load_const(Const::Str(text.clone()), Loc::NONE);
                    Ok(())
                }
                FormatPart::Value {
                    value,
                    conversion,
                    spec,
                } => {
                    self.visit_expr(*value)?;
                    let loc = self.eloc(*value);
                    self.addop_i(Opcode::CONVERT_VALUE, *conversion, loc);
                    match spec {
                        Some(spec) => {
                            self.load_const(Const::str(spec), Loc::NONE);
                            self.addop(Opcode::FORMAT_WITH_SPEC, loc);
                        }
                        None => self.addop(Opcode::FORMAT_SIMPLE, loc),
                    }
                    Ok(())
                }
            },
        }
    }

    /// `codegen_template_str`.
    fn template_str(&mut self, loc: Loc, values: List<ExprId>) -> R {
        let ast = self.ast;
        let values = &ast[values];
        let mut last_was_interpolation = true;
        let mut strings = 0;
        for &value in values {
            if matches!(ast[value], Expr::Interpolation { .. }) {
                if last_was_interpolation {
                    self.load_const(Const::str(""), loc);
                    strings += 1;
                }
                last_was_interpolation = true;
            } else {
                self.visit_expr(value)?;
                strings += 1;
                last_was_interpolation = false;
            }
        }
        if last_was_interpolation {
            self.load_const(Const::str(""), loc);
            strings += 1;
        }
        self.addop_i(Opcode::BUILD_TUPLE, strings, loc);
        let mut interpolations = 0;
        for &value in values {
            if matches!(ast[value], Expr::Interpolation { .. }) {
                self.visit_expr(value)?;
                interpolations += 1;
            }
        }
        self.addop_i(Opcode::BUILD_TUPLE, interpolations, loc);
        self.addop(Opcode::BUILD_TEMPLATE, loc);
        Ok(())
    }

    /// `fold_binop` and `optimize_format` of `ast_preprocess.c`: `'fmt' % (a, b)` with only
    /// `%s`, `%r` and `%a` units becomes an f-string; `None` leaves the `BinOp` alone.
    fn optimize_format(&self, left: ExprId, right: ExprId) -> Option<Vec<FormatPart>> {
        let ast = self.ast;
        let fmt = self.str_constant(left)?;
        let Expr::Tuple { elts, .. } = ast[right] else {
            return None;
        };
        let elts = &ast[elts];
        if elts
            .iter()
            .any(|&elt| matches!(ast[elt], Expr::Starred { .. }))
        {
            return None;
        }
        let fmt: Vec<u32> = fmt.code_points().collect();
        let mut parts = Vec::with_capacity(elts.len() * 2 + 1);
        let mut pos = 0;
        let mut count = 0;
        loop {
            if let Some(literal) = parse_literal(&fmt, &mut pos) {
                parts.push(FormatPart::Literal(literal));
            }
            if pos >= fmt.len() {
                break;
            }
            if count >= elts.len() {
                return None;
            }
            debug_assert_eq!(fmt[pos], u32::from('%'));
            pos += 1;
            let part = parse_format(&fmt, &mut pos, elts[count])?;
            count += 1;
            parts.push(part);
        }
        if count < elts.len() {
            return None;
        }
        Some(parts)
    }

    /// The number of positional arguments of call `e` (for `super()` forms).
    pub(super) fn call_arg_count(&self, e: ExprId) -> usize {
        match self.ast[e] {
            Expr::Call { args, .. } => args.len(),
            _ => 0,
        }
    }

    /// Whether the current unit is a class body (`ste_type == ClassBlock`).
    pub(super) fn in_class_block(&self) -> bool {
        self.ste().kind == ScopeKind::Class
    }
}

/// The `CONVERT_VALUE` argument of a conversion; `None` for no conversion.
const fn conversion_oparg(conversion: Conversion) -> Option<i32> {
    match conversion {
        Conversion::None => None,
        Conversion::Str => Some(oparg::FVC_STR),
        Conversion::Repr => Some(oparg::FVC_REPR),
        Conversion::Ascii => Some(oparg::FVC_ASCII),
    }
}

/// `parse_literal`: the literal run at `pos`, `%%` unescaped; `None` if empty.
fn parse_literal(fmt: &[u32], pos: &mut usize) -> Option<PyString> {
    let start = *pos;
    let mut at = start;
    let percent = u32::from('%');
    while at < fmt.len() {
        if fmt[at] != percent {
            at += 1;
        } else if at + 1 < fmt.len() && fmt[at + 1] == percent {
            at += 2;
        } else {
            break;
        }
    }
    *pos = at;
    if at == start {
        return None;
    }
    let mut text = PyString::new();
    let mut i = start;
    while i < at {
        text.push_code_point(fmt[i]);
        i += if fmt[i] == percent { 2 } else { 1 };
    }
    Some(text)
}

/// `simple_format_arg_parse`: the conversion spec, flags, width and precision of the unit
/// after a `%`; `None` for anything else.
fn simple_format_arg_parse(fmt: &[u32], pos: &mut usize) -> Option<(u32, u32, i32, i32)> {
    /// `NEXTC`: the next code point, or failure at the end.
    fn next(fmt: &[u32], at: &mut usize) -> Option<u32> {
        let ch = *fmt.get(*at)?;
        *at += 1;
        Some(ch)
    }
    /// The value of an ASCII digit.
    fn digit(ch: u32) -> Option<i32> {
        (u32::from('0')..=u32::from('9'))
            .contains(&ch)
            .then(|| (ch - u32::from('0')) as i32)
    }
    let mut at = *pos;
    let mut flags = 0;
    let mut ch;
    loop {
        ch = next(fmt, &mut at)?;
        flags |= match char::from_u32(ch) {
            Some('-') => F_LJUST,
            Some('+') => F_SIGN,
            Some(' ') => F_BLANK,
            Some('#') => F_ALT,
            Some('0') => F_ZERO,
            _ => break,
        };
    }
    let (mut width, mut prec) = (-1, -1);
    if digit(ch).is_some() {
        width = 0;
        let mut digits = 0;
        while let Some(value) = digit(ch) {
            width = width * 10 + value;
            ch = next(fmt, &mut at)?;
            digits += 1;
            if digits >= MAXDIGITS {
                return None;
            }
        }
    }
    if ch == u32::from('.') {
        ch = next(fmt, &mut at)?;
        prec = 0;
        let mut digits = 0;
        while let Some(value) = digit(ch) {
            prec = prec * 10 + value;
            ch = next(fmt, &mut at)?;
            digits += 1;
            if digits >= MAXDIGITS {
                return None;
            }
        }
    }
    *pos = at;
    Some((ch, flags, width, prec))
}

/// `parse_format`: the `FormattedValue` for one `%s`, `%r` or `%a` unit applied to `arg`.
fn parse_format(fmt: &[u32], pos: &mut usize, arg: ExprId) -> Option<FormatPart> {
    let (spec, flags, width, prec) = simple_format_arg_parse(fmt, pos)?;
    let conversion = match char::from_u32(spec)? {
        's' => oparg::FVC_STR,
        'r' => oparg::FVC_REPR,
        'a' => oparg::FVC_ASCII,
        _ => return None,
    };
    let mut buf = String::new();
    if flags & F_LJUST == 0 && width > 0 {
        buf.push('>');
    }
    if width >= 0 {
        buf.push_str(&width.to_string());
    }
    if prec >= 0 {
        buf.push('.');
        buf.push_str(&prec.to_string());
    }
    Some(FormatPart::Value {
        value: arg,
        conversion,
        spec: (!buf.is_empty()).then_some(buf),
    })
}

/// `_PyCompile_CleanDoc`: a docstring with tabs expanded and the common indentation of the
/// lines after the first removed; `None` if it cannot be encoded as UTF-8 (lone surrogates),
/// where CPython raises.
pub(super) fn clean_doc(doc: PyStr<'_>) -> Option<Const> {
    // `str.expandtabs()`.
    let mut text: Vec<u32> = Vec::with_capacity(doc.as_bytes().len());
    let mut column = 0usize;
    for cp in doc.code_points() {
        if (0xd800..0xe000).contains(&cp) {
            return None;
        }
        match cp {
            0x09 => {
                let spaces = 8 - column % 8;
                text.extend(std::iter::repeat_n(u32::from(' '), spaces));
                column += spaces;
            }
            0x0a | 0x0d => {
                text.push(cp);
                column = 0;
            }
            _ => {
                text.push(cp);
                column += 1;
            }
        }
    }
    let (space, newline) = (u32::from(' '), u32::from('\n'));
    let end = text.len();
    let mut p = 0;
    // First pass: the minimum indentation of the non-blank lines after the first.
    while p < end {
        p += 1;
        if text[p - 1] == newline {
            break;
        }
    }
    let mut margin = usize::MAX;
    while p < end {
        let start = p;
        while p < end && text[p] == space {
            p += 1;
        }
        if p < end && text[p] != newline {
            margin = margin.min(p - start);
        }
        while p < end {
            p += 1;
            if text[p - 1] == newline {
                break;
            }
        }
    }
    if margin == usize::MAX {
        margin = 0;
    }
    // Second pass: the first line without leading spaces, the others without the margin.
    p = 0;
    while p < end && text[p] == space {
        p += 1;
    }
    let mut out = PyString::new();
    if p == 0 && margin == 0 {
        for &cp in &text {
            out.push_code_point(cp);
        }
        return Some(Const::Str(out));
    }
    while p < end {
        let ch = text[p];
        out.push_code_point(ch);
        p += 1;
        if ch == newline {
            break;
        }
    }
    while p < end {
        for _ in 0..margin {
            if p >= end || text[p] != space {
                break;
            }
            p += 1;
        }
        while p < end {
            let ch = text[p];
            out.push_code_point(ch);
            p += 1;
            if ch == newline {
                break;
            }
        }
    }
    Some(Const::Str(out))
}
