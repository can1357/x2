//! Code units and the compiler stack: `struct compiler_unit` and the scope, name and
//! frame-block functions of `Python/compile.c`, with `codegen_enter_scope` and `codegen_nameop`
//! of `Python/codegen.c`.

use std::borrow::Cow;
use std::collections::BTreeSet;

use frontend::ast::{Expr, ExprContext, List, Name, Stmt, StmtId};
use frontend::hash::FastMap;
use frontend::scope::{ScopeFlags, ScopeId, ScopeKey, ScopeKind, SymbolFlags, SymbolScope};

use super::{Codegen, Dict, R, oparg, unsupported};
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::{Label, Loc, Sequence, UnitMetadata};
use crate::cpython::{CodeObject, Const, flags};

/// What a unit compiles (`COMPILE_SCOPE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScopeType {
    /// `COMPILE_SCOPE_MODULE`.
    Module,
    /// `COMPILE_SCOPE_CLASS`.
    Class,
    /// `COMPILE_SCOPE_FUNCTION`.
    Function,
    /// `COMPILE_SCOPE_ASYNC_FUNCTION`.
    AsyncFunction,
    /// `COMPILE_SCOPE_LAMBDA`.
    Lambda,
    /// `COMPILE_SCOPE_COMPREHENSION`.
    Comprehension,
    /// `COMPILE_SCOPE_ANNOTATIONS`: `__annotate__`, type parameters, type aliases.
    Annotations,
}

/// A symbol-table entry as `_PyST_GetSymbol` reads it: the flags and the resolved scope
/// (`None` for an unknown name, CPython's 0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Sym {
    /// The `DEF_*`/`USE` bits.
    pub(super) flags: SymbolFlags,
    /// `SYMBOL_TO_SCOPE`.
    pub(super) scope: Option<SymbolScope>,
}

/// `enum _PyCompile_FBlockType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FBlockType {
    /// `COMPILE_FBLOCK_WHILE_LOOP`.
    WhileLoop,
    /// `COMPILE_FBLOCK_FOR_LOOP`.
    ForLoop,
    /// `COMPILE_FBLOCK_ASYNC_FOR_LOOP`.
    AsyncForLoop,
    /// `COMPILE_FBLOCK_TRY_EXCEPT`.
    TryExcept,
    /// `COMPILE_FBLOCK_FINALLY_TRY`.
    FinallyTry,
    /// `COMPILE_FBLOCK_FINALLY_END`.
    FinallyEnd,
    /// `COMPILE_FBLOCK_WITH`.
    With,
    /// `COMPILE_FBLOCK_ASYNC_WITH`.
    AsyncWith,
    /// `COMPILE_FBLOCK_HANDLER_CLEANUP`.
    HandlerCleanup,
    /// `COMPILE_FBLOCK_POP_VALUE`.
    PopValue,
    /// `COMPILE_FBLOCK_EXCEPTION_HANDLER`.
    ExceptionHandler,
    /// `COMPILE_FBLOCK_EXCEPTION_GROUP_HANDLER`.
    ExceptionGroupHandler,
    /// `COMPILE_FBLOCK_ASYNC_COMPREHENSION_GENERATOR`.
    AsyncComprehensionGenerator,
    /// `COMPILE_FBLOCK_INLINED_COMPREHENSION`.
    InlinedComprehension,
    /// `COMPILE_FBLOCK_STOP_ITERATION`.
    StopIteration,
}

/// `fb_datum`: what unwinding a block needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FBlockDatum {
    /// No datum (`NULL`).
    None,
    /// The `finally` body of a [`FBlockType::FinallyTry`].
    Finally(List<StmtId>),
    /// The bound name of a [`FBlockType::HandlerCleanup`].
    Name(Name),
}

