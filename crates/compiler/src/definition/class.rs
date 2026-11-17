//! Class definitions (codegen.md §2.4.3) and generic classes (§2.4.4).
//!
//! `class C(bases, **keywords): body` calls `__build_class__(body_function, 'C', *bases,
//! **keywords)` in an ordinary call window; the body function runs the class-body unit with
//! the namespace in slot 0. A generic class does the same inside its type-parameter unit,
//! with `Generic[*.type_params]` appended to the bases, and that unit returns the class.

use abi::Op;
use frontend::ast::{ExprId, Keyword, List, Name, PyStr, Stmt, StmtId, TypeParam};
use frontend::scope::{ScopeFlags, ScopeKey};

use super::annotate::{deferred_annotations, setup_annotations};
use super::docstring::doc_constant;
use super::function::{apply_decorators, open_decorators};
use super::{namespace, type_params};
use crate::code::{ConstIdx, Constant, Int, Intrinsic, Location};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::operand::{Count, Reg};
use crate::regs::CallWindow;
use crate::{expr, stmt};

/// The global site name `LOAD_BUILD_CLASS` reads.
const BUILD_CLASS: &str = "__build_class__";
/// The type-parameter unit's local holding the tuple of type parameters.
const TYPE_PARAMS: &str = ".type_params";
/// The type-parameter unit's local holding `Generic[*.type_params]`.
const GENERIC_BASE: &str = ".generic_base";

/// The parts of a `class` statement.
#[derive(Clone, Copy, Debug)]
struct Class {
    name: Name,
    bases: List<ExprId>,
    keywords: List<Keyword>,
    body: List<StmtId>,
    decorators: List<ExprId>,
    type_params: List<TypeParam>,
}

impl Class {
    fn of(cx: &Compiler<'_>, stmt: StmtId) -> Self {
        match cx.ast[stmt] {
            Stmt::ClassDef {
                name,
                bases,
                keywords,
                body,
                decorator_list,
                type_params,
            } => Self {
                name,
                bases,
                keywords,
                body,
                decorators: decorator_list,
                type_params,
            },
            other => panic!("{other:?} is not a class"),
        }
    }
}

/// `class`: the class built by `__build_class__`, decorated, bound to its name.
pub fn class_def(cx: &mut Compiler<'_>, stmt: StmtId) {
    let ast = cx.ast;
    let class = Class::of(cx, stmt);
    let decorators = open_decorators(cx, class.decorators);
    let value = if class.type_params.is_empty() {
        plain(cx, stmt, class)
    } else {
        generic(cx, stmt, class)
    };
    let value = apply_decorators(cx, decorators, value);
    let location = cx.set_location(ast.span(stmt));
    cx.store_name(class.name, value);
    cx.restore_location(location);
}

/// A class without type parameters: the bases and keywords are staged by `expr::call_args`
/// after the body function and the name (`CALL`, `CALL_KW` or, with `*`/`**`, `CALL_EX`).
fn plain(cx: &mut Compiler<'_>, stmt: StmtId, class: Class) -> ExprDesc {
    let ast = cx.ast;
    let location = cx.set_location(ast.span(stmt));
    let call = stage_build_class(cx, stmt, class);
    let value = expr::call_args(cx, call, class.bases, None, class.keywords);
    cx.restore_location(location);
    value
}

/// Opens `__build_class__`'s call window and stages its first two arguments: the body
/// function (with the closure cells the body needs) and the class name.
fn stage_build_class(cx: &mut Compiler<'_>, stmt: StmtId, class: Class) -> CallWindow {
    let ast = cx.ast;
    let mut call = cx.open_call();
    let site = cx.emit().global_site(BUILD_CLASS);
    cx.emit().ad(Op::LOAD_BUILD_CLASS, call.callee(), site);
    let slot = cx.call_arg(&mut call);
    let function = cx.begin_function();
    let code = cx.nested_unit(ScopeKey::Class(stmt), |cx| class_body(cx, class, stmt));
    let body = cx.finish_function(function, code);
    cx.materialize_reg(body, slot);
    let slot = cx.call_arg(&mut call);
    let name = cx.constant(Constant::str(PyStr::new(&ast[class.name])));
    cx.materialize_reg(name, slot);
    call
}

