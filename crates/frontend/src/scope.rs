//! Symbol-table model: what the symtable pass produces and the compiler reads.
//!
//! Scopes and symbol flags mirror CPython's `pycore_symtable.h` as the
//! `symtable` module exposes it, so the `sym` dump compares directly with the
//! oracle. On top of that each scope records what code generation needs:
//! frame slots and whole-function flags.

use std::ops::{BitOr, BitOrAssign, Index, IndexMut};

use crate::ast::{ExprId, Name, StmtId};
use fast_hash::FastMap;

macro_rules! flag_set {
    (
        $(#[doc = $doc:literal])*
        $name:ident($repr:ty) {
            $($(#[doc = $flag_doc:literal])* $flag:ident = $bit:expr,)*
        }
    ) => {
        $(#[doc = $doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        pub struct $name($repr);

        impl $name {
            $($(#[doc = $flag_doc])* pub const $flag: Self = Self($bit);)*

            /// Every named flag with its name, in bit order.
            pub const NAMED: &[(Self, &'static str)] = &[$((Self::$flag, stringify!($flag)),)*];

            /// No flags.
            pub const fn empty() -> Self {
                Self(0)
            }

            /// The raw bits.
            pub const fn bits(self) -> $repr {
                self.0
            }

            /// Whether every flag in `other` is set.
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }

            /// Whether any flag in `other` is set.
            pub const fn intersects(self, other: Self) -> bool {
                self.0 & other.0 != 0
            }

            /// Set the flags in `other`.
            pub const fn insert(&mut self, other: Self) {
                self.0 |= other.0;
            }

            /// Clear the flags in `other`.
            pub const fn remove(&mut self, other: Self) {
                self.0 &= !other.0;
            }
        }

        impl BitOr for $name {
            type Output = Self;

            fn bitor(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }
        }

        impl BitOrAssign for $name {
            fn bitor_assign(&mut self, other: Self) {
                self.0 |= other.0;
            }
        }
    };
}

flag_set! {
    /// How a name is used in one scope: CPython's `DEF_*`/`USE` bits, same values.
    SymbolFlags(u16) {
        /// Declared `global`.
        DEF_GLOBAL = 1,
        /// Bound in this scope (assignment, `def`, `class`, `for`, `with`, `except`, `del`, walrus, match capture).
        DEF_LOCAL = 2,
        /// A parameter.
        DEF_PARAM = 4,
        /// Declared `nonlocal`.
        DEF_NONLOCAL = 8,
        /// Read in this scope.
        USE = 16,
        /// Free in a method body and also bound in the enclosing class.
        DEF_FREE_CLASS = 64,
        /// Bound by `import`.
        DEF_IMPORT = 128,
        /// Annotated (`x: T`).
        DEF_ANNOT = 256,
        /// A comprehension iteration variable.
        DEF_COMP_ITER = 512,
        /// A PEP 695 type parameter.
        DEF_TYPE_PARAM = 1024,
        /// Free in an inlined comprehension, so a cell in the enclosing function.
        DEF_COMP_CELL = 2048,
    }
}

impl SymbolFlags {
    /// Any binding: CPython's `DEF_BOUND` (`DEF_LOCAL | DEF_PARAM | DEF_IMPORT`).
    pub const DEF_BOUND: Self = Self(Self::DEF_LOCAL.0 | Self::DEF_PARAM.0 | Self::DEF_IMPORT.0);
}

flag_set! {
    /// Whole-scope facts; CPython keeps these as `ste_*` fields, the compiler needs them.
    ScopeFlags(u16) {
        /// Contains `yield` or `yield from` (`ste_generator`), even in dead code.
        GENERATOR = 1,
        /// `async def`, or an async comprehension (`ste_coroutine`).
        COROUTINE = 1 << 1,
        /// A comprehension or generator-expression scope (`ste_comprehension`).
        COMPREHENSION = 1 << 2,
        /// A comprehension inlined into its parent per PEP 709 (`ste_comp_inlined`).
        COMP_INLINED = 1 << 3,
        /// Has a `*args` parameter (`ste_varargs`).
        VARARGS = 1 << 4,
        /// Has a `**kwargs` parameter (`ste_varkeywords`).
        VARKEYWORDS = 1 << 5,
        /// Class body needs a `__class__` cell (`ste_needs_class_closure`).
        NEEDS_CLASS_CLOSURE = 1 << 6,
        /// Class body needs a `__classdict__` cell (`ste_needs_classdict`).
        NEEDS_CLASSDICT = 1 << 7,
        /// Annotation or type-parameter scope that may read the class namespace (`ste_can_see_class_scope`).
        CAN_SEE_CLASS_SCOPE = 1 << 8,
        /// Has annotations under `if`/`try`/loops, so `__conditional_annotations__` is used (`ste_has_conditional_annotations`).
        HAS_CONDITIONAL_ANNOTATIONS = 1 << 9,
        /// A child scope has free variables (`ste_child_free`).
        CHILD_FREE = 1 << 10,
        /// Body starts with a docstring (`ste_has_docstring`).
        HAS_DOCSTRING = 1 << 11,
        /// A function defined directly in a class body (`ste_method`).
        METHOD = 1 << 12,
    }
}

/// Resolved scope of a name in one scope: CPython's `SCOPE_*` values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SymbolScope {
    /// Not yet resolved; never left behind by a finished pass.
    #[default]
    Unresolved = 0,
    /// Local to this scope (`LOCAL`).
    Local = 1,
    /// Declared `global` here (`GLOBAL_EXPLICIT`).
    GlobalExplicit = 2,
    /// Not bound in any enclosing function, so a global or builtin (`GLOBAL_IMPLICIT`).
    GlobalImplicit = 3,
    /// Bound in an enclosing function scope (`FREE`).
    Free = 4,
    /// Local here and captured by an inner scope (`CELL`).
    Cell = 5,
}

impl SymbolScope {
    /// Name printed by the `sym` dump.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unresolved => "NONE",
            Self::Local => "LOCAL",
            Self::GlobalExplicit => "GLOBAL_EXPLICIT",
            Self::GlobalImplicit => "GLOBAL_IMPLICIT",
            Self::Free => "FREE",
            Self::Cell => "CELL",
        }
    }
}

/// Kind of a scope, as `SymbolTable.get_type()` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    /// The module body.
    Module,
    /// `def`, `lambda`, comprehension or generator expression.
    Function,
    /// A class body.
    Class,
    /// A PEP 649 `__annotate__` scope.
    Annotation,
    /// The lazily evaluated value of a `type` statement.
    TypeAlias,
    /// The PEP 695 scope wrapping a generic `def`, `class` or `type`.
    TypeParameters,
    /// The lazily evaluated bound, constraints or default of one type parameter.
    TypeVariable,
}

impl ScopeKind {
    /// Name printed by the `sym` dump.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::Function => "function",
            Self::Class => "class",
            Self::Annotation => "annotation",
            Self::TypeAlias => "type_alias",
            Self::TypeParameters => "type_parameters",
            Self::TypeVariable => "type_variable",
        }
    }
}

/// The AST construct that opens a scope; the compiler's way to find it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKey {
    /// The module (or the single scope of `eval`/`single` input).
    Module,
    /// Body of a `def` or `async def` statement.
    Function(StmtId),
    /// Body of a `class` statement.
    Class(StmtId),
    /// A `lambda` expression.
    Lambda(ExprId),
    /// A comprehension or generator expression, inlined or not.
    Comprehension(ExprId),
    /// The type-parameter scope of a generic `def`, `class` or `type` statement.
    TypeParams(StmtId),
    /// The value scope of a `type` statement.
    TypeAlias(StmtId),
    /// The `__annotate__` scope of the module body.
    ModuleAnnotations,
    /// The `__annotate__` scope of a `def` (parameter and return annotations) or a `class` body.
    Annotations(StmtId),
    /// The bound or constraints scope of type parameter `index` of the statement.
    TypeParamBound {
        /// The generic `def`, `class` or `type` statement.
        owner: StmtId,
        /// Position in its `type_params`.
        index: u32,
    },
    /// The default-value scope of type parameter `index` of the statement.
    TypeParamDefault {
        /// The generic `def`, `class` or `type` statement.
        owner: StmtId,
        /// Position in its `type_params`.
        index: u32,
    },
}

