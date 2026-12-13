//! Call-window staging; positional expressions precede keyword expressions, as in CPython.

use abi::Op;
use frontend::ast::{Expr, ExprId, Keyword, List, Name, PyStr};

use crate::code::Constant;
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::operand::{Count, Reg};
use crate::regs::CallWindow;

use super::{display, expr, expr_to, super_attr};

/// `codegen_validate_keywords`: a keyword name given twice is a `SyntaxError` at its
/// second occurrence.
fn validate_keywords(cx: &mut Compiler<'_>, keywords: List<Keyword>) {
    let ast = cx.ast;
    let keywords = &ast[keywords];
    for (index, keyword) in keywords.iter().enumerate() {
        let Some(name) = keyword.arg else {
            continue;
        };
        if let Some(other) = keywords[index + 1..]
            .iter()
            .find(|other| other.arg.is_some_and(|arg| ast[arg] == ast[name]))
        {
            let message = format!("keyword argument repeated: {}", &ast[name]);
            cx.fail(other.span, &message);
            return;
        }
    }
}

/// Opens a call, using method lookup for attribute calls without unpacking.
pub(super) fn call(
    cx: &mut Compiler<'_>,
    func: ExprId,
    args: List<ExprId>,
    keywords: List<Keyword>,
) -> ExprDesc {
    validate_keywords(cx, keywords);
    let ast = cx.ast;
    if let &[list] = &ast[args]
        && matches!(ast[list], Expr::ListComp { .. })
        && ast[keywords].is_empty()
        && let Expr::Name { id, .. } = ast[func]
        && &ast[id] == "len"
        && let Some(result) = crate::definition::try_count_list(cx, func, list)
    {
        return result;
    }
    let mut call = cx.open_call();
    if ast[keywords].iter().all(|keyword| keyword.arg.is_some())
        && !ast[args]
            .iter()
            .any(|&id| matches!(ast[id], Expr::Starred { .. }))
        && let Expr::Attribute { value, attr, .. } = ast[func]
    {
        let slot = cx.call_arg(&mut call);
        if let Some(super_call) = super_attr::optimizable(cx, value, attr) {
            super_attr::load_method(cx, &mut call, super_call, attr, ast.span(func));
            return arguments(cx, call, args, None, keywords);
        }
        // A local (or other settled register) is read in place; LOAD_METHOD itself stores
        // the receiver or NoSelf into the slot.
        let receiver = match expr(cx, value) {
            ExprDesc::Slot(reg) => reg,
            other => {
                cx.materialize_reg(other, slot);
                slot
            }
        };
        let previous = cx.set_location(ast.span(func));
        cx.load_method(&mut call, receiver, attr);
        cx.restore_location(previous);
    } else {
        expr_to(cx, func, call.callee());
    }
    let result = arguments(cx, call, args, None, keywords);
    if cx.ui_pubsub()
        && let Expr::Attribute { value, attr, .. } = ast[func]
        && crate::ui_pubsub::is_mutating_method(&ast[attr])
    {
        let result = cx.pin(result);
        cx.emit_ui_pub_expr_mutation(value);
        return result;
    }
    result
}

/// Stages remaining arguments and emits the matching call instruction.
pub(super) fn arguments(
    cx: &mut Compiler<'_>,
    mut call: CallWindow,
    args: List<ExprId>,
    injected: Option<Name>,
    keywords: List<Keyword>,
) -> ExprDesc {
    validate_keywords(cx, keywords);
    let ast = cx.ast;
    let expanded = ast[args]
        .iter()
        .any(|&id| matches!(ast[id], Expr::Starred { .. }))
        || ast[keywords].iter().any(|keyword| keyword.arg.is_none());
    if !expanded {
        for &id in &ast[args] {
            let slot = cx.call_arg(&mut call);
            expr_to(cx, id, slot);
        }
        if let Some(name) = injected {
            let slot = cx.call_arg(&mut call);
            let value = cx.load_name(name);
            cx.materialize_reg(value, slot);
        }
        let mut names = Vec::with_capacity(ast[keywords].len());
        for keyword in &ast[keywords] {
            names.push(keyword.arg.expect("plain call keywords have names"));
            let slot = cx.call_arg(&mut call);
            expr_to(cx, keyword.value, slot);
        }
        return cx.finish_call(call, &names);
    }

    if injected.is_none()
        && call.args() == 0
        && ast[args].len() == 1
        && let Expr::Starred { value, .. } = ast[ast[args][0]]
    {
        // Leave conversion to CALL_EX: f(*1) has a callee-specific error message.
        let slot = cx.call_arg(&mut call);
        expr_to(cx, value, slot);
    } else {
        let leading = ast[args]
            .iter()
            .take_while(|&&id| !matches!(ast[id], Expr::Starred { .. }))
            .count();
        for &id in &ast[args][..leading] {
            let slot = cx.call_arg(&mut call);
            expr_to(cx, id, slot);
        }
        cx.pack_positional(&mut call);
        for &id in &ast[args][leading..] {
            let (value, op) = match ast[id] {
                Expr::Starred { value, .. } => (value, Op::LIST_EXTEND),
                _ => (id, Op::LIST_APPEND),
            };
            display::append(cx, call.base(), value, op);
        }
    }

    if let Some(name) = injected {
        let value = cx.load_name(name);
        let value = cx.materialize_any_reg(value);
        cx.release(value);
        cx.emit().ad(Op::LIST_APPEND, call.base(), value.reg());
    }
    let pack = cx.call_arg(&mut call);
    if ast[keywords].is_empty() {
        cx.materialize_reg(ExprDesc::None, pack);
    } else {
        let leading = ast[keywords]
            .iter()
            .take_while(|keyword| keyword.arg.is_some())
            .count();
        let initial = keyword_dict(cx, &ast[keywords][..leading]);
        cx.materialize_reg(initial, pack);
        let mut index = leading;
        while index < ast[keywords].len() {
            let keyword = ast[keywords][index];
            if keyword.arg.is_none() {
                display::append(cx, pack, keyword.value, Op::DICT_MERGE);
                index += 1;
            } else {
                let count = ast[keywords][index..]
                    .iter()
                    .take_while(|keyword| keyword.arg.is_some())
                    .count();
                let additions = keyword_dict(cx, &ast[keywords][index..index + count]);
                let additions = cx.materialize_any_reg(additions);
                cx.release(additions);
                cx.emit().ad(Op::DICT_MERGE, pack, additions.reg());
                index += count;
            }
        }
    }
    cx.finish_call_ex(call)
}

fn keyword_dict(cx: &mut Compiler<'_>, keywords: &[Keyword]) -> ExprDesc {
    let ast = cx.ast;
    if !keywords.is_empty() && keywords.len() <= abi::MAX_INLINE_DICT_VALUES {
        // validate_keywords checked uniqueness. Keep every ** merge (and its
        // duplicate-key exception) at exactly the same point in the call.
        return display::fixed_pairs(cx, keywords.iter().map(|keyword| {
            (PyStr::new(&ast[keyword.arg.expect("a named keyword")]), keyword.value)
        }));
    }
    let start = cx.regs().top();
    for keyword in keywords {
        let key = cx.constant(Constant::str(PyStr::new(
            &ast[keyword.arg.expect("a named keyword")],
        )));
        let slot = cx.regs().alloc();
        cx.materialize_reg(key, slot);
        let slot = cx.regs().alloc();
        expr_to(cx, keyword.value, slot);
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(cx.emit().abc(
        Op::BUILD_DICT,
        Reg::PENDING,
        start,
        Count(keywords.len() as u32),
    ))
}