/// A generic class: its `TypeParams` unit, called at once, creates the type parameters and
/// returns the class.
fn generic(cx: &mut Compiler<'_>, stmt: StmtId, class: Class) -> ExprDesc {
    let call = cx.open_call();
    let function = cx.begin_function();
    let code = cx.nested_unit(ScopeKey::TypeParams(stmt), |cx| {
        generic_body(cx, stmt, class);
    });
    let generic = cx.finish_function(function, code);
    cx.materialize_reg(generic, call.callee());
    cx.finish_call(call, &[])
}

/// The body of a generic class's `TypeParams` unit, CPython's order:
///
/// ```text
/// … the type parameters, created and bound …
/// .type_params = (T, …)
/// window: __build_class__, body function, name
/// .generic_base = SubscriptGeneric(.type_params)
/// … bases …, .generic_base, … keywords …;  CALL / CALL_KW / CALL_EX   (expr::call_args)
/// RETURN class
/// ```
fn generic_body(cx: &mut Compiler<'_>, stmt: StmtId, class: Class) {
    let ast = cx.ast;
    cx.set_location(ast.span(stmt));
    type_params::declare(cx, stmt, class.type_params);
    let params = type_params::tuple(cx, class.type_params);
    cx.store_name(namespace::synthetic(cx, TYPE_PARAMS), params);
    let call = stage_build_class(cx, stmt, class);
    let generic_base = subscript_generic(cx);
    cx.store_name(namespace::synthetic(cx, GENERIC_BASE), generic_base);
    let generic_base = namespace::synthetic(cx, GENERIC_BASE);
    let built = expr::call_args(cx, call, class.bases, Some(generic_base), class.keywords);
    cx.return_value(built);
}

/// `SubscriptGeneric(.type_params)`: `typing.Generic[*type_params]`.
fn subscript_generic(cx: &mut Compiler<'_>) -> ExprDesc {
    let mut call = cx.open_call();
    let callee = cx.constant(Constant::Intrinsic(Intrinsic::SubscriptGeneric));
    cx.materialize_reg(callee, call.callee());
    let slot = cx.call_arg(&mut call);
    let params = cx.load_name(namespace::synthetic(cx, TYPE_PARAMS));
    cx.materialize_reg(params, slot);
    cx.finish_call(call, &[])
}

