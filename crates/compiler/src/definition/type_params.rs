//! PEP 695/696 type parameters (codegen.md §2.4.4): creating them inside a type-parameter
//! scope, their `__type_params__` tuple, the lazily evaluated units of bounds, constraints,
//! defaults and alias values, and `type` statements.

use abi::Op;
use frontend::ast::{Expr, ExprId, List, Name, PyStr, Stmt, StmtId, TypeParam};
use frontend::scope::ScopeKey;

use super::annotate::{format_guard, unpack_single};
use crate::closure::FunctionInput;
use crate::code::{Constant, Int, Intrinsic};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::expr;
use crate::operand::{Count, Reg};

/// Whether a lazily evaluated value may be `*Ts`, unpacked to its single item.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Starred {
    /// A `TypeVarTuple` default (`*Ts = *tuple[int, ...]`).
    Unpacked,
    /// Anything else: a starred expression is compiled as written.
    Plain,
}

/// Creates the type parameters `params` of `owner` in the current type-parameter scope and
/// binds each to its name, in order.
///
/// Each is the intrinsic's result (`TypeVar(name)`, `TypeVarWithBound(name, evaluate)`,
/// `TypeVarWithConstraints(name, evaluate)` for a tuple bound, `ParamSpec(name)`,
/// `TypeVarTuple(name)`), wrapped in `SetTypeParamDefault(param, evaluate)` when it has a
/// default. A parameter without a default after one with a default is CPython's compile
/// error.
pub fn declare(cx: &mut Compiler<'_>, owner: StmtId, params: List<TypeParam>) {
    let ast = cx.ast;
    let mut seen_default = false;
    for (index, &param) in (0..).zip(&ast[params]) {
        let location = cx.set_location(param.span());
        let value = if let Some(default) = param.default_value() {
            seen_default = true;
            let mut call = cx.open_call();
            let callee = cx.constant(Constant::Intrinsic(Intrinsic::SetTypeParamDefault));
            cx.materialize_reg(callee, call.callee());
            let slot = cx.call_arg(&mut call);
            let created = create(cx, owner, index, param);
            cx.materialize_reg(created, slot);
            let slot = cx.call_arg(&mut call);
            let starred = match param {
                TypeParam::TypeVarTuple { .. } => Starred::Unpacked,
                TypeParam::TypeVar { .. } | TypeParam::ParamSpec { .. } => Starred::Plain,
            };
            let evaluate = lazy_value(
                cx,
                ScopeKey::TypeParamDefault { owner, index },
                default,
                starred,
            );
            cx.materialize_reg(evaluate, slot);
            cx.finish_call(call, &[])
        } else {
            if seen_default {
                let name = &ast[param.name()];
                let message =
                    format!("non-default type parameter '{name}' follows default type parameter");
                cx.fail(param.span(), &message);
            }
            create(cx, owner, index, param)
        };
        cx.store_name(param.name(), value);
        cx.restore_location(location);
    }
}

/// Calls the intrinsic that makes type parameter `param` (number `index` of `owner`).
fn create(cx: &mut Compiler<'_>, owner: StmtId, index: u32, param: TypeParam) -> ExprDesc {
    let ast = cx.ast;
    let (intrinsic, bound) = match param {
        TypeParam::TypeVar {
            bound: Some(bound), ..
        } => {
            let constraints = matches!(ast[bound], Expr::Tuple { .. });
            let intrinsic = if constraints {
                Intrinsic::TypeVarWithConstraints
            } else {
                Intrinsic::TypeVarWithBound
            };
            (intrinsic, Some(bound))
        }
        TypeParam::TypeVar { bound: None, .. } => (Intrinsic::TypeVar, None),
        TypeParam::ParamSpec { .. } => (Intrinsic::ParamSpec, None),
        TypeParam::TypeVarTuple { .. } => (Intrinsic::TypeVarTuple, None),
    };
    let mut call = cx.open_call();
    let callee = cx.constant(Constant::Intrinsic(intrinsic));
    cx.materialize_reg(callee, call.callee());
    let slot = cx.call_arg(&mut call);
    let name = cx.constant(Constant::str(PyStr::new(&ast[param.name()])));
    cx.materialize_reg(name, slot);
    if let Some(bound) = bound {
        let slot = cx.call_arg(&mut call);
        let evaluate = lazy_value(
            cx,
            ScopeKey::TypeParamBound { owner, index },
            bound,
            Starred::Plain,
        );
        cx.materialize_reg(evaluate, slot);
    }
    cx.finish_call(call, &[])
}

