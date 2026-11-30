//! Name resolution and the load, store and delete operations on names, attributes and items.
//!
//! Resolution follows CPython 3.14's `codegen_nameop`: fast locals in function-like scopes,
//! cells for captured and free variables, globals through cache sites, namespace lookups in
//! module and class bodies, and the class-namespace-first loads of class bodies and of
//! annotation scopes that can see a class (`LOAD_FROM_DICT_OR_DEREF`,
//! `LOAD_FROM_DICT_OR_GLOBALS`). Inside a PEP 709 inlined comprehension the comprehension's
//! own variables are fast slots of the enclosing unit.

use core::hint::cold_path;
use std::borrow::Cow;

use abi::Op;
use frontend::ast::Name;
use frontend::scope::{ScopeFlags, SymbolFlags, SymbolScope};

use crate::code::CellIdx;
use crate::desc::ExprDesc;
use crate::driver::{Compiler, UnitKind};
use crate::operand::{Reg, Site};

/// CPython's private-name mangling: `__x` inside class `C` becomes `_C__x`.
pub fn mangle<'n>(private: Option<&str>, name: &'n str) -> Cow<'n, str> {
    let Some(private) = private else {
        return Cow::Borrowed(name);
    };
    if !name.starts_with("__") || name.ends_with("__") || name.contains('.') {
        return Cow::Borrowed(name);
    }
    let private = private.trim_start_matches('_');
    if private.is_empty() {
        cold_path();
        return Cow::Borrowed(name);
    }
    Cow::Owned(format!("_{private}{name}"))
}

/// How a name is stored in the current unit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// A fast local in this frame slot.
    Fast(Reg),
    /// A cell or free variable.
    Cell(CellIdx),
    /// A module global, through a global cache site.
    Global,
    /// The unit's namespace mapping (`LOAD_NAME`/`STORE_NAME`/`DELETE_NAME`).
    Name,
}

/// Which mapping a load consults before a cell or the globals.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Through {
    /// None.
    Direct,
    /// A mapping consulted first.
    ///
    /// The class body's own namespace (`None`, `LOAD_LOCALS`) or the enclosing class namespace in
    /// the `__classdict__` cell.
    Mapping(Option<CellIdx>),
}

/// A resolved name: how it is stored, its mangled text and the mapping a load consults first.
#[derive(Clone, Debug)]
pub struct Resolved<'a> {
    /// How the name is stored.
    pub access: Access,
    /// The mangled identifier.
    pub text: Cow<'a, str>,
    through: Through,
}

