//! PEP 649/749 annotations (codegen.md §2.3.4): the `__annotate__` functions of functions,
//! modules and classes, the module prelude, `from __future__ import annotations`, and the
//! `format` check every lazily evaluated unit starts with.
//!
//! An `__annotate__` function takes one positional parameter, `format` (`.format` in the
//! symbol table, renamed in the code object as CPython does), rejects formats above
//! `VALUE_WITH_FAKE_GLOBALS` (2) with `NotImplementedError` and returns a fresh dict of the
//! annotations evaluated in the annotation scope. Under `from __future__ import annotations`
//! a function's values are their source text, and module and class bodies have no
//! `__annotate__`: like CPython they fill an `__annotations__` dict as they run.

use std::borrow::Cow;

use abi::{BranchSense, CommonConst, Op};
use frontend::ast::{CmpOp, Expr, ExprId, List, Name, PyStr, Stmt, StmtId};
use frontend::scope::{ScopeFlags, ScopeKey};

use super::namespace;
use super::unparse::annotation_text;
use crate::code::{CodeUnit, Constant, Int, Location};
use crate::desc::ExprDesc;
use crate::driver::{Compiler, UnitKind};
use crate::expr;
use crate::operand::{Count, Flags, Reg};
use crate::opflags::RAISE_EXC;

/// `VALUE_WITH_FAKE_GLOBALS`: the highest `format` an `__annotate__` function accepts.
const VALUE_WITH_FAKE_GLOBALS: i16 = 2;
/// The set of executed conditional annotations of a module or class body.
const CONDITIONAL: &str = "__conditional_annotations__";

/// One entry of an annotation dict: the annotated name (`None` for `return`) and its
/// annotation.
type Entry = (Option<Name>, ExprId);

/// Where the `__annotate__` function of a module or class body finds the indices of the
/// conditional annotations that ran.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Conditions {
    /// Every annotation is included.
    None,
    /// The module global `__conditional_annotations__` (`LOAD_GLOBAL`).
    Module,
    /// The class's `__conditional_annotations__` cell, closed over (`LOAD_CELL`).
    Class,
}

/// The `__annotate__` function of `def` statement `stmt`, or `None` when nothing is annotated.
///
/// Keys in CPython 3.15's order (`codegen_annotations_in_scope`): positional-only
/// parameters, positional-or-keyword parameters, `*args`, keyword-only parameters,
/// `**kwargs`, then `return`; parameter names are mangled. One `BUILD_DICT` of all pairs.
pub fn function_annotations(cx: &mut Compiler<'_>, stmt: StmtId) -> Option<CodeUnit> {
    let ast = cx.ast;
    let (Stmt::FunctionDef { args, returns, .. } | Stmt::AsyncFunctionDef { args, returns, .. }) =
        ast[stmt]
    else {
        panic!("{:?} is not a def", ast[stmt]);
    };
    let args = ast[args];
    let parameters = ast[args.posonlyargs]
        .iter()
        .chain(&ast[args.args])
        .chain(&args.vararg)
        .chain(&ast[args.kwonlyargs])
        .chain(&args.kwarg);
    let mut entries: Vec<Entry> = parameters
        .filter_map(|parameter| {
            parameter
                .annotation
                .map(|annotation| (Some(parameter.arg), annotation))
        })
        .collect();
    entries.extend(returns.map(|annotation| (None, annotation)));
    if entries.is_empty() {
        return None;
    }
    let span = ast.span(stmt);
    let code = cx.nested_unit(ScopeKey::Annotations(stmt), |cx| {
        cx.set_location(span);
        annotate_prologue(cx);
        let dict = all_annotations(cx, &entries);
        cx.return_value(dict);
    });
    Some(code)
}