/// The class-body unit (slot 0 is the namespace), CPython's `codegen_class_body` order:
///
/// ```text
/// __module__ = __name__; __qualname__ = '…'; __firstlineno__ = n
/// [__type_params__ = .type_params]                    generic class
/// [__classdict__ cell = the namespace]                NEEDS_CLASSDICT
/// [__conditional_annotations__ cell = set()]          HAS_CONDITIONAL_ANNOTATIONS
/// [__annotations__ = {} unless present]               future annotations, annotated body
/// [__doc__ = '…']
/// … body …
/// [__annotate_func__ = <__annotate__>]                annotated names, no future import
/// __static_attributes__ = ('a', …)
/// [__classdictcell__ = the __classdict__ cell]        NEEDS_CLASSDICT
/// [__classcell__ = the __class__ cell; return it]     NEEDS_CLASS_CLOSURE
/// ```
fn class_body(cx: &mut Compiler<'_>, class: Class, stmt: StmtId) {
    let ast = cx.ast;
    let flags = cx.scope().flags;
    let first_line = cx.unit().first_line;
    cx.emit().set_location(Location::line(first_line));
    let module = namespace::load(cx, "__name__");
    namespace::store(cx, "__module__", module);
    let qualname = cx.unit().qualname.clone();
    let qualname = cx.constant(Constant::str(PyStr::new(&qualname)));
    namespace::store(cx, "__qualname__", qualname);
    let line = cx.int(Int::Small(i64::from(first_line)));
    namespace::store(cx, "__firstlineno__", line);
    if !class.type_params.is_empty() {
        let params = cx.load_name(namespace::synthetic(cx, TYPE_PARAMS));
        namespace::store(cx, "__type_params__", params);
    }
    if flags.contains(ScopeFlags::NEEDS_CLASSDICT) {
        let mapping = cx.regs().alloc();
        cx.emit().ad(Op::LOAD_LOCALS, mapping, ());
        store_class_cell(cx, "__classdict__", mapping);
    }
    if flags.contains(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS) {
        let set = cx.regs().alloc();
        cx.emit().abc(Op::BUILD_SET, set, set, Count(0));
        store_class_cell(cx, "__conditional_annotations__", set);
    }
    let annotations = ScopeKey::Annotations(stmt);
    if cx.future_annotations() && cx.symbols.scope_for(annotations).is_some() {
        setup_annotations(cx);
    }
    if let Some((doc_stmt, doc)) = cx.docstring(class.body) {
        let location = cx.set_location(ast.span(doc_stmt));
        let doc = ExprDesc::Const(doc_constant(cx, doc));
        namespace::store(cx, "__doc__", doc);
        cx.restore_location(location);
    }
    let docstring = crate::driver::docstring(ast, class.body).is_some();
    stmt::unit_body(cx, class.body, docstring);
    cx.emit().set_location(Location::line(first_line));
    if !cx.future_annotations()
        && let Some(annotate) = deferred_annotations(cx, annotations)
    {
        namespace::store(cx, "__annotate_func__", annotate);
    }
    // The rest is artificial: CPython gives it no position.
    cx.emit().set_location(Location::NONE);
    let attributes = static_attributes(cx);
    namespace::store(cx, "__static_attributes__", attributes);
    if flags.contains(ScopeFlags::NEEDS_CLASSDICT) {
        let cell = cell_reference(cx, "__classdict__");
        namespace::store(cx, "__classdictcell__", ExprDesc::Temp(cell));
    }
    if flags.contains(ScopeFlags::NEEDS_CLASS_CLOSURE) {
        let cell = cell_reference(cx, "__class__");
        namespace::store(cx, "__classcell__", ExprDesc::Slot(cell));
        cx.emit().ad(Op::RETURN, cell, ());
        cx.regs().free(cell);
    }
}

/// `STORE_CELL` of the temporary `value` (released) into hidden class cell `name`.
fn store_class_cell(cx: &mut Compiler<'_>, name: &str, value: Reg) {
    let cell = cx
        .cell(name)
        .unwrap_or_else(|| panic!("a class body that needs it has a `{name}` cell"));
    cx.emit().ad(Op::STORE_CELL, cell, value);
    cx.regs().free(value);
}

/// `CELL_REF t, U name`: the hidden class cell `name` itself, in a new temporary.
fn cell_reference(cx: &mut Compiler<'_>, name: &str) -> Reg {
    let cell = cx
        .cell(name)
        .unwrap_or_else(|| panic!("a class body that needs it has a `{name}` cell"));
    let reg = cx.regs().alloc();
    cx.emit().ad(Op::CELL_REF, reg, cell);
    reg
}

/// `__static_attributes__`: the sorted names of the `self.<name> = …` stores in the class's
/// methods, as a tuple constant.
fn static_attributes(cx: &mut Compiler<'_>) -> ExprDesc {
    let names = cx.take_static_attributes();
    let items: Box<[ConstIdx]> = names
        .iter()
        .map(|name| cx.emit().constant(Constant::str(PyStr::new(name))))
        .collect();
    cx.constant(Constant::Tuple(items))
}