/// `_PyCompile_FBlockInfo`.
#[derive(Clone, Copy, Debug)]
pub(super) struct FBlock {
    /// `fb_type`.
    pub(super) kind: FBlockType,
    /// `fb_block`.
    pub(super) block: Label,
    /// `fb_loc`.
    pub(super) loc: Loc,
    /// `fb_exit`.
    pub(super) exit: Label,
    /// `fb_datum`.
    pub(super) datum: FBlockDatum,
}

/// What `_PyCompile_EnterScope` is given for a scope: name, kind, private name, first line
/// and argument counts.
#[derive(Clone, Debug)]
pub(super) struct UnitInfo {
    /// `u_name`.
    pub(super) name: Box<str>,
    /// `u_scope_type`.
    pub(super) scope_type: ScopeType,
    /// The `private` argument (`None` inherits the enclosing unit's).
    pub(super) private: Option<Box<str>>,
    /// `u_firstlineno`.
    pub(super) lineno: i32,
    /// `u_argcount`.
    pub(super) argcount: u32,
    /// `u_posonlyargcount`.
    pub(super) posonlyargcount: u32,
    /// `u_kwonlyargcount`.
    pub(super) kwonlyargcount: u32,
}

impl UnitInfo {
    /// A unit without arguments.
    pub(super) fn new(name: impl Into<Box<str>>, scope_type: ScopeType, lineno: i32) -> Self {
        Self {
            name: name.into(),
            scope_type,
            private: None,
            lineno,
            argcount: 0,
            posonlyargcount: 0,
            kwonlyargcount: 0,
        }
    }
}

/// `struct compiler_unit`.
pub(super) struct Unit {
    /// `u_ste`.
    pub(super) ste: ScopeId,
    /// `u_scope_type`.
    pub(super) scope_type: ScopeType,
    /// `u_private`: the class name private names are mangled with.
    pub(super) private: Option<Box<str>>,
    /// `u_metadata`.
    pub(super) metadata: UnitMetadata,
    /// `u_instr_sequence`.
    pub(super) seq: Sequence,
    /// `u_fblock`.
    pub(super) fblocks: Vec<FBlock>,
    /// `u_in_inlined_comp`.
    pub(super) in_inlined_comp: u32,
    /// `u_in_conditional_block`.
    pub(super) in_conditional_block: u32,
    /// Entries of `u_ste->ste_symbols` that `_PyCompile_TweakInlinedComprehensionScopes`
    /// replaced (and its revert restored); they shadow the symbol table.
    pub(super) overrides: FastMap<Name, Sym>,
    /// `u_static_attributes`: for a class, the attributes its methods assign on `self`.
    pub(super) static_attributes: Option<BTreeSet<Box<str>>>,
    /// `u_deferred_annotations` with `u_conditional_annotation_indices`: the simple annotated
    /// assignments of a class body, with their conditional-annotation index (-1: always).
    pub(super) deferred_annotations: Vec<(StmtId, i64)>,
    /// `u_next_conditional_annotation_index`.
    pub(super) next_conditional_annotation_index: i64,
}

/// Which instruction family a resolved name uses (`_PyCompile_optype`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpType {
    /// `COMPILE_OP_FAST`.
    Fast,
    /// `COMPILE_OP_GLOBAL`.
    Global,
    /// `COMPILE_OP_DEREF`.
    Deref,
    /// `COMPILE_OP_NAME`.
    Name,
}

/// `_PyST_IsFunctionLike` on a scope kind.
pub(super) const fn function_like(kind: ScopeKind) -> bool {
    matches!(
        kind,
        ScopeKind::Function
            | ScopeKind::Annotation
            | ScopeKind::TypeVariable
            | ScopeKind::TypeAlias
            | ScopeKind::TypeParameters
    )
}

/// `_Py_Mangle`: `__private` becomes `_classname__private` inside class `private`.
pub(super) fn mangle<'s>(private: Option<&str>, ident: &'s str) -> Cow<'s, str> {
    let Some(private) = private else {
        return Cow::Borrowed(ident);
    };
    if !ident.starts_with("__") || ident.ends_with("__") || ident.contains('.') {
        return Cow::Borrowed(ident);
    }
    let stripped = private.trim_start_matches('_');
    if stripped.is_empty() {
        return Cow::Borrowed(ident);
    }
    Cow::Owned(format!("_{stripped}{ident}"))
}