/// Index of a scope in [`SymbolTable::scopes`]; the module scope is [`ScopeId::MODULE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub u32);

impl ScopeId {
    /// The module scope, always first.
    pub const MODULE: Self = Self(0);

    /// Position in [`SymbolTable::scopes`].
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// One name as seen from one scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Symbol {
    /// The identifier, already mangled for private names in classes.
    pub name: Name,
    /// How the scope uses it.
    pub flags: SymbolFlags,
    /// How it resolves.
    pub scope: SymbolScope,
    /// Frame slot of a `Local` or `Cell` symbol of a function-like scope, or of
    /// an inlined comprehension's variable in a module or class scope; `None`
    /// otherwise. Slots number the `varnames` first, in order, then the other
    /// `Local`/`Cell` symbols in first-mention order.
    pub slot: Option<u32>,
}

/// One namespace: module, class body, function, annotation or type-parameter scope.
#[derive(Clone, Debug)]
pub struct Scope {
    /// What kind of scope this is.
    pub kind: ScopeKind,
    /// `top`, the function or class name, `lambda`, `listcomp`, `__annotate__`, …
    pub name: Name,
    /// Line of the construct that opens the scope; 0 for the module.
    pub lineno: u32,
    /// Enclosed by a function-like scope (`ste_nested`).
    pub nested: bool,
    /// Enclosing scope; `None` only for the module.
    pub parent: Option<ScopeId>,
    /// Children as the `symtable` module lists them: source order, inlined
    /// comprehensions replaced by their own children.
    pub children: Vec<ScopeId>,
    /// Parameter names in CPython's `co_varnames` order (`ste_varnames`):
    /// positional-only, positional, keyword-only, `*args`, `**kwargs`.
    pub varnames: Vec<Name>,
    /// Whole-scope facts.
    pub flags: ScopeFlags,
    /// Number of frame slots `Symbol::slot` uses.
    pub slot_count: u32,
    /// CPython's `ste_mangled_names`: in a generic class's type-parameter scope and the
    /// non-class scopes nested in it, the scope whose [`Scope::mangled_names`] are the only
    /// names private-name mangling applies to; `None` elsewhere.
    pub mangle_only: Option<ScopeId>,
    /// The type parameters a generic class header mangles (for the scope that owns them).
    pub mangled_names: Vec<Name>,
    /// Unmangled names this scope can unbind with `del` or an exception handler.
    pub unbinds: Vec<Name>,
    /// Unmangled assignment-expression targets, including in nested comprehensions.
    pub walrus_targets: Vec<Name>,
    symbols: Vec<Symbol>,
    by_name: FastMap<Name, u32>,
}

