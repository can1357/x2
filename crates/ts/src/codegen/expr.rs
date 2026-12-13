//! Expression lowering: values, short-circuit branches, calls, functions and destructuring.
//!
//! Results go to a destination register chosen by the caller ([`Cx::expr_to`]) or to a new
//! temporary ([`Cx::expr`]), which returns a bound fast local in place instead of copying it,
//! so `i < n` and `x + 1` on locals read their slots directly. Binary operators and branch
//! comparisons can read a constant operand directly, on either side of the operator.

use std::borrow::Cow;

use abi::{CommonConst, Op};
use compiler::opflags::{JsControlOp, JsPrivateOp};
use compiler::build::{CallWindow, Count, Flags, Reg};
use compiler::opflags::{
    JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_IF_FALSE, JS_BR_IF_TRUE,
    JS_OP_PREPARE_KEY, JS_UNARY_DEC, JS_UNARY_INC, JS_UNARY_TONUMERIC,
    JS_UNARY_TOSTRING, JS_UNARY_TYPEOF, YIELD_DELEGATED, YIELD_VALUE,
};
use compiler::{CodeUnit, ConstIdx, Constant, EnvSpec, FunctionInputs, FunctionSpec, Int, Intrinsic};
use fast_hash::FastMap;

use super::{Body, Callee, Cx, FunctionHead, Storage, Val, number_constant, number_key};
use crate::ast::{
    ArrayElem, ArrayPatElem, ArrowBody, AssignOp, AssignTarget, BinaryOp, CallArg, Expr,
    FuncExpr, LogicalOp, MemberProp, MethodKind, ObjectProp, Param, Pattern, PropKey, Span,
    Stmt, TemplateChunk, UnaryOp, UpdateOp,
};
use crate::scope::{BindKind, BindingId, FuncId, PrivateSlot};

/// One element of a list being built: an array literal element or a call argument.
#[derive(Clone, Copy, Debug)]
pub enum Item<'a> {
    /// A value.
    Expr(&'a Expr<'a>),
    /// `...iterable`.
    Spread(&'a Expr<'a>),
    /// An elision (`undefined`).
    Hole,
    /// A value already in a register.
    Reg(Reg),
}

/// The property part of a member access.
#[derive(Clone, Debug)]
pub enum Key<'a> {
    /// A static name (`#x` for a private name).
    Name(Cow<'a, str>),
    /// A computed key in a register.
    Reg(Val),
    /// A private name: the register holds the private environment it resolves to, and the
    /// slot carries the name's index and lexical access operations.
    Private(Val, PrivateSlot),
}

/// The value evaluation order and storage order of a statically known literal prefix.
#[derive(Default)]
struct StaticObject<'a> {
    keys: Vec<(ConstIdx, u32)>,
    slots: FastMap<ConstIdx, usize>,
    /// Every staged member in evaluation order; an accessor's function is staged past the
    /// shape's value window and installed on its slot once the object exists.
    values: Vec<(&'a ObjectProp<'a>, usize)>,
    /// Per slot: the key is an accessor (`get`/`set` members only).
    accessor: Vec<bool>,
}

impl StaticObject<'_> {
    fn slot(&mut self, key: (ConstIdx, u32)) -> usize {
        *self.slots.entry(key.0).or_insert_with(|| {
            let slot = self.keys.len();
            self.keys.push(key);
            self.accessor.push(false);
            slot
        })
    }

    fn spread(&mut self, source: Self) {
        // Object spread copies integer-index keys first, not in value-evaluation order.
        if source.keys.iter().any(|&(_, index)| index != u32::MAX) {
            let mut order: Vec<usize> = (0..source.keys.len()).collect();
            order.sort_unstable_by_key(|&slot| (source.keys[slot].1, slot));
            for source_slot in order {
                self.slot(source.keys[source_slot]);
            }
        } else {
            for &key in &source.keys {
                self.slot(key);
            }
        }
        for (prop, slot) in source.values {
            self.values.push((prop, self.slots[&source.keys[slot].0]));
        }
    }
}

/// Accessor keys one `JsObjectAccessors` call defines (`vm::js_runtime::object_literal`).
const MAX_STATIC_ACCESSORS: usize = 16;

/// Whether `expr` always evaluates to a string primitive (or throws), so a template's
/// `ToString` of it is the value itself: string literals, untagged templates, `typeof`, a
/// `+` with such an operand (it concatenates whatever the other side is), the last of a
/// sequence, and a choice between such values.
fn always_string(expr: &Expr) -> bool {
    match expr {
        Expr::Str(..) | Expr::Template { tag: None, .. } => true,
        Expr::Unary { op: UnaryOp::Typeof, .. } => true,
        Expr::Binary { op: BinaryOp::Add, left, right, .. } => {
            always_string(left) || always_string(right)
        }
        Expr::Conditional { consequent, alternate, .. } => {
            always_string(consequent) && always_string(alternate)
        }
        Expr::Sequence(items, _) => items.last().is_some_and(always_string),
        _ => false,
    }
}

/// An object's keys that are canonical `u32` indices are ordered before its string keys.
fn object_index(name: &str) -> u32 {
    if (name.len() > 1 && name.starts_with('0')) || !name.bytes().all(|c| c.is_ascii_digit()) {
        return u32::MAX;
    }
    name.parse().unwrap_or(u32::MAX)
}

/// The static name of a property key (`#x` for a private name), when it has one.
pub fn static_key<'a>(key: &PropKey<'a>) -> Option<Cow<'a, str>> {
    match key {
        PropKey::Ident(name) | PropKey::Str(name) => Some(Cow::Borrowed(*name)),
        PropKey::Num(value) => Some(Cow::Owned(number_key(*value))),
        PropKey::Private(name) => Some(Cow::Owned(format!("#{name}"))),
        PropKey::Computed(_) => None,
    }
}

/// Whether evaluating `expr` may assign a variable (so a local read before it must be
/// copied first). Nested functions do not count: they cannot write a fast local.
#[allow(
    clippy::cognitive_complexity,
    reason = "one arm per syntax form keeps each construct's lowering in one place"
)]
pub fn mutates_locals(expr: &Expr) -> bool {
    match expr {
        Expr::Assign { .. } | Expr::Update { .. } => true,
        Expr::Null(_)
        | Expr::Undefined(_)
        | Expr::Bool(..)
        | Expr::Int(..)
        | Expr::Float(..)
        | Expr::BigInt(..)
        | Expr::Str(..)
        | Expr::Regex { .. }
        | Expr::Ident(..)
        | Expr::This(_)
        | Expr::Super(_)
        | Expr::FuncExpr(_)
        | Expr::Arrow { .. }
        | Expr::NewTarget(_)
        | Expr::ImportMeta(_) => false,
        Expr::Array(elems, _) => elems.iter().any(|elem| match elem {
            ArrayElem::Expr(expr) | ArrayElem::Spread(expr) => mutates_locals(expr),
            ArrayElem::Hole => false,
        }),
        Expr::Object(props, _) => props.iter().any(|prop| match prop {
            ObjectProp::KeyValue { key, value, .. } => {
                matches!(key, PropKey::Computed(key) if mutates_locals(key)) || mutates_locals(value)
            }
            ObjectProp::Method { key, .. } => {
                matches!(key, PropKey::Computed(key) if mutates_locals(key))
            }
            ObjectProp::Spread(expr, _) => mutates_locals(expr),
        }),
        Expr::Template { exprs, tag, .. } => {
            tag.as_deref().is_some_and(mutates_locals) || exprs.iter().any(mutates_locals)
        }
        Expr::Unary { arg, .. } | Expr::Await(arg, _) | Expr::OptionalChain(arg, _) => {
            mutates_locals(arg)
        }
        Expr::ImportCall(arg, options, _) => mutates_locals(arg) || options.as_deref().is_some_and(mutates_locals),
        Expr::Binary { left, right, .. } | Expr::Logical { left, right, .. } => {
            mutates_locals(left) || mutates_locals(right)
        }
        Expr::Conditional {
            test,
            consequent,
            alternate,
            ..
        } => mutates_locals(test) || mutates_locals(consequent) || mutates_locals(alternate),
        Expr::Member { object, prop, .. } => {
            mutates_locals(object) || matches!(prop, MemberProp::Computed(key) if mutates_locals(key))
        }
        Expr::Call { callee, args, .. } | Expr::New { callee, args, .. } => {
            mutates_locals(callee)
                || args.iter().any(|arg| match arg {
                    CallArg::Expr(expr) | CallArg::Spread(expr) => mutates_locals(expr),
                })
        }
        Expr::ClassExpr(_) => true,
        Expr::Sequence(exprs, _) => exprs.iter().any(mutates_locals),
        Expr::Yield { arg, .. } => arg.as_deref().is_some_and(mutates_locals),
        Expr::PrivateIn { right, .. } => mutates_locals(right),
    }
}

/// The value of a `BigInt` literal as an exact int (`0x`, `0o`, `0b` prefixes kept).
fn bigint_constant(text: &str) -> Constant {
    let (radix, digits) = match text.get(..2) {
        Some("0x" | "0X") => (16u32, &text[2..]),
        Some("0o" | "0O") => (8, &text[2..]),
        Some("0b" | "0B") => (2, &text[2..]),
        _ => (10, text),
    };
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Constant::BigInt(Int::Small(0));
    }
    if let Ok(value) = i64::from_str_radix(digits, radix) {
        return Constant::BigInt(Int::Small(value));
    }
    // The lexer has already checked the digits and stripped any separators.
    // Power-of-two bases pack directly into limbs from the low end; decimal
    // needs only one long multiply-add for each group of nine digits.
    let limbs = if radix.is_power_of_two() {
        let width = radix.trailing_zeros();
        let capacity = (digits.len() / 32) * width as usize + (digits.len() % 32 * width as usize).div_ceil(32);
        let mut limbs = Vec::with_capacity(capacity);
        let mut word = 0u64;
        let mut bits = 0;
        for byte in digits.bytes().rev() {
            let digit = char::from(byte).to_digit(radix).expect("validated bigint digit");
            word |= u64::from(digit) << bits;
            bits += width;
            if bits >= 32 {
                limbs.push(word as u32);
                word >>= 32;
                bits -= 32;
            }
        }
        if word != 0 {
            limbs.push(word as u32);
        }
        limbs
    } else {
        let mut limbs = Vec::new();
        for chunk in digits.as_bytes().chunks(9) {
            let scale = 10u64.pow(chunk.len() as u32);
            let mut carry = chunk.iter().fold(0u64, |n, &b| n * 10 + u64::from(b - b'0'));
            for limb in &mut limbs {
                let value = u64::from(*limb) * scale + carry;
                *limb = value as u32;
                carry = value >> 32;
            }
            if carry != 0 {
                limbs.push(carry as u32);
            }
        }
        limbs
    };
    Constant::BigInt(Int::Big { negative: false, magnitude: limbs.into_boxed_slice() })
}

impl<'a> Cx<'a> {
    // ── entry points ───────────────────────────────────────────────────────────

    /// Evaluates `expr`: a bound local in place, anything else into a new temporary.
    pub(crate) fn expr(&mut self, expr: &'a Expr<'a>) -> Val {
        if let Some(binding) = self.expr_binding(expr) {
            return self.load_binding(binding);
        }
        let dst = self.alloc();
        self.expr_to(expr, dst);
        Val::temp(dst)
    }

    fn expr_binding(&self, expr: &Expr) -> Option<BindingId> {
        match expr {
            Expr::Ident(_, span) if !self.t.constant_reads.contains_key(span.start) =>
            {
                self.t.refs.get(span.start)
            }
            Expr::This(_) => self.t.this_of(self.func()),
            _ => None,
        }
    }

    /// A register usable directly, without skipping a TDZ or live import lookup.
    fn bound_expr_slot(&mut self, expr: &Expr) -> Option<Reg> {
        let binding = self.expr_binding(expr)?;
        self.bound_binding_slot(binding)
    }

    /// Evaluates `left` for an operation that evaluates `later` before using it: copied to a
    /// temporary when `later` may reassign it.
    fn expr_before(&mut self, left: &'a Expr<'a>, later: &'a Expr<'a>) -> Val {
        if let Some(binding) = self.expr_binding(left) && !mutates_locals(later) {
            return self.load_binding(binding);
        }
        let dst = self.alloc();
        self.expr_to(left, dst);
        Val::temp(dst)
    }

