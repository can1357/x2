//! `super().attr` and `super(C, obj).attr` without a `super` object: CPython 3.14's
//! `can_optimize_super_call` and `load_args_for_super`, lowered to `LOAD_SUPER_ATTR` and
//! `LOAD_SUPER_METHOD` over a three-slot window (`super`, the class, the object).

use abi::Op;
use frontend::ast::{Expr, ExprId, Name};
use frontend::scope::{ScopeId, SymbolScope};
use frontend::token::Span;

use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::names::Access;
use crate::operand::{Flags, Reg};
use crate::opflags::{SUPER_TWO_ARGS, SUPER_ZERO_ARGS};
use crate::regs::CallWindow;

use super::expr_to;

/// A `super(…)` call whose attribute can be loaded without building the `super` object.
#[derive(Clone, Copy, Debug)]
pub(super) struct SuperCall {
    /// The call expression `super(…)`.
    call: ExprId,
    /// Its callee, the name `super`.
    func: ExprId,
    /// What the call passes.
    args: SuperArgs,
}

/// The operands a [`SuperCall`] stages after `super`.
#[derive(Clone, Copy, Debug)]
enum SuperArgs {
    /// `super()`: the `__class__` cell and the unit's first parameter.
    Zero { class: Name, first: Name },
    /// `super(C, obj)`.
    Two(ExprId, ExprId),
}

impl SuperCall {
    /// The X word of the opcodes.
    const fn flags(self) -> u32 {
        match self.args {
            SuperArgs::Zero { .. } => SUPER_ZERO_ARGS,
            SuperArgs::Two(..) => SUPER_TWO_ARGS,
        }
    }
}

/// CPython's `can_optimize_super_call` for the load `value.attr`.
///
/// `value` is a call of the name `super` without keywords that resolves as an implicit global
/// here (no local, cell or `global` binding, none in an inlined comprehension) and that the
/// module's own scope never mentions, and `attr` is not `__class__`. Then either two
/// arguments, neither starred, or none, in a unit that has a positional parameter and sees
/// `__class__` as a free variable.
pub(super) fn optimizable(cx: &Compiler<'_>, value: ExprId, attr: Name) -> Option<SuperCall> {
    let ast = cx.ast;
    let Expr::Call {
        func,
        args,
        keywords,
    } = ast[value]
    else {
        return None;
    };
    let Expr::Name { id, .. } = ast[func] else {
        return None;
    };
    if &ast[id] != "super" || &ast[attr] == "__class__" || !ast[keywords].is_empty() {
        return None;
    }
    let own = cx.scope().lookup(id).map(|symbol| symbol.scope);
    if !matches!(own, None | Some(SymbolScope::GlobalImplicit))
        || cx.resolve(id).access != Access::Global
        || cx.symbols[ScopeId::MODULE].lookup(id).is_some()
    {
        return None;
    }
    let args = match &ast[args] {
        &[first, second] => {
            let starred = |id: ExprId| matches!(ast[id], Expr::Starred { .. });
            if starred(first) || starred(second) {
                return None;
            }
            SuperArgs::Two(first, second)
        }
        [] => {
            if cx.unit().argcount() == 0 {
                return None;
            }
            let class = ast.lookup_name("__class__")?;
            if cx.scope().lookup(class)?.scope != SymbolScope::Free {
                return None;
            }
            let first = *cx.scope().varnames.first()?;
            SuperArgs::Zero { class, first }
        }
        _ => return None,
    };
    Some(SuperCall {
        call: value,
        func,
        args,
    })
}

/// Evaluates `super`, then the class and the object (CPython's `load_args_for_super`) into
/// three consecutive new temporaries, releases them and returns the first.
///
/// `super()` loads the `__class__` cell and the first parameter at the call's location, as
/// CPython does, so an unbound parameter raises `UnboundLocalError` before the lookup.
fn stage(cx: &mut Compiler<'_>, call: SuperCall) -> Reg {
    let ast = cx.ast;
    let start = cx.regs().alloc();
    expr_to(cx, call.func, start);
    match call.args {
        SuperArgs::Two(class, object) => {
            let class_slot = cx.regs().alloc();
            expr_to(cx, class, class_slot);
            let object_slot = cx.regs().alloc();
            expr_to(cx, object, object_slot);
        }
        SuperArgs::Zero { class, first } => {
            let previous = cx.set_location(ast.span(call.call));
            let class_slot = cx.regs().alloc();
            let value = cx.load_name(class);
            cx.materialize_reg(value, class_slot);
            let object_slot = cx.regs().alloc();
            let value = cx.load_name(first);
            cx.materialize_reg(value, object_slot);
            cx.restore_location(previous);
        }
    }
    cx.regs().release_to(start);
    start
}

/// `super(…).attr` as a value: `LOAD_SUPER_ATTR`.
pub(super) fn load_attr(cx: &mut Compiler<'_>, call: SuperCall, attr: Name) -> ExprDesc {
    let window = stage(cx, call);
    let site = cx.attr_site(attr);
    ExprDesc::Reloc(cx.emit().abcx(
        Op::LOAD_SUPER_ATTR,
        Reg::PENDING,
        window,
        site,
        Flags(call.flags()),
    ))
}

/// `super(…).attr(…)` with plain positional arguments: `LOAD_SUPER_METHOD` into `call`, whose
/// receiver slot is reserved as its only argument; the instruction gets `location`'s
/// position, the attribute expression's.
pub(super) fn load_method(
    cx: &mut Compiler<'_>,
    call: &mut CallWindow,
    super_call: SuperCall,
    attr: Name,
    location: Span,
) {
    let window = stage(cx, super_call);
    let previous = cx.set_location(location);
    cx.load_super_method(call, window, attr, super_call.flags());
    cx.restore_location(previous);
}