/// The module's annotation set-up, at the start of its body (CPython's order):
///
/// ```text
/// __annotate__ = <__annotate__>                  annotated names, no future import
/// __conditional_annotations__ = set()            HAS_CONDITIONAL_ANNOTATIONS
/// ```
///
/// Under `from __future__ import annotations`: `__conditional_annotations__ = set()` when
/// the scope has it, then `__annotations__ = {}` unless the namespace has one, when the body
/// annotates anything (CPython's `SETUP_ANNOTATIONS`). The annotated statements are the
/// module unit's (`Compiler::annotated_statements`), which `_body` holds.
pub fn annotations_prelude(cx: &mut Compiler<'_>, key: ScopeKey, _body: List<StmtId>) {
    let line = cx.unit().first_line;
    let location = cx.emit().set_location(Location::line(line));
    let annotated = cx.symbols.scope_for(key).is_some();
    if cx.future_annotations() {
        conditional_set(cx);
        if annotated {
            setup_annotations(cx);
        }
    } else {
        if let Some(annotate) = deferred_annotations(cx, key) {
            namespace::store(cx, "__annotate__", annotate);
        }
        conditional_set(cx);
    }
    cx.restore_location(location);
}

/// `__conditional_annotations__ = set()` in a module whose scope has
/// `HAS_CONDITIONAL_ANNOTATIONS`.
fn conditional_set(cx: &mut Compiler<'_>) {
    if !cx
        .scope()
        .flags
        .contains(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS)
    {
        return;
    }
    let set = cx.regs().alloc();
    cx.emit().abc(Op::BUILD_SET, set, set, Count(0));
    namespace::store(cx, CONDITIONAL, ExprDesc::Temp(set));
}

/// CPython's `SETUP_ANNOTATIONS` in a module or class body: `__annotations__ = {}` unless the
/// namespace mapping already has the key.
///
/// ```text
///       LOAD_CONST k, '__annotations__'
///       LOAD_LOCALS m
///       BR_CMP_VV k, m, IN|IfTrue -> done
///       BUILD_DICT d, d, #0
///       STORE_NAME d, '__annotations__'
/// done:
/// ```
pub fn setup_annotations(cx: &mut Compiler<'_>) {
    let done = cx.label();
    let key = cx.constant(Constant::str(PyStr::new("__annotations__")));
    let key = cx.materialize_next_reg(key);
    let mapping = cx.regs().alloc();
    cx.emit().ad(Op::LOAD_LOCALS, mapping, ());
    cx.branch_compare(
        CmpOp::In,
        ExprDesc::Temp(key),
        ExprDesc::Temp(mapping),
        BranchSense::IfTrue,
        done,
    );
    let dict = cx.regs().alloc();
    cx.emit().abc(Op::BUILD_DICT, dict, dict, Count(0));
    namespace::store(cx, "__annotations__", ExprDesc::Temp(dict));
    cx.bind(done);
}

/// A simple-name annotated assignment of a module or class body under
/// `from __future__ import annotations`: `__annotations__['<mangled name>'] = '<source text>'`.
///
/// It replaces the `__conditional_annotations__` record of the deferred evaluation; the
/// statement's value, if any, has been assigned already.
pub fn future_annotation(cx: &mut Compiler<'_>, stmt: StmtId) {
    let ast = cx.ast;
    let Stmt::AnnAssign {
        target, annotation, ..
    } = ast[stmt]
    else {
        panic!("{:?} is not an annotated assignment", ast[stmt]);
    };
    let Expr::Name { id, .. } = ast[target] else {
        panic!("{:?} is not a simple annotation target", ast[target]);
    };
    let text = annotation_text(ast, annotation);
    let value = cx.constant(Constant::str(PyStr::new(&text)));
    let annotations = namespace::load(cx, "__annotations__");
    let annotations = cx.pin(annotations);
    let key = cx.mangled(id);
    let key = cx.constant(Constant::str(PyStr::new(&key)));
    cx.store_item(annotations, key, value);
}