impl<'a> Compiler<'a> {
    /// The identifier `name` with the current class's private-name mangling applied.
    pub fn mangled(&self, name: Name) -> Cow<'a, str> {
        let ast = self.ast;
        // `_Py_MaybeMangle`: a generic class header mangles only its type parameters.
        if let Some(owner) = self.symbols[self.unit().scope].mangle_only
            && !self.symbols[owner].mangled_names.contains(&name)
        {
            return Cow::Borrowed(&ast[name]);
        }
        mangle(self.unit().private.map(|private| &ast[private]), &ast[name])
    }

    /// Resolves `name` in the current unit.
    pub fn resolve(&self, name: Name) -> Resolved<'a> {
        let text = self.mangled(name);
        let symbol_name = match &text {
            Cow::Borrowed(_) => Some(name), // mangling left the interned spelling unchanged
            Cow::Owned(mangled) => self.ast.lookup_name(mangled),
        };
        let unit = self.unit();
        let mut scope = None;
        let mut free_in_comprehension = false;
        for &comp in unit.inlined.iter().rev() {
            let Some(symbol) = symbol_name.and_then(|name| self.symbols[comp].lookup(name)) else {
                continue;
            };
            match symbol.scope {
                SymbolScope::Local | SymbolScope::Cell => {
                    let access = self.comprehension_local(symbol.name, &text, symbol.scope);
                    return Resolved {
                        access,
                        text,
                        through: Through::Direct,
                    };
                }
                SymbolScope::GlobalExplicit | SymbolScope::GlobalImplicit => {
                    scope = Some(symbol.scope);
                    break;
                }
                // A name free in a nested comprehension may still be a variable of an
                // enclosing one: keep looking outwards.
                SymbolScope::Free => free_in_comprehension = true,
                SymbolScope::Unresolved => {}
            }
        }
        // In a class body the outermost comprehension's symbols override the class's own
        // (CPython's `push_inlined_comprehension_state`): a name free in the comprehensions
        // reads the enclosing function's cell, never the class namespace or a `global` the
        // class declared.
        if scope.is_none() && free_in_comprehension && unit.kind == UnitKind::Class {
            scope = Some(SymbolScope::Free);
        }
        let own = symbol_name
            .and_then(|name| self.scope().lookup(name))
            .copied();
        let scope = scope
            .or_else(|| own.map(|symbol| symbol.scope))
            .unwrap_or(SymbolScope::GlobalImplicit);
        let function_like = unit.kind.is_function_like();
        let class_dict = if self.scope().flags.contains(ScopeFlags::CAN_SEE_CLASS_SCOPE) {
            unit.cell_named("__classdict__")
                .map_or(Through::Direct, |cell| Through::Mapping(Some(cell)))
        } else {
            Through::Direct
        };
        let (access, through) = match scope {
            SymbolScope::Local | SymbolScope::Cell if function_like => {
                let access = if scope == SymbolScope::Cell {
                    Access::Cell(self.cell_for(&text))
                } else {
                    Access::Fast(self.fast_slot(&text, own.and_then(|symbol| symbol.slot)))
                };
                (access, Through::Direct)
            }
            SymbolScope::Free => {
                let through = if unit.kind == UnitKind::Class && unit.inlined.is_empty() {
                    Through::Mapping(None)
                } else {
                    class_dict
                };
                (Access::Cell(self.cell_for(&text)), through)
            }
            SymbolScope::GlobalExplicit => (Access::Global, Through::Direct),
            SymbolScope::GlobalImplicit | SymbolScope::Unresolved if function_like => {
                (Access::Global, class_dict)
            }
            SymbolScope::Local
            | SymbolScope::Cell
            | SymbolScope::GlobalImplicit
            | SymbolScope::Unresolved => (Access::Name, Through::Direct),
        };
        Resolved {
            access,
            text,
            through,
        }
    }

    /// A comprehension variable of an inlined comprehension: a slot of the enclosing unit.
    fn comprehension_local(&self, name: Name, text: &str, scope: SymbolScope) -> Access {
        let own = self.scope().lookup(name);
        let is_cell = scope == SymbolScope::Cell
            || own.is_some_and(|symbol| {
                symbol.scope == SymbolScope::Cell
                    || symbol.flags.contains(SymbolFlags::DEF_COMP_CELL)
            });
        if is_cell {
            return Access::Cell(self.cell_for(text));
        }
        Access::Fast(self.fast_slot(text, own.and_then(|symbol| symbol.slot)))
    }

    /// The frame slot of a fast local.
    ///
    /// Its symbol-table slot, or the hidden slot the unit layout gave a comprehension variable the
    /// symbol table left without one.
    fn fast_slot(&self, text: &str, slot: Option<u32>) -> Reg {
        let unit = self.unit();
        slot.map(|slot| Reg::new(unit.slot_base + slot))
            .or_else(|| unit.hidden.get(text).copied())
            .unwrap_or_else(|| panic!("local `{text}` has no frame slot"))
    }

    /// The cell descriptor named `text`, which the unit layout created.
    fn cell_for(&self, text: &str) -> CellIdx {
        self.unit()
            .cell_named(text)
            .unwrap_or_else(|| panic!("`{text}` has no cell"))
    }

    /// Loads `name` at its evaluation point.
    ///
    /// `__debug__` is the constant `optimize == 0`, as in CPython (it cannot be bound).
    pub fn load_name(&mut self, name: Name) -> ExprDesc {
        if &self.ast[name] == "__debug__" {
            return ExprDesc::Bool(self.optimize() == 0);
        }
        self.load_resolved(self.resolve(name))
    }

    /// Loads a non-`__debug__` name whose storage was already needed by operand lowering.
    pub(crate) fn load_resolved(&mut self, resolved: Resolved<'a>) -> ExprDesc {
        let class_comprehension =
            self.unit().kind == UnitKind::Class && !self.unit().inlined.is_empty();
        let ins = match (resolved.access, resolved.through) {
            (Access::Fast(reg), _) => {
                if self.emit().is_bound(reg) {
                    return ExprDesc::Slot(reg);
                }
                self.emit().ad(Op::LOAD_LOCAL, Reg::PENDING, reg)
            }
            (Access::Cell(cell), Through::Direct) => {
                self.emit().ad(Op::LOAD_CELL, Reg::PENDING, cell)
            }
            (Access::Cell(cell), Through::Mapping(dict)) => {
                let mapping = self.class_mapping(dict);
                let name = self.emit().name(&resolved.text);
                self.emit().abcx(
                    Op::LOAD_FROM_DICT_OR_DEREF,
                    Reg::PENDING,
                    mapping,
                    cell,
                    name,
                )
            }
            (Access::Global, Through::Mapping(dict)) => {
                let mapping = self.class_mapping(dict);
                let name = self.emit().name(&resolved.text);
                self.emit()
                    .abc(Op::LOAD_FROM_DICT_OR_GLOBALS, Reg::PENDING, mapping, name)
            }
            (Access::Name, _) if class_comprehension => {
                let site = self.emit().global_site(&resolved.text);
                self.emit().ad(Op::LOAD_GLOBAL, Reg::PENDING, site)
            }
            (Access::Global, _) => {
                let site = self.emit().global_site(&resolved.text);
                self.emit().ad(Op::LOAD_GLOBAL, Reg::PENDING, site)
            }
            (Access::Name, _) => {
                let name = self.emit().name(&resolved.text);
                self.emit().ad(Op::LOAD_NAME, Reg::PENDING, name)
            }
        };
        ExprDesc::Reloc(ins)
    }

    /// Loads the mapping a class-aware load consults into a released scratch register.
    ///
    /// `None` is the class body's namespace, else the contents of the `__classdict__` cell.
    /// The load that follows reads the register.
    fn class_mapping(&mut self, dict: Option<CellIdx>) -> Reg {
        let mapping = self.regs().alloc();
        match dict {
            None => {
                self.emit().ad(Op::LOAD_LOCALS, mapping, ());
            }
            Some(cell) => {
                self.emit().ad(Op::LOAD_CELL, mapping, cell);
            }
        }
        self.regs().free(mapping);
        mapping
    }

    /// Binds `name` to `value`. A local is written by the value's final instruction only, or
    /// by a `MOVE` when that instruction is on another line than the store: the `MOVE` reports
    /// the store's line, as CPython's `STORE_FAST` (a decorated definition binds on its `def`
    /// or `class` line).
    pub fn store_name(&mut self, name: Name, value: ExprDesc) {
        let resolved = self.resolve(name);
        match resolved.access {
            Access::Fast(reg)
                if matches!(value, ExprDesc::Temp(_) | ExprDesc::Reloc(_))
                    && self.emit().on_other_line() =>
            {
                let value = self.materialize_any_reg(value);
                self.release(value);
                self.emit().ad(Op::MOVE, reg, value.reg());
            }
            Access::Fast(reg) => self.materialize_reg(value, reg),
            Access::Cell(cell) => {
                let value = self.materialize_any_reg(value);
                self.release(value);
                self.emit().ad(Op::STORE_CELL, cell, value.reg());
            }
            Access::Global => {
                let value = self.materialize_any_reg(value);
                self.release(value);
                let site = self.emit().global_site(&resolved.text);
                self.emit().ad(Op::STORE_GLOBAL, value.reg(), site);
            }
            Access::Name => {
                let value = self.materialize_any_reg(value);
                self.release(value);
                let name = self.emit().name(&resolved.text);
                self.emit().ad(Op::STORE_NAME, value.reg(), name);
            }
        }
    }

    /// `del name`.
    pub fn delete_name(&mut self, name: Name) {
        let resolved = self.resolve(name);
        match resolved.access {
            Access::Fast(reg) => {
                self.emit().ad(Op::DELETE_LOCAL, reg, ());
            }
            Access::Cell(cell) => {
                self.emit().ad(Op::DELETE_CELL, cell, ());
            }
            Access::Global => {
                let site = self.emit().global_site(&resolved.text);
                self.emit().ad(Op::DELETE_GLOBAL, (), site);
            }
            Access::Name => {
                let name = self.emit().name(&resolved.text);
                self.emit().ad(Op::DELETE_NAME, (), name);
            }
        }
    }

    // ── attributes and items ─────────────────────────────────────────────────────

    /// A new attribute site for `attr`, mangled in a class.
    pub fn attr_site(&mut self, attr: Name) -> Site {
        let text = self.mangled(attr);
        self.emit().attr_site(&text)
    }

    /// `obj.attr`.
    pub fn load_attr(&mut self, obj: ExprDesc, attr: Name) -> ExprDesc {
        let obj = self.materialize_any_reg(obj);
        self.release(obj);
        let site = self.attr_site(attr);
        ExprDesc::Reloc(
            self.emit()
                .abc(Op::LOAD_ATTR, Reg::PENDING, obj.reg(), site),
        )
    }

    /// `obj.attr = value`; `value` was pinned before `obj` was compiled.
    pub fn store_attr(&mut self, obj: ExprDesc, attr: Name, value: ExprDesc) {
        let (value, obj) = self.both_in_regs(value, obj);
        self.release_all(&[value, obj]);
        let site = self.attr_site(attr);
        self.emit()
            .abc(Op::STORE_ATTR, value.reg(), obj.reg(), site);
    }

    /// `del obj.attr`.
    pub fn delete_attr(&mut self, obj: ExprDesc, attr: Name) {
        let obj = self.materialize_any_reg(obj);
        self.release(obj);
        let site = self.attr_site(attr);
        self.emit().abc(Op::DELETE_ATTR, obj.reg(), (), site);
    }

    /// `obj[key]`; `obj` was pinned before `key` was compiled. A literal key uses `GET_ITEM_K`.
    pub fn get_item(&mut self, obj: ExprDesc, key: ExprDesc) -> ExprDesc {
        let key = self.discharge(key);
        if let Some(folded) = self.fold_subscript(obj, key) {
            return folded;
        }
        let site = self.emit().item_site();
        if let Some(k) = self.konst(key) {
            let obj = self.materialize_any_reg(obj);
            self.release(obj);
            return ExprDesc::Reloc(self.emit().abcx(
                Op::GET_ITEM_K,
                Reg::PENDING,
                obj.reg(),
                k,
                site,
            ));
        }
        let (obj, key) = self.both_in_regs(obj, key);
        self.release_all(&[obj, key]);
        ExprDesc::Reloc(
            self.emit()
                .abcx(Op::GET_ITEM, Reg::PENDING, obj.reg(), key.reg(), site),
        )
    }

    /// `obj[key] = value`; `value`, then `obj`, were pinned before the next part was compiled.
    pub fn store_item(&mut self, obj: ExprDesc, key: ExprDesc, value: ExprDesc) {
        let key = self.discharge(key);
        let site = self.emit().item_site();
        if let Some(k) = self.konst(key) {
            let (value, obj) = self.both_in_regs(value, obj);
            self.release_all(&[value, obj]);
            self.emit()
                .abcx(Op::SET_ITEM_K, value.reg(), obj.reg(), k, site);
            return;
        }
        let key = self.materialize_any_reg(key);
        let (value, obj) = self.both_in_regs(value, obj);
        self.release_all(&[value, obj, key]);
        self.emit()
            .abcx(Op::SET_ITEM, value.reg(), obj.reg(), key.reg(), site);
    }

    /// `del obj[key]`; `obj` was pinned before `key` was compiled.
    pub fn delete_item(&mut self, obj: ExprDesc, key: ExprDesc) {
        let (obj, key) = self.both_in_regs(obj, key);
        self.release_all(&[obj, key]);
        let site = self.emit().item_site();
        self.emit()
            .abcx(Op::DEL_ITEM, obj.reg(), key.reg(), (), site);
    }
}

#[cfg(test)]
mod tests {
    use super::mangle;

    #[test]
    fn mangling_follows_cpython() {
        assert_eq!(mangle(Some("C"), "__x"), "_C__x");
        assert_eq!(mangle(Some("__C"), "__x"), "_C__x");
        assert_eq!(mangle(Some("___"), "__x"), "__x");
        assert_eq!(mangle(Some("C"), "__x__"), "__x__");
        assert_eq!(mangle(Some("C"), "_x"), "_x");
        assert_eq!(mangle(Some("C"), "__a.b"), "__a.b");
        assert_eq!(mangle(None, "__x"), "__x");
    }
}
