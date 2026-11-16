//! f-string formatting and Python 3.14 template strings.

use abi::Op;
use frontend::ast::{ConstId, Constant as Literal, Conversion, Expr, ExprId, List, PyString};

use crate::code::Constant;
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::operand::{Count, Flags, Reg};
use crate::opflags::{
    CONVERSION_ASCII, CONVERSION_NONE, CONVERSION_REPR, CONVERSION_STR, FORMAT_HAS_SPEC,
};

use super::{display, expr, expr_to};

/// Formats consecutive string pieces and concatenates all but a singleton display.
pub(super) fn joined(cx: &mut Compiler<'_>, values: List<ExprId>) -> ExprDesc {
    let ast = cx.ast;
    if let [only] = &ast[values] {
        return expr(cx, *only);
    }
    display::window(cx, &ast[values], Op::BUILD_STR)
}

/// Evaluates a field before its spec, then applies conversion and formatting.
pub(super) fn formatted(
    cx: &mut Compiler<'_>,
    value: ExprId,
    conversion: Conversion,
    spec: Option<ExprId>,
) -> ExprDesc {
    let value = expr(cx, value);
    let (value, spec, flags) = if let Some(spec) = spec {
        let value = cx.pin(value);
        let spec = expr(cx, spec);
        let (value, spec) = cx.both_in_regs(value, spec);
        cx.release_all(&[value, spec]);
        (
            value.reg(),
            spec.reg(),
            conversion_flag(conversion) | FORMAT_HAS_SPEC,
        )
    } else {
        let value = cx.materialize_any_reg(value);
        cx.release(value);
        (value.reg(), value.reg(), conversion_flag(conversion))
    };
    ExprDesc::Reloc(
        cx.emit()
            .abcx(Op::FORMAT_VALUE, Reg::PENDING, value, spec, Flags(flags)),
    )
}

/// Builds an interpolation from its three-slot value/text/spec window.
pub(super) fn interpolation(
    cx: &mut Compiler<'_>,
    value: ExprId,
    text: ConstId,
    conversion: Conversion,
    spec: Option<ExprId>,
) -> ExprDesc {
    let start = cx.regs().alloc();
    expr_to(cx, value, start);
    let text_slot = cx.regs().alloc();
    let text = cx.literal(text);
    cx.materialize_reg(text, text_slot);
    let spec_slot = cx.regs().alloc();
    if let Some(spec) = spec {
        expr_to(cx, spec, spec_slot);
    } else {
        let empty = cx.constant(Constant::Str(PyString::new()));
        cx.materialize_reg(empty, spec_slot);
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(cx.emit().abc(
        Op::BUILD_INTERPOLATION,
        Reg::PENDING,
        start,
        Flags(conversion_flag(conversion)),
    ))
}

/// Interleaves interpolation objects with an immutable constant of static strings.
pub(super) fn template(cx: &mut Compiler<'_>, values: List<ExprId>) -> ExprDesc {
    let ast = cx.ast;
    let start = cx.regs().top();
    let mut text = PyString::new();
    let mut strings = Vec::new();
    let mut count = 0;
    for &id in &ast[values] {
        match ast[id] {
            Expr::Constant { value, .. } => {
                let Literal::Str(piece) = ast.constant(value) else {
                    unreachable!("template literals are strings")
                };
                text.push_py_str(piece);
            }
            Expr::Interpolation { .. } => {
                strings.push(cx.emit().constant(Constant::Str(text)));
                text = PyString::new();
                let dst = cx.regs().alloc();
                expr_to(cx, id, dst);
                count += 1;
            }
            _ => unreachable!("template pieces are strings or interpolations"),
        }
    }
    strings.push(cx.emit().constant(Constant::Str(text)));
    let strings = cx
        .emit()
        .constant(Constant::Template(strings.into_boxed_slice()));
    cx.regs().release_to(start);
    ExprDesc::Reloc(cx.emit().abcx(
        Op::BUILD_TEMPLATE,
        Reg::PENDING,
        start,
        Count(count),
        strings,
    ))
}

const fn conversion_flag(conversion: Conversion) -> u32 {
    match conversion {
        Conversion::None => CONVERSION_NONE,
        Conversion::Str => CONVERSION_STR,
        Conversion::Repr => CONVERSION_REPR,
        Conversion::Ascii => CONVERSION_ASCII,
    }
}