/// The tuple of the type parameters `params`, loaded by name: `__type_params__`.
pub fn tuple(cx: &mut Compiler<'_>, params: List<TypeParam>) -> ExprDesc {
    let ast = cx.ast;
    let count = u32::try_from(params.len()).expect("type parameter counts fit u32");
    let items = cx.regs().reserve(count);
    for (index, &param) in (0..).zip(&ast[params]) {
        let value = cx.load_name(param.name());
        cx.materialize_reg(value, items.offset(index));
    }
    let tuple = cx
        .emit()
        .abc(Op::BUILD_TUPLE, Reg::PENDING, items, Count(count));
    cx.regs().release_to(items);
    ExprDesc::Reloc(tuple)
}

/// The function that evaluates `value` lazily, for scope `key`: a type-parameter bound,
/// constraints or default, or a type alias's value.
///
/// Like CPython's, it takes one parameter `.format` with the default `1` (`VALUE`), checks
/// it as an `__annotate__` function does and returns the value.
pub fn lazy_value(
    cx: &mut Compiler<'_>,
    key: ScopeKey,
    value: ExprId,
    starred: Starred,
) -> ExprDesc {
    let ast = cx.ast;
    let mut function = cx.begin_function();
    let defaults = cx.function_input(&mut function, FunctionInput::Defaults);
    let one = cx.emit().constant(Constant::Int(Int::Small(1)));
    let format_defaults = cx.constant(Constant::Tuple([one].into()));
    cx.materialize_reg(format_defaults, defaults);
    let code = cx.nested_unit(key, |cx| {
        cx.set_location(ast.span(value));
        format_guard(cx);
        let result = match ast[value] {
            Expr::Starred { value: item, .. } if starred == Starred::Unpacked => {
                let dst = cx.regs().alloc();
                unpack_single(cx, value, item, dst);
                ExprDesc::Temp(dst)
            }
            _ => expr::expr(cx, value),
        };
        cx.return_value(result);
    });
    cx.finish_function(function, code)
}

/// `type A[params] = value`: `TypeAlias('A', params, evaluate_value)` bound to `A`.
///
/// A generic alias is made inside its `TypeParams` unit, called at once, with the tuple of
/// its type parameters; a plain one directly, with `None`.
pub fn type_alias(cx: &mut Compiler<'_>, stmt: StmtId) {
    let ast = cx.ast;
    let Stmt::TypeAlias {
        name,
        type_params,
        value,
    } = ast[stmt]
    else {
        panic!("{:?} is not a type alias", ast[stmt]);
    };
    let Expr::Name { id: name, .. } = ast[name] else {
        panic!("a type alias is named by a Name");
    };
    let alias = if type_params.is_empty() {
        make_alias(cx, stmt, name, None, value)
    } else {
        let call = cx.open_call();
        let function = cx.begin_function();
        let code = cx.nested_unit(ScopeKey::TypeParams(stmt), |cx| {
            cx.set_location(ast.span(stmt));
            declare(cx, stmt, type_params);
            let alias = make_alias(cx, stmt, name, Some(type_params), value);
            cx.return_value(alias);
        });
        let generic = cx.finish_function(function, code);
        cx.materialize_reg(generic, call.callee());
        cx.finish_call(call, &[])
    };
    let location = cx.set_location(ast.span(stmt));
    cx.store_name(name, alias);
    cx.restore_location(location);
}

/// `TypeAlias(name, params or None, evaluate_value)`, the value a lazily evaluated unit.
fn make_alias(
    cx: &mut Compiler<'_>,
    stmt: StmtId,
    name: Name,
    params: Option<List<TypeParam>>,
    value: ExprId,
) -> ExprDesc {
    let ast = cx.ast;
    let mut call = cx.open_call();
    let callee = cx.constant(Constant::Intrinsic(Intrinsic::TypeAlias));
    cx.materialize_reg(callee, call.callee());
    let slot = cx.call_arg(&mut call);
    let text = cx.constant(Constant::str(PyStr::new(&ast[name])));
    cx.materialize_reg(text, slot);
    let slot = cx.call_arg(&mut call);
    let params = match params {
        Some(params) => tuple(cx, params),
        None => ExprDesc::None,
    };
    cx.materialize_reg(params, slot);
    let slot = cx.call_arg(&mut call);
    let evaluate = lazy_value(cx, ScopeKey::TypeAlias(stmt), value, Starred::Plain);
    cx.materialize_reg(evaluate, slot);
    cx.finish_call(call, &[])
}
