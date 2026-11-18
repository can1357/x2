//! Lexical binding resolution and PEP 709 comprehension inlining.

use std::mem;

use crate::ast::Name;
use crate::hash::FastSet;
use crate::scope::{Scope, ScopeFlags, ScopeId, ScopeKind, SymbolFlags, SymbolScope};
use crate::token::Span;

use super::{Builder, Result, function_like};

impl Builder<'_> {
    pub(super) fn analyze(&mut self) -> Result<()> {
        let empty = FastSet::default();
        self.analyze_block(ScopeId::MODULE, None, &empty, &empty, None, &empty)?;
        // Future-annotations blocks exist in the arena, but cannot affect their parent.
        for i in 1..self.table.scopes.len() {
            let id = ScopeId(u32::try_from(i).expect("scope index fits u32"));
            if self.table[id]
                .symbols()
                .iter()
                .any(|symbol| symbol.scope == SymbolScope::Unresolved)
            {
                self.analyze_block(id, Some(&empty), &empty, &empty, None, &empty)?;
            }
        }
        Ok(())
    }

    fn directive_span(&self, id: ScopeId, name: Name) -> Span {
        self.blocks[id.index()]
            .directives
            .get(&name)
            .copied()
            .unwrap_or_else(|| Span::empty(0))
    }

    fn analyze_block(
        &mut self,
        id: ScopeId,
        inherited_bound: Option<&FastSet<Name>>,
        inherited_globals: &FastSet<Name>,
        inherited_types: &FastSet<Name>,
        class: Option<ScopeId>,
        inherited_free: &FastSet<Name>,
    ) -> Result<FastSet<Name>> {
        let kind = self.table[id].kind;
        let is_class = kind == ScopeKind::Class;
        let class_visible = self.table[id]
            .flags
            .contains(ScopeFlags::CAN_SEE_CLASS_SCOPE);
        let mut bound = inherited_bound.cloned();
        let mut globals = inherited_globals.clone();
        let mut types = inherited_types.clone();
        let mut free = inherited_free.clone();
        let mut locals = FastSet::default();
        let mut child_bound = FastSet::default();
        let mut child_globals = FastSet::default();
        if is_class {
            child_bound.extend(inherited_bound.into_iter().flatten().copied());
            child_globals.extend(inherited_globals.iter().copied());
        }
        for index in 0..self.table[id].symbols().len() {
            let symbol = self.table[id].symbols()[index];
            let name = symbol.name;
            let flags = symbol.flags;
            let scope = if flags.contains(SymbolFlags::DEF_GLOBAL) {
                if flags.contains(SymbolFlags::DEF_NONLOCAL) {
                    let message = format!("name '{}' is nonlocal and global", &self.ast[name]);
                    return Err(self.error(self.directive_span(id, name), &message));
                }
                globals.insert(name);
                if let Some(bound) = &mut bound {
                    bound.remove(&name);
                }
                SymbolScope::GlobalExplicit
            } else if flags.contains(SymbolFlags::DEF_NONLOCAL) {
                if bound.is_none() {
                    return Err(self.error(
                        self.directive_span(id, name),
                        "nonlocal declaration not allowed at module level",
                    ));
                }
                if !bound.as_ref().is_some_and(|bound| bound.contains(&name)) {
                    let message = format!("no binding for nonlocal '{}' found", &self.ast[name]);
                    return Err(self.error(self.directive_span(id, name), &message));
                }
                if types.contains(&name) {
                    let message = format!(
                        "nonlocal binding not allowed for type parameter '{}'",
                        &self.ast[name]
                    );
                    return Err(self.error(self.directive_span(id, name), &message));
                }
                free.insert(name);
                SymbolScope::Free
            } else if flags.intersects(SymbolFlags::DEF_BOUND) {
                locals.insert(name);
                globals.remove(&name);
                if flags.contains(SymbolFlags::DEF_TYPE_PARAM) {
                    types.insert(name);
                } else {
                    types.remove(&name);
                }
                SymbolScope::Local
            } else if let Some(class) = class
                && let Some(class_symbol) = self.table[class].lookup(name)
                && class_symbol.flags.contains(SymbolFlags::DEF_GLOBAL)
            {
                SymbolScope::GlobalExplicit
            } else if let Some(class) = class
                && let Some(class_symbol) = self.table[class].lookup(name)
                && class_symbol.flags.intersects(SymbolFlags::DEF_BOUND)
                && !class_symbol.flags.contains(SymbolFlags::DEF_NONLOCAL)
            {
                SymbolScope::GlobalImplicit
            } else if bound.as_ref().is_some_and(|bound| bound.contains(&name)) {
                free.insert(name);
                SymbolScope::Free
            } else {
                SymbolScope::GlobalImplicit
            };
            self.table[id].symbols_mut()[index].scope = scope;
        }
        if is_class {
            for text in ["__class__", "__classdict__", "__conditional_annotations__"] {
                child_bound.insert(self.ast.intern(text));
            }
        } else {
            if function_like(kind) {
                child_bound.extend(locals);
            }
            child_bound.extend(bound.iter().flatten().copied());
            child_globals.extend(globals);
        }
        let mut child_free = FastSet::default();
        let mut inlined_cells = FastSet::default();
        for index in 0..self.table[id].children.len() {
            let child = self.table[id].children[index];
            let child_class = if self.table[child]
                .flags
                .contains(ScopeFlags::CAN_SEE_CLASS_SCOPE)
            {
                if is_class { Some(id) } else { class }
            } else {
                None
            };
            let inline = self.table[child].flags.contains(ScopeFlags::COMPREHENSION)
                && !self.table[child].flags.contains(ScopeFlags::GENERATOR)
                && !class_visible;
            let mut pending = self.analyze_block(
                child,
                Some(&child_bound),
                &child_globals,
                &types,
                child_class,
                &child_free,
            )?;
            if inline {
                self.inline_comprehension(id, child, &mut pending, &mut inlined_cells);
                self.table[child].flags |= ScopeFlags::COMP_INLINED;
            }
            if !pending.is_empty() || self.table[child].flags.contains(ScopeFlags::CHILD_FREE) {
                self.table[id].flags |= ScopeFlags::CHILD_FREE;
            }
            child_free.extend(pending);
        }
        let mut children = mem::take(&mut self.table[id].children);
        for i in (0..children.len()).rev() {
            let child = children[i];
            if self.table[child].flags.contains(ScopeFlags::COMP_INLINED) {
                children.splice(i..=i, self.table[child].children.iter().copied());
            }
        }
        self.table[id].children = children;
        if function_like(kind) {
            for symbol in self.table[id].symbols_mut() {
                if symbol.scope == SymbolScope::Local
                    && (child_free.contains(&symbol.name) || inlined_cells.contains(&symbol.name))
                {
                    symbol.scope = SymbolScope::Cell;
                    child_free.remove(&symbol.name);
                }
            }
        } else if is_class {
            for (text, flag) in [
                ("__class__", ScopeFlags::NEEDS_CLASS_CLOSURE),
                ("__classdict__", ScopeFlags::NEEDS_CLASSDICT),
                (
                    "__conditional_annotations__",
                    ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS,
                ),
            ] {
                let name = self.ast.intern(text);
                if child_free.remove(&name) {
                    self.table[id].flags |= flag;
                }
            }
        }
        for symbol in self.table[id].symbols_mut() {
            if inlined_cells.contains(&symbol.name) {
                symbol.flags |= SymbolFlags::DEF_COMP_CELL;
            }
        }
        for &name in &child_free {
            if self.table[id].lookup(name).is_some() {
                if is_class || class_visible {
                    self.table[id].entry(name).flags |= SymbolFlags::DEF_FREE_CLASS;
                }
            } else if bound.as_ref().is_none_or(|bound| bound.contains(&name)) {
                self.table[id].entry(name).scope = SymbolScope::Free;
            }
        }
        free.extend(child_free);
        Ok(free)
    }

    fn free_in_child(&self, id: ScopeId, name: Name) -> bool {
        self.table[id].children.iter().any(|&child| {
            self.table[child]
                .lookup(name)
                .is_some_and(|symbol| symbol.scope == SymbolScope::Free)
        })
    }

    fn inline_comprehension(
        &mut self,
        parent: ScopeId,
        comp: ScopeId,
        free: &mut FastSet<Name>,
        cells: &mut FastSet<Name>,
    ) {
        let class = self.table[parent].kind == ScopeKind::Class;
        let mut remove_special = false;
        for i in 0..self.table[comp].symbols().len() {
            let mut symbol = self.table[comp].symbols()[i];
            if symbol.flags.contains(SymbolFlags::DEF_PARAM) {
                continue;
            }
            if symbol.scope == SymbolScope::Cell
                || symbol.flags.contains(SymbolFlags::DEF_COMP_CELL)
            {
                cells.insert(symbol.name);
            }
            if class
                && symbol.scope == SymbolScope::Free
                && matches!(
                    &self.ast[symbol.name],
                    "__class__" | "__classdict__" | "__conditional_annotations__"
                )
            {
                symbol.scope = SymbolScope::GlobalImplicit;
                remove_special = true;
                if !self.free_in_child(comp, symbol.name) {
                    free.remove(&symbol.name);
                }
            }
            if let Some(existing) = self.table[parent]
                .lookup(symbol.name)
                .map(|found| found.flags)
            {
                // CPython 3.15 propagates uses of enclosing bindings, but not of class
                // locals, which comprehensions cannot see.
                if symbol.scope == SymbolScope::Free
                    && !class
                    && symbol.flags.contains(SymbolFlags::USE)
                    && !existing.contains(SymbolFlags::USE)
                {
                    self.table[parent].entry(symbol.name).flags |= SymbolFlags::USE;
                }
                if !class
                    && existing.intersects(SymbolFlags::DEF_BOUND)
                    && !self.free_in_child(comp, symbol.name)
                {
                    free.remove(&symbol.name);
                }
            } else {
                let entry = self.table[parent].entry(symbol.name);
                entry.flags = symbol.flags;
                entry.scope = symbol.scope;
            }
        }
        if remove_special {
            // The public scope model intentionally has no deletion operation.
            // Rebuild only this rare case to keep its name index consistent.
            let scope = &mut self.table[comp];
            let mut filtered = Scope::new(scope.kind, scope.name, scope.lineno, scope.parent);
            filtered.nested = scope.nested;
            filtered.flags = scope.flags;
            filtered.slot_count = scope.slot_count;
            filtered.children = mem::take(&mut scope.children);
            filtered.varnames = mem::take(&mut scope.varnames);
            for &symbol in scope.symbols() {
                if symbol.scope != SymbolScope::Free
                    || !matches!(
                        &self.ast[symbol.name],
                        "__class__" | "__classdict__" | "__conditional_annotations__"
                    )
                {
                    *filtered.entry(symbol.name) = symbol;
                }
            }
            *scope = filtered;
        }
    }

    pub(super) fn slots(&mut self) {
        for scope in &mut self.table.scopes {
            if scope.flags.contains(ScopeFlags::COMP_INLINED) {
                continue;
            }
            let fast_scope = function_like(scope.kind);
            let mut slot = 0;
            if fast_scope {
                for i in 0..scope.varnames.len() {
                    let name = scope.varnames[i];
                    let symbol = scope.entry(name);
                    if matches!(symbol.scope, SymbolScope::Local | SymbolScope::Cell) {
                        symbol.slot = Some(slot);
                        slot += 1;
                    }
                }
            }
            for symbol in scope.symbols_mut() {
                if symbol.slot.is_none()
                    && matches!(symbol.scope, SymbolScope::Local | SymbolScope::Cell)
                    && (fast_scope
                        || symbol
                            .flags
                            .intersects(SymbolFlags::DEF_COMP_ITER | SymbolFlags::DEF_COMP_CELL))
                {
                    symbol.slot = Some(slot);
                    slot += 1;
                }
            }
            scope.slot_count = slot;
        }
    }
}