impl Scope {
    /// A scope with no symbols, children or flags.
    pub fn new(kind: ScopeKind, name: Name, lineno: u32, parent: Option<ScopeId>) -> Self {
        Self {
            kind,
            name,
            lineno,
            nested: false,
            parent,
            children: Vec::new(),
            varnames: Vec::new(),
            flags: ScopeFlags::empty(),
            slot_count: 0,
            mangle_only: None,
            mangled_names: Vec::new(),
            unbinds: Vec::new(),
            walrus_targets: Vec::new(),
            symbols: Vec::new(),
            by_name: FastMap::default(),
        }
    }

    /// Symbols in first-mention order (CPython's `ste_symbols` dict order).
    pub fn symbols(&self) -> &[Symbol] {
        &self.symbols
    }

    /// Mutable view of all symbols, for resolution and slot assignment.
    pub fn symbols_mut(&mut self) -> &mut [Symbol] {
        &mut self.symbols
    }

    /// The symbol for `name`, if the scope mentions it.
    pub fn lookup(&self, name: Name) -> Option<&Symbol> {
        self.by_name
            .get(&name)
            .map(|&at| &self.symbols[at as usize])
    }

    /// The symbol for `name`, added unresolved with no flags on first mention.
    pub fn entry(&mut self, name: Name) -> &mut Symbol {
        let at = *self.by_name.entry(name).or_insert_with(|| {
            self.symbols.push(Symbol {
                name,
                flags: SymbolFlags::empty(),
                scope: SymbolScope::Unresolved,
                slot: None,
            });
            u32::try_from(self.symbols.len() - 1).expect("scope exceeds u32 symbols")
        });
        &mut self.symbols[at as usize]
    }
}