/// The `__annotate__` function of the current module or class body (`key` is its
/// `ModuleAnnotations` / `Annotations(class)` scope), or `None` when no simple name is
/// annotated. Its value is the function object.
///
/// Without conditional annotations the dict is one `BUILD_DICT` of all pairs. Otherwise each
/// entry `i` (its `Compiler::annotation_index`, which the statement recorded when it ran) is
/// added only if `i in __conditional_annotations__`:
///
/// ```text
///       BUILD_DICT d, d, #0
///       LOAD_SMALLINT t, i;  <the set> s;  BR_CMP_VV t, s, IN|IfFalse -> skip
///       <value> v;  LOAD_CONST k, 'name';  DICT_SET d, k, v
/// skip: …
///       RETURN d
/// ```
pub fn deferred_annotations(cx: &mut Compiler<'_>, key: ScopeKey) -> Option<ExprDesc> {
    let ast = cx.ast;
    let statements = cx.annotated_statements().to_vec();
    if statements.is_empty() {
        return None;
    }
    let entries: Vec<Entry> = statements
        .iter()
        .map(|&stmt| match ast[stmt] {
            Stmt::AnnAssign {
                target: name,
                annotation,
                ..
            } => match ast[name] {
                Expr::Name { id, .. } => (Some(id), annotation),
                other => panic!("{other:?} is not a simple annotation target"),
            },
            other => panic!("{other:?} is not an annotated assignment"),
        })
        .collect();
    let conditions = if !cx
        .scope()
        .flags
        .contains(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS)
    {
        Conditions::None
    } else if cx.unit().kind == UnitKind::Class {
        Conditions::Class
    } else {
        Conditions::Module
    };
    let line = cx.unit().first_line;
    let code = cx.nested_unit(key, |cx| {
        cx.emit().set_location(Location::line(line));
        annotate_prologue(cx);
        let dict = if conditions == Conditions::None {
            all_annotations(cx, &entries)
        } else {
            executed_annotations(cx, &statements, &entries, conditions)
        };
        cx.emit().set_location(Location::line(line));
        cx.return_value(dict);
    });
    let function = cx.begin_function();
    Some(cx.finish_function(function, code))
}

/// One `BUILD_DICT` of every entry: keys and values in a pairs window.
fn all_annotations(cx: &mut Compiler<'_>, entries: &[Entry]) -> ExprDesc {
    let count = u32::try_from(entries.len()).expect("annotation counts fit u32");
    let pairs = cx.regs().reserve(2 * count);
    for (index, &(name, annotation)) in (0..).zip(entries) {
        let key = entry_key(cx, name);
        cx.materialize_reg(key, pairs.offset(2 * index));
        annotation_value(cx, annotation, pairs.offset(2 * index + 1));
    }
    let dict = cx
        .emit()
        .abc(Op::BUILD_DICT, Reg::PENDING, pairs, Count(count));
    cx.regs().release_to(pairs);
    ExprDesc::Reloc(dict)
}

/// The dict of the entries whose statements ran: each tested against
/// `__conditional_annotations__`, then added with `DICT_SET` (value, then key, as CPython).
fn executed_annotations(
    cx: &mut Compiler<'_>,
    statements: &[StmtId],
    entries: &[Entry],
    conditions: Conditions,
) -> ExprDesc {
    let ast = cx.ast;
    let dict = cx.regs().alloc();
    cx.emit().abc(Op::BUILD_DICT, dict, dict, Count(0));
    for (index, (&stmt, &(name, annotation))) in (0..).zip(statements.iter().zip(entries)) {
        let location = cx.set_location(ast.span(stmt));
        let skip = cx.label();
        let index = cx.int(Int::Small(index));
        let index = cx.materialize_next_reg(index);
        let set = match conditions {
            Conditions::Class => {
                let cell = cx
                    .cell(CONDITIONAL)
                    .expect("a class's __annotate__ closes over the set");
                ExprDesc::Reloc(cx.emit().ad(Op::LOAD_CELL, Reg::PENDING, cell))
            }
            Conditions::Module | Conditions::None => {
                let name = namespace::synthetic(cx, CONDITIONAL);
                cx.load_name(name)
            }
        };
        cx.branch_compare(
            CmpOp::In,
            ExprDesc::Temp(index),
            set,
            BranchSense::IfFalse,
            skip,
        );
        let value = cx.regs().alloc();
        annotation_value(cx, annotation, value);
        let key = entry_key(cx, name);
        let key = cx.materialize_next_reg(key);
        cx.emit().abc(Op::DICT_SET, dict, key, value);
        cx.regs().free(key);
        cx.regs().free(value);
        cx.bind(skip);
        cx.restore_location(location);
    }
    ExprDesc::Temp(dict)
}