    /// Evaluates `expr` into `dst`, naming an anonymous function or class `name`.
    pub(crate) fn expr_named(&mut self, expr: &'a Expr<'a>, dst: Reg, name: Option<&'a str>) {
        match expr {
            Expr::FuncExpr(func) if func.name.is_none() => {
                self.func_expr_to(func, dst, name.unwrap_or(""));
            }
            Expr::Arrow { .. } => self.arrow_to(expr, dst, name.unwrap_or("")),
            Expr::ClassExpr(class) if class.name.is_none() => {
                self.class_expr_to(class, dst, name.unwrap_or(""));
            }
            _ => self.expr_to(expr, dst),
        }
    }

    /// Evaluates `expr` for its effects only.
    pub(crate) fn expr_discard(&mut self, expr: &'a Expr<'a>) {
        match expr {
            Expr::Assign {
                op, left, right, ..
            } => self.assign(*op, left, right, None),
            Expr::Update {
                op, prefix, arg, ..
            } => self.update(*op, *prefix, arg, None),
            Expr::Sequence(exprs, _) => {
                for expr in *exprs {
                    self.expr_discard(expr);
                }
            }
            Expr::Unary {
                op: UnaryOp::Void,
                arg,
                ..
            } => self.expr_discard(arg),
            Expr::Null(_)
            | Expr::Undefined(_)
            | Expr::Bool(..)
            | Expr::Int(..)
            | Expr::Float(..)
            | Expr::Str(..) => {}
            _ => {
                let value = self.expr(expr);
                self.free(value);
            }
        }
    }

