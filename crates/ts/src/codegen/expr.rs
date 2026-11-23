//! Expression lowering: values, short-circuit branches, calls, functions and destructuring.
//!
//! Results go to a destination register chosen by the caller ([`Cx::expr_to`]) or to a new
//! temporary ([`Cx::expr`]), which returns a bound fast local in place instead of copying it,
//! so `i < n` and `x + 1` on locals read their slots directly. Binary operators with a
//! literal right operand use `JS_BINOP_K`; comparisons in a test position branch with
//! `JS_BR_CMP` without materializing a boolean.

use std::borrow::Cow;

use abi::{CommonConst, Op};
use compiler::build::{CallWindow, Count, Flags, Reg};
use compiler::opflags::{
    JS_BR_IF_FALSE, JS_BR_IF_TRUE, JS_OP_IN, JS_OP_SUB, JS_UNARY_POS, JS_UNARY_TOSTRING,
    JS_UNARY_TYPEOF, YIELD_DELEGATED, YIELD_VALUE,
};
use compiler::{Constant, FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite};

use super::{Body, Callee, Cx, EnumCtx, Storage, Val, number_constant, number_key};
use crate::ast::{
    ArrayElem, ArrayPatElem, ArrowBody, AssignOp, AssignTarget, BinaryOp, CallArg, Expr,
    FuncExpr, LogicalOp, MemberProp, MethodKind, ObjectProp, Param, Pattern, PropKey, Span,
    Stmt, TemplateChunk, UnaryOp, UpdateOp,
};
use crate::scope::FuncId;

