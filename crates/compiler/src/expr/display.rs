//! Display windows and incremental unpacking.

use abi::{CommonConst, Op};
use frontend::ast::{Constant as Literal, Expr, ExprId, PyStr};

use crate::code::Constant;
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::names::Access;
use crate::operand::{Count, Flags, Reg};

use super::{expr, expr_to};

/// Evaluates consecutive elements and emits a builder over their register window.
pub(super) fn window(cx: &mut Compiler<'_>, elements: &[ExprId], op: Op) -> ExprDesc {
    // `BUILD_SET` hashes, which may run Python that rebinds a later local through
    // `frame.f_locals` before the builder reads it; only the non-reentrant builders read in place.
    if op != Op::BUILD_SET
        && let Some(first) = local_run(cx, elements)
    {
        return ExprDesc::Reloc(cx.emit().abc(
            op,
            Reg::PENDING,
            first,
            Count(elements.len() as u32),
        ));
    }
    let start = cx.regs().top();
    for &element in elements {
        let dst = cx.regs().alloc();
        expr_to(cx, element, dst);
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(
        cx.emit()
            .abc(op, Reg::PENDING, start, Count(elements.len() as u32)),
    )
}

/// The first slot when every element is a fast local proven bound and the locals occupy
/// consecutive slots in element order (`(dx, dy, dz)`, `[a]`): the builder then reads its
/// window in place instead of copying each local into temporaries.
///
/// Reading a bound local has no effect and cannot raise, so reading them all at the builder
/// is the same as reading them one by one; no walrus can rebind one in between because every
/// element is a bare name.
fn local_run(cx: &mut Compiler<'_>, elements: &[ExprId]) -> Option<Reg> {
    let ast = cx.ast;
    let mut first: Option<Reg> = None;
    for (offset, &element) in elements.iter().enumerate() {
        let Expr::Name { id, .. } = ast[element] else {
            return None;
        };
        if &ast[id] == "__debug__" {
            return None;
        }
        let Access::Fast(reg) = cx.resolve(id).access else {
            return None;
        };
        if !cx.emit().is_bound(reg) {
            return None;
        }
        let start = *first.get_or_insert(reg);
        if reg.index() != start.index() + offset as u32 {
            return None;
        }
    }
    first
}

/// Elements of one builder window in a display too large for a single window: larger
/// displays build in steps (`LIST_EXTEND`, `SET_UPDATE`, `DICT_UPDATE`), as CPython's code
/// generator does past `_PY_STACK_USE_GUIDELINE`, so they never need more registers than
/// the encoding can address ([`crate::code::MAX_FRAMESIZE`]).
const DISPLAY_CHUNK: usize = 4096;

/// Builds a list, tuple or set, including iterable unpacking.
pub(super) fn sequence(cx: &mut Compiler<'_>, elements: &[ExprId], op: Op) -> ExprDesc {
    let ast = cx.ast;
    let Some(first_star) = elements
        .iter()
        .position(|&id| matches!(ast[id], Expr::Starred { .. }))
    else {
        if elements.len() > DISPLAY_CHUNK {
            return chunked(cx, elements, op);
        }
        return window(cx, elements, op);
    };
    let build = if op == Op::BUILD_TUPLE {
        Op::BUILD_LIST
    } else {
        op
    };
    let initial = if first_star > DISPLAY_CHUNK {
        chunked(cx, &elements[..first_star], build)
    } else {
        window(cx, &elements[..first_star], build)
    };
    let result = cx.materialize_next_reg(initial);
    for &element in &elements[first_star..] {
        let (value, update) = match ast[element] {
            Expr::Starred { value, .. } => (
                value,
                if build == Op::BUILD_SET {
                    Op::SET_UPDATE
                } else {
                    Op::LIST_EXTEND
                },
            ),
            _ => (
                element,
                if build == Op::BUILD_SET {
                    Op::SET_ADD
                } else {
                    Op::LIST_APPEND
                },
            ),
        };
        append(cx, result, value, update);
    }
    if op == Op::BUILD_TUPLE {
        list_to_tuple(cx, result)
    } else {
        ExprDesc::Temp(result)
    }
}

/// A list, tuple or set display of more than [`DISPLAY_CHUNK`] plain elements: the first
/// window builds the container (a list for a tuple), each further window is merged in.
fn chunked(cx: &mut Compiler<'_>, elements: &[ExprId], op: Op) -> ExprDesc {
    let (build, merge) = if op == Op::BUILD_SET {
        (Op::BUILD_SET, Op::SET_UPDATE)
    } else {
        (Op::BUILD_LIST, Op::LIST_EXTEND)
    };
    let mut windows = elements.chunks(DISPLAY_CHUNK);
    let first = window(cx, windows.next().expect("a non-empty display"), build);
    let result = cx.materialize_next_reg(first);
    for elements in windows {
        let part = window(cx, elements, build);
        let part = cx.materialize_any_reg(part);
        cx.release(part);
        cx.emit().ad(merge, result, part.reg());
    }
    if op == Op::BUILD_TUPLE {
        list_to_tuple(cx, result)
    } else {
        ExprDesc::Temp(result)
    }
}

/// Concatenates f-string pieces with `BUILD_STR`, in windows of at most [`DISPLAY_CHUNK`]
/// pieces: each later window's string is joined onto the running result.
pub(super) fn strings(cx: &mut Compiler<'_>, pieces: &[ExprId]) -> ExprDesc {
    if pieces.len() <= DISPLAY_CHUNK {
        return window(cx, pieces, Op::BUILD_STR);
    }
    let mut windows = pieces.chunks(DISPLAY_CHUNK);
    let first = window(cx, windows.next().expect("a non-empty join"), Op::BUILD_STR);
    let result = cx.materialize_next_reg(first);
    for pieces in windows {
        let part = window(cx, pieces, Op::BUILD_STR);
        let part = cx.materialize_next_reg(part);
        cx.regs().free(part);
        cx.emit().abc(Op::BUILD_STR, result, result, Count(2));
    }
    ExprDesc::Temp(result)
}

/// `tuple(result)` for the list in the temporary `result`, which it frees.
fn list_to_tuple(cx: &mut Compiler<'_>, result: Reg) -> ExprDesc {
    let mut call = cx.open_call();
    cx.emit().ad(
        Op::LOAD_COMMON_CONST,
        call.callee(),
        Flags(CommonConst::Tuple as u32),
    );
    let argument = cx.call_arg(&mut call);
    cx.materialize_reg(ExprDesc::Slot(result), argument);
    let tuple = cx.finish_call(call, &[]);
    cx.regs().free(result);
    tuple
}

/// Evaluates and consumes one incremental container operand.
pub(super) fn append(cx: &mut Compiler<'_>, result: Reg, id: ExprId, op: Op) {
    let value = expr(cx, id);
    let value = cx.materialize_any_reg(value);
    cx.release(value);
    cx.emit().ad(op, result, value.reg());
}

/// Builds a dictionary from a run of key/value pairs, in windows of at most
/// [`DISPLAY_CHUNK`] registers each.
pub(super) fn pairs(cx: &mut Compiler<'_>, keys: &[Option<ExprId>], values: &[ExprId]) -> ExprDesc {
    let chunk = DISPLAY_CHUNK / 2;
    if keys.len() <= chunk {
        return pair_window(cx, keys, values);
    }
    let first = pair_window(cx, &keys[..chunk], &values[..chunk]);
    let result = cx.materialize_next_reg(first);
    for (keys, values) in keys[chunk..]
        .chunks(chunk)
        .zip(values[chunk..].chunks(chunk))
    {
        let part = pair_window(cx, keys, values);
        let part = cx.materialize_any_reg(part);
        cx.release(part);
        cx.emit().ad(Op::DICT_UPDATE, result, part.reg());
    }
    ExprDesc::Temp(result)
}

/// A run of distinct literal names. Keep key/value order in the public constant pool,
/// but stage only the values in VM temporaries. Earlier values stay rooted until build.
pub(super) fn fixed_pairs<'a>(
    cx: &mut Compiler<'_>,
    pairs: impl ExactSizeIterator<Item = (PyStr<'a>, ExprId)>,
) -> ExprDesc {
    let count = pairs.len();
    let base = cx.regs().top();
    let mut keys = Vec::with_capacity(count);
    for (name, value) in pairs {
        keys.push(cx.emit().constant(Constant::str(name)));
        let dst = cx.regs().alloc();
        expr_to(cx, value, dst);
    }
    let shape = cx.emit().constant(Constant::DictShape(keys.into_boxed_slice()));
    cx.regs().release_to(base);
    ExprDesc::Reloc(cx.emit().abcx(
        Op::BUILD_DICT_SHAPE, Reg::PENDING, base, Count(count as u32), shape,
    ))
}

/// Evaluates a run of key/value pairs before hashing its keys.
fn pair_window(cx: &mut Compiler<'_>, keys: &[Option<ExprId>], values: &[ExprId]) -> ExprDesc {
    // Keep computed keys and repeated keys on the pair builder. In particular do not
    // split a run at a computed key: hashing even the first pair may execute Python.
    if !keys.is_empty() && keys.len() <= abi::MAX_INLINE_DICT_VALUES {
        let ast = cx.ast;
        let literals = keys.iter().map(|&key| {
            let Expr::Constant { value, .. } = ast[key?] else { return None };
            let Literal::Str(text) = ast.constant(value) else { return None };
            Some(text)
        });
        let mut seen = frontend::hash::FastSet::default();
        if literals.clone().all(|name| name.is_some_and(|name| seen.insert(name))) {
            return fixed_pairs(cx, literals.map(Option::unwrap).zip(values.iter().copied()));
        }
    }
    let start = cx.regs().top();
    for (&key, &value) in keys.iter().zip(values) {
        let slot = cx.regs().alloc();
        expr_to(cx, key.expect("a plain dictionary entry has a key"), slot);
        let slot = cx.regs().alloc();
        expr_to(cx, value, slot);
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(cx.emit().abc(
        Op::BUILD_DICT,
        Reg::PENDING,
        start,
        Count(keys.len() as u32),
    ))
}

/// Builds a dictionary, merging unpacked mappings between ordinary pair runs.
pub(super) fn dict(cx: &mut Compiler<'_>, keys: &[Option<ExprId>], values: &[ExprId]) -> ExprDesc {
    let first_unpack = keys.iter().position(Option::is_none).unwrap_or(keys.len());
    let initial = pairs(cx, &keys[..first_unpack], &values[..first_unpack]);
    if first_unpack == keys.len() {
        return initial;
    }
    let result = cx.materialize_next_reg(initial);
    let mut index = first_unpack;
    while index < keys.len() {
        if keys[index].is_none() {
            append(cx, result, values[index], Op::DICT_UPDATE);
            index += 1;
        } else {
            let count = keys[index..].iter().take_while(|key| key.is_some()).count();
            if count == 1 {
                let key = expr(cx, keys[index].expect("a plain entry"));
                let key = cx.pin(key);
                let value = expr(cx, values[index]);
                let (key, value) = cx.both_in_regs(key, value);
                cx.release_all(&[key, value]);
                cx.emit().abc(Op::DICT_SET, result, key.reg(), value.reg());
            } else {
                // CPython hashes a whole run only after evaluating all its pairs.
                let additions = pairs(
                    cx,
                    &keys[index..index + count],
                    &values[index..index + count],
                );
                let additions = cx.materialize_any_reg(additions);
                cx.release(additions);
                cx.emit().ad(Op::DICT_UPDATE, result, additions.reg());
            }
            index += count;
        }
    }
    ExprDesc::Temp(result)
}