    /// Evaluates `expr` into `dst`.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn expr_to(&mut self, expr: &'a Expr<'a>, dst: Reg) {
        match expr {
            Expr::Null(_) => {
                self.e().ad(Op::LOAD_NONE, dst, ());
            }
            Expr::Undefined(_) => self.load_undefined(dst),
            Expr::Bool(value, _) => {
                self.e().ad(Op::LOAD_BOOL, dst, Flags(u32::from(*value)));
            }
            Expr::Int(value, _) => self.load_int(dst, *value),
            Expr::Float(value, _) => self.load_const(dst, Constant::float(*value)),
            Expr::Str(value, _) => self.load_const(dst, Constant::Str(value.to_py_string())),
            Expr::BigInt(text, _) => self.load_const(dst, bigint_constant(text)),
            Expr::Regex { pattern, flags, .. } => {
                let source = self.str_const(pattern);
                let flags = self.str_const(flags);
                let site = self.alloc();
                self.load_const(site, Constant::Tuple(Box::new([source, flags])));
                self.call_with(Callee::Intrinsic(Intrinsic::JsRegExpLiteral), &[site], dst);
                self.free_reg(site);
            }
            Expr::Ident(name, span) => {
                if !self.t.module_constants.is_empty() && let Some(value) = self.constant_of(expr) {
                    self.load_folded(dst, value);
                } else {
                    self.ident_to(name, *span, dst);
                }
            }
            Expr::This(_) => match self.t.this_of(self.func()) {
                Some(binding) => self.load_binding_to(binding, dst),
                None if self.commonjs => self.load_global(dst, "this"),
                None => self.load_undefined(dst),
            },
            Expr::Super(span) => {
                self.fail("'super' must be called or accessed", *span);
                self.load_undefined(dst);
            }
            Expr::Array(elems, _) => {
                self.build_list(elems.iter().map(|elem| match elem {
                    ArrayElem::Expr(expr) => Item::Expr(expr),
                    ArrayElem::Spread(expr) => Item::Spread(expr),
                    ArrayElem::Hole => Item::Hole,
                }), dst);
            }
            Expr::Object(props, _) => self.object_to(props, dst),
            Expr::Template {
                quasis,
                exprs,
                tag,
                span,
            } => match tag {
                None => self.template_to(quasis, exprs, dst),
                Some(tag) => self.tagged_template_to(tag, quasis, exprs, dst, *span),
            },
            Expr::Unary { op, arg, span } => {
                if *op == UnaryOp::Minus && let Some(value) = crate::scope::primitive_constant(expr) {
                    self.load_folded(dst, value);
                } else {
                    self.unary_to(*op, arg, dst, *span);
                }
            }
            Expr::Update {
                op, prefix, arg, ..
            } => self.update(*op, *prefix, arg, Some(dst)),
            Expr::Binary {
                op, left, right, ..
            } => self.binary_to(*op, left, right, dst),
            Expr::Logical {
                op, left, right, ..
            } => self.logical_to(*op, left, right, dst),
            Expr::Conditional {
                test,
                consequent,
                alternate,
                ..
            } => {
                let otherwise = self.label();
                let end = self.label();
                self.branch(test, false, otherwise);
                self.expr_to(consequent, dst);
                self.jump(end);
                self.bind(otherwise);
                self.expr_to(alternate, dst);
                self.bind(end);
            }
            Expr::Assign {
                op, left, right, ..
            } => self.assign(*op, left, right, Some(dst)),
            Expr::Member {
                object,
                prop,
                optional,
                span,
            } => {
                if !self.t.const_enums.is_empty() && let Some(value) = self.constant_of(expr) {
                    self.load_folded(dst, value);
                } else {
                    self.member_to(object, prop, *optional, dst, *span);
                }
            }
            Expr::Call {
                callee,
                args,
                optional,
                span,
            } => {
                let location = self.set_loc(*span);
                self.call_to(callee, args, *optional, dst, None);
                self.e().set_location(location);
            }
            Expr::New { callee, args, span } => {
                let location = self.set_loc(*span);
                self.new_to(callee, args, dst);
                self.e().set_location(location);
            }
            Expr::FuncExpr(func) => {
                let name = func.name.unwrap_or("");
                self.func_expr_to(func, dst, name);
            }
            Expr::Arrow { .. } => self.arrow_to(expr, dst, ""),
            Expr::ClassExpr(class) => {
                let name = class.name.unwrap_or("");
                self.class_expr_to(class, dst, name);
            }
            Expr::Sequence(exprs, _) => {
                if let Some((last, rest)) = exprs.split_last() {
                    for expr in rest {
                        self.expr_discard(expr);
                    }
                    self.expr_to(last, dst);
                }
            }
            Expr::Await(arg, span) => {
                let location = self.set_loc(*span);
                self.await_to(arg, dst);
                self.e().set_location(location);
            }
            Expr::Yield { arg, delegate, .. } => self.yield_to(arg.as_deref(), *delegate, dst),
            Expr::OptionalChain(inner, _) => {
                let short = self.label();
                let end = self.label();
                self.u().chains.push(short);
                self.expr_to(inner, dst);
                self.u().chains.pop();
                self.jump(end);
                self.bind(short);
                self.load_undefined(dst);
                self.bind(end);
            }
            Expr::NewTarget(span) => match self.t.new_targets.get(span.start) {
                Some(binding) => self.load_binding_to(binding, dst),
                None => self.load_undefined(dst),
            },
            Expr::ImportMeta(_) => {
                // The module's `ImportMeta` object, created once per module by the runtime.
                let spec = self.alloc();
                self.load_str(spec, "internal:meta");
                self.call_with(Callee::Intrinsic(Intrinsic::JsImport), &[spec], dst);
                self.free_reg(spec);
            }
            Expr::ImportCall(arg, options, _) => {
                let count = if options.is_some() { 3 } else { 2 };
                let args = self.regs().reserve(count);
                self.expr_to(arg, args);
                self.load_const(args.offset(1), Constant::Filename);
                if let Some(options) = options {
                    self.expr_to(options, args.offset(2));
                }
                let regs = [args, args.offset(1), args.offset(2)];
                self.call_with(Callee::Intrinsic(Intrinsic::JsImportAsync), &regs[..count as usize], dst);
                self.regs().release_to(args);
            }
            Expr::PrivateIn { right, span, .. } => {
                let (name, slot) = self.private_name(span.start);
                let object = self.expr(right);
                self.private_op(JsPrivateOp::Has, slot.index, &[object.reg, name.reg], dst);
                self.free(object);
                self.free(name);
            }
        }
    }

    /// Selects the same immediate forms for folded values as for source literals.
    fn load_folded(&mut self, dst: Reg, value: Constant) {
        match value {
            Constant::None => {
                self.e().ad(Op::LOAD_NONE, dst, ());
            }
            Constant::Bool(value) => {
                self.e().ad(Op::LOAD_BOOL, dst, Flags(u32::from(value)));
            }
            Constant::Int(Int::Small(value)) if i32::try_from(value).is_ok() => self.load_int(dst, value),
            value => self.load_const(dst, value),
        }
    }

    /// Jumps to `target` when the truthiness of `expr` is `jump_if`.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn branch(&mut self, expr: &'a Expr<'a>, jump_if: bool, target: compiler::build::Label) {
        match expr {
            Expr::Unary {
                op: UnaryOp::Not,
                arg,
                ..
            } => self.branch(arg, !jump_if, target),
            Expr::Logical {
                op: LogicalOp::And,
                left,
                right,
                ..
            } => {
                if jump_if {
                    let skip = self.label();
                    self.branch(left, false, skip);
                    self.branch(right, true, target);
                    self.bind(skip);
                } else {
                    self.branch(left, false, target);
                    self.branch(right, false, target);
                }
            }
            Expr::Logical {
                op: LogicalOp::Or,
                left,
                right,
                ..
            } => {
                if jump_if {
                    self.branch(left, true, target);
                    self.branch(right, true, target);
                } else {
                    let skip = self.label();
                    self.branch(left, true, skip);
                    self.branch(right, false, target);
                    self.bind(skip);
                }
            }
            Expr::Binary {
                op, left, right, ..
            } if op.br_cmp().is_some() => {
                let id = op.br_cmp().expect("checked above");
                let flags = (id << 1) | u32::from(jump_if);
                if let Some((k, variable, constant_left)) = self.binary_constant(left, right) {
                    let value = self.expr(variable);
                    let side = if constant_left { JS_BR_CMP_CONST_LEFT } else { 0 };
                    self.e().abcx(
                        Op::JS_BR_CMP, value.reg, k, Flags(flags | JS_BR_CMP_CONST | side), target,
                    );
                    self.free(value);
                } else {
                    let a = self.expr_before(left, right);
                    let b = self.expr(right);
                    self.e().abcx(Op::JS_BR_CMP, a.reg, b.reg, Flags(flags), target);
                    self.free(b);
                    self.free(a);
                }
            }
            Expr::Bool(value, _) => {
                if *value == jump_if {
                    self.jump(target);
                }
            }
            Expr::Null(_) | Expr::Undefined(_) => {
                if !jump_if {
                    self.jump(target);
                }
            }
            Expr::Int(value, _) => {
                if (*value != 0) == jump_if {
                    self.jump(target);
                }
            }
            _ => {
                let value = self.expr(expr);
                let sense = if jump_if { JS_BR_IF_TRUE } else { JS_BR_IF_FALSE };
                self.e()
                    .abcx(Op::JS_BR_TRUTHY, value.reg, Flags(sense), (), target);
                self.free(value);
            }
        }
    }

    // ── constants and names ─────────────────────────────────────────────────────

    /// The constant `expr` denotes: a literal, a propagated primitive, or a `const enum` member.
    pub(crate) fn constant_of(&self, expr: &Expr) -> Option<Constant> {
        Some(match expr {
            Expr::Ident(_, span) => {
                let binding = self.t.constant_reads.get(span.start)?;
                self.t.module_constants.get(&binding)?.clone()
            }
            Expr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                let member = match prop {
                    MemberProp::Ident(member) => &**member,
                    MemberProp::Computed(key) => match &**key {
                        Expr::Str(key, _) => key.as_str()?,
                        _ => return None,
                    },
                    MemberProp::Private(_) => return None,
                };
                match self.t.const_enum_member(object, member)? {
                    crate::scope::EnumValue::Num(value) => number_constant(*value),
                    crate::scope::EnumValue::Str(value) => Constant::Str(value.clone()),
                }
            }
            _ => return crate::scope::primitive_constant(expr),
        })
    }

    fn ident_to(&mut self, name: &str, span: Span, dst: Reg) {
        match self.t.refs.get(span.start) {
            Some(binding) => self.load_binding_to(binding, dst),
            None => self.load_global(dst, name),
        }
    }

    /// Stores `R[value]` into the variable named by the identifier at `span`.
    pub(crate) fn store_ident(&mut self, name: &str, span: Span, value: Reg, decl: bool) {
        match self.t.refs.get(span.start) {
            Some(binding) => {
                if decl {
                    self.store_binding(binding, value);
                } else {
                    // PutValue: the TDZ check precedes the immutable-binding `TypeError`.
                    self.check_tdz_write(binding);
                    self.store_assignment(Some(binding), name, value);
                }
            }
            // A declaration the analyzer did not bind is a fallback: it declares a name of
            // the module's own environment, not one of the global object.
            None if decl => self.store_global(value, name),
            None => self.store_unbound(value, name),
        }
    }

    fn needs_tdz_write_check(&mut self, binding: BindingId) -> bool {
        let entry = &self.t.bindings[binding];
        !entry.global
            && matches!(entry.kind, BindKind::Let | BindKind::Const | BindKind::Class)
            && !matches!(self.storage(binding), Storage::Slot(slot) if self.unit().emit.is_bound(slot))
    }

    /// `PutValue` checks a private lexical binding is initialized after evaluating the RHS.
    fn check_tdz_write(&mut self, binding: BindingId) {
        if self.needs_tdz_write_check(binding) {
            let previous = self.load_binding(binding);
            self.free(previous);
        }
    }

    fn store_assignment(&mut self, binding: Option<BindingId>, name: &str, value: Reg) {
        match binding {
            Some(binding) if self.t.bindings[binding].kind.is_read_only() => {
                self.reject_readonly_write();
            }
            Some(binding) => self.store_binding(binding, value),
            None => self.store_unbound(value, name),
        }
    }

    /// Throws the runtime `TypeError` of an assignment to an immutable binding.
    fn reject_readonly_write(&mut self) {
        let scratch = self.alloc();
        self.call_with(Callee::Intrinsic(Intrinsic::JsReadonly), &[], scratch);
        self.free_reg(scratch);
    }

    // ── operators ──────────────────────────────────────────────────────────────

    /// Finds a side-effect-free constant and leaves the other operand to be evaluated.
    fn binary_constant(
        &mut self,
        left: &'a Expr<'a>,
        right: &'a Expr<'a>,
    ) -> Option<(compiler::ConstIdx, &'a Expr<'a>, bool)> {
        if let Some(constant) = self.constant_of(right) {
            Some((self.e().constant(constant), left, false))
        } else {
            let constant = self.constant_of(left)?;
            Some((self.e().constant(constant), right, true))
        }
    }

    fn binary_to(&mut self, op: BinaryOp, left: &'a Expr<'a>, right: &'a Expr<'a>, dst: Reg) {
        if let Some((k, variable, constant_left)) = self.binary_constant(left, right) {
            let value = self.expr(variable);
            let side = if constant_left { JS_BINOP_K_LEFT } else { 0 };
            self.e()
                .abcx(Op::JS_BINOP_K, dst, value.reg, k, Flags(op.js_op() | side));
            self.free(value);
        } else {
            let a = self.expr_before(left, right);
            let b = self.expr(right);
            self.e()
                .abcx(Op::JS_BINOP, dst, a.reg, b.reg, Flags(op.js_op()));
            self.free(b);
            self.free(a);
        }
    }

    fn logical_to(&mut self, op: LogicalOp, left: &'a Expr<'a>, right: &'a Expr<'a>, dst: Reg) {
        let end = self.label();
        self.expr_to(left, dst);
        self.skip_logical(op, dst, end);
        self.expr_to(right, dst);
        self.bind(end);
    }

    /// Jumps to `end` when `R[value]` decides logical operator `op` without its right side.
    fn skip_logical(&mut self, op: LogicalOp, value: Reg, end: compiler::build::Label) {
        match op {
            LogicalOp::And => {
                self.e()
                    .abcx(Op::JS_BR_TRUTHY, value, Flags(JS_BR_IF_FALSE), (), end);
            }
            LogicalOp::Or => {
                self.e()
                    .abcx(Op::JS_BR_TRUTHY, value, Flags(JS_BR_IF_TRUE), (), end);
            }
            LogicalOp::Nullish => self.branch_nullish(value, false, end),
        }
    }

    fn unary_to(&mut self, op: UnaryOp, arg: &'a Expr<'a>, dst: Reg, span: Span) {
        match op {
            UnaryOp::Void => {
                self.expr_discard(arg);
                self.load_undefined(dst);
            }
            UnaryOp::Delete => self.delete_to(arg, dst, span),
            UnaryOp::Typeof => {
                if let Expr::Ident(name, ident) = arg
                    && !self.t.refs.contains_key(ident.start)
                {
                    self.typeof_global(name, dst);
                } else {
                    let value = self.expr(arg);
                    self.e()
                        .abc(Op::JS_UNARY, dst, value.reg, Flags(JS_UNARY_TYPEOF));
                    self.free(value);
                }
            }
            _ => {
                let code = op.js_unary().expect("every other operator converts");
                let value = self.expr(arg);
                self.e().abc(Op::JS_UNARY, dst, value.reg, Flags(code));
                self.free(value);
            }
        }
    }

    /// `typeof name` for a global that may not exist: `"undefined"` instead of a
    /// `ReferenceError`.
    fn typeof_global(&mut self, name: &str, dst: Reg) {
        let exception = self.alloc();
        let handler = self.label();
        let done = self.label();
        let region = self.e().push_handler(handler, exception);
        self.load_global(dst, name);
        self.e().pop_handler(region);
        self.e()
            .abc(Op::JS_UNARY, dst, dst, Flags(JS_UNARY_TYPEOF));
        self.e().jump_hidden(done);
        self.bind(handler);
        let saved = self.alloc();
        self.e().ad(Op::EXC_ENTER, saved, exception);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.free_reg(saved);
        self.load_str(dst, "undefined");
        self.bind(done);
        self.free_reg(exception);
    }

    fn delete_to(&mut self, arg: &'a Expr<'a>, dst: Reg, span: Span) {
        let target = match arg {
            Expr::OptionalChain(inner, _) => &**inner,
            other => other,
        };
        let Expr::Member { object, prop, .. } = target else {
            self.expr_discard(arg);
            self.e().ad(Op::LOAD_BOOL, dst, Flags(1));
            return;
        };
        if matches!(**object, Expr::Super(_)) {
            self.delete_super(prop, span);
            return;
        }
        let short = self.label();
        let end = self.label();
        let chained = matches!(arg, Expr::OptionalChain(..));
        if chained {
            self.u().chains.push(short);
        }
        let args = self.regs().reserve(2);
        self.expr_to(object, args);
        if let Expr::Member { optional: true, .. } = target {
            self.optional_check(args);
        }
        match prop {
            MemberProp::Ident(name) => self.load_str(args.offset(1), name),
            MemberProp::Private(_) => self.fail("private fields cannot be deleted", span),
            MemberProp::Computed(key) => self.expr_to(key, args.offset(1)),
        }
        self.call_with(
            Callee::Intrinsic(Intrinsic::JsDeleteProp),
            &[args, args.offset(1)],
            dst,
        );
        self.regs().release_to(args);
        if chained {
            self.u().chains.pop();
            self.jump(end);
            self.bind(short);
            self.e().ad(Op::LOAD_BOOL, dst, Flags(1));
            self.bind(end);
        }
    }

    /// `++x`, `x--`, …; the expression's value goes to `dst` when given.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn update(&mut self, op: UpdateOp, prefix: bool, arg: &'a Expr<'a>, dst: Option<Reg>) {
        let old = if prefix { None } else { dst };
        match arg {
            Expr::Ident(name, span) => {
                let binding = self.t.refs.get(span.start);
                if let Some(binding) = binding
                    && !self.t.bindings[binding].kind.is_read_only()
                    && let Storage::Slot(slot) = self.storage(binding)
                    && self.unit().emit.is_bound(slot)
                {
                    self.step(op, slot, old);
                    self.store_mirrors(binding, slot);
                    if prefix && let Some(dst) = dst && dst != slot {
                        self.e().ad(Op::MOVE, dst, slot);
                    }
                    return;
                }
                let work = self.alloc();
                match binding {
                    Some(binding) => self.load_binding_to(binding, work),
                    None => self.load_global(work, name),
                }
                self.step(op, work, old);
                self.store_assignment(binding, name, work);
                if prefix && let Some(dst) = dst {
                    self.e().ad(Op::MOVE, dst, work);
                }
                self.free_reg(work);
            }
            Expr::Member { object: target, prop, span, .. } => {
                let (object, key) = self.member_target(target, prop, *span);
                let work = if prefix && let Some(dst) = dst && self.regs().is_temp(dst) {
                    Val::slot(dst)
                } else {
                    Val::temp(self.alloc())
                };
                self.get_target(work.reg, object.reg, &key, target);
                self.step(op, work.reg, old);
                self.set_member(work.reg, object.reg, &key);
                if prefix && let Some(dst) = dst && dst != work.reg {
                    self.e().ad(Op::MOVE, dst, work.reg);
                }
                self.free(work);
                self.free_key(key);
                self.free(object);
            }
            _ => self.fail("Invalid left-hand side expression in update", arg.span()),
        }
    }

    /// Steps `R[work]` by one; optionally keeps its old numeric value in `R[old]`.
    fn step(&mut self, op: UpdateOp, work: Reg, old: Option<Reg>) {
        let numeric = if let Some(old) = old {
            self.e().abc(Op::JS_UNARY, old, work, Flags(JS_UNARY_TONUMERIC));
            old
        } else {
            work
        };
        let step = match op {
            UpdateOp::Inc => JS_UNARY_INC,
            UpdateOp::Dec => JS_UNARY_DEC,
        };
        self.e().abc(Op::JS_UNARY, work, numeric, Flags(step));
    }

    // ── members ────────────────────────────────────────────────────────────────

    /// Evaluates the object and raw key of a member target (`super` stands for `this`).
    /// The property operations coerce the raw key independently on each read and write.
    fn member_target(&mut self, object: &'a Expr<'a>, prop: &'a MemberProp<'a>, span: Span) -> (Val, Key<'a>) {
        let object = if matches!(object, Expr::Super(_)) {
            if let Some(binding) = self.t.this_of(self.func()) {
                self.load_binding(binding)
            } else {
                let dst = self.alloc();
                self.load_undefined(dst);
                Val::temp(dst)
            }
        } else if let MemberProp::Computed(key) = prop {
            self.expr_before(object, key)
        } else {
            self.expr(object)
        };
        let key = self.key_of(prop, span);
        (object, key)
    }

    /// The key of the member expression at `span` with property `prop`.
    fn key_of(&mut self, prop: &'a MemberProp<'a>, span: Span) -> Key<'a> {
        match prop {
            MemberProp::Ident(name) => Key::Name(Cow::Borrowed(name)),
            MemberProp::Private(_) => {
                let (name, slot) = self.private_name(span.end);
                Key::Private(name, slot)
            }
            MemberProp::Computed(key) => Key::Reg(self.expr(key)),
        }
    }

    /// The private environment the private reference recorded under `key` resolves to, and
    /// the name's slot and access operations in it.
    fn private_name(&mut self, key: u32) -> (Val, PrivateSlot) {
        let binding = self.t.private_refs.at(key);
        (self.load_binding(binding), self.t.private_slots[&binding])
    }

    fn free_key(&mut self, key: Key<'_>) {
        if let Key::Reg(value) | Key::Private(value, _) = key {
            self.free(value);
        }
    }

    fn get_member(&mut self, dst: Reg, object: Reg, key: &Key<'_>) {
        match key {
            Key::Name(name) => self.get_prop(dst, object, name),
            Key::Reg(key) => self.get_elem(dst, object, key.reg),
            Key::Private(name, slot) => self.private_op(slot.get, slot.index, &[object, name.reg], dst),
        }
    }

    /// Reads the member `key` of a target `member_target` evaluated from `target`: a
    /// `super` member is read through `super` with the receiver `R[object]`.
    fn get_target(&mut self, dst: Reg, object: Reg, key: &Key<'_>, target: &Expr) {
        match target {
            Expr::Super(span) => self.super_get(dst, object, key, *span),
            _ => self.get_member(dst, object, key),
        }
    }

    fn set_member(&mut self, value: Reg, object: Reg, key: &Key<'_>) {
        match key {
            Key::Name(name) => self.set_prop(value, object, name),
            Key::Reg(key) => self.set_elem(value, object, key.reg),
            Key::Private(name, slot) => {
                let result = self.alloc();
                self.private_op(slot.set, slot.index, &[object, name.reg, value], result);
                self.free_reg(result);
            }
        }
    }

    /// Jumps to the enclosing optional chain's short-circuit when `R[value]` is nullish.
    fn optional_check(&mut self, value: Reg) {
        if let Some(&short) = self.unit().chains.last() {
            self.branch_nullish(value, true, short);
        }
    }

    fn member_to(
        &mut self,
        object: &'a Expr<'a>,
        prop: &'a MemberProp<'a>,
        optional: bool,
        dst: Reg,
        span: Span,
    ) {
        if matches!(object, Expr::Super(_)) {
            self.super_prop_to(prop, dst, span);
            return;
        }
        // `arguments.length` of a `JS_ARGC` function: its `arguments` binding is the count.
        if !optional
            && matches!(prop, MemberProp::Ident(name) if &**name == "length")
            && let Expr::Ident(name, ident_span) = object
            && &**name == "arguments"
            && let Some(binding) = self.t.refs.get(ident_span.start)
            && self.t.funcs[self.t.bindings[binding].owner].arguments == Some(binding)
            && self.t.funcs[self.t.bindings[binding].owner].argc_only
        {
            self.ident_to(name, *ident_span, dst);
            return;
        }
        let location = self.set_loc(span);
        if !optional && matches!(prop, MemberProp::Ident(name) if &**name == "value")
            && self.awaits_in_driver()
            && self.projected_next_value(object, dst)
        {
            self.e().set_location(location);
            return;
        }
        let object = match prop {
            MemberProp::Computed(key) => self.expr_before(object, key),
            _ => self.expr(object),
        };
        if optional {
            self.optional_check(object.reg);
        }
        let key = self.key_of(prop, span);
        self.get_member(dst, object.reg, &key);
        self.free_key(key);
        self.free(object);
        self.e().set_location(location);
    }

    /// Lowers `(await receiver.next()).value` when the call and await are the property's
    /// sole input. Both paths keep their intermediates in a private temporary: even a
    /// handler reached from the call, await or getter must still see the old `dst`.
    fn projected_next_value(&mut self, object: &'a Expr<'a>, dst: Reg) -> bool {
        let Expr::Await(arg, await_span) = object else { return false };
        let Expr::Call { callee, args, optional: false, span: call_span } = &**arg else {
            return false;
        };
        let Expr::Member { object, prop: MemberProp::Ident(name), optional: false, .. } = &**callee else {
            return false;
        };
        if !args.is_empty() || &**name != "next" || matches!(&**object, Expr::Super(_)) {
            return false;
        }

        let result = self.alloc();
        let property_location = self.set_loc(*call_span);
        self.method_call(object, name, false, false, &[], args, result);
        self.set_loc(*await_span);
        let ordinary = self.label();
        let slow = self.label();
        let finish = self.label();
        self.e().jump_over_projected_call(ordinary);
        self.e().abc(
            Op::YIELD,
            result,
            result,
            Flags(compiler::opflags::YIELD_JS_AWAIT_CALL_ITEM),
        );
        self.jump(slow);
        self.jump(finish);

        // The call-handler proof requires this label to land directly on the ordinary await.
        self.bind(ordinary);
        self.js_await(result, result);
        self.bind(slow);
        self.e().set_location(property_location);
        self.get_prop(result, result, "value");
        self.bind(finish);
        self.e().ad(Op::MOVE, dst, result);
        self.free_reg(result);
        true
    }

    // ── assignment ─────────────────────────────────────────────────────────────

    /// `left op right`; the expression's value goes to `dst` when given.
    pub(crate) fn assign(
        &mut self,
        op: AssignOp,
        left: &'a AssignTarget<'a>,
        right: &'a Expr<'a>,
        dst: Option<Reg>,
    ) {
        match left {
            AssignTarget::Ident(name, span) => self.assign_ident(op, name, *span, right, dst),
            AssignTarget::Member(member) => {
                let Expr::Member { object, prop, span, .. } = &**member else {
                    self.fail("Invalid assignment target", member.span());
                    return;
                };
                self.assign_member(op, object, prop, *span, right, dst);
            }
            AssignTarget::Pattern(pat) if dst.is_none() && self.bind_literal(pat, right, false) => {}
            AssignTarget::Pattern(pat) => {
                let value = if let Some(dst) = dst {
                    Val::slot(dst)
                } else {
                    let reg = self.alloc();
                    Val::temp(reg)
                };
                self.expr_to(right, value.reg);
                self.bind_pattern(pat, value.reg, false);
                self.free(value);
            }
        }
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn assign_ident(
        &mut self,
        op: AssignOp,
        name: &'a str,
        span: Span,
        right: &'a Expr<'a>,
        dst: Option<Reg>,
    ) {
        let binding = self.t.refs.get(span.start);
        let writable = binding.is_none_or(|binding| !self.t.bindings[binding].kind.is_read_only());
        if op == AssignOp::Assign {
            if dst.is_none()
                && let Some(binding) = binding
                && writable
                && !self.needs_tdz_write_check(binding)
            {
                self.assign_binding(binding, right, Some(name));
            } else {
                let value = dst.map_or_else(|| Val::temp(self.alloc()), Val::slot);
                self.expr_named(right, value.reg, Some(name));
                if let Some(binding) = binding {
                    self.check_tdz_write(binding);
                }
                self.store_assignment(binding, name, value.reg);
                self.free(value);
            }
            return;
        }
        if let Some(binary) = op.binary() {
            if writable
                && let Some(binding) = binding
                && let Storage::Slot(slot) = self.storage(binding)
                && self.unit().emit.is_bound(slot)
                && !mutates_locals(right)
            {
                self.binop_into(slot, slot, binary, right);
                self.store_mirrors(binding, slot);
                if let Some(dst) = dst {
                    self.e().ad(Op::MOVE, dst, slot);
                }
                return;
            }
            let work = dst.map_or_else(|| Val::temp(self.alloc()), Val::slot);
            self.ident_to(name, span, work.reg);
            self.binop_into(work.reg, work.reg, binary, right);
            self.store_assignment(binding, name, work.reg);
            self.free(work);
            return;
        }
        let logical = op.logical().expect("assignment operators are plain, compound or logical");
        let work = dst.map_or_else(|| Val::temp(self.alloc()), Val::slot);
        let end = self.label();
        self.ident_to(name, span, work.reg);
        self.skip_logical(logical, work.reg, end);
        self.expr_named(right, work.reg, Some(name));
        self.store_assignment(binding, name, work.reg);
        self.bind(end);
        self.free(work);
    }

    /// `R[dst] = R[left] op right`.
    fn binop_into(&mut self, dst: Reg, left: Reg, op: BinaryOp, right: &'a Expr<'a>) {
        if let Some(constant) = self.constant_of(right) {
            let k = self.e().constant(constant);
            self.e()
                .abcx(Op::JS_BINOP_K, dst, left, k, Flags(op.js_op()));
        } else {
            let value = self.expr(right);
            self.e()
                .abcx(Op::JS_BINOP, dst, left, value.reg, Flags(op.js_op()));
            self.free(value);
        }
    }

    fn assign_member(
        &mut self,
        op: AssignOp,
        object: &'a Expr<'a>,
        prop: &'a MemberProp<'a>,
        span: Span,
        right: &'a Expr<'a>,
        dst: Option<Reg>,
    ) {
        let target = object;
        let rhs_mutates = mutates_locals(right);
        let (object, key) = if rhs_mutates && !matches!(object, Expr::Super(_)) {
            let reg = self.alloc();
            self.expr_to(object, reg);
            (Val::temp(reg), self.key_of(prop, span))
        } else {
            self.member_target(object, prop, span)
        };
        let name = match prop {
            MemberProp::Ident(name) => Some(&**name),
            _ => None,
        };
        let key = if rhs_mutates && let Key::Reg(value) = key && !value.temp {
            // Keep the original key across RHS assignments. GetValue and PutValue each
            // convert this raw key; they may produce different property names.
            let reg = self.alloc();
            self.e().ad(Op::MOVE, reg, value.reg);
            Key::Reg(Val::temp(reg))
        } else {
            key
        };
        let work = if op == AssignOp::Assign && let Some(slot) = self.bound_expr_slot(right) {
            self.set_member(slot, object.reg, &key);
            Val::slot(slot)
        } else {
            let work = if let Some(dst) = dst && self.regs().is_temp(dst) {
                Val::slot(dst)
            } else {
                Val::temp(self.alloc())
            };
            if op == AssignOp::Assign {
                self.expr_named(right, work.reg, name);
                self.set_member(work.reg, object.reg, &key);
            } else if let Some(binary) = op.binary() {
                self.get_target(work.reg, object.reg, &key, target);
                self.binop_into(work.reg, work.reg, binary, right);
                self.set_member(work.reg, object.reg, &key);
            } else {
                let logical = op.logical().expect("assignment operators are plain, compound or logical");
                let end = self.label();
                self.get_target(work.reg, object.reg, &key, target);
                self.skip_logical(logical, work.reg, end);
                self.expr_named(right, work.reg, name);
                self.set_member(work.reg, object.reg, &key);
                self.bind(end);
            }
            work
        };
        if let Some(dst) = dst && dst != work.reg {
            self.e().ad(Op::MOVE, dst, work.reg);
        }
        self.free(work);
        self.free_key(key);
        self.free(object);
    }

    // ── destructuring ──────────────────────────────────────────────────────────

    /// Binds (`decl`) or assigns pattern `pat` from `R[value]`, which stays intact.
    pub(crate) fn bind_pattern(&mut self, pat: &'a Pattern<'a>, value: Reg, decl: bool) {
        match pat {
            Pattern::Ident(name, span) => self.store_ident(name, *span, value, decl),
            Pattern::Member(member, span) => {
                let Expr::Member { object, prop, span, .. } = &**member else {
                    self.fail("Invalid destructuring assignment target", *span);
                    return;
                };
                let (object, key) = self.member_target(object, prop, *span);
                self.set_member(value, object.reg, &key);
                self.free_key(key);
                self.free(object);
            }
            Pattern::Array { elems, span } => self.bind_array(elems, value, decl, *span),
            Pattern::Object { props, rest, span } => {
                self.bind_object(props, rest.as_deref(), value, decl, *span);
            }
        }
    }

    /// Applies the default of a destructured element in `R[item]` when it is `undefined`.
    fn apply_default(&mut self, item: Reg, default: Option<&'a Expr<'a>>, target: &'a Pattern<'a>) {
        if let Some(default) = default {
            let skip = self.label();
            self.branch_undefined(item, false, skip);
            let name = match target {
                Pattern::Ident(name, _) => Some(&**name),
                _ => None,
            };
            self.expr_named(default, item, name);
            self.bind(skip);
        }
    }

    /// A direct binding skips `IteratorClose`. Besides checking for `return` at acquisition,
    /// prove that no store/default/nested pattern can install it before the close.
    fn direct_pattern(&mut self, elems: &[Option<ArrayPatElem<'a>>], decl: bool) -> bool {
        elems.iter().flatten().all(|elem| {
            let pat = match elem {
                ArrayPatElem::Elem { pat, default: None } => pat,
                ArrayPatElem::Rest(pat) => *pat,
                ArrayPatElem::Elem { default: Some(_), .. } => return false,
            };
            let Pattern::Ident(_, span) = pat else { return false };
            self.t.refs.get(span.start).is_some_and(|binding| {
                let entry = &self.t.bindings[binding];
                !entry.global && entry.mirrors.is_empty() && entry.ns_mirror.is_none()
                    && (decl || (!entry.kind.is_read_only() && !self.needs_tdz_write_check(binding)))
            })
        })
    }

    /// Binds the array pattern `pat` to the array literal `init` (no holes, no spreads)
    /// without making the array while the builtin iterator and `next` are intact and no
    /// `return` is inherited. Only non-reentrant local bindings may skip the close.
    pub(crate) fn bind_literal(&mut self, pat: &'a Pattern<'a>, init: &'a Expr<'a>, decl: bool) -> bool {
        let (Pattern::Array { elems, span }, Expr::Array(items, _)) = (pat, init) else {
            return false;
        };
        if items.is_empty() || !items.iter().all(|item| matches!(item, ArrayElem::Expr(_)))
            || !self.direct_pattern(elems, decl)
        {
            return false;
        }
        let count = items.len() as u32;
        let block = self.regs().reserve(count);
        for (index, item) in items.iter().enumerate() {
            if let ArrayElem::Expr(expr) = item {
                self.item_to(Item::Expr(expr), block.offset(index as u32));
            }
        }
        let location = self.set_loc(*span);
        let generic = self.label();
        let done = self.label();
        let intact = self.alloc();
        self.control(JsControlOp::ArrayIntact, &[block], intact);
        self.e().ad(Op::BR_FALSE, intact, generic);
        self.free_reg(intact);
        for (index, elem) in elems.iter().enumerate() {
            let Some(elem) = elem else { continue };
            let element_mark = self.regs().top();
            let pat = match elem {
                ArrayPatElem::Elem { pat, .. } => pat,
                ArrayPatElem::Rest(pat) => *pat,
            };
            let index = index as u32;
            let item = match elem {
                ArrayPatElem::Rest(_) => {
                    let rest = self.alloc();
                    if index < count {
                        self.e().abc(Op::BUILD_LIST, rest, block.offset(index), Count(count - index));
                    } else {
                        self.e().abc(Op::BUILD_LIST, rest, rest, Count(0));
                    }
                    rest
                }
                ArrayPatElem::Elem { .. } if index < count => block.offset(index),
                ArrayPatElem::Elem { .. } => {
                    let missing = self.alloc();
                    self.load_undefined(missing);
                    missing
                }
            };
            self.bind_pattern(pat, item, decl);
            self.regs().release_to(element_mark);
        }
        self.jump(done);
        self.bind(generic);
        let value = self.alloc();
        self.e().abc(Op::BUILD_LIST, value, block, Count(count));
        self.bind_array(elems, value, decl, *span);
        self.bind(done);
        self.regs().release_to(block);
        self.e().set_location(location);
        true
    }

    fn bind_array(
        &mut self,
        elems: &'a [Option<ArrayPatElem>],
        value: Reg,
        decl: bool,
        span: Span,
    ) {
        let location = self.set_loc(span);
        let mark = self.regs().top();
        let iterator = self.alloc();
        let fast = self.direct_pattern(elems, decl);
        let item = self.alloc();
        let index_reg = self.alloc();
        let fixed = elems.len() - usize::from(matches!(elems.last(), Some(Some(ArrayPatElem::Rest(_)))));
        self.load_int(index_reg, if fast { fixed as i64 } else { -1 });
        self.control(JsControlOp::BindStart, &[value, index_reg], iterator);
        let fast_done = fast.then(|| {
            let generic = self.label();
            let done = self.label();
            // BindStart returns the source itself only after proving that indexed reads
            // are equivalent (dense and long enough, with the builtin iterator).
            self.e().abcx(
                Op::JS_BR_CMP, iterator, value, Flags(compiler::opflags::JS_BR_CMP_SEQ << 1), generic,
            );
            for (index, elem) in elems.iter().enumerate() {
                let Some(elem) = elem else { continue };
                self.load_int(index_reg, index as i64);
                let pat = match elem {
                    ArrayPatElem::Elem { pat, .. } => {
                        self.get_elem(item, iterator, index_reg);
                        pat
                    }
                    ArrayPatElem::Rest(pat) => {
                        self.control(JsControlOp::BindRest, &[iterator, index_reg], item);
                        *pat
                    }
                };
                self.bind_pattern(pat, item, decl);
            }
            self.jump(done);
            self.bind(generic);
            done
        });
        // Simple identifier stores cannot call user code. Otherwise close on an abrupt
        // default, assignment, nested binding or reference evaluation.
        let unwind = (!fast).then(|| {
            let exception = self.alloc();
            let handler = self.label();
            (exception, handler, self.e().push_handler(handler, exception))
        });
        let mut has_rest = false;
        for (index, elem) in elems.iter().enumerate() {
            let (pat, default, op) = match elem {
                Some(ArrayPatElem::Elem { pat, default }) => (Some(pat), default.as_ref(), JsControlOp::BindNext),
                Some(ArrayPatElem::Rest(pat)) => {
                    has_rest = true;
                    (Some(*pat), None, JsControlOp::BindRest)
                }
                None => (None, None, JsControlOp::BindSkip),
            };
            let element_mark = self.regs().top();
            // Destructuring assignment evaluates a member reference before the iterator
            // step. Keep it live across both the step and the default expression.
            let member = if let Some(Pattern::Member(member, _)) = pat
                && let Expr::Member { object, prop, span, .. } = &**member
            {
                let (object, key) = self.member_target(object, prop, *span);
                let object = self.keep_binding_ref(object);
                // Keep the raw key: only PutValue coerces it, after next/default.
                let key = match key {
                    Key::Reg(key) => Key::Reg(self.keep_binding_ref(key)),
                    name => name,
                };
                Some((object, key))
            } else {
                None
            };
            self.load_int(index_reg, index as i64);
            self.control(op, &[iterator, index_reg], item);
            if let Some(pat) = pat {
                self.apply_default(item, default, pat);
                if let Some((object, key)) = &member {
                    self.set_member(item, object.reg, key);
                } else {
                    self.bind_pattern(pat, item, decl);
                }
            }
            self.regs().release_to(element_mark);
        }
        let unwind = unwind.map(|(exception, handler, region)| {
            self.e().pop_handler(region);
            (exception, handler)
        });
        if !has_rest {
            self.control(JsControlOp::BindClose, &[iterator], item);
        }
        if let Some((exception, handler)) = unwind {
            let done = self.label();
            self.e().jump_hidden(done);
            self.bind(handler);
            self.control(JsControlOp::BindAbort, &[iterator], item);
            self.e().ad(Op::RERAISE, exception, Flags(0));
            self.bind(done);
        }
        if let Some(done) = fast_done {
            self.bind(done);
        }
        self.regs().release_to(mark);
        self.e().set_location(location);
    }

    fn keep_binding_ref(&mut self, value: Val) -> Val {
        if value.temp {
            return value;
        }
        let copy = self.alloc();
        self.e().ad(Op::MOVE, copy, value.reg);
        Val::temp(copy)
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn bind_object(
        &mut self,
        props: &'a [crate::ast::ObjectPatProp],
        rest: Option<&'a Pattern<'a>>,
        value: Reg,
        decl: bool,
        span: Span,
    ) {
        let location = self.set_loc(span);
        let computed = props
            .iter()
            .any(|prop| matches!(prop.key, PropKey::Computed(_)));
        // With a rest pattern and computed keys, the excluded keys are collected at run time.
        let excluded = (rest.is_some() && computed).then(|| {
            let list = self.alloc();
            self.e().abc(Op::BUILD_LIST, list, list, Count(0));
            list
        });
        for prop in props {
            let item = self.alloc();
            match &prop.key {
                PropKey::Computed(key) => {
                    let key = self.expr(key);
                    self.get_elem(item, value, key.reg);
                    if let Some(excluded) = excluded {
                        self.e().ad(Op::LIST_APPEND, excluded, key.reg);
                    }
                    self.free(key);
                }
                key => {
                    let name = static_key(key).unwrap_or_default();
                    self.get_prop(item, value, &name);
                    if let Some(excluded) = excluded {
                        let key = self.alloc();
                        self.load_str(key, &name);
                        self.e().ad(Op::LIST_APPEND, excluded, key);
                        self.free_reg(key);
                    }
                }
            }
            self.apply_default(item, prop.default.as_ref(), &prop.value);
            self.bind_pattern(&prop.value, item, decl);
            self.free_reg(item);
        }
        if let Some(rest) = rest {
            let args = self.regs().reserve(2);
            self.e().ad(Op::MOVE, args, value);
            if let Some(list) = excluded {
                let tuple = self.alloc();
                self.e().ad(
                    Op::LOAD_COMMON_CONST,
                    tuple,
                    Flags(CommonConst::Tuple as u32),
                );
                self.call_with(Callee::Reg(tuple), &[list], args.offset(1));
                self.free_reg(tuple);
            } else {
                let keys: Box<[compiler::ConstIdx]> = props
                    .iter()
                    .filter_map(|prop| static_key(&prop.key))
                    .map(|name| self.str_const(&name))
                    .collect();
                self.load_const(args.offset(1), Constant::Tuple(keys));
            }
            let result = self.alloc();
            self.call_with(
                Callee::Intrinsic(Intrinsic::JsObjectRest),
                &[args, args.offset(1)],
                result,
            );
            self.bind_pattern(rest, result, decl);
            self.free_reg(result);
            self.regs().release_to(args);
        }
        if let Some(excluded) = excluded {
            self.free_reg(excluded);
        }
        self.e().set_location(location);
    }

    // ── literals ───────────────────────────────────────────────────────────────

    /// Build the dense prefix in one register window. Elisions advance the length
    /// without creating a property; spreads use the JS iterator, not Python's list slots.
    fn build_list(&mut self, mut items: impl ExactSizeIterator<Item = Item<'a>> + Clone, dst: Reg) {
        let leading = items
            .clone()
            .take_while(|item| !matches!(item, Item::Spread(_) | Item::Hole))
            .count();
        // Do not publish a partially built literal into a user binding while a later
        // element, spread iterator or getter can still observe that binding.
        let result = dst;
        let dst = if leading < items.len() && !self.regs().is_temp(dst) { self.alloc() } else { dst };
        if leading == 0 {
            self.e().abc(Op::BUILD_LIST, dst, dst, Count(0));
        } else {
            let block = self.regs().reserve(leading as u32);
            for (index, item) in items.by_ref().take(leading).enumerate() {
                self.item_to(item, block.offset(index as u32));
            }
            self.e()
                .abc(Op::BUILD_LIST, dst, block, Count(leading as u32));
            self.regs().release_to(block);
        }
        let mut remaining = items.peekable();
        while let Some(item) = remaining.next() {
            match item {
                Item::Hole => {
                    let mut count = 1;
                    while remaining.next_if(|item| matches!(item, Item::Hole)).is_some() {
                        count += 1;
                    }
                    let n = self.alloc();
                    self.load_int(n, count);
                    self.control(JsControlOp::ArrayElide, &[dst, n], dst);
                    self.free_reg(n);
                }
                Item::Spread(expr) => self.spread_list(dst, expr),
                other => {
                    let value = self.alloc();
                    self.item_to(other, value);
                    self.e().ad(Op::LIST_APPEND, dst, value);
                    self.free_reg(value);
                }
            }
        }
        if dst != result {
            self.e().ad(Op::MOVE, result, dst);
            self.free_reg(dst);
        }
    }

    fn spread_list(&mut self, target: Reg, expr: &'a Expr<'a>) {
        const fn short<'a>(expr: &'a Expr<'a>) -> Option<&'a [ArrayElem<'a>]> {
            match expr {
                Expr::Array(items, _) if matches!(*items, [] | [ArrayElem::Expr(_)]) => Some(items),
                _ => None,
            }
        }
        if let Expr::Conditional { test, consequent, alternate, .. } = expr
            && let (Some(yes), Some(no)) = (short(consequent), short(alternate))
        {
            let otherwise = self.label();
            let done = self.label();
            self.branch(test, false, otherwise);
            self.spread_short_list(target, yes);
            self.jump(done);
            self.bind(otherwise);
            self.spread_short_list(target, no);
            self.bind(done);
        } else if let Some(items) = short(expr) {
            self.spread_short_list(target, items);
        } else {
            let value = self.expr(expr);
            self.control(JsControlOp::ArraySpread, &[target, value.reg], target);
            self.free(value);
        }
    }

    /// The element initializer can replace Array.prototype[Symbol.iterator],
    /// so check *after* evaluating it. A custom iterator sees the ordinary fresh
    /// array, even for `...[]`. The builtin sees no holes and cannot observe it.
    fn spread_short_list(&mut self, target: Reg, items: &'a [ArrayElem<'a>]) {
        let value = match items {
            [] => None,
            [ArrayElem::Expr(expr)] => Some(self.expr(expr)),
            _ => unreachable!("empty or singleton dense literal"),
        };
        let generic = self.label();
        let done = self.label();
        let scratch = self.alloc();
        self.control(JsControlOp::ArrayIntact, &[target], scratch);
        self.e().ad(Op::BR_FALSE, scratch, generic);
        if let Some(item) = &value {
            self.e().ad(Op::LIST_APPEND, target, item.reg);
        }
        self.jump(done);
        self.bind(generic);
        self.e().abc(Op::BUILD_LIST, scratch, value.as_ref().map_or(scratch, |item| item.reg), Count(items.len() as u32));
        self.control(JsControlOp::ArraySpread, &[target, scratch], target);
        self.bind(done);
        self.free_reg(scratch);
        if let Some(item) = value { self.free(item); }
    }

    pub(crate) fn item_to(&mut self, item: Item<'a>, dst: Reg) {
        match item {
            Item::Expr(expr) => self.expr_to(expr, dst),
            Item::Hole => unreachable!("elisions are not values"),
            Item::Reg(reg) => {
                self.e().ad(Op::MOVE, dst, reg);
            }
            Item::Spread(_) => unreachable!("spreads are not single items"),
        }
    }

    /// Plan a value window for the longest prefix of statically named members. A nested
    /// literal used solely as a spread source needs no intermediate allocation when all of
    /// its properties are data.
    ///
    /// A named `get`/`set` member takes a slot of the shape at its key's first position, as
    /// its definition would, and its function is installed after the allocation. A key that
    /// is both an accessor and a data property ends the prefix: the later definition
    /// replaces the earlier one's kind, which only the ordered definitions express.
    fn static_object_prefix(&mut self, props: &'a [ObjectProp<'a>], out: &mut StaticObject<'a>) -> usize {
        for (index, prop) in props.iter().enumerate() {
            let (key, accessor) = match prop {
                ObjectProp::KeyValue { key, .. } if prop.proto_setter_span().is_none() => (key, false),
                ObjectProp::Method { key, kind, .. } => (key, !matches!(kind, MethodKind::Method)),
                ObjectProp::Spread(Expr::Object(props, _), _) => {
                    let mut source = StaticObject::default();
                    // A spread reads its source's accessors; only data copies by slot.
                    if self.static_object_prefix(props, &mut source) != props.len()
                        || source.accessor.contains(&true)
                        || source.keys.iter().any(|(name, _)| out.slots.get(name).is_some_and(|&slot| out.accessor[slot]))
                    {
                        return index;
                    }
                    out.spread(source);
                    continue;
                }
                _ => return index,
            };
            let name = match key {
                PropKey::Ident(name) | PropKey::Str(name) => Cow::Borrowed(&**name),
                PropKey::Num(value) => Cow::Owned(number_key(*value)),
                PropKey::Private(_) | PropKey::Computed(_) => return index,
            };
            let id = (self.str_const(&name), object_index(&name));
            match out.slots.get(&id.0) {
                Some(&slot) if out.accessor[slot] != accessor => return index,
                Some(_) => {}
                // An integer index is ordered by the runtime's own definition, and one
                // call defines a bounded number of accessors.
                None if accessor
                    && (id.1 != u32::MAX
                        || out.accessor.iter().filter(|&&accessor| accessor).count() == MAX_STATIC_ACCESSORS) =>
                {
                    return index;
                }
                None => {}
            }
            let slot = out.slot(id);
            out.accessor[slot] = accessor;
            out.values.push((prop, slot));
        }
        props.len()
    }

    fn static_object_to(&mut self, plan: StaticObject<'a>, dst: Reg) {
        let count = plan.keys.len() as u32;
        // Accessor keys in slot order. The value of such a slot is the getter itself, or
        // a `(getter, setter)` pair when the literal has a setter for the key, whose
        // halves are staged past the shape's value window until all members ran.
        let accessors: Vec<usize> = (0..plan.keys.len()).filter(|&slot| plan.accessor[slot]).collect();
        let paired: Vec<usize> = accessors.iter().copied().filter(|&slot| {
            plan.values.iter().any(|&(prop, other)| {
                other == slot && matches!(prop, ObjectProp::Method { kind: MethodKind::Set, .. })
            })
        }).collect();
        let slots: Box<[ConstIdx]> = accessors.iter()
            .map(|&slot| self.e().constant(Constant::Int(Int::Small(slot as i64))))
            .collect();
        let shape = self.e().constant(Constant::DictShape(
            plan.keys.into_iter().map(|(name, _)| name).collect(),
        ));
        let pairs = 2 * paired.len() as u32;
        let base = if count == 0 { dst } else { self.regs().reserve(count + pairs) };
        // Functions evaluate in source order like every other member.
        let mut seen = vec![false; paired.len()];
        for &(prop, slot) in &plan.values {
            match prop {
                ObjectProp::KeyValue { key, value, .. } => {
                    self.expr_named(value, base.offset(slot as u32), prop_name(key));
                }
                ObjectProp::Method { key, kind: MethodKind::Method, .. } => {
                    let name = static_key(key).unwrap_or_default();
                    self.object_method_to(prop, &name, base.offset(slot as u32));
                }
                ObjectProp::Method { key, kind, .. } => {
                    let name = static_key(key).unwrap_or_default();
                    let setter = matches!(kind, MethodKind::Set);
                    let name = format!("{} {name}", if setter { "set" } else { "get" });
                    let Some(index) = paired.iter().position(|&other| other == slot) else {
                        self.object_method_to(prop, &name, base.offset(slot as u32));
                        continue;
                    };
                    let pair = base.offset(count + 2 * index as u32);
                    if !core::mem::replace(&mut seen[index], true) {
                        self.load_undefined(pair.offset(u32::from(!setter)));
                    }
                    self.object_method_to(prop, &name, pair.offset(u32::from(setter)));
                }
                ObjectProp::Spread(..) => unreachable!("only named members are staged in a shape"),
            }
        }
        for (index, &slot) in paired.iter().enumerate() {
            let pair = base.offset(count + 2 * index as u32);
            self.e().abc(Op::BUILD_TUPLE, base.offset(slot as u32), pair, Count(2));
        }
        self.e().abcx(Op::BUILD_DICT_SHAPE, dst, base, Count(count), shape);
        if !accessors.is_empty() {
            let spec = self.alloc();
            self.load_const(spec, Constant::Tuple(slots));
            self.call_with(Callee::Intrinsic(Intrinsic::JsObjectAccessors), &[dst, spec], dst);
            self.free_reg(spec);
        }
        if count != 0 {
            self.regs().release_to(base);
        }
    }

    fn object_to(&mut self, props: &'a [ObjectProp<'a>], dst: Reg) {
        let mut plan = StaticObject::default();
        let leading = self.static_object_prefix(props, &mut plan);
        if leading == props.len() {
            self.static_object_to(plan, dst);
            return;
        }

        // A property initializer can still read the old value of `dst` or throw.
        let object = self.alloc();
        self.static_object_to(plan, object);
        for prop in &props[leading..] {
            match prop {
                ObjectProp::KeyValue { value, .. } if prop.proto_setter_span().is_some() => {
                    let proto = self.expr(value);
                    self.call_with(Callee::Intrinsic(Intrinsic::JsObjectWithProto), &[object, proto.reg], object);
                    self.free(proto);
                }
                ObjectProp::Spread(expr, _) if let Some((test, yes, no)) = Self::conditional_spread(expr) =>
                {
                    // Both sources are unpublished literals. Copy only the chosen arm's
                    // data properties; even an empty arm must still evaluate the test.
                    let end = self.label();
                    if yes.is_empty() {
                        self.branch(test, true, end);
                    } else {
                        let otherwise = if no.is_empty() { end } else { self.label() };
                        self.branch(test, false, otherwise);
                        self.spread_data(object, yes);
                        if !no.is_empty() {
                            self.jump(end);
                            self.bind(otherwise);
                        }
                    }
                    self.spread_data(object, no);
                    self.bind(end);
                }
                ObjectProp::Spread(expr, _) => {
                    let source = self.expr(expr);
                    self.call_with(Callee::Intrinsic(Intrinsic::JsObjectSpread), &[object, source.reg], object);
                    self.free(source);
                }
                ObjectProp::KeyValue { key, .. } | ObjectProp::Method { key, .. } => {
                    self.object_property(object, key, prop);
                }
            }
        }
        self.e().ad(Op::MOVE, dst, object);
        self.free_reg(object);
    }

    /// Every falsey JS primitive (including the empty string) spreads no keys.
    fn conditional_spread(expr: &'a Expr<'a>) -> Option<(&'a Expr<'a>, &'a [ObjectProp<'a>], &'a [ObjectProp<'a>])> {
        match expr {
            Expr::Conditional { test, consequent, alternate, .. } => {
                Some((test, Self::simple_spread(consequent)?, Self::simple_spread(alternate)?))
            }
            Expr::Logical { op: LogicalOp::And, left, right, .. } => {
                Some((left, Self::simple_spread(right)?, &[]))
            }
            _ => None,
        }
    }

    /// Plain named data properties copy in evaluation order: no getters, prototype
    /// setter, computed keys, or integer indices that `OwnPropertyKeys` could reorder.
    fn simple_spread(expr: &'a Expr<'a>) -> Option<&'a [ObjectProp<'a>]> {
        let Expr::Object(props, _) = expr else { return None };
        props.iter().all(|prop| matches!(prop,
            ObjectProp::KeyValue { key: PropKey::Ident(name) | PropKey::Str(name), .. }
            if prop.proto_setter_span().is_none() && object_index(name) == u32::MAX
        )).then_some(props)
    }

    fn spread_data(&mut self, object: Reg, props: &'a [ObjectProp<'a>]) {
        for prop in props {
            let ObjectProp::KeyValue { key, .. } = prop else { unreachable!() };
            self.object_property(object, key, prop);
        }
    }

    fn object_method_to(&mut self, prop: &'a ObjectProp<'a>, name: &str, dst: Reg) {
        let ObjectProp::Method { key, kind, params, body, span, .. } = prop else {
            unreachable!("object method has a function body");
        };
        let func = self.t.func_of.at(span.start);
        self.make_function(func, name, Body::Function { head: FunctionHead::Method(key, *kind), params, body }, dst, *span);
    }

    /// Evaluates the computed key (including conversion) before evaluating the property value.
    fn object_property(&mut self, object: Reg, key: &'a PropKey<'a>, prop: &'a ObjectProp<'a>) {
        let name = static_key(key);
        let computed = if let PropKey::Computed(expr) = key {
            let key = self.alloc();
            self.expr_to(expr, key);
            self.e().abcx(Op::JS_BINOP, key, object, key, Flags(JS_OP_PREPARE_KEY));
            Some(key)
        } else {
            None
        };
        let value = self.alloc();
        // JsObjectDefine uses 0/1/2 for data/get/set; bit 2 requests a computed name, bit 3
        // marks a class field (`init_field`).
        let kind = match prop {
            ObjectProp::KeyValue { value: expr, .. } => {
                self.expr_named(expr, value, prop_name(key));
                if computed.is_some() && (matches!(expr, Expr::Arrow { .. })
                    || matches!(expr, Expr::FuncExpr(func) if func.name.is_none())
                    || matches!(expr, Expr::ClassExpr(class) if class.name.is_none()))
                {
                    4
                } else {
                    0
                }
            }
            ObjectProp::Method { kind, .. } => {
                let name = name.as_deref().unwrap_or_default();
                let kind = match kind {
                    MethodKind::Method => {
                        self.object_method_to(prop, name, value);
                        0
                    }
                    MethodKind::Get => {
                        self.object_method_to(prop, &format!("get {name}"), value);
                        1
                    }
                    MethodKind::Set => {
                        self.object_method_to(prop, &format!("set {name}"), value);
                        2
                    }
                };
                kind | if computed.is_some() { 4 } else { 0 }
            }
            ObjectProp::Spread(_, _) => unreachable!("object property has a key"),
        };
        // An object literal property is `CreateDataPropertyOrThrow`: the own data property is
        // defined without consulting the prototype chain, so an inherited setter (Annex B's
        // `Object.prototype.__proto__`, or one a script installed) never runs. The plain
        // prefix went through `static_object_to`; every property reaching here (a computed
        // key, one after a spread or a `__proto__` setter, a method or an accessor) is
        // defined the same way.
        let args = self.regs().reserve(2);
        let key = if let Some(key) = computed {
            key
        } else {
            self.load_str(args, name.as_deref().unwrap_or_default());
            args
        };
        self.load_int(args.offset(1), kind);
        self.call_with(
            Callee::Intrinsic(Intrinsic::JsObjectDefine),
            &[object, key, value, args.offset(1)],
            object,
        );
        self.regs().release_to(args);
        self.free_reg(value);
        if let Some(key) = computed {
            self.free_reg(key);
        }
    }

    fn template_to(&mut self, quasis: &'a [TemplateChunk<'a>], exprs: &'a [Expr<'a>], dst: Reg) {
        enum Part<'p> {
            Text(crate::token::Literal<'p>),
            Value(&'p Expr<'p>),
        }
        let mut parts = Vec::with_capacity(quasis.len() + exprs.len());
        for (index, chunk) in quasis.iter().enumerate() {
            if let Some(cooked) = &chunk.cooked
                && !cooked.is_empty()
            {
                parts.push(Part::Text(*cooked));
            }
            if let Some(expr) = exprs.get(index) {
                parts.push(Part::Value(expr));
            }
        }
        match parts.as_slice() {
            [] => self.load_str(dst, ""),
            [Part::Text(text)] => self.load_const(dst, Constant::Str(text.to_py_string())),
            [Part::Value(expr)] if always_string(expr) => self.expr_to(expr, dst),
            [Part::Value(expr)] => {
                let value = self.expr(expr);
                self.e()
                    .abc(Op::JS_UNARY, dst, value.reg, Flags(JS_UNARY_TOSTRING));
                self.free(value);
            }
            _ => {
                let block = self.regs().reserve(parts.len() as u32);
                for (index, part) in parts.iter().enumerate() {
                    let slot = block.offset(index as u32);
                    match part {
                        Part::Text(text) => self.load_const(slot, Constant::Str(text.to_py_string())),
                        Part::Value(expr) if always_string(expr) => self.expr_to(expr, slot),
                        Part::Value(expr) => {
                            let value = self.expr(expr);
                            self.e()
                                .abc(Op::JS_UNARY, slot, value.reg, Flags(JS_UNARY_TOSTRING));
                            self.free(value);
                        }
                    }
                }
                self.e()
                    .abc(Op::BUILD_STR, dst, block, Count(parts.len() as u32));
                self.regs().release_to(block);
            }
        }
    }

    fn tagged_template_to(
        &mut self,
        tag: &'a Expr<'a>,
        quasis: &'a [TemplateChunk<'a>],
        exprs: &'a [Expr<'a>],
        dst: Reg,
        span: Span,
    ) {
        let location = self.set_loc(span);
        // The site's template object: made once (frozen, with its frozen `raw`) and cached
        // in the site's module-scope binding.
        let site = self.t.templates.at(span.end);
        let strings = self.alloc();
        self.load_binding_to(site, strings);
        let ready = self.label();
        self.branch_undefined(strings, false, ready);
        let cooked: Box<[_]> = quasis
            .iter()
            .map(|chunk| {
                let cooked = chunk
                    .cooked
                    .map_or(Constant::Undefined, |text| Constant::Str(text.to_py_string()));
                self.e().constant(cooked)
            })
            .collect();
        let raw: Box<[_]> = quasis
            .iter()
            .map(|chunk| self.str_const(chunk.raw))
            .collect();
        let tuples = self.regs().reserve(2);
        self.load_const(tuples, Constant::Tuple(cooked));
        self.load_const(tuples.offset(1), Constant::Tuple(raw));
        self.control(JsControlOp::TemplateObject, &[tuples, tuples.offset(1)], strings);
        self.regs().release_to(tuples);
        self.store_binding(site, strings);
        self.bind(ready);
        self.call_values(tag, strings, exprs, dst);
        self.free_reg(strings);
        self.e().set_location(location);
    }

    // ── calls ──────────────────────────────────────────────────────────────────

    /// Stages `args` (no spreads) into `window`.
    fn stage_args(&mut self, window: &mut CallWindow, args: &'a [CallArg<'a>]) {
        for arg in args {
            let slot = self.regs().call_arg(window);
            match arg {
                CallArg::Expr(expr) | CallArg::Spread(expr) => self.expr_to(expr, slot),
            }
        }
    }

    pub(crate) fn items_of(lead: &[Item<'a>], args: &'a [CallArg<'a>]) -> Vec<Item<'a>> {
        let mut items = Vec::with_capacity(lead.len() + args.len());
        items.extend_from_slice(lead);
        items.extend(args.iter().map(|arg| match arg {
            CallArg::Expr(expr) => Item::Expr(expr),
            CallArg::Spread(expr) => Item::Spread(expr),
        }));
        items
    }

    /// Finishes a non-method call whose callee is staged: `CALL`, or `CALL_EX` over a list
    /// when an argument is spread.
    pub(crate) fn finish_plain_call(&mut self, mut window: CallWindow, items: &[Item<'a>], dst: Reg) {
        let spread = items.iter().any(|item| matches!(item, Item::Spread(_)));
        let site = self.e().call_site(None);
        if spread {
            let list = self.regs().call_arg(&mut window);
            self.build_list(items.iter().copied(), list);
            let keywords = self.regs().call_arg(&mut window);
            self.e().ad(Op::LOAD_NONE, keywords, ());
            let base = window.base();
            self.e().abcx(Op::CALL_EX, dst, base, base, site);
        } else {
            for item in items {
                let slot = self.regs().call_arg(&mut window);
                self.item_to(*item, slot);
            }
            let base = window.base();
            self.e()
                .abcx(Op::CALL, dst, base, Count(items.len() as u32), site);
        }
        self.regs().close_call(window);
    }

    /// The common call path stages the AST arguments themselves. A spread pack
    /// needs the synthetic leading items and arguments together as one list.
    fn finish_args(&mut self, mut window: CallWindow, lead: &[Item<'a>], args: &'a [CallArg<'a>],
                   spread: bool, dst: Reg) {
        if spread {
            self.finish_plain_call(window, &Self::items_of(lead, args), dst);
            return;
        }
        let site = self.e().call_site(None);
        for &item in lead {
            let slot = self.regs().call_arg(&mut window);
            self.item_to(item, slot);
        }
        self.stage_args(&mut window, args);
        self.e().abcx(Op::CALL, dst, window.base(), Count((lead.len() + args.len()) as u32), site);
        self.regs().close_call(window);
    }

    /// A call of `callee` with `args`; `lead` is an extra first argument (a tagged
    /// template's strings).
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn call_to(
        &mut self,
        callee: &'a Expr<'a>,
        args: &'a [CallArg<'a>],
        optional: bool,
        dst: Reg,
        lead: Option<Reg>,
    ) {
        let spread = args.iter().any(|arg| matches!(arg, CallArg::Spread(_)));
        let lead_item = lead.map(Item::Reg);
        let lead_items = lead_item.as_slice();
        match callee {
            Expr::Super(span) => self.super_call(args, dst, *span),
            Expr::Member {
                object, prop, span, ..
            } if matches!(**object, Expr::Super(_)) => {
                self.super_method_call(prop, &Self::items_of(lead_items, args), dst, *span);
            }
            Expr::Member {
                object,
                prop: MemberProp::Ident(name),
                optional: member_optional,
                ..
            } if !spread => {
                self.method_call(object, name, *member_optional, optional, lead_items, args, dst);
            }
            Expr::Member {
                object,
                prop,
                optional: member_optional,
                span,
            } => {
                let items = Self::items_of(lead_items, args);
                let member = (&**object, prop, *span);
                self.call_reference(member, *member_optional, false, optional, &items, dst);
            }
            // `(a?.b)(…)`: the parenthesized chain still yields a reference, so the call
            // keeps `a` as its receiver (and calls `undefined` when the chain short-circuits).
            Expr::OptionalChain(inner, _)
                if matches!(&**inner, Expr::Member { object, .. } if !matches!(**object, Expr::Super(_))) =>
            {
                let Expr::Member {
                    object,
                    prop,
                    optional: member_optional,
                    span,
                } = &**inner
                else {
                    unreachable!("guarded above")
                };
                let items = Self::items_of(lead_items, args);
                let member = (&**object, prop, *span);
                self.call_reference(member, *member_optional, true, optional, &items, dst);
            }
            _ if lead.is_none() && !optional && self.is_direct_eval(callee) => {
                self.direct_eval_call(callee, args, dst);
            }
            _ => {
                let window = self.regs().open_call();
                let callee_slot = window.callee();
                self.expr_to(callee, callee_slot);
                if optional {
                    self.optional_check(callee_slot);
                }
                self.finish_args(window, lead_items, args, spread, dst);
            }
        }
    }

    /// A call of the member `(object, prop, span)` with `object` as `this`, for a computed
    /// or private key, a spread argument or a parenthesized optional chain (`chained`):
    /// the reference supplies `this` independently of any properties of its function.
    fn call_reference(
        &mut self,
        (object, prop, span): (&'a Expr<'a>, &'a MemberProp<'a>, Span),
        member_optional: bool,
        chained: bool,
        optional: bool,
        items: &[Item<'a>],
        dst: Reg,
    ) {
        let mut window = self.regs().open_call();
        let function = self.regs().call_arg(&mut window);
        let receiver = self.regs().call_arg(&mut window);
        let chain = chained.then(|| {
            let short = self.label();
            self.u().chains.push(short);
            short
        });
        self.expr_to(object, receiver);
        if member_optional {
            self.optional_check(receiver);
        }
        let key = self.key_of(prop, span);
        self.get_member(function, receiver, &key);
        self.free_key(key);
        if let Some(short) = chain {
            self.u().chains.pop();
            let end = self.label();
            self.jump(end);
            self.bind(short);
            self.load_undefined(function);
            self.bind(end);
        }
        if optional {
            self.optional_check(function);
        }
        self.finish_this_call(window, items, dst);
    }

    /// The first two slots contain the resolved function and receiver. With a
    /// spread, pass its expanded list as a third argument, not a `CALL_EX` pack.
    /// Neither form reads the function's public `call` or `apply`.
    pub(crate) fn finish_this_call(&mut self, mut window: CallWindow, items: &[Item<'a>], dst: Reg) {
        let intrinsic = if items.iter().any(|item| matches!(item, Item::Spread(_))) {
            let arguments = self.regs().call_arg(&mut window);
            self.build_list(items.iter().copied(), arguments);
            Intrinsic::JsReferenceApply
        } else {
            for &item in items {
                let slot = self.regs().call_arg(&mut window);
                self.item_to(item, slot);
            }
            Intrinsic::JsReferenceCall
        };
        self.load_const(window.callee(), Constant::Intrinsic(intrinsic));
        let site = self.e().call_site(None);
        self.e().abcx(Op::CALL, dst, window.base(), Count(window.args()), site);
        self.regs().close_call(window);
    }

    /// `object.name(args)` through `JS_LOAD_METHOD` and `CALL_METHOD`.
    fn method_call(
        &mut self,
        object: &'a Expr<'a>,
        name: &str,
        member_optional: bool,
        optional: bool,
        lead: &[Item<'a>],
        args: &'a [CallArg<'a>],
        dst: Reg,
    ) {
        let mut window = self.regs().open_call();
        let callee = self.stage_method(&mut window, object, name, member_optional);
        if optional {
            self.optional_check(callee);
        }
        for item in lead {
            let slot = self.regs().call_arg(&mut window);
            self.item_to(*item, slot);
        }
        self.stage_args(&mut window, args);
        let site = self.e().call_site(None);
        let base = window.base();
        let count = lead.len() as u32 + args.len() as u32;
        self.e()
            .abcx(Op::CALL_METHOD, dst, base, Count(count), site);
        self.regs().close_call(window);
    }

    /// `JS_LOAD_METHOD` writes the method receiver into the call window itself. No staging
    /// copy is needed if the object is already in a proven-bound register.
    fn stage_method(
        &mut self,
        window: &mut CallWindow,
        object: &'a Expr<'a>,
        name: &str,
        optional: bool,
    ) -> Reg {
        let slot = self.regs().call_arg(window);
        let receiver = if let Some(receiver) = self.bound_expr_slot(object) {
            receiver
        } else {
            self.expr_to(object, slot);
            slot
        };
        if optional {
            self.optional_check(receiver);
        }
        let site = self.e().attr_site(name);
        let callee = window.callee();
        self.e().abc(Op::JS_LOAD_METHOD, callee, receiver, site);
        window.set_method();
        callee
    }

    /// A tagged template call: `tag(strings, ...exprs)`, as a method call for a member tag.
    fn call_values(&mut self, tag: &'a Expr<'a>, strings: Reg, exprs: &'a [Expr<'a>], dst: Reg) {
        let args: Vec<Item<'a>> = std::iter::once(Item::Reg(strings))
            .chain(exprs.iter().map(Item::Expr))
            .collect();
        match tag {
            Expr::Member {
                object,
                prop: MemberProp::Ident(name),
                ..
            } if !matches!(**object, Expr::Super(_)) => {
                let mut window = self.regs().open_call();
                self.stage_method(&mut window, object, name, false);
                for item in &args {
                    let slot = self.regs().call_arg(&mut window);
                    self.item_to(*item, slot);
                }
                let site = self.e().call_site(None);
                let base = window.base();
                self.e()
                    .abcx(Op::CALL_METHOD, dst, base, Count(args.len() as u32), site);
                self.regs().close_call(window);
            }
            Expr::Member {
                object, prop, span, ..
            } if !matches!(**object, Expr::Super(_)) => {
                self.call_reference((&**object, prop, *span), false, false, false, &args, dst);
            }
            Expr::OptionalChain(inner, _)
                if matches!(&**inner, Expr::Member { object, .. } if !matches!(**object, Expr::Super(_))) =>
            {
                let Expr::Member {
                    object,
                    prop,
                    optional,
                    span,
                } = &**inner
                else {
                    unreachable!("guarded above")
                };
                self.call_reference((&**object, prop, *span), *optional, true, false, &args, dst);
            }
            _ => {
                let window = self.regs().open_call();
                let callee = window.callee();
                self.expr_to(tag, callee);
                self.finish_plain_call(window, &args, dst);
            }
        }
    }

    /// `new callee(args)`: `JsNew(callee, ...args)`.
    fn new_to(&mut self, callee: &'a Expr<'a>, args: &'a [CallArg<'a>], dst: Reg) {
        let window = self.regs().open_call();
        let slot = window.callee();
        self.load_const(slot, Constant::Intrinsic(Intrinsic::JsNew));
        let spread = args.iter().any(|arg| matches!(arg, CallArg::Spread(_)));
        self.finish_args(window, &[Item::Expr(callee)], args, spread, dst);
    }

    // ── functions ──────────────────────────────────────────────────────────────

    /// Compiles scope `func`, whose source is `span`, and creates the function object in
    /// `dst` with its closure.
    pub(crate) fn make_function(
        &mut self,
        func: FuncId,
        name: &str,
        body: Body<'a>,
        dst: Reg,
        span: Span,
    ) {
        let t = self.t;
        // The function shares this unit's environment when this unit is the parent the
        // analysis laid it out for (a field initializer's closure can be made elsewhere).
        let creator = self.func();
        let env = (t.funcs[func].shares_env && t.funcs[func].parent == Some(creator))
            .then(|| t.funcs[creator].env)
            .flatten();
        let shared = env.map(|_| creator);
        let code = match self.try_make_lazy(func, name, body, span, shared) {
            Some(stub) => stub,
            None => self.compile_unit_in(func, name, body, span, shared),
        };
        if let Some(env) = env {
            self.make_shared_function(func, code, dst, env);
            return;
        }
        let base = self.regs().top();
        let mut cells = 0;
        for &binding in &t.funcs[func].free {
            let slot = self.alloc();
            if t.bindings[binding].by_value {
                // The closure holds the value: the owner's slot or this unit's own entry.
                self.load_binding_storage_to(binding, slot);
            } else if let Some(cell) = self.cell_of(binding) {
                self.e().ad(Op::CELL_REF, slot, cell);
            } else {
                let name = &t.bindings[binding].name;
                self.fail(
                    format!("internal error: no cell for `{name}`"),
                    Span::default(),
                );
            }
            cells += 1;
        }
        let code = self.e().code(code);
        let spec = self.e().constant(Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: base.index(),
            cells,
            env: None,
        }));
        self.e().abc(Op::MAKE_FUNCTION, dst, code, spec);
        self.regs().release_to(base);
    }

    /// `MAKE_FUNCTION` of `code`, the unit of scope `func`, whose closure is this unit's
    /// shared environment in the slot of `env`: stages the entries `func` reads that
    /// straight-line code has not stored since, and names their indices in the spec.
    fn make_shared_function(&mut self, func: FuncId, code: CodeUnit, dst: Reg, env: BindingId) {
        let t = self.t;
        let creator = self.func();
        let mark = self.unit().env_mark;
        if !self.e().straight_since(mark) {
            self.u().env_stored.clear();
        }
        let base = self.regs().top();
        let mut targets = Vec::new();
        for &binding in &t.funcs[func].free {
            let index = t.env_index[&(creator, binding)];
            if self.unit().env_stored.contains(&index) {
                continue;
            }
            let slot = self.alloc();
            if t.bindings[binding].by_value {
                self.load_binding_storage_to(binding, slot);
            } else if let Some(cell) = self.cell_of(binding) {
                self.e().ad(Op::CELL_REF, slot, cell);
            } else {
                let name = &t.bindings[binding].name;
                self.fail(
                    format!("internal error: no cell for `{name}`"),
                    Span::default(),
                );
            }
            targets.push(index);
        }
        let code = self.e().code(code);
        let spec = self.e().constant(Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: base.index(),
            cells: targets.len() as u32,
            env: Some(EnvSpec {
                slot: t.bindings[env].slot,
                len: t.funcs[creator].env_layout.len() as u32,
                targets: targets.as_slice().into(),
            }),
        }));
        self.e().abc(Op::MAKE_FUNCTION, dst, code, spec);
        self.regs().release_to(base);
        let mark = self.e().position();
        let unit = self.u();
        unit.env_stored.extend(targets);
        unit.env_mark = mark;
    }

    /// A function expression; a named one sees itself through its own (fresh) cell.
    pub(crate) fn func_expr_to(&mut self, func: &'a FuncExpr<'a>, dst: Reg, name: &str) {
        let id = self.t.func_of.at(func.span.start);
        let own = self
            .t
            .decls
            .get(func.span.start)
            .filter(|&binding| self.t.bindings[binding].capture.is_some());
        if let Some(binding) = own {
            self.fresh_cells(&[binding]);
        }
        self.make_function(
            id,
            name,
            Body::Function {
                head: FunctionHead::Function(func.name),
                params: func.params,
                body: func.body,
            },
            dst,
            func.span,
        );
        if let Some(binding) = own {
            self.store_binding(binding, dst);
        }
    }

    pub(crate) fn arrow_to(&mut self, arrow: &'a Expr<'a>, dst: Reg, name: &str) {
        let Expr::Arrow {
            params, body, span, ..
        } = arrow
        else {
            unreachable!("arrow_to takes an arrow")
        };
        let id = self.t.func_of.at(span.start);
        let body = match body {
            ArrowBody::Expr(expr) => Body::Arrow { params, body: expr },
            ArrowBody::Block(stmts) => Body::Function { head: FunctionHead::Arrow, params, body: stmts },
        };
        self.make_function(id, name, body, dst, *span);
    }

    /// Creates the function declared by a hoisted declaration in `dst`.
    pub(crate) fn func_decl_value(
        &mut self,
        span: Span,
        name: &'a str,
        params: &'a [Param<'a>],
        body: &'a [Stmt<'a>],
        dst: Reg,
    ) {
        let id = self.t.func_of.at(span.start);
        let head = FunctionHead::Function((name != "default").then_some(name));
        self.make_function(id, name, Body::Function { head, params, body }, dst, span);
    }

    // ── suspension ─────────────────────────────────────────────────────────────

    /// The `JavaScript` `await` loop over the newest temporary `delegate`, a promise from
    /// `JsAwait`. Sending `undefined` guarantees at least one job even when settled.
    /// The delegated `YIELD` also tells an async generator's `await` from its `yield`.
    pub(crate) fn delegate_js(&mut self, delegate: Reg) {
        self.delegate_promise(delegate, true);
    }

    /// Awaits a module evaluation, proceeding immediately if it is already fulfilled.
    pub(crate) fn delegate(&mut self, delegate: Reg) {
        self.delegate_promise(delegate, false);
    }

    fn delegate_promise(&mut self, delegate: Reg, always_suspend: bool) {
        let value = self.alloc();
        debug_assert_eq!(value.index(), delegate.index() + 1);
        if always_suspend {
            self.load_undefined(value);
        } else {
            self.e().ad(Op::LOAD_NONE, value, ());
        }
        let send = self.e().loop_label();
        let done = self.label();
        self.bind(send);
        self.e().abcx(Op::SEND, value, delegate, value, done);
        self.e()
            .abc(Op::YIELD, value, value, Flags(YIELD_DELEGATED));
        if value.index() > u32::from(u8::MAX) {
            self.jump(send);
        }
        self.bind(done);
        self.e().ad(Op::MOVE, delegate, value);
        self.free_reg(value);
    }

    /// `R[delegate] = await R[value]`. An async function or generator suspends on the value
    /// itself (`YIELD … JS_AWAIT`): its driver awaits it and resumes the frame with the
    /// fulfillment value or throws the reason in. A module's top-level `await` goes through
    /// the JS promise adapter, since its evaluation has other drivers.
    pub(crate) fn js_await(&mut self, value: Reg, delegate: Reg) {
        if self.awaits_in_driver() {
            self.e().abc(Op::YIELD, value, delegate, Flags(compiler::opflags::YIELD_JS_AWAIT));
            return;
        }
        self.call_with(Callee::Intrinsic(Intrinsic::JsAwait), &[value], delegate);
        self.delegate_js(delegate);
    }

    /// Whether the unit being compiled suspends on what it awaits (`YIELD … JS_AWAIT`): an
    /// async function or async generator, not a module.
    pub(crate) fn awaits_in_driver(&self) -> bool {
        let scope = &self.t.funcs[self.func()];
        scope.is_async && scope.kind != crate::scope::FuncKind::Module
    }

    /// Whether the unit being compiled is an `async function*`.
    pub(crate) fn in_async_generator(&self) -> bool {
        let scope = &self.t.funcs[self.func()];
        scope.is_async && scope.is_generator
    }

    fn await_to(&mut self, arg: &'a Expr<'a>, dst: Reg) {
        let value = self.expr(arg);
        self.free(value);
        let delegate = self.alloc();
        self.js_await(value.reg, delegate);
        self.e().ad(Op::MOVE, dst, delegate);
        self.free_reg(delegate);
    }

    /// `yield* arg` forwards next, throw and return through JavaScript's iterator protocol.
    fn yield_star(&mut self, arg: &'a Expr<'a>, dst: Reg) {
        let asynchronous = self.in_async_generator();
        let mark = self.regs().top();
        let value = self.expr(arg);
        self.free(value);
        let iterator = self.alloc();
        if asynchronous {
            self.call_with(
                Callee::Intrinsic(Intrinsic::JsGetAsyncIterator),
                &[value.reg],
                iterator,
            );
        } else {
            self.control(JsControlOp::YieldIterator, &[value.reg], iterator);
        }
        let received = self.alloc();
        let returning = self.alloc();
        let exception = self.alloc();
        let result = self.alloc();
        self.load_undefined(received);
        let top = self.e().loop_label();
        let resumed = self.e().loop_label();
        let abrupt = self.label();
        let returned = self.label();
        let item = self.label();
        let finished = self.label();
        self.bind(top);
        self.e().ad(Op::LOAD_BOOL, returning, Flags(0));
        let next = if asynchronous { JsControlOp::AsyncNext } else { JsControlOp::YieldNext };
        self.control(next, &[iterator, received], result);
        self.bind(resumed);
        if asynchronous {
            self.js_await(result, result);
        }
        let done = self.alloc();
        self.control(JsControlOp::AsyncDone, &[result], done);
        self.e().ad(Op::BR_FALSE, done, item);
        self.free_reg(done);
        self.get_prop(result, result, "value");
        self.e().ad(Op::BR_TRUE, returning, returned);
        self.jump(finished);
        // A forwarded return completed the delegate, so it also completes this generator.
        self.bind(returned);
        if asynchronous {
            self.js_await(result, result);
        }
        self.control(JsControlOp::AsyncReturn, &[result], result);
        self.bind(item);
        self.get_prop(result, result, "value");
        let region = self.e().push_handler(abrupt, exception);
        self.e().abc(Op::YIELD, result, received, Flags(YIELD_VALUE));
        self.e().pop_handler(region);
        self.jump(top);
        self.bind(abrupt);
        self.control(JsControlOp::AsyncIsReturn, &[exception], returning);
        let forward = if asynchronous { JsControlOp::AsyncAbrupt } else { JsControlOp::YieldAbrupt };
        self.control(forward, &[iterator, exception], result);
        self.jump(resumed);
        self.bind(finished);
        self.e().ad(Op::MOVE, dst, result);
        self.regs().release_to(mark);
    }

    fn yield_to(&mut self, arg: Option<&'a Expr<'a>>, delegate: bool, dst: Reg) {
        if delegate {
            let Some(arg) = arg else {
                self.load_undefined(dst);
                return;
            };
            self.yield_star(arg, dst);
            return;
        }
        let value = if let Some(arg) = arg {
            self.expr(arg)
        } else {
            let reg = self.alloc();
            self.load_undefined(reg);
            Val::temp(reg)
        };
        self.free(value);
        // An async generator's `yield v` is `yield await v`.
        let awaited = self.in_async_generator().then(|| {
            let delegate = self.alloc();
            self.js_await(value.reg, delegate);
            delegate
        });
        let operand = awaited.unwrap_or(value.reg);
        let sent = self.alloc();
        self.e()
            .abc(Op::YIELD, operand, sent, Flags(YIELD_VALUE));
        self.e().ad(Op::MOVE, dst, sent);
        self.free_reg(sent);
        if let Some(awaited) = awaited {
            self.free_reg(awaited);
        }
    }
}