impl Codegen<'_> {
    /// The current unit (`c->u`).
    pub(super) fn u(&self) -> &Unit {
        self.units.last().expect("a unit is entered")
    }

    /// The current unit, mutably.
    pub(super) fn um(&mut self) -> &mut Unit {
        self.units.last_mut().expect("a unit is entered")
    }

    /// The current unit's symbol-table entry (`SYMTABLE_ENTRY(c)`).
    pub(super) fn ste(&self) -> &frontend::scope::Scope {
        &self.table[self.u().ste]
    }

    /// Whether the current unit's scope has `flag`.
    pub(super) fn ste_has(&self, flag: ScopeFlags) -> bool {
        self.ste().flags.contains(flag)
    }

    /// `ste_has_docstring` as the symbol table of the preprocessed tree has it: `-OO` removes
    /// docstrings before the symbol table is built.
    pub(super) fn has_docstring(&self) -> bool {
        self.ste_has(ScopeFlags::HAS_DOCSTRING) && self.options.optimize < 2
    }

    /// The first line of a `def` or `class`: its first decorator's line if decorated
    /// (`codegen_function`, `codegen_class`).
    pub(super) fn definition_firstlineno(&self, s: StmtId) -> i32 {
        let decorators = match self.ast[s] {
            Stmt::FunctionDef { decorator_list, .. }
            | Stmt::AsyncFunctionDef { decorator_list, .. }
            | Stmt::ClassDef { decorator_list, .. } => decorator_list,
            _ => List::EMPTY,
        };
        match self.ast[decorators].first() {
            Some(&first) => self.eloc(first).line,
            None => self.sloc(s).line,
        }
    }

    /// What CPython passes to `_PyCompile_EnterScope` for scope `id`; `None` for inlined
    /// comprehensions, which have no unit.
    pub(super) fn unit_info(&self, id: ScopeId) -> Option<UnitInfo> {
        if self.table[id].flags.contains(ScopeFlags::COMP_INLINED) {
            return None;
        }
        let ast = self.ast;
        let annotations = |name: &str, lineno: i32| UnitInfo {
            posonlyargcount: 1,
            ..UnitInfo::new(name, ScopeType::Annotations, lineno)
        };
        let lineno = self.table[id].lineno as i32;
        Some(match self.keys[id.index()]? {
            ScopeKey::Module => UnitInfo::new("<module>", ScopeType::Module, 1),
            ScopeKey::Function(s) => {
                let (name, args, scope_type) = match ast[s] {
                    Stmt::FunctionDef { name, args, .. } => (name, args, ScopeType::Function),
                    Stmt::AsyncFunctionDef { name, args, .. } => {
                        (name, args, ScopeType::AsyncFunction)
                    }
                    _ => return None,
                };
                let args = ast[args];
                UnitInfo {
                    argcount: args.args.len() as u32,
                    posonlyargcount: args.posonlyargs.len() as u32,
                    kwonlyargcount: args.kwonlyargs.len() as u32,
                    ..UnitInfo::new(&ast[name], scope_type, self.definition_firstlineno(s))
                }
            }
            ScopeKey::Class(s) => {
                let Stmt::ClassDef { name, .. } = ast[s] else {
                    return None;
                };
                UnitInfo {
                    private: Some(ast[name].into()),
                    ..UnitInfo::new(&ast[name], ScopeType::Class, self.definition_firstlineno(s))
                }
            }
            ScopeKey::Lambda(e) => {
                let Expr::Lambda { args, .. } = ast[e] else {
                    return None;
                };
                let args = ast[args];
                UnitInfo {
                    argcount: args.args.len() as u32,
                    posonlyargcount: args.posonlyargs.len() as u32,
                    kwonlyargcount: args.kwonlyargs.len() as u32,
                    ..UnitInfo::new("<lambda>", ScopeType::Lambda, self.eloc(e).line)
                }
            }
            ScopeKey::Comprehension(e) => {
                let name = match ast[e] {
                    Expr::GeneratorExp { .. } => "<genexpr>",
                    Expr::ListComp { .. } => "<listcomp>",
                    Expr::SetComp { .. } => "<setcomp>",
                    Expr::DictComp { .. } => "<dictcomp>",
                    _ => return None,
                };
                UnitInfo {
                    argcount: 1,
                    ..UnitInfo::new(name, ScopeType::Comprehension, self.eloc(e).line)
                }
            }
            ScopeKey::TypeParams(s) => {
                let (name, private) = match ast[s] {
                    Stmt::FunctionDef { name, .. } | Stmt::AsyncFunctionDef { name, .. } => {
                        (&ast[name], None)
                    }
                    Stmt::ClassDef { name, .. } => (&ast[name], Some(ast[name].into())),
                    Stmt::TypeAlias { name, .. } => match ast[name] {
                        Expr::Name { id, .. } => (&ast[id], None),
                        _ => return None,
                    },
                    _ => return None,
                };
                UnitInfo {
                    private,
                    ..UnitInfo::new(
                        format!("<generic parameters of {name}>"),
                        ScopeType::Annotations,
                        lineno,
                    )
                }
            }
            ScopeKey::TypeAlias(s) => {
                let Stmt::TypeAlias { name, .. } = ast[s] else {
                    return None;
                };
                let Expr::Name { id, .. } = ast[name] else {
                    return None;
                };
                annotations(&ast[id], lineno)
            }
            ScopeKey::ModuleAnnotations | ScopeKey::Annotations(_) => {
                annotations("__annotate__", lineno)
            }
            ScopeKey::TypeParamBound { owner, index }
            | ScopeKey::TypeParamDefault { owner, index } => {
                let (Stmt::FunctionDef {
                    type_params: params,
                    ..
                }
                | Stmt::AsyncFunctionDef {
                    type_params: params,
                    ..
                }
                | Stmt::ClassDef {
                    type_params: params,
                    ..
                }
                | Stmt::TypeAlias {
                    type_params: params,
                    ..
                }) = ast[owner]
                else {
                    return None;
                };
                let param = *ast[params].get(index as usize)?;
                annotations(&ast[param.name()], lineno)
            }
        })
    }

    /// Enters, as empty units, the scopes CPython's compiler stack holds while it compiles
    /// `scope`: every enclosing scope from the module down, inlined comprehensions excepted.
    pub(super) fn enter_ancestors(&mut self, scope: ScopeId) -> R {
        let mut chain = Vec::new();
        let mut at = self.table[scope].parent;
        while let Some(id) = at {
            if !self.table[id].flags.contains(ScopeFlags::COMP_INLINED) {
                chain.push(id);
            }
            at = self.table[id].parent;
        }
        for &id in chain.iter().rev() {
            let Some(info) = self.unit_info(id) else {
                return Err(unsupported(
                    "a scope nested in an unrecognised construct",
                    self.table[id].lineno,
                ));
            };
            self.enter_unit(info, id);
        }
        Ok(())
    }

    /// `_PyCompile_EnterScope` followed by `_PyCompile_SetQualname`.
    pub(super) fn enter_unit(&mut self, info: UnitInfo, ste: ScopeId) {
        let ast = self.ast;
        let scope = &self.table[ste];
        let mut metadata = UnitMetadata {
            name: info.name,
            argcount: info.argcount,
            posonlyargcount: info.posonlyargcount,
            kwonlyargcount: info.kwonlyargcount,
            firstlineno: info.lineno,
            ..UnitMetadata::default()
        };
        for &name in &scope.varnames {
            metadata.varnames.add(&ast[name]);
        }
        // `dictbytype`: the symbols in sorted order.
        let mut sorted: Vec<_> = scope.symbols().iter().collect();
        sorted.sort_unstable_by(|a, b| ast[a.name].cmp(&ast[b.name]));
        for symbol in &sorted {
            if symbol.scope == SymbolScope::Cell
                || symbol.flags.contains(SymbolFlags::DEF_COMP_CELL)
            {
                metadata.cellvars.add(&ast[symbol.name]);
            }
        }
        for (flag, name) in [
            (ScopeFlags::NEEDS_CLASS_CLOSURE, "__class__"),
            (ScopeFlags::NEEDS_CLASSDICT, "__classdict__"),
            (
                ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS,
                "__conditional_annotations__",
            ),
        ] {
            if scope.flags.contains(flag) {
                metadata.cellvars.add(name);
            }
        }
        for symbol in &sorted {
            if symbol.scope == SymbolScope::Free
                || symbol.flags.contains(SymbolFlags::DEF_FREE_CLASS)
            {
                metadata.freevars.add(&ast[symbol.name]);
            }
        }
        let private = info
            .private
            .or_else(|| self.units.last().and_then(|parent| parent.private.clone()));
        self.units.push(Unit {
            ste,
            scope_type: info.scope_type,
            private,
            metadata,
            seq: Sequence::new(),
            fblocks: Vec::new(),
            in_inlined_comp: 0,
            in_conditional_block: 0,
            overrides: FastMap::default(),
            static_attributes: (info.scope_type == ScopeType::Class).then(BTreeSet::new),
            deferred_annotations: Vec::new(),
            next_conditional_annotation_index: 0,
        });
        self.set_qualname();
    }

    /// `codegen_enter_scope`: enters the unit and emits the generator prefix and `RESUME`.
    pub(super) fn enter_scope(&mut self, info: UnitInfo, ste: ScopeId) {
        let lineno = info.lineno;
        let scope_type = info.scope_type;
        self.enter_unit(info, ste);
        let mut loc = Loc::line(lineno);
        if scope_type == ScopeType::Module {
            loc.line = 0;
        }
        if self.ste_has(ScopeFlags::COROUTINE) || self.ste_has(ScopeFlags::GENERATOR) {
            let loc = Loc {
                line: lineno,
                end_line: lineno,
                col: -1,
                end_col: -1,
            };
            self.addop(Opcode::RETURN_GENERATOR, loc);
            self.addop(Opcode::POP_TOP, loc);
        }
        self.addop_i(Opcode::RESUME, oparg::RESUME_AT_FUNC_START, loc);
        if scope_type == ScopeType::Module {
            self.addop(Opcode::ANNOTATIONS_PLACEHOLDER, loc);
        }
    }

    /// `ste_function_name`: for the `__annotate__` scope of a `def`, the function's name.
    fn function_name(&self, ste: ScopeId) -> Option<String> {
        let ScopeKey::Annotations(s) = self.keys[ste.index()]? else {
            return None;
        };
        match self.ast[s] {
            Stmt::FunctionDef { name, .. } | Stmt::AsyncFunctionDef { name, .. } => {
                Some(self.ast[name].to_owned())
            }
            _ => None,
        }
    }

    /// `_PyCompile_SetQualname`.
    fn set_qualname(&mut self) {
        let n = self.units.len();
        let u = &self.units[n - 1];
        let name = u.metadata.name.clone();
        if u.scope_type == ScopeType::Module {
            self.um().metadata.qualname = name;
            return;
        }
        let function_name = self.function_name(u.ste);
        let stack_size = n - 1;
        let mut base: Option<String> = None;
        if stack_size > 1 {
            let mut parent = &self.units[n - 2];
            if parent.scope_type == ScopeType::Annotations {
                if stack_size == 2 {
                    self.um().metadata.qualname = name;
                    return;
                }
                parent = &self.units[n - 3];
            }
            let force_global = matches!(
                u.scope_type,
                ScopeType::Function | ScopeType::AsyncFunction | ScopeType::Class
            ) && {
                let mangled = mangle(parent.private.as_deref(), &name);
                let scope = self.symbol_in(parent, &mangled).scope;
                debug_assert_ne!(scope, Some(SymbolScope::GlobalImplicit));
                scope == Some(SymbolScope::GlobalExplicit)
            };
            if !force_global {
                base = Some(
                    if matches!(
                        parent.scope_type,
                        ScopeType::Function | ScopeType::AsyncFunction | ScopeType::Lambda
                    ) {
                        format!("{}.<locals>", parent.metadata.qualname)
                    } else {
                        parent.metadata.qualname.to_string()
                    },
                );
            }
            if let Some(function_name) = function_name {
                base = Some(format!("{}.{function_name}", base.unwrap_or_default()));
            }
        } else if let Some(function_name) = function_name {
            base = Some(function_name);
        }
        let qualname = match base {
            Some(base) => format!("{base}.{name}").into_boxed_str(),
            None => name,
        };
        self.um().metadata.qualname = qualname;
    }

    /// `compute_code_flags`.
    pub(super) fn compute_code_flags(&self) -> u32 {
        let ste = self.ste();
        let has = |flag| ste.flags.contains(flag);
        let mut code_flags = 0;
        if function_like(ste.kind) {
            code_flags |= flags::NEWLOCALS | flags::OPTIMIZED;
            if ste.nested {
                code_flags |= flags::NESTED;
            }
            let generator = has(ScopeFlags::GENERATOR);
            let coroutine = has(ScopeFlags::COROUTINE);
            if generator && !coroutine {
                code_flags |= flags::GENERATOR;
            }
            if generator && coroutine {
                code_flags |= flags::ASYNC_GENERATOR;
            }
            if has(ScopeFlags::VARARGS) {
                code_flags |= flags::VARARGS;
            }
            if has(ScopeFlags::VARKEYWORDS) {
                code_flags |= flags::VARKEYWORDS;
            }
            if self.has_docstring() {
                code_flags |= flags::HAS_DOCSTRING;
            }
            if has(ScopeFlags::METHOD) {
                code_flags |= flags::METHOD;
            }
        }
        if has(ScopeFlags::COROUTINE) && !has(ScopeFlags::GENERATOR) {
            code_flags |= flags::COROUTINE;
        }
        code_flags | (self.options.future & flags::FUTURE_MASK)
    }

    /// `_PyCodegen_AddReturnAtEnd`.
    fn add_return_at_end(&mut self, add_none: bool) {
        if add_none {
            self.load_const(Const::None, Loc::NONE);
        }
        self.addop(Opcode::RETURN_VALUE, Loc::NONE);
    }

    /// `_PyCompile_OptimizeAndAssemble` followed by `_PyCompile_ExitScope`: the current unit's
    /// code object.
    pub(super) fn optimize_and_assemble(&mut self, add_none: bool) -> R<CodeObject> {
        let code_flags = self.compute_code_flags();
        self.add_return_at_end(add_none);
        let unit = self.units.pop().expect("a unit is entered");
        let nparams = self.table[unit.ste].varnames.len() as u32;
        crate::cpython::optimize_and_assemble(
            unit.metadata,
            unit.seq,
            code_flags,
            nparams,
            self.filename,
            &mut *self.fold,
        )
    }

    // ── symbols and names ───────────────────────────────────────────────────

    /// `_PyST_GetSymbol` on `unit`'s entry, with its inlined-comprehension tweaks.
    pub(super) fn symbol_of(&self, unit: &Unit, name: Name) -> Sym {
        if let Some(&sym) = unit.overrides.get(&name) {
            return sym;
        }
        self.table[unit.ste]
            .lookup(name)
            .map_or_else(Sym::default, |symbol| Sym {
                flags: symbol.flags,
                scope: Some(symbol.scope),
            })
    }

    /// `_PyST_GetSymbol` on `unit`'s entry by text.
    pub(super) fn symbol_in(&self, unit: &Unit, name: &str) -> Sym {
        self.ast
            .lookup_name(name)
            .map_or_else(Sym::default, |name| self.symbol_of(unit, name))
    }

    /// `_PyST_GetSymbol` on the current unit's entry.
    pub(super) fn symbol(&self, name: &str) -> Sym {
        self.symbol_in(self.u(), name)
    }

    /// `_PyCompile_MaybeMangle` (`_Py_MaybeMangle`): mangling, limited in generic classes'
    /// type-parameter scopes to the type parameters (`ste_mangled_names`).
    pub(super) fn maybe_mangle<'s>(&self, name: &'s str) -> Cow<'s, str> {
        let u = self.u();
        if let Some(owner) = self.table[u.ste].mangle_only
            && !self.table[owner]
                .mangled_names
                .iter()
                .any(|&mangled| &self.ast[mangled] == name)
        {
            return Cow::Borrowed(name);
        }
        mangle(u.private.as_deref(), name)
    }

    /// `_PyCompile_ResolveNameop`: the instruction family for `mangled`, and its argument
    /// unless it is a fast local.
    fn resolve_nameop(&mut self, mangled: &str, scope: Option<SymbolScope>) -> (OpType, i32) {
        let function_like = function_like(self.ste().kind);
        let (optype, dict) = match scope {
            Some(SymbolScope::Free) => (OpType::Deref, Dict::Freevars),
            Some(SymbolScope::Cell) => (OpType::Deref, Dict::Cellvars),
            Some(SymbolScope::Local) => {
                if function_like || self.u().metadata.fasthidden.get(mangled).copied() == Some(true)
                {
                    (OpType::Fast, Dict::Names)
                } else {
                    (OpType::Name, Dict::Names)
                }
            }
            Some(SymbolScope::GlobalImplicit) if function_like => (OpType::Global, Dict::Names),
            Some(SymbolScope::GlobalExplicit) => (OpType::Global, Dict::Names),
            _ => (OpType::Name, Dict::Names),
        };
        if optype == OpType::Fast {
            return (optype, 0);
        }
        (optype, self.dict_add(dict, mangled))
    }

    /// `codegen_load_classdict_freevar`.
    fn load_classdict_freevar(&mut self, loc: Loc) {
        self.addop_n(Opcode::LOAD_DEREF, Dict::Freevars, "__classdict__", loc);
    }

    /// `codegen_nameop`: loads, stores or deletes `name`.
    pub(super) fn nameop(&mut self, loc: Loc, name: &str, ctx: ExprContext) {
        debug_assert!(!matches!(name, "None" | "True" | "False"));
        let mangled = self.maybe_mangle(name).into_owned();
        let scope = self.symbol(&mangled).scope;
        let (optype, mut arg) = self.resolve_nameop(&mangled, scope);
        let in_class = self.ste().kind == ScopeKind::Class;
        let can_see_class = self.ste_has(ScopeFlags::CAN_SEE_CLASS_SCOPE);
        let in_inlined_comp = self.u().in_inlined_comp > 0;
        let op = match optype {
            OpType::Deref => match ctx {
                ExprContext::Load => {
                    if in_class && !in_inlined_comp {
                        self.addop(Opcode::LOAD_LOCALS, loc);
                        Opcode::LOAD_FROM_DICT_OR_DEREF
                    } else if can_see_class {
                        self.load_classdict_freevar(loc);
                        Opcode::LOAD_FROM_DICT_OR_DEREF
                    } else {
                        Opcode::LOAD_DEREF
                    }
                }
                ExprContext::Store => Opcode::STORE_DEREF,
                ExprContext::Del => Opcode::DELETE_DEREF,
            },
            OpType::Fast => {
                let op = match ctx {
                    ExprContext::Load => Opcode::LOAD_FAST,
                    ExprContext::Store => Opcode::STORE_FAST,
                    ExprContext::Del => Opcode::DELETE_FAST,
                };
                self.addop_n(op, Dict::Varnames, &mangled, loc);
                return;
            }
            OpType::Global => match ctx {
                ExprContext::Load => {
                    if can_see_class && scope == Some(SymbolScope::GlobalImplicit) {
                        self.load_classdict_freevar(loc);
                        Opcode::LOAD_FROM_DICT_OR_GLOBALS
                    } else {
                        Opcode::LOAD_GLOBAL
                    }
                }
                ExprContext::Store => Opcode::STORE_GLOBAL,
                ExprContext::Del => Opcode::DELETE_GLOBAL,
            },
            OpType::Name => match ctx {
                ExprContext::Load => {
                    if in_class && in_inlined_comp {
                        Opcode::LOAD_GLOBAL
                    } else {
                        Opcode::LOAD_NAME
                    }
                }
                ExprContext::Store => Opcode::STORE_NAME,
                ExprContext::Del => Opcode::DELETE_NAME,
            },
        };
        if op == Opcode::LOAD_GLOBAL {
            arg <<= 1;
        }
        self.addop_i(op, arg, loc);
    }

    /// `_PyCompile_GetRefType`: the scope of `name` in the current unit.
    pub(super) fn get_ref_type(&self, name: &str) -> Option<SymbolScope> {
        if self.u().scope_type == ScopeType::Class
            && matches!(
                name,
                "__class__" | "__classdict__" | "__conditional_annotations__"
            )
        {
            return Some(SymbolScope::Cell);
        }
        self.symbol(name).scope
    }

    /// `_PyCompile_LookupArg`: the `LOAD_CLOSURE` argument for free variable `name` of a
    /// nested code object.
    pub(super) fn lookup_arg(&self, name: &str, loc: Loc) -> R<i32> {
        let metadata = &self.u().metadata;
        let arg = match self.get_ref_type(name) {
            Some(SymbolScope::Cell) => metadata.cellvars.get(name),
            Some(_) => metadata
                .freevars
                .get(name)
                .map(|at| metadata.cellvars.len() as u32 + at),
            None => None,
        };
        arg.map(|arg| arg as i32).ok_or_else(|| {
            Self::unsupported_at(loc, "a closure variable the symbol table does not resolve")
        })
    }

    // ── frame blocks ────────────────────────────────────────────────────────

    /// `_PyCompile_PushFBlock`.
    pub(super) fn push_fblock(
        &mut self,
        loc: Loc,
        kind: FBlockType,
        block: Label,
        exit: Label,
        datum: FBlockDatum,
    ) -> R {
        if self.u().fblocks.len() >= oparg::CO_MAXBLOCKS {
            return Err(Self::error(loc, "too many statically nested blocks"));
        }
        self.um().fblocks.push(FBlock {
            kind,
            block,
            loc,
            exit,
            datum,
        });
        Ok(())
    }

    /// `_PyCompile_PopFBlock`.
    pub(super) fn pop_fblock(&mut self, kind: FBlockType, block: Label) {
        let top = self.um().fblocks.pop();
        debug_assert!(top.is_some_and(|top| top.kind == kind && top.block == block));
    }

    /// `_PyCompile_TopFBlock`.
    pub(super) fn top_fblock(&self) -> Option<FBlock> {
        self.u().fblocks.last().copied()
    }

    /// `_PyCompile_InExceptionHandler`.
    pub(super) fn in_exception_handler(&self) -> bool {
        self.u().fblocks.iter().any(|block| {
            matches!(
                block.kind,
                FBlockType::TryExcept
                    | FBlockType::FinallyTry
                    | FBlockType::FinallyEnd
                    | FBlockType::ExceptionHandler
                    | FBlockType::ExceptionGroupHandler
                    | FBlockType::HandlerCleanup
            )
        })
    }
}