/// One element of a list being built: an array literal element or a call argument.
#[derive(Clone, Copy, Debug)]
pub enum Item<'a> {
    /// A value.
    Expr(&'a Expr),
    /// `...iterable`.
    Spread(&'a Expr),
    /// An elision (`undefined`).
    Hole,
    /// A value already in a register.
    Reg(Reg),
}

/// The property part of a member access.
#[derive(Clone, Debug)]
enum Key<'a> {
    /// A static name (`#x` for a private name).
    Name(Cow<'a, str>),
    /// A computed key in a register.
    Reg(Val),
}

/// The static name of a property key (`#x` for a private name), when it has one.
pub fn static_key(key: &PropKey) -> Option<String> {
    match key {
        PropKey::Ident(name) | PropKey::Str(name) => Some(name.to_string()),
        PropKey::Num(value) => Some(number_key(*value)),
        PropKey::Private(name) => Some(format!("#{name}")),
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
        Expr::ImportCall(arg, _) => mutates_locals(arg),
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
    let lower = text.to_ascii_lowercase();
    let (radix, digits) = match lower.get(..2) {
        Some("0x") => (16, &lower[2..]),
        Some("0o") => (8, &lower[2..]),
        Some("0b") => (2, &lower[2..]),
        _ => (10, &lower[..]),
    };
    let mut limbs: Vec<u32> = Vec::new();
    for digit in digits.chars().filter_map(|c| c.to_digit(radix)) {
        let mut carry = u64::from(digit);
        for limb in &mut limbs {
            let value = u64::from(*limb) * u64::from(radix) + carry;
            *limb = value as u32;
            carry = value >> 32;
        }
        if carry != 0 {
            limbs.push(carry as u32);
        }
    }
    Constant::Int(Int::from_limbs(&limbs))
}

impl<'a> Cx<'a> {
    // ── entry points ───────────────────────────────────────────────────────────

    /// Evaluates `expr`: a bound local in place, anything else into a new temporary.
    pub(crate) fn expr(&mut self, expr: &'a Expr) -> Val {
        match expr {
            Expr::Ident(name, span) if !self.is_enum_member(name) => {
                if let Some(&binding) = self.t.refs.get(&span.start) {
                    return self.load_binding(binding);
                }
            }
            Expr::This(_) => {
                if let Some(binding) = self.t.this_of(self.func()) {
                    return self.load_binding(binding);
                }
            }
            _ => {}
        }
        let dst = self.alloc();
        self.expr_to(expr, dst);
        Val::temp(dst)
    }

    /// Evaluates `left` for an operation that evaluates `later` before using it: copied to a
    /// temporary when `later` may reassign it.
    fn expr_before(&mut self, left: &'a Expr, later: &'a Expr) -> Val {
        if mutates_locals(later) {
            let dst = self.alloc();
            self.expr_to(left, dst);
            Val::temp(dst)
        } else {
            self.expr(left)
        }
    }

    /// Evaluates `expr` into `dst`, naming an anonymous function or class `name`.
    pub(crate) fn expr_named(&mut self, expr: &'a Expr, dst: Reg, name: Option<&'a str>) {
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
    pub(crate) fn expr_discard(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Assign {
                op, left, right, ..
            } => self.assign(*op, left, right, None),
            Expr::Update {
                op, prefix, arg, ..
            } => self.update(*op, *prefix, arg, None),
            Expr::Sequence(exprs, _) => {
                for expr in exprs {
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
    pub(crate) fn expr_to(&mut self, expr: &'a Expr, dst: Reg) {
        if let Some(constant) = self.constant_of(expr) {
            match constant {
                Constant::None => {
                    self.e().ad(Op::LOAD_NONE, dst, ());
                }
                Constant::Bool(value) => {
                    self.e().ad(Op::LOAD_BOOL, dst, Flags(u32::from(value)));
                }
                Constant::Int(Int::Small(value)) if i32::try_from(value).is_ok() => {
                    self.load_int(dst, value);
                }
                constant => self.load_const(dst, constant),
            }
            return;
        }
        match expr {
            Expr::BigInt(text, _) => self.load_const(dst, bigint_constant(text)),
            Expr::Regex { pattern, flags, .. } => {
                let args = self.regs().reserve(2);
                self.load_str(args, pattern);
                self.load_str(args.offset(1), flags);
                self.call_with(Callee::Global("RegExp"), &[args, args.offset(1)], dst);
                self.regs().release_to(args);
            }
            Expr::Ident(name, span) => self.ident_to(name, *span, dst),
            Expr::This(_) => match self.t.this_of(self.func()) {
                Some(binding) => self.load_binding_to(binding, dst),
                None => self.load_undefined(dst),
            },
            Expr::Super(span) => {
                self.fail("'super' must be called or accessed", *span);
                self.load_undefined(dst);
            }
            Expr::Array(elems, _) => {
                let items: Vec<Item<'a>> = elems
                    .iter()
                    .map(|elem| match elem {
                        ArrayElem::Expr(expr) => Item::Expr(expr),
                        ArrayElem::Spread(expr) => Item::Spread(expr),
                        ArrayElem::Hole => Item::Hole,
                    })
                    .collect();
                self.build_list(&items, dst);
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
            Expr::Unary { op, arg, span } => self.unary_to(*op, arg, dst, *span),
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
            } => self.member_to(object, prop, *optional, dst, *span),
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
                let name = func.name.as_deref().unwrap_or("");
                self.func_expr_to(func, dst, name);
            }
            Expr::Arrow { .. } => self.arrow_to(expr, dst, ""),
            Expr::ClassExpr(class) => {
                let name = class.name.as_deref().unwrap_or("");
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
            Expr::NewTarget(_) => self.load_undefined(dst),
            Expr::ImportMeta(_) => {
                let pair = self.regs().reserve(2);
                self.load_str(pair, "url");
                let filename = self.filename;
                self.load_str(pair.offset(1), filename);
                self.e().abc(Op::BUILD_DICT, dst, pair, Count(1));
                self.regs().release_to(pair);
            }
            Expr::ImportCall(arg, _) => {
                let args = self.regs().reserve(2);
                self.expr_to(arg, args);
                let filename = self.filename;
                self.load_str(args.offset(1), filename);
                self.call_with(
                    Callee::Intrinsic(Intrinsic::JsImport),
                    &[args, args.offset(1)],
                    dst,
                );
                self.regs().release_to(args);
            }
            Expr::PrivateIn { name, right, .. } => {
                let key = self.alloc();
                self.load_str(key, &format!("#{name}"));
                let object = self.expr(right);
                self.e()
                    .abcx(Op::JS_BINOP, dst, key, object.reg, Flags(JS_OP_IN));
                self.free(object);
                self.free_reg(key);
            }
            Expr::Null(_)
            | Expr::Undefined(_)
            | Expr::Bool(..)
            | Expr::Int(..)
            | Expr::Float(..)
            | Expr::Str(..) => unreachable!("literals are constants"),
        }
    }

    /// Jumps to `target` when the truthiness of `expr` is `jump_if`.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn branch(&mut self, expr: &'a Expr, jump_if: bool, target: compiler::build::Label) {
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
                let a = self.expr_before(left, right);
                let b = self.expr(right);
                let flags = (id << 1) | u32::from(jump_if);
                self.e().abcx(Op::JS_BR_CMP, a.reg, b.reg, Flags(flags), target);
                self.free(b);
                self.free(a);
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

    /// The constant `expr` denotes: a literal, a negated number, or a `const enum` member.
    pub(crate) fn constant_of(&self, expr: &Expr) -> Option<Constant> {
        Some(match expr {
            Expr::Null(_) => Constant::None,
            Expr::Undefined(_) => Constant::Undefined,
            Expr::Bool(value, _) => Constant::Bool(*value),
            Expr::Int(value, _) => number_constant(*value as f64),
            Expr::Float(value, _) => Constant::float(*value),
            Expr::Str(value, _) => Constant::Str(value.clone()),
            Expr::Unary {
                op: UnaryOp::Minus,
                arg,
                ..
            } => match &**arg {
                Expr::Int(value, _) => number_constant(-(*value as f64)),
                Expr::Float(value, _) => Constant::float(-value),
                _ => return None,
            },
            Expr::Member {
                object,
                prop: MemberProp::Ident(member),
                optional: false,
                ..
            } => {
                let Expr::Ident(_, span) = &**object else {
                    return None;
                };
                let binding = self.t.refs.get(&span.start)?;
                match self.t.const_enums.get(binding)?.get(member)? {
                    crate::scope::EnumValue::Num(value) => number_constant(*value),
                    crate::scope::EnumValue::Str(value) => Constant::Str(value.clone()),
                }
            }
            _ => return None,
        })
    }

    fn is_enum_member(&self, name: &str) -> bool {
        self.unit()
            .enum_ctx
            .as_ref()
            .is_some_and(|ctx| ctx.members.iter().any(|member| &**member == name))
    }

    fn ident_to(&mut self, name: &str, span: Span, dst: Reg) {
        if self.is_enum_member(name) {
            let object = self
                .unit()
                .enum_ctx
                .as_ref()
                .map(|ctx| ctx.object)
                .expect("checked above");
            self.get_prop(dst, object, name);
            return;
        }
        match self.t.refs.get(&span.start) {
            Some(&binding) => self.load_binding_to(binding, dst),
            None => self.load_global(dst, name),
        }
    }

    /// Stores `R[value]` into the variable named by the identifier at `span`.
    pub(crate) fn store_ident(&mut self, name: &str, span: Span, value: Reg, decl: bool) {
        match self.t.refs.get(&span.start) {
            Some(&binding) => {
                if !decl && self.t.bindings[binding].kind.is_read_only() {
                    self.fail("Assignment to constant variable.", span);
                    return;
                }
                self.store_binding(binding, value);
            }
            None => self.store_global(value, name),
        }
    }

    // ── operators ──────────────────────────────────────────────────────────────

    fn binary_to(&mut self, op: BinaryOp, left: &'a Expr, right: &'a Expr, dst: Reg) {
        let a = self.expr_before(left, right);
        if let Some(constant) = self.constant_of(right) {
            let k = self.e().constant(constant);
            self.e()
                .abcx(Op::JS_BINOP_K, dst, a.reg, k, Flags(op.js_op()));
        } else {
            let b = self.expr(right);
            self.e()
                .abcx(Op::JS_BINOP, dst, a.reg, b.reg, Flags(op.js_op()));
            self.free(b);
        }
        self.free(a);
    }

    fn logical_to(&mut self, op: LogicalOp, left: &'a Expr, right: &'a Expr, dst: Reg) {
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

    fn unary_to(&mut self, op: UnaryOp, arg: &'a Expr, dst: Reg, span: Span) {
        match op {
            UnaryOp::Void => {
                self.expr_discard(arg);
                self.load_undefined(dst);
            }
            UnaryOp::Delete => self.delete_to(arg, dst, span),
            UnaryOp::Typeof => {
                if let Expr::Ident(name, ident) = arg
                    && !self.t.refs.contains_key(&ident.start)
                    && !self.is_enum_member(name)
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

    fn delete_to(&mut self, arg: &'a Expr, dst: Reg, span: Span) {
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
            self.fail("Unsupported reference to 'super'", span);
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
            MemberProp::Private(name) => self.load_str(args.offset(1), &format!("#{name}")),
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

    /// The `JS_BINOP_K` constant adding one (`x - -1`) or subtracting one (`x - 1`):
    /// `ToNumeric` included, so `"5"++` is `6`.
    fn step_constant(&mut self, op: UpdateOp) -> compiler::ConstIdx {
        let step = match op {
            UpdateOp::Inc => -1,
            UpdateOp::Dec => 1,
        };
        self.e().constant(Constant::Int(Int::Small(step)))
    }

    /// `++x`, `x--`, …; the expression's value goes to `dst` when given.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn update(&mut self, op: UpdateOp, prefix: bool, arg: &'a Expr, dst: Option<Reg>) {
        let step = self.step_constant(op);
        let sub = Flags(JS_OP_SUB);
        match arg {
            Expr::Ident(name, span) => {
                let binding = self.t.refs.get(&span.start).copied();
                if let Some(binding) = binding
                    && self.t.bindings[binding].kind.is_read_only()
                {
                    self.fail("Assignment to constant variable.", *span);
                    return;
                }
                if let Some(binding) = binding
                    && let Storage::Slot(slot) = self.storage(binding)
                    && self.unit().emit.is_bound(slot)
                {
                    match dst {
                        Some(dst) if !prefix => {
                            self.e()
                                .abc(Op::JS_UNARY, dst, slot, Flags(JS_UNARY_POS));
                            self.e().abcx(Op::JS_BINOP_K, slot, dst, step, sub);
                        }
                        _ => {
                            self.e().abcx(Op::JS_BINOP_K, slot, slot, step, sub);
                            if let Some(dst) = dst {
                                self.e().ad(Op::MOVE, dst, slot);
                            }
                        }
                    }
                    self.store_mirrors(binding, slot);
                    return;
                }
                let work = self.alloc();
                match binding {
                    Some(binding) => self.load_binding_to(binding, work),
                    None => self.load_global(work, name),
                }
                self.step(work, step, prefix, dst);
                match binding {
                    Some(binding) => self.store_binding(binding, work),
                    None => self.store_global(work, name),
                }
                if prefix && let Some(dst) = dst {
                    self.e().ad(Op::MOVE, dst, work);
                }
                self.free_reg(work);
            }
            Expr::Member { object, prop, .. } => {
                let (object, key) = self.member_target(object, prop);
                let work = self.alloc();
                self.get_member(work, object.reg, &key);
                self.step(work, step, prefix, dst);
                self.set_member(work, object.reg, &key);
                if prefix && let Some(dst) = dst {
                    self.e().ad(Op::MOVE, dst, work);
                }
                self.free_reg(work);
                self.free_key(key);
                self.free(object);
            }
            _ => self.fail("Invalid left-hand side expression in update", arg.span()),
        }
    }

    /// `R[work]` stepped by one; a postfix value (`ToNumeric` of the old one) to `dst`.
    fn step(&mut self, work: Reg, step: compiler::ConstIdx, prefix: bool, dst: Option<Reg>) {
        let sub = Flags(JS_OP_SUB);
        match dst {
            Some(dst) if !prefix => {
                self.e()
                    .abc(Op::JS_UNARY, dst, work, Flags(JS_UNARY_POS));
                self.e().abcx(Op::JS_BINOP_K, work, dst, step, sub);
            }
            _ => {
                self.e().abcx(Op::JS_BINOP_K, work, work, step, sub);
            }
        }
    }

    // ── members ────────────────────────────────────────────────────────────────

    /// Evaluates the object and key of a member target (`super` stands for `this`).
    fn member_target(&mut self, object: &'a Expr, prop: &'a MemberProp) -> (Val, Key<'a>) {
        let object = if matches!(object, Expr::Super(_)) {
            match self.t.this_of(self.func()) {
                Some(binding) => self.load_binding(binding),
                None => {
                    let dst = self.alloc();
                    self.load_undefined(dst);
                    Val::temp(dst)
                }
            }
        } else if let MemberProp::Computed(key) = prop {
            self.expr_before(object, key)
        } else {
            self.expr(object)
        };
        let key = self.key_of(prop);
        (object, key)
    }

    fn key_of(&mut self, prop: &'a MemberProp) -> Key<'a> {
        match prop {
            MemberProp::Ident(name) => Key::Name(Cow::Borrowed(name)),
            MemberProp::Private(name) => Key::Name(Cow::Owned(format!("#{name}"))),
            MemberProp::Computed(key) => Key::Reg(self.expr(key)),
        }
    }

    fn free_key(&mut self, key: Key<'_>) {
        if let Key::Reg(value) = key {
            self.free(value);
        }
    }

    fn get_member(&mut self, dst: Reg, object: Reg, key: &Key<'_>) {
        match key {
            Key::Name(name) => self.get_prop(dst, object, name),
            Key::Reg(key) => self.get_elem(dst, object, key.reg),
        }
    }

    fn set_member(&mut self, value: Reg, object: Reg, key: &Key<'_>) {
        match key {
            Key::Name(name) => self.set_prop(value, object, name),
            Key::Reg(key) => self.set_elem(value, object, key.reg),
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
        object: &'a Expr,
        prop: &'a MemberProp,
        optional: bool,
        dst: Reg,
        span: Span,
    ) {
        if matches!(object, Expr::Super(_)) {
            self.super_prop_to(prop, dst, span);
            return;
        }
        let location = self.set_loc(span);
        let object = match prop {
            MemberProp::Computed(key) => self.expr_before(object, key),
            _ => self.expr(object),
        };
        if optional {
            self.optional_check(object.reg);
        }
        let key = self.key_of(prop);
        self.get_member(dst, object.reg, &key);
        self.free_key(key);
        self.free(object);
        self.e().set_location(location);
    }

    // ── assignment ─────────────────────────────────────────────────────────────

    /// `left op right`; the expression's value goes to `dst` when given.
    pub(crate) fn assign(
        &mut self,
        op: AssignOp,
        left: &'a AssignTarget,
        right: &'a Expr,
        dst: Option<Reg>,
    ) {
        match left {
            AssignTarget::Ident(name, span) => self.assign_ident(op, name, *span, right, dst),
            AssignTarget::Member(member) => {
                let Expr::Member { object, prop, .. } = &**member else {
                    self.fail("Invalid assignment target", member.span());
                    return;
                };
                self.assign_member(op, object, prop, right, dst);
            }
            AssignTarget::Pattern(pat) => {
                let value = match dst {
                    Some(dst) => Val::slot(dst),
                    None => {
                        let reg = self.alloc();
                        Val::temp(reg)
                    }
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
        right: &'a Expr,
        dst: Option<Reg>,
    ) {
        let binding = self.t.refs.get(&span.start).copied();
        if let Some(binding) = binding
            && self.t.bindings[binding].kind.is_read_only()
        {
            self.fail("Assignment to constant variable.", span);
            return;
        }
        if op == AssignOp::Assign {
            match (dst, binding) {
                (None, Some(binding)) => self.assign_binding(binding, right, Some(name)),
                (Some(dst), _) => {
                    self.expr_named(right, dst, Some(name));
                    self.store_ident(name, span, dst, false);
                }
                (None, None) => {
                    let value = self.alloc();
                    self.expr_named(right, value, Some(name));
                    self.store_global(value, name);
                    self.free_reg(value);
                }
            }
            return;
        }
        if let Some(binary) = op.binary() {
            if let Some(binding) = binding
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
            self.store_ident(name, span, work.reg, false);
            self.free(work);
            return;
        }
        let logical = op.logical().expect("assignment operators are plain, compound or logical");
        let work = dst.map_or_else(|| Val::temp(self.alloc()), Val::slot);
        let end = self.label();
        self.ident_to(name, span, work.reg);
        self.skip_logical(logical, work.reg, end);
        self.expr_named(right, work.reg, Some(name));
        self.store_ident(name, span, work.reg, false);
        self.bind(end);
        self.free(work);
    }

    /// `R[dst] = R[left] op right`.
    fn binop_into(&mut self, dst: Reg, left: Reg, op: BinaryOp, right: &'a Expr) {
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
        object: &'a Expr,
        prop: &'a MemberProp,
        right: &'a Expr,
        dst: Option<Reg>,
    ) {
        let (object, key) = if mutates_locals(right) && !matches!(object, Expr::Super(_)) {
            let reg = self.alloc();
            self.expr_to(object, reg);
            (Val::temp(reg), self.key_of(prop))
        } else {
            self.member_target(object, prop)
        };
        let work = dst.map_or_else(|| Val::temp(self.alloc()), Val::slot);
        let name = match prop {
            MemberProp::Ident(name) => Some(&**name),
            _ => None,
        };
        if op == AssignOp::Assign {
            self.expr_named(right, work.reg, name);
            self.set_member(work.reg, object.reg, &key);
        } else if let Some(binary) = op.binary() {
            self.get_member(work.reg, object.reg, &key);
            self.binop_into(work.reg, work.reg, binary, right);
            self.set_member(work.reg, object.reg, &key);
        } else {
            let logical = op.logical().expect("assignment operators are plain, compound or logical");
            let end = self.label();
            self.get_member(work.reg, object.reg, &key);
            self.skip_logical(logical, work.reg, end);
            self.expr_named(right, work.reg, name);
            self.set_member(work.reg, object.reg, &key);
            self.bind(end);
        }
        self.free(work);
        self.free_key(key);
        self.free(object);
    }

    // ── destructuring ──────────────────────────────────────────────────────────

    /// Binds (`decl`) or assigns pattern `pat` from `R[value]`, which stays intact.
    pub(crate) fn bind_pattern(&mut self, pat: &'a Pattern, value: Reg, decl: bool) {
        match pat {
            Pattern::Ident(name, span) => self.store_ident(name, *span, value, decl),
            Pattern::Member(member, span) => {
                let Expr::Member { object, prop, .. } = &**member else {
                    self.fail("Invalid destructuring assignment target", *span);
                    return;
                };
                let (object, key) = self.member_target(object, prop);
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
    fn apply_default(&mut self, item: Reg, default: Option<&'a Expr>, target: &'a Pattern) {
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

    fn bind_array(
        &mut self,
        elems: &'a [Option<ArrayPatElem>],
        value: Reg,
        decl: bool,
        span: Span,
    ) {
        let location = self.set_loc(span);
        let has_rest = matches!(elems.last(), Some(Some(ArrayPatElem::Rest(_))));
        let source = if has_rest {
            let list = self.alloc();
            self.e().abc(Op::BUILD_LIST, list, list, Count(0));
            self.e().ad(Op::LIST_EXTEND, list, value);
            Val::temp(list)
        } else {
            Val::slot(value)
        };
        for (index, elem) in elems.iter().enumerate() {
            let Some(elem) = elem else { continue };
            let item = self.alloc();
            let position = self.alloc();
            self.load_int(position, index as i64);
            match elem {
                ArrayPatElem::Elem { pat, default } => {
                    self.get_elem(item, source.reg, position);
                    self.free_reg(position);
                    self.apply_default(item, default.as_ref(), pat);
                    self.bind_pattern(pat, item, decl);
                }
                ArrayPatElem::Rest(pat) => {
                    self.call_method_regs(source.reg, "slice", &[position], item);
                    self.free_reg(position);
                    self.bind_pattern(pat, item, decl);
                }
            }
            self.free_reg(item);
        }
        self.free(source);
        self.e().set_location(location);
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn bind_object(
        &mut self,
        props: &'a [crate::ast::ObjectPatProp],
        rest: Option<&'a Pattern>,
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
            match excluded {
                Some(list) => {
                    let tuple = self.alloc();
                    self.e().ad(
                        Op::LOAD_COMMON_CONST,
                        tuple,
                        Flags(CommonConst::Tuple as u32),
                    );
                    self.call_with(Callee::Reg(tuple), &[list], args.offset(1));
                    self.free_reg(tuple);
                }
                None => {
                    let keys: Box<[compiler::ConstIdx]> = props
                        .iter()
                        .filter_map(|prop| static_key(&prop.key))
                        .map(|name| self.str_const(&name))
                        .collect();
                    self.load_const(args.offset(1), Constant::Tuple(keys));
                }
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

    /// Builds a list of `items` into `dst` (`BUILD_LIST`, then `LIST_EXTEND`/`LIST_APPEND`).
    pub(crate) fn build_list(&mut self, items: &[Item<'a>], dst: Reg) {
        let leading = items
            .iter()
            .take_while(|item| !matches!(item, Item::Spread(_)))
            .count();
        if leading == 0 {
            self.e().abc(Op::BUILD_LIST, dst, dst, Count(0));
        } else {
            let block = self.regs().reserve(leading as u32);
            for (index, item) in items[..leading].iter().enumerate() {
                self.item_to(*item, block.offset(index as u32));
            }
            self.e()
                .abc(Op::BUILD_LIST, dst, block, Count(leading as u32));
            self.regs().release_to(block);
        }
        for item in &items[leading..] {
            match *item {
                Item::Spread(expr) => {
                    let value = self.expr(expr);
                    self.e().ad(Op::LIST_EXTEND, dst, value.reg);
                    self.free(value);
                }
                other => {
                    let value = self.alloc();
                    self.item_to(other, value);
                    self.e().ad(Op::LIST_APPEND, dst, value);
                    self.free_reg(value);
                }
            }
        }
    }

    pub(crate) fn item_to(&mut self, item: Item<'a>, dst: Reg) {
        match item {
            Item::Expr(expr) => self.expr_to(expr, dst),
            Item::Hole => self.load_undefined(dst),
            Item::Reg(reg) => {
                self.e().ad(Op::MOVE, dst, reg);
            }
            Item::Spread(_) => unreachable!("spreads are not single items"),
        }
    }

    /// Build a plain literal from one value window. Reject duplicates before emitting any
    /// value expressions, so the generic path can preserve overwrite and evaluation order.
    fn static_object_to(&mut self, props: &'a [ObjectProp], dst: Reg) -> bool {
        let mut names = Vec::with_capacity(props.len());
        let mut distinct = std::collections::HashSet::with_capacity(props.len());
        for prop in props {
            let ObjectProp::KeyValue { key, .. } = prop else {
                return false;
            };
            let name = match key {
                PropKey::Ident(name) | PropKey::Str(name) => self.e().name(name),
                PropKey::Num(value) => self.e().name(&number_key(*value)),
                PropKey::Private(_) | PropKey::Computed(_) => return false,
            };
            if !distinct.insert(name) {
                return false;
            }
            names.push(name);
        }
        let shape = self.e().constant(Constant::JsShape(names.into_boxed_slice()));
        let count = props.len() as u32;
        let base = if count == 0 { dst } else { self.regs().reserve(count) };
        for (index, prop) in props.iter().enumerate() {
            let ObjectProp::KeyValue { key, value, .. } = prop else {
                unreachable!("static object has only data properties")
            };
            self.expr_named(value, base.offset(index as u32), prop_name(key));
        }
        self.e().abcx(Op::JS_BUILD_OBJECT, dst, base, Count(count), shape);
        if count != 0 {
            self.regs().release_to(base);
        }
        true
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn object_to(&mut self, props: &'a [ObjectProp], dst: Reg) {
        let is_proto = |prop: &ObjectProp| {
            matches!(prop, ObjectProp::KeyValue { key: PropKey::Ident(name) | PropKey::Str(name), value, .. }
                if &**name == "__proto__" && !matches!(value, Expr::Ident(value, _) if &**value == "__proto__"))
        };
        let leading = props
            .iter()
            .take_while(|prop| {
                matches!(prop, ObjectProp::KeyValue { key, .. } if !matches!(key, PropKey::Computed(_)))
                    && !is_proto(prop)
            })
            .count();
        if leading == props.len() && self.static_object_to(props, dst) {
            return;
        }
        if leading == 0 {
            self.e().abc(Op::BUILD_DICT, dst, dst, Count(0));
        } else {
            let block = self.regs().reserve(2 * leading as u32);
            for (index, prop) in props[..leading].iter().enumerate() {
                let ObjectProp::KeyValue { key, value, .. } = prop else {
                    unreachable!("the leading run holds static key-value entries")
                };
                let name = static_key(key).unwrap_or_default();
                let slot = block.offset(2 * index as u32);
                self.load_str(slot, &name);
                self.expr_named(value, slot.offset(1), prop_name(key));
            }
            self.e()
                .abc(Op::BUILD_DICT, dst, block, Count(leading as u32));
            self.regs().release_to(block);
        }
        let mut accessors_done: Vec<String> = Vec::new();
        for prop in &props[leading..] {
            match prop {
                ObjectProp::KeyValue { value, .. } if is_proto(prop) => {
                    let proto = self.expr(value);
                    let object = self.alloc();
                    self.load_global(object, "Object");
                    let result = self.alloc();
                    self.call_method_regs(object, "setPrototypeOf", &[dst, proto.reg], result);
                    self.free_reg(result);
                    self.free_reg(object);
                    self.free(proto);
                }
                ObjectProp::KeyValue { key, value, .. } => {
                    if let PropKey::Computed(key) = key {
                        let key = self.expr(key);
                        let item = self.alloc();
                        self.expr_to(value, item);
                        self.set_elem(item, dst, key.reg);
                        self.free_reg(item);
                        self.free(key);
                    } else {
                        let name = static_key(key).unwrap_or_default();
                        let item = self.alloc();
                        self.expr_named(value, item, prop_name(key));
                        self.set_prop(item, dst, &name);
                        self.free_reg(item);
                    }
                }
                ObjectProp::Method {
                    key,
                    kind: MethodKind::Method,
                    params,
                    body,
                    span,
                    ..
                } => {
                    let func = self.t.func_of[&span.start];
                    let key_val = match key {
                        PropKey::Computed(key) => Some(self.expr(key)),
                        _ => None,
                    };
                    let name = static_key(key).unwrap_or_default();
                    let item = self.alloc();
                    self.make_function(func, &name, Body::Function { params, body }, item, span.line);
                    match key_val {
                        Some(key) => {
                            self.set_elem(item, dst, key.reg);
                            self.free_reg(item);
                            self.free(key);
                        }
                        None => {
                            self.set_prop(item, dst, &name);
                            self.free_reg(item);
                        }
                    }
                }
                ObjectProp::Method { key, .. } => {
                    let name = static_key(key);
                    if let Some(name) = &name {
                        if accessors_done.contains(name) {
                            continue;
                        }
                        accessors_done.push(name.clone());
                    }
                    let (getter, setter) = match &name {
                        Some(name) => accessor_pair(&props[leading..], name),
                        None => match prop {
                            ObjectProp::Method {
                                kind: MethodKind::Get,
                                ..
                            } => (Some(prop), None),
                            _ => (None, Some(prop)),
                        },
                    };
                    self.define_accessor(dst, key, name.as_deref(), getter, setter);
                }
                ObjectProp::Spread(expr, _) => {
                    let value = self.expr(expr);
                    let skip = self.label();
                    self.branch_nullish(value.reg, true, skip);
                    self.e().ad(Op::DICT_UPDATE, dst, value.reg);
                    self.bind(skip);
                    self.free(value);
                }
            }
        }
    }

    /// `Object.defineProperty(object, key, { get, set, enumerable: true, configurable: true })`.
    fn define_accessor(
        &mut self,
        object: Reg,
        key: &'a PropKey,
        name: Option<&str>,
        getter: Option<&'a ObjectProp>,
        setter: Option<&'a ObjectProp>,
    ) {
        let args = self.regs().reserve(3);
        self.e().ad(Op::MOVE, args, object);
        match (key, name) {
            (PropKey::Computed(key), _) => self.expr_to(key, args.offset(1)),
            (_, name) => self.load_str(args.offset(1), name.unwrap_or_default()),
        }
        let accessors = [("get", getter), ("set", setter)];
        let present = accessors.iter().filter(|(_, prop)| prop.is_some()).count() as u32;
        let pairs = self.regs().reserve(2 * (present + 2));
        let mut slot = pairs;
        for (field, prop) in accessors {
            let Some(ObjectProp::Method {
                params, body, span, ..
            }) = prop
            else {
                continue;
            };
            self.load_str(slot, field);
            let func = self.t.func_of[&span.start];
            let label = format!("{field} {}", name.unwrap_or_default());
            self.make_function(func, &label, Body::Function { params, body }, slot.offset(1), span.line);
            slot = slot.offset(2);
        }
        for field in ["enumerable", "configurable"] {
            self.load_str(slot, field);
            self.e().ad(Op::LOAD_BOOL, slot.offset(1), Flags(1));
            slot = slot.offset(2);
        }
        self.e()
            .abc(Op::BUILD_DICT, args.offset(2), pairs, Count(present + 2));
        self.regs().release_to(pairs);
        let target = self.alloc();
        self.load_global(target, "Object");
        let result = self.alloc();
        self.call_method_regs(
            target,
            "defineProperty",
            &[args, args.offset(1), args.offset(2)],
            result,
        );
        self.free_reg(result);
        self.free_reg(target);
        self.regs().release_to(args);
    }

    fn template_to(&mut self, quasis: &'a [TemplateChunk], exprs: &'a [Expr], dst: Reg) {
        enum Part<'p> {
            Text(&'p frontend::ast::PyString),
            Value(&'p Expr),
        }
        let mut parts = Vec::with_capacity(quasis.len() + exprs.len());
        for (index, chunk) in quasis.iter().enumerate() {
            if let Some(cooked) = &chunk.cooked
                && cooked.as_py_str().code_points().next().is_some()
            {
                parts.push(Part::Text(cooked));
            }
            if let Some(expr) = exprs.get(index) {
                parts.push(Part::Value(expr));
            }
        }
        match parts.as_slice() {
            [] => self.load_str(dst, ""),
            [Part::Text(text)] => self.load_const(dst, Constant::Str((*text).clone())),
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
                        Part::Text(text) => self.load_const(slot, Constant::Str((*text).clone())),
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
        tag: &'a Expr,
        quasis: &'a [TemplateChunk],
        exprs: &'a [Expr],
        dst: Reg,
        span: Span,
    ) {
        let location = self.set_loc(span);
        let count = Count(quasis.len() as u32);
        let strings = self.alloc();
        let raw = self.alloc();
        let block = self.regs().reserve(count.0);
        for (index, chunk) in quasis.iter().enumerate() {
            let slot = block.offset(index as u32);
            match &chunk.cooked {
                Some(cooked) => self.load_const(slot, Constant::Str(cooked.clone())),
                None => self.load_undefined(slot),
            }
        }
        self.e().abc(Op::BUILD_LIST, strings, block, count);
        for (index, chunk) in quasis.iter().enumerate() {
            self.load_str(block.offset(index as u32), &chunk.raw);
        }
        self.e().abc(Op::BUILD_LIST, raw, block, count);
        self.regs().release_to(block);
        self.set_prop(raw, strings, "raw");
        self.free_reg(raw);
        self.call_values(tag, strings, exprs, dst);
        self.free_reg(strings);
        self.e().set_location(location);
    }

    // ── calls ──────────────────────────────────────────────────────────────────

    /// Stages `args` (no spreads) into `window`.
    fn stage_args(&mut self, window: &mut CallWindow, args: &'a [CallArg]) {
        for arg in args {
            let slot = self.regs().call_arg(window);
            match arg {
                CallArg::Expr(expr) | CallArg::Spread(expr) => self.expr_to(expr, slot),
            }
        }
    }

    pub(crate) fn items_of(lead: &[Item<'a>], args: &'a [CallArg]) -> Vec<Item<'a>> {
        let mut items: Vec<Item<'a>> = lead.to_vec();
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
            self.build_list(items, list);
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

    /// A call of `callee` with `args`; `lead` is an extra first argument (a tagged
    /// template's strings).
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn call_to(
        &mut self,
        callee: &'a Expr,
        args: &'a [CallArg],
        optional: bool,
        dst: Reg,
        lead: Option<Reg>,
    ) {
        let spread = args.iter().any(|arg| matches!(arg, CallArg::Spread(_)));
        let lead_items: Vec<Item<'a>> = lead.into_iter().map(Item::Reg).collect();
        match callee {
            Expr::Super(span) => self.super_call(args, dst, *span),
            Expr::Member {
                object, prop, span, ..
            } if matches!(**object, Expr::Super(_)) => {
                self.super_method_call(prop, &Self::items_of(&lead_items, args), dst, *span);
            }
            Expr::Member {
                object,
                prop: MemberProp::Ident(name),
                optional: member_optional,
                ..
            } if !spread => {
                self.method_call(object, name, *member_optional, optional, &lead_items, args, dst);
            }
            Expr::Member {
                object,
                prop: MemberProp::Private(name),
                optional: member_optional,
                ..
            } if !spread => {
                let name = format!("#{name}");
                self.method_call(object, &name, *member_optional, optional, &lead_items, args, dst);
            }
            Expr::Member {
                object,
                prop,
                optional: member_optional,
                ..
            } => {
                // `o[k](…)` is `o[k].call(o, …)`; a spread call `o.m(...a)` is
                // `o.m.apply(o, [...a])`.
                let receiver = self.alloc();
                self.expr_to(object, receiver);
                if *member_optional {
                    self.optional_check(receiver);
                }
                let function = self.alloc();
                let key = self.key_of(prop);
                self.get_member(function, receiver, &key);
                self.free_key(key);
                if optional {
                    self.optional_check(function);
                }
                let mut window = self.regs().open_call();
                let slot = self.regs().call_arg(&mut window);
                self.e().ad(Op::MOVE, slot, function);
                let callee_slot = window.callee();
                let method = if spread { "apply" } else { "call" };
                let site = self.e().attr_site(method);
                self.e()
                    .abc(Op::JS_LOAD_METHOD, callee_slot, slot, site);
                window.set_method();
                let this = self.regs().call_arg(&mut window);
                self.e().ad(Op::MOVE, this, receiver);
                let count = if spread {
                    let list = self.regs().call_arg(&mut window);
                    self.build_list(&Self::items_of(&lead_items, args), list);
                    2
                } else {
                    for item in &lead_items {
                        let slot = self.regs().call_arg(&mut window);
                        self.item_to(*item, slot);
                    }
                    self.stage_args(&mut window, args);
                    1 + lead_items.len() as u32 + args.len() as u32
                };
                let site = self.e().call_site(None);
                let base = window.base();
                self.e()
                    .abcx(Op::CALL_METHOD, dst, base, Count(count), site);
                self.regs().close_call(window);
                self.free_reg(function);
                self.free_reg(receiver);
            }
            _ => {
                let window = self.regs().open_call();
                let callee_slot = window.callee();
                self.expr_to(callee, callee_slot);
                if optional {
                    self.optional_check(callee_slot);
                }
                self.finish_plain_call(window, &Self::items_of(&lead_items, args), dst);
            }
        }
    }

    /// `object.name(args)` through `JS_LOAD_METHOD` and `CALL_METHOD`.
    fn method_call(
        &mut self,
        object: &'a Expr,
        name: &str,
        member_optional: bool,
        optional: bool,
        lead: &[Item<'a>],
        args: &'a [CallArg],
        dst: Reg,
    ) {
        let mut window = self.regs().open_call();
        let receiver = self.regs().call_arg(&mut window);
        self.expr_to(object, receiver);
        if member_optional {
            self.optional_check(receiver);
        }
        let site = self.e().attr_site(name);
        let callee = window.callee();
        self.e().abc(Op::JS_LOAD_METHOD, callee, receiver, site);
        window.set_method();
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

    /// A tagged template call: `tag(strings, ...exprs)`, as a method call for a member tag.
    fn call_values(&mut self, tag: &'a Expr, strings: Reg, exprs: &'a [Expr], dst: Reg) {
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
                let receiver = self.regs().call_arg(&mut window);
                self.expr_to(object, receiver);
                let site = self.e().attr_site(name);
                let callee = window.callee();
                self.e().abc(Op::JS_LOAD_METHOD, callee, receiver, site);
                window.set_method();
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
            _ => {
                let window = self.regs().open_call();
                let callee = window.callee();
                self.expr_to(tag, callee);
                self.finish_plain_call(window, &args, dst);
            }
        }
    }

    /// `new callee(args)`: `JsNew(callee, ...args)`.
    fn new_to(&mut self, callee: &'a Expr, args: &'a [CallArg], dst: Reg) {
        let window = self.regs().open_call();
        let slot = window.callee();
        self.load_const(slot, Constant::Intrinsic(Intrinsic::JsNew));
        let items = Self::items_of(&[Item::Expr(callee)], args);
        self.finish_plain_call(window, &items, dst);
    }

    // ── functions ──────────────────────────────────────────────────────────────

    /// Compiles scope `func` and creates the function object in `dst` with its closure.
    pub(crate) fn make_function(
        &mut self,
        func: FuncId,
        name: &str,
        body: Body<'a>,
        dst: Reg,
        first_line: u32,
    ) {
        let code = self.compile_unit(func, name, body, first_line);
        let t = self.t;
        let base = self.regs().top();
        let mut cells = 0;
        for &binding in &t.funcs[func].free {
            let slot = self.alloc();
            match self.cell_of(binding) {
                Some(cell) => {
                    self.e().ad(Op::CELL_REF, slot, cell);
                }
                None => {
                    let name = t.bindings[binding].name.clone();
                    self.fail(
                        format!("internal error: no cell for `{name}`"),
                        Span::default(),
                    );
                }
            }
            cells += 1;
        }
        let code = self.e().code(code);
        let spec = self.e().constant(Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: base.index(),
            cells,
        }));
        self.e().abc(Op::MAKE_FUNCTION, dst, code, spec);
        self.regs().release_to(base);
    }

    /// A function expression; a named one sees itself through its own (fresh) cell.
    pub(crate) fn func_expr_to(&mut self, func: &'a FuncExpr, dst: Reg, name: &str) {
        let id = self.t.func_of[&func.span.start];
        let own = self
            .t
            .decls
            .get(&func.span.start)
            .copied()
            .filter(|&binding| self.t.bindings[binding].captured);
        if let Some(binding) = own {
            self.fresh_cells(&[binding]);
        }
        self.make_function(
            id,
            name,
            Body::Function {
                params: &func.params,
                body: &func.body,
            },
            dst,
            func.span.line,
        );
        if let Some(binding) = own {
            self.store_binding(binding, dst);
        }
    }

    pub(crate) fn arrow_to(&mut self, arrow: &'a Expr, dst: Reg, name: &str) {
        let Expr::Arrow {
            params, body, span, ..
        } = arrow
        else {
            unreachable!("arrow_to takes an arrow")
        };
        let id = self.t.func_of[&span.start];
        let body = match body {
            ArrowBody::Expr(expr) => Body::Arrow { params, body: expr },
            ArrowBody::Block(stmts) => Body::Function { params, body: stmts },
        };
        self.make_function(id, name, body, dst, span.line);
    }

    /// Creates the function declared by a hoisted declaration in `dst`.
    pub(crate) fn func_decl_value(
        &mut self,
        start: u32,
        name: &str,
        params: &'a [Param],
        body: &'a [Stmt],
        line: u32,
        dst: Reg,
    ) {
        let id = self.t.func_of[&start];
        self.make_function(id, name, Body::Function { params, body }, dst, line);
    }

    // ── suspension ─────────────────────────────────────────────────────────────

    /// The delegation loop of `await` and `yield*` over the newest temporary `delegate`;
    /// the result replaces it.
    pub(crate) fn delegate(&mut self, delegate: Reg) {
        let value = self.alloc();
        debug_assert_eq!(value.index(), delegate.index() + 1);
        self.e().ad(Op::LOAD_NONE, value, ());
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

    fn await_to(&mut self, arg: &'a Expr, dst: Reg) {
        let value = self.expr(arg);
        self.free(value);
        let delegate = self.alloc();
        self.e().ad(Op::GET_AWAITABLE, delegate, value.reg);
        self.delegate(delegate);
        self.e().ad(Op::MOVE, dst, delegate);
        self.free_reg(delegate);
    }

    fn yield_to(&mut self, arg: Option<&'a Expr>, delegate: bool, dst: Reg) {
        if delegate {
            let Some(arg) = arg else {
                self.load_undefined(dst);
                return;
            };
            let value = self.expr(arg);
            self.free(value);
            let iterator = self.alloc();
            let site = self.e().iter_site(IterSite::YieldFrom);
            self.e().adx(Op::GET_ITER, iterator, value.reg, site);
            self.delegate(iterator);
            self.e().ad(Op::MOVE, dst, iterator);
            self.free_reg(iterator);
            return;
        }
        let value = match arg {
            Some(arg) => self.expr(arg),
            None => {
                let reg = self.alloc();
                self.load_undefined(reg);
                Val::temp(reg)
            }
        };
        self.free(value);
        let sent = self.alloc();
        self.e()
            .abc(Op::YIELD, value.reg, sent, Flags(YIELD_VALUE));
        self.e().ad(Op::MOVE, dst, sent);
        self.free_reg(sent);
    }

    /// Defines the members of an enum: `with` runs with the earlier members readable.
    pub(crate) fn with_enum<R>(&mut self, ctx: EnumCtx, with: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.u().enum_ctx.replace(ctx);
        let result = with(self);
        self.u().enum_ctx = saved;
        result
    }

}

/// The static name of `key` borrowed from the tree, for naming functions.
pub const fn prop_name(key: &PropKey) -> Option<&str> {
    match key {
        PropKey::Ident(name) | PropKey::Str(name) => Some(name),
        _ => None,
    }
}

/// The getter and setter for static key `name` among `props`.
fn accessor_pair<'a>(
    props: &'a [ObjectProp],
    name: &str,
) -> (Option<&'a ObjectProp>, Option<&'a ObjectProp>) {
    let mut getter = None;
    let mut setter = None;
    for prop in props {
        if let ObjectProp::Method { key, kind, .. } = prop
            && static_key(key).as_deref() == Some(name)
        {
            match kind {
                MethodKind::Get => getter = Some(prop),
                MethodKind::Set => setter = Some(prop),
                MethodKind::Method => {}
            }
        }
    }
    (getter, setter)
}