/// The static name of `key` borrowed from the tree, for naming functions.
pub const fn prop_name<'a>(key: &PropKey<'a>) -> Option<&'a str> {
    match key {
        PropKey::Ident(name) | PropKey::Str(name) => Some(name),
        _ => None,
    }
}

#[cfg(test)]
mod bigint_tests {
    use super::{Constant, Int, bigint_constant};

    #[test]
    fn radices_agree_across_limb_and_signed_boundaries() {
        let wide = Constant::BigInt(Int::Big { negative: false, magnitude: Box::new([1, 0, 1]) });
        for text in ["18446744073709551617", "0X10000000000000001", "0o2000000000000000000001"] {
            assert_eq!(bigint_constant(text), wide, "{text}");
        }
        assert_eq!(bigint_constant(&format!("0b1{}1", "0".repeat(63))), wide);
        assert_eq!(bigint_constant("0x7FFFFFFFFFFFFFFF"), Constant::BigInt(Int::Small(i64::MAX)));
        assert_eq!(bigint_constant("0X0000"), Constant::BigInt(Int::Small(0)));
        assert_eq!(bigint_constant("9223372036854775808"), Constant::BigInt(Int::Big {
            negative: false,
            magnitude: Box::new([0, 1 << 31]),
        }));
    }
}