/// Result of the symtable pass over one [`Ast`](crate::ast::Ast).
#[derive(Clone, Debug, Default)]
pub struct SymbolTable {
    /// Every scope, inlined comprehensions included; the module first.
    pub scopes: Vec<Scope>,
    /// Scope opened by each construct.
    pub keys: FastMap<ScopeKey, ScopeId>,
}

impl SymbolTable {
    /// Append a scope opened by `key` and return its id.
    pub fn add(&mut self, key: ScopeKey, scope: Scope) -> ScopeId {
        let id =
            ScopeId(u32::try_from(self.scopes.len()).expect("symbol table exceeds u32 scopes"));
        self.scopes.push(scope);
        self.keys.insert(key, id);
        id
    }

    /// The scope opened by `key`.
    pub fn scope_for(&self, key: ScopeKey) -> Option<ScopeId> {
        self.keys.get(&key).copied()
    }
}

impl Index<ScopeId> for SymbolTable {
    type Output = Scope;

    fn index(&self, id: ScopeId) -> &Scope {
        &self.scopes[id.index()]
    }
}

impl IndexMut<ScopeId> for SymbolTable {
    fn index_mut(&mut self, id: ScopeId) -> &mut Scope {
        &mut self.scopes[id.index()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Ast;

    #[test]
    fn entry_keeps_first_mention_order_and_merges_flags() {
        let mut ast = Ast::new("");
        let (b, a) = (ast.intern("b"), ast.intern("a"));
        let mut scope = Scope::new(
            ScopeKind::Function,
            ast.intern("f"),
            1,
            Some(ScopeId::MODULE),
        );
        scope.entry(b).flags |= SymbolFlags::USE;
        scope.entry(a).flags |= SymbolFlags::DEF_PARAM;
        scope.entry(b).flags |= SymbolFlags::DEF_LOCAL;
        let names: Vec<Name> = scope.symbols().iter().map(|symbol| symbol.name).collect();
        assert_eq!(names, [b, a]);
        let b_flags = scope.lookup(b).map(|symbol| symbol.flags);
        assert_eq!(b_flags, Some(SymbolFlags::USE | SymbolFlags::DEF_LOCAL));
        assert_eq!(scope.lookup(ast.intern("c")), None);
    }

    #[test]
    fn flag_values_match_cpython() {
        assert_eq!(SymbolFlags::DEF_BOUND.bits(), 134);
        assert_eq!(SymbolFlags::DEF_COMP_CELL.bits(), 2048);
        assert_eq!(SymbolScope::Cell as u8, 5);
        let mut flags = SymbolFlags::DEF_LOCAL | SymbolFlags::USE;
        assert!(flags.contains(SymbolFlags::USE));
        assert!(!flags.contains(SymbolFlags::DEF_BOUND));
        assert!(flags.intersects(SymbolFlags::DEF_BOUND));
        flags.remove(SymbolFlags::USE);
        assert_eq!(flags, SymbolFlags::DEF_LOCAL);
        flags.insert(SymbolFlags::DEF_ANNOT);
        assert_eq!(flags.bits(), 258);
    }

    #[test]
    fn keys_find_scopes() {
        let mut ast = Ast::new("");
        let top = ast.intern("top");
        let mut table = SymbolTable::default();
        let module = table.add(
            ScopeKey::Module,
            Scope::new(ScopeKind::Module, top, 0, None),
        );
        assert_eq!(module, ScopeId::MODULE);
        assert_eq!(table.scope_for(ScopeKey::Module), Some(ScopeId::MODULE));
        assert_eq!(table.scope_for(ScopeKey::ModuleAnnotations), None);
        assert_eq!(table[module].kind, ScopeKind::Module);
    }
}