/// The key of an annotation entry: the mangled name, or `'return'`.
fn entry_key(cx: &mut Compiler<'_>, name: Option<Name>) -> ExprDesc {
    let key = name.map_or(Cow::Borrowed("return"), |name| cx.mangled(name));
    cx.constant(Constant::str(PyStr::new(&key)))
}

/// The start of an `__annotate__` function: names its parameter `format` and checks it.
pub fn annotate_prologue(cx: &mut Compiler<'_>) {
    let format = format_parameter(cx);
    cx.set_slot_name(format, "format");
    format_guard(cx);
}

/// `if format > 2: raise NotImplementedError`, the start of every `__annotate__` function and
/// of every lazily evaluated type-parameter bound, constraint, default and alias value.
///
/// ```text
///       BR_CMP_VK format, K=2, GT|IfFalse -> body
///       LOAD_COMMON_CONST t, NotImplementedError
///       RAISE t, t, EXC
/// body:
/// ```
pub fn format_guard(cx: &mut Compiler<'_>) {
    let format = format_parameter(cx);
    let body = cx.label();
    let limit = ExprDesc::SmallInt(VALUE_WITH_FAKE_GLOBALS);
    cx.branch_compare(
        CmpOp::Gt,
        ExprDesc::Slot(format),
        limit,
        BranchSense::IfFalse,
        body,
    );
    let error = cx.regs().alloc();
    cx.emit().ad(
        Op::LOAD_COMMON_CONST,
        error,
        Flags(CommonConst::NotImplementedError as u32),
    );
    cx.emit().abc(Op::RAISE, error, error, Flags(RAISE_EXC));
    cx.regs().free(error);
    cx.bind(body);
}

/// The slot of a lazily evaluated unit's only parameter, `.format`.
fn format_parameter(cx: &Compiler<'_>) -> Reg {
    Reg::new(cx.unit().slot_base)
}

/// Evaluates annotation `annotation` into `dst`: its source text under
/// `from __future__ import annotations`, else its value, a starred annotation
/// (`*args: *Ts`) being unpacked to its single item as CPython does.
pub fn annotation_value(cx: &mut Compiler<'_>, annotation: ExprId, dst: Reg) {
    let ast = cx.ast;
    if cx.future_annotations() {
        let text = annotation_text(ast, annotation);
        let text = cx.constant(Constant::str(PyStr::new(&text)));
        cx.materialize_reg(text, dst);
    } else if let Expr::Starred { value, .. } = ast[annotation] {
        unpack_single(cx, annotation, value, dst);
    } else {
        expr::expr_to(cx, annotation, dst);
    }
}

/// `*value` where exactly one item is wanted (`[dst] = [*value]`): `UNPACK dst, v, #1`, so a
/// value that does not hold exactly one item raises CPython's unpacking errors.
pub fn unpack_single(cx: &mut Compiler<'_>, starred: ExprId, value: ExprId, dst: Reg) {
    let ast = cx.ast;
    let value = expr::expr(cx, value);
    let location = cx.set_location(ast.span(starred));
    let value = cx.materialize_any_reg(value);
    cx.release(value);
    cx.emit().abc(Op::UNPACK, dst, value.reg(), Count(1));
    cx.restore_location(location);
}
