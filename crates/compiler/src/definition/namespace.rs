//! Names of the module and class namespace protocol: `__module__`, `__qualname__`,
//! `__doc__`, `__annotate__`, `__classcell__`, ….
//!
//! They are loaded and stored like any name in a module or class body (CPython's
//! `codegen_nameop`). A name the program itself spells is resolved through the core; one it
//! never mentions is not interned in the tree, and then can only be a namespace entry, so
//! it is read and written with `LOAD_NAME`/`STORE_NAME` directly.

use abi::Op;
use frontend::ast::Name;

use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::operand::Reg;

/// Loads protocol name `text` in the current module or class body.
pub fn load(cx: &mut Compiler<'_>, text: &str) -> ExprDesc {
    if let Some(name) = cx.ast.lookup_name(text) {
        return cx.load_name(name);
    }
    let name = cx.emit().name(text);
    ExprDesc::Reloc(cx.emit().ad(Op::LOAD_NAME, Reg::PENDING, name))
}

/// Binds protocol name `text` to `value` in the current module or class body.
pub fn store(cx: &mut Compiler<'_>, text: &str, value: ExprDesc) {
    if let Some(name) = cx.ast.lookup_name(text) {
        cx.store_name(name, value);
        return;
    }
    let value = cx.materialize_any_reg(value);
    cx.release(value);
    let name = cx.emit().name(text);
    cx.emit().ad(Op::STORE_NAME, value.reg(), name);
}

/// The interned name of a variable the symbol table made up (`.type_params`, `.defaults`, …).
pub fn synthetic(cx: &Compiler<'_>, text: &str) -> Name {
    cx.ast
        .lookup_name(text)
        .unwrap_or_else(|| panic!("the symbol table interned `{text}`"))
}
