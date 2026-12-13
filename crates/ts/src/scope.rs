//! Scope analysis: resolves every binding of a parsed [`Program`] before code generation.
//!
//! The analyzer walks the tree once with a stack of lexical frames, then settles captures
//! and frame slots:
//!
//! - `var` declarations and function-level function declarations hoist to the enclosing
//!   function (or module) scope; `let`/`const`/`class` and block-level function declarations
//!   are scoped to their block, and every one of them gets its own frame slot, so sibling
//!   blocks that both declare `let x` never share a slot.
//! - A binding read or written by a nested function becomes a cell: its owner creates the
//!   cell (`CellSource::Slot`) and every function between the owner and the user, the user
//!   included, receives it through its closure (`CellSource::Closure`), in the order of
//!   [`FuncScope::free`].
//! - `this` is a binding of the nearest non-arrow function: slot 0 of methods, constructors
//!   and static initializers, and of plain functions that reference it (through nested arrows
//!   too). Functions and object-literal methods compile with `CodeFlags::JS_THIS`, class
//!   methods and accessors with `METHOD | JS_THIS`, constructors and static initializers
//!   with `METHOD`. Arrows reach it as a captured cell.
//! - A `for (let …)` loop whose head bindings are captured is listed in
//!   [`ScopeTable::per_iter`] so the code generator gives each iteration a fresh cell.
//! - `const enum` members with constant initializers are folded into
//!   [`ScopeTable::const_enums`].
//! - Inside a namespace block, the other blocks' exports (never their private bindings)
//!   are bindings of the namespace object's properties ([`Binding::ns_mirror`]), as are
//!   the members of every declaration of an enum inside its member initializers (closer
//!   bindings shadow them).
//! - At module top level, exported declarations (and every top-level declaration of a
//!   script) are globals of the module namespace; `export { a as b }` makes every store to
//!   `a` also store the global `b`. Private module declarations are frame slots or closure
//!   cells, not names in the namespace. An immutable primitive can be copied at reads
//!   proven to follow initialization, unless a hoisted/early closure retains its cell.
//!
//! Function-like nodes are keyed by their `span.start` ([`ScopeTable::func_of`]); identifier
//! references, declaration names and parameter names by the `span.start` of their identifier
//! ([`ScopeTable::refs`]); declarations without an identifier span (functions, classes,
//! enums, namespaces) by the `span.start` of the declaration ([`ScopeTable::decls`]).

use std::borrow::Cow;
use std::cell::RefCell;

use compiler::Constant;
use compiler::opflags::JsPrivateOp;

use frontend::ast::PyString;
use fast_hash::FastMap;

use crate::ast::{
    ArrayElem, ArrayPatElem, ArrowBody, AssignTarget, BinaryOp, CallArg, ClassMember, ExportDecl,
    Expr, ForEachLeft, ForInit, MemberProp, MethodKind, ObjectProp, Param, Pattern, Program,
    PropKey, Stmt, UnaryOp, VarKind,
};
use crate::codegen::{number_constant, number_key};
use crate::{CompileError, Mode};

mod dynamic;
mod span_map;

pub use span_map::SpanMap;

pub use dynamic::{EvalScope, EvalSite, Outer, OuterEntry, analyze_eval, describe, parse_outer};

/// Index of a function-like scope in [`ScopeTable::funcs`]; the module is `0`.
pub type FuncId = usize;

/// Index of a binding in [`ScopeTable::bindings`].
pub type BindingId = usize;

/// The module scope's [`FuncId`].
pub const MODULE: FuncId = 0;
/// Computed `this[key] = …` writes counted per class (see `computed_attributes`).
pub const MAX_COMPUTED_THIS_KEYS: usize = 4;

/// `super` reference targeting an enclosing class or object method.
pub(crate) const LAZY_USES_SUPER: u8 = 1 << 0;
/// Private field/method reference targeting an enclosing class.
pub(crate) const LAZY_USES_PRIVATE: u8 = 1 << 1;
/// Direct `eval(...)` call inside this function or a descendant.
pub(crate) const LAZY_USES_DIRECT_EVAL: u8 = 1 << 2;
/// `this` reference inside an arrow function.
pub(crate) const LAZY_USES_THIS: u8 = 1 << 3;
/// Tagged template literal (uses module-scope cache cell).
pub(crate) const LAZY_USES_TAGGED_TEMPLATE: u8 = 1 << 4;
/// Assignment/update targeting a read-only exported module global.
pub(crate) const LAZY_WRITES_READONLY_GLOBAL: u8 = 1 << 5;

/// What kind of code unit a function-like scope compiles to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FuncKind {
    /// The module (or script) body.
    Module,
    /// A `function` declaration or expression.
    Function,
    /// An object-literal method or accessor.
    ObjectMethod,
    /// An arrow function: `this` and `super` resolve lexically.
    Arrow,
    /// A class instance method.
    Method,
    /// A class instance getter.
    Getter,
    /// A class instance setter.
    Setter,
    /// A class constructor, compiled to `__init__`, possibly synthesized.
    Constructor,
    /// A `static` method or accessor: `this` is the class (a `classmethod` when used).
    StaticMethod,
    /// A class body, run by `__build_class__` with the namespace in slot 0.
    ClassBody,
    /// The static field initializers and `static {}` blocks of a class, called with the
    /// class as `this` once it exists.
    StaticInit,
    /// A `namespace` body, called with the namespace object.
    Namespace,
}

impl FuncKind {
    /// Whether `this` inside resolves to this function's own `this` binding.
    pub const fn provides_this(self) -> bool {
        matches!(
            self,
            Self::Function
                | Self::ObjectMethod
                | Self::Method
                | Self::Getter
                | Self::Setter
                | Self::Constructor
                | Self::StaticMethod
                | Self::StaticInit
        )
    }

    /// Whether `this` resolves through to the enclosing function.
    pub const fn is_transparent(self) -> bool {
        matches!(self, Self::Arrow | Self::ClassBody)
    }

    /// Whether the function always has a `this` slot (a Python `self`), used or not.
    pub const fn always_this(self) -> bool {
        matches!(
            self,
            Self::Method | Self::Getter | Self::Setter | Self::Constructor | Self::StaticInit
        )
    }
}

/// What declared a binding.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum BindKind {
    /// A compiler-created binding (a destructured parameter's argument, `...args`).
    Hidden,
    /// `var`.
    Var,
    /// An `enum` (merges with namespaces and functions of the same name).
    Enum,
    /// A `namespace`.
    Namespace,
    /// A function declaration.
    Function,
    /// A formal parameter.
    Param,
    /// `let`, or a `catch` parameter.
    Let,
    /// `const`.
    Const,
    /// A class declaration's outer binding (`let`-like).
    Class,
    /// A class's inner, read-only name binding (also the home object `super` uses).
    ClassInner,
    /// A named function expression's own read-only name.
    FuncName,
    /// An `import` binding (read-only).
    Import,
    /// The `this` of a function.
    This,
}

impl BindKind {
    /// Whether assigning to the binding is an error.
    pub const fn is_read_only(self) -> bool {
        matches!(
            self,
            Self::Const | Self::ClassInner | Self::FuncName | Self::Import | Self::This
        )
    }

    /// Whether declaring `other` in a scope that already declares this kind is an early
    /// error: a `let`/`const`/`using` beside another variable, function, class or import
    /// of the same name (`TypeScript` declaration merging involves none of these).
    const fn conflicts_with(self, other: Self) -> bool {
        const fn declared(kind: BindKind) -> bool {
            matches!(
                kind,
                BindKind::Var
                    | BindKind::Function
                    | BindKind::Let
                    | BindKind::Const
                    | BindKind::Class
                    | BindKind::Import
            )
        }
        let lexical = matches!(self, Self::Let | Self::Const) || matches!(other, Self::Let | Self::Const);
        lexical && declared(self) && declared(other)
    }

    /// Whether two declarations of this kind and `other` in one scope share a binding
    /// (a namespace also merges into a preceding class of the same name).
    const fn merges_with(self, other: Self) -> bool {
        const fn var_like(kind: BindKind) -> bool {
            matches!(
                kind,
                BindKind::Var
                    | BindKind::Enum
                    | BindKind::Namespace
                    | BindKind::Function
                    | BindKind::Param
            )
        }
        (var_like(self) && var_like(other))
            || matches!(
                (self, other),
                (Self::Class, Self::Namespace) | (Self::Namespace, Self::Class)
            )
    }
}

/// One binding: a variable, parameter, function, class, import or `this`.
#[derive(Clone, Debug)]
pub struct Binding<'p> {
    /// The declared name.
    pub name: Cow<'p, str>,
    /// What declared it.
    pub kind: BindKind,
    /// The function whose frame holds it.
    pub owner: FuncId,
    /// Its frame slot in the owner (absolute: generator slot and `this` included). Unused
    /// for globals.
    pub slot: u32,
    /// One-based capture ID when a nested function uses it, so the slot holds a
    /// cell. Lowering indexes its active closure layout by this compact ID.
    pub capture: Option<std::num::NonZeroU32>,
    /// A captured loop-head binding whose fresh cell can be deferred until escape.
    pub lazy_cell: bool,
    /// A captured binding no closure can see change: a parameter nothing writes after its
    /// function's entry, or a `const` every capturing closure is made after. Its owner keeps
    /// it in its slot and closures hold its value (`CellSource::Value`), not a cell.
    pub by_value: bool,
    /// For a `const` of a declaration statement in a block or body (not a loop head or a
    /// `switch` case), the end of that statement: closures made after it see the value.
    /// 0 otherwise.
    pub init_end: u32,
    /// For a `let` or `const` of a declaration statement in a block or body (not a loop
    /// head or a `switch` case), the end of its declarator while no reference precedes that
    /// end: no code can then find the binding uninitialized. 0 otherwise.
    pub settled_end: u32,
    /// Whether it lives in the module namespace (`LOAD_GLOBAL`/`STORE_GLOBAL`).
    pub global: bool,
    /// Extra module globals every store to it also writes (`export { a as b }`).
    pub mirrors: Vec<Box<str>>,
    /// The namespace (or enum) object binding whose property of the same name holds the
    /// value: a namespace export, another block's export, or an enum member.
    pub ns_mirror: Option<BindingId>,
    /// Whether any code references it.
    pub referenced: bool,
    /// Whether an activation of its owner can hold several instances of it: it is declared
    /// in the head of a loop of the owner or in a scope nested in a loop's body (a `var`
    /// declared there belongs to the function's top scope, so it is not).
    pub in_loop: bool,
}

/// One function-like scope.
#[derive(Clone, Debug)]
pub struct FuncScope {
    /// The code unit kind.
    pub kind: FuncKind,
    /// The function whose code creates this one (`MAKE_FUNCTION`) and supplies its cells.
    pub parent: Option<FuncId>,
    /// `async`, or a module with top-level `await`.
    pub is_async: bool,
    /// `function*`.
    pub is_generator: bool,
    /// This body can inspect locals dynamically (eval/debugger), including code from
    /// a constructor's instance initializers when it runs those at `super()` in an arrow.
    pub keep_all_locals: bool,
    /// No closure is made while the parameters are bound (in a default or a pattern).
    pub closure_free_params: bool,
    /// The function's source start (0 for scopes without their own syntax node).
    pub start: u32,
    /// A function declaration, made when its scope is entered.
    pub hoisted: bool,
    /// The `this` binding, in slot `base()`, when the function has one.
    pub this_binding: Option<BindingId>,
    /// The original arguments, materialized only when the implicit binding is referenced.
    pub arguments: Option<BindingId>,
    /// References to the implicit `arguments` binding, and how many of them read
    /// `arguments.length` and nothing else.
    pub arguments_refs: u32,
    /// The `arguments.length` reads among [`Self::arguments_refs`].
    pub arguments_length_reads: u32,
    /// A reference to `arguments.length` that is not a plain read (an assignment target, a
    /// `delete` operand, a callee or a tag).
    pub arguments_length_misused: bool,
    /// The function reads `arguments` only as `arguments.length` (no direct `eval`, no
    /// `debugger`): its binding holds the count of explicit arguments, not an object
    /// (`CodeFlags::JS_ARGC`). Settled by [`Analyzer::finish`].
    pub argc_only: bool,
    /// The hidden binding holding the function's `new.target`, when code reads it: a
    /// constructible function (or class constructor) stores it at entry
    /// (`JsControl(NewTarget, this)`, see `docs/contracts/vm.md`), and its arrows and direct
    /// evals read it as a captured cell.
    pub new_target: Option<BindingId>,
    /// One binding per non-rest formal parameter, in order (a hidden one for a
    /// destructured parameter).
    pub params: Vec<BindingId>,
    /// The `...rest` parameter's slot binding.
    pub rest: Option<BindingId>,
    /// A derived constructor whose `super(…)` an arrow may call: the bindings holding the
    /// raw receiver `new` allocated and whether `super()` has run. The arrow reads and
    /// writes them as cells, since the constructor's own copies are frame registers.
    pub super_state: Option<(BindingId, BindingId)>,
    /// Bindings declared directly in the function's top scope, besides `this` and the
    /// parameter slots: hoisted `var`s and functions, top-level lexical declarations,
    /// destructured parameter names, imports. A derived constructor whose `super(…)` runs
    /// in an arrow also lists the bindings its field initializers declare, so their cells
    /// exist before the arrow captures them.
    pub body_bindings: Vec<BindingId>,
    /// The binding naming each frame slot, in slot order starting at `base()`. Block
    /// bindings nothing can find uninitialized share the slots after the dedicated ones
    /// with those of disjoint blocks; such a slot lists the first binding it holds.
    pub slots: Vec<BindingId>,
    /// Fixed slots that hold cells.
    pub captured_locals: usize,
    /// The closure: captured bindings of enclosing functions, in closure order.
    pub free: Vec<BindingId>,
    /// The closure tuple index of each `free` entry of a lazily compiled root function whose
    /// closure is its creator's shared environment; empty when `free` is the closure itself.
    pub free_index: Vec<u32>,
    /// The hidden binding whose slot holds the shared environment of an activation: the
    /// one closure tuple of every function it makes that shares it ([`Self::shares_env`]).
    /// Unbound until the first of them is made.
    pub env: Option<BindingId>,
    /// The shared environment's entries: the union of the `free` lists of the functions
    /// that share it, in first-use order. Each holds what a private closure tuple would: the
    /// binding's cell, or its value ([`Binding::by_value`]).
    pub env_layout: Vec<BindingId>,
    /// Whether the function, when its parent's code makes it, takes the parent's shared
    /// environment as its closure and reads its free variables at that layout's indices:
    /// every binding it captures has one instance per activation of the parent, which
    /// therefore stores it at most once ([`Analyzer::settle_environments`]).
    pub shares_env: bool,
    /// Bitmask of `LAZY_*` flags inhibiting lazy codegen.
    pub lazy_flags: u8,
    /// Private module primitive constants folded inside this function (or nested functions).
    pub module_const_refs: Vec<BindingId>,
}

impl FuncScope {
    /// Whether calls create a generator, coroutine or async generator.
    pub const fn is_resumable(&self) -> bool {
        self.is_async || self.is_generator
    }

    /// The first slot after the generator object (resumable code) or the namespace mapping
    /// (class bodies).
    pub const fn base(&self) -> u32 {
        if matches!(self.kind, FuncKind::ClassBody) {
            1
        } else {
            self.is_resumable() as u32
        }
    }

    /// Positional parameter slots, `this` included (`co_argcount`).
    pub fn argcount(&self) -> u32 {
        u32::from(self.this_binding.is_some()) + self.params.len() as u32
    }

    /// Fixed frame slots.
    pub const fn nlocals(&self) -> u32 {
        self.base() + self.slots.len() as u32
    }
}

/// A lexical scope other than a function's top scope, for the bindings it declares.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BlockKey {
    /// A `{ … }` statement, by its `span.start`.
    Block(u32),
    /// The protected block of a `try`, by the statement's `span.start`.
    Try(u32),
    /// The `finally` block of a `try`, by the statement's `span.start`.
    Finally(u32),
    /// A `catch` clause (parameter and body), by the clause's `span.start`.
    Catch(u32),
    /// The head of a `for (;;)` loop, by the statement's `span.start`.
    For(u32),
    /// The per-iteration binding of a `for…in`/`for…of`, by the statement's `span.start`.
    ForEach(u32),
    /// The case block of a `switch`, by the statement's `span.start`.
    Switch(u32),
    /// The scope holding a class's inner name binding, by the class's `span.start`.
    Class(u32),
    /// A `static { … }` block, by its `span.start`.
    Static(u32),
}

/// The scopes of one class.
#[derive(Clone, Debug)]
pub struct ClassInfo {
    /// The class body unit.
    pub body: FuncId,
    /// The constructor (explicit or synthesized), compiled to `__init__`.
    pub ctor: FuncId,
    /// The static initializer, when the class has static fields or blocks.
    pub static_init: Option<FuncId>,
    /// Instance fields whose computed names are absent from `__static_attributes__`.
    pub computed_fields: u8,
    /// The inner name binding, which holds the class once it is created.
    pub binding: BindingId,
    /// The private names the class declares, in declaration order.
    pub privates: Vec<PrivateName>,
    /// The hidden binding holding each private method or accessor function, by the
    /// member's `span.start`.
    pub private_fns: SpanMap,
}

/// The slot and access operations of a lexically declared private element.
#[derive(Clone, Copy, Debug)]
pub struct PrivateSlot {
    /// The name's position among the class's names of the same placement (static or instance).
    pub index: u32,
    /// The read operation for this declaration kind.
    pub get: JsPrivateOp,
    /// The write operation for this declaration kind.
    pub set: JsPrivateOp,
}

/// A private name a class declares.
#[derive(Clone, Debug)]
pub struct PrivateName {
    /// The name, without `#`.
    pub name: Box<str>,
    /// The hidden binding holding the private environment of the name's placement, made
    /// when the class is evaluated; [`ScopeTable::private_slots`] gives the name's slot in it.
    pub binding: BindingId,
    /// Whether the name is declared `static` (lives on the class, not its instances).
    pub is_static: bool,
}

/// The compile-time value of an enum member.
#[derive(Clone, PartialEq, Debug)]
pub enum EnumValue {
    /// A number.
    Num(f64),
    /// A string.
    Str(PyString),
}

/// Everything the code generator needs to know about bindings.
#[derive(Clone, Debug, Default)]
pub struct ScopeTable<'p> {
    /// The function-like scopes; [`MODULE`] first.
    pub funcs: Vec<FuncScope>,
    /// Every binding.
    pub bindings: Vec<Binding<'p>>,
    /// Number of distinct captured bindings across the module.
    pub capture_count: u32,
    /// The binding each identifier (reference, declaration name, parameter) resolves to,
    /// by the identifier's `span.start`. Absent: a global.
    pub refs: SpanMap,
    /// The scope of each function-like node, by its `span.start`.
    pub func_of: SpanMap,
    /// The binding a function, class, enum or namespace declaration (or a named function
    /// expression, for its own name) initializes, by the node's `span.start`.
    pub decls: SpanMap,
    /// The bindings each block-like scope declares.
    pub blocks: FastMap<BlockKey, Vec<BindingId>>,
    /// The scopes of each class, by the class's `span.start`.
    pub classes: FastMap<u32, ClassInfo>,
    /// The bindings of each `import`'s specifiers, in order, by the declaration's
    /// `span.start`.
    pub imports: FastMap<u32, Vec<BindingId>>,
    /// The export a named or default import reads (`default` for a default import): a live
    /// import reads it as a property of what its slot or cell holds (the holder
    /// `JsImport("internal:binding", …)` gives). Namespace imports just read their slot.
    pub import_values: FastMap<BindingId, Box<str>>,
    /// Private module primitive constants eligible for propagation.
    pub module_constants: FastMap<BindingId, Constant>,
    /// Identifier read positions eligible for primitive constant propagation.
    pub constant_reads: SpanMap,
    /// Statically named instance attributes, keyed by the class body function.
    pub static_attributes: FastMap<FuncId, Vec<PyString>>,
    /// Distinct module-level keys of computed `this[key] = …` writes (a brand or tag
    /// symbol such as `this[kType]`), keyed by the class body function. Each reserves an
    /// inline key/value pair, as a computed class field does; at most
    /// [`MAX_COMPUTED_THIS_KEYS`] per class.
    pub computed_attributes: FastMap<FuncId, Vec<Box<str>>>,
    /// The captured `let`/`const` head bindings of each `for (;;)` loop that needs a fresh
    /// cell per iteration, by the statement's `span.start`.
    pub per_iter: FastMap<u32, Vec<BindingId>>,
    /// Member values of each `enum` declaration (`None` when computed at run time), by
    /// the declaration's `span.start`.
    pub enum_values: FastMap<u32, Vec<Option<EnumValue>>>,
    /// The constant members of each `const enum` binding, for inlining `E.A`.
    pub const_enums: FastMap<BindingId, FastMap<Box<str>, EnumValue>>,
    /// The private name binding each private reference resolves to: `o.#x` by the
    /// member expression's `span.end`, `#x in o` by its `span.start`.
    pub private_refs: SpanMap,
    /// The slot and access operations of each private name binding.
    pub private_slots: FastMap<BindingId, PrivateSlot>,
    /// The hidden module-scope binding caching each tagged template site's template
    /// object (`undefined` until the site first runs), by the template's `span.end`.
    pub templates: SpanMap,
    /// The exported enum and namespace declarations of each namespace binding (the outer
    /// declaration and the block's own parameter), for inlining `NS.E.A`.
    pub ns_members: FastMap<BindingId, FastMap<Cow<'p, str>, BindingId>>,
    /// Each direct `eval(…)` call, by the `span.start` of its `eval` identifier.
    pub direct_evals: FastMap<u32, EvalSite>,
    /// The binding each `new.target` expression reads, by its `span.start`; absent where
    /// `new.target` is always `undefined` (methods, accessors, static initializers).
    pub new_targets: SpanMap,
    /// The index of each entry of each function's shared environment
    /// ([`FuncScope::env_layout`]), by the function and the binding.
    pub env_index: FastMap<(FuncId, BindingId), u32>,
    /// Whether code names `require` where no declaration binds it, so an ES module's
    /// prologue binds Bun's module `require` (as a direct `eval` might name it too).
    pub names_require: bool,
    /// Whether this CommonJS module can observe its wrapper bindings.
    pub needs_commonjs_wrapper: bool,
}

#[derive(Default)]
struct ScopeBuffers {
    funcs: Vec<FuncScope>,
    spans: [SpanMap; 7],
    blocks: FastMap<BlockKey, Vec<BindingId>>,
}

thread_local! {
    static SCOPE_BUFFERS: RefCell<Option<ScopeBuffers>> = const { RefCell::new(None) };
    static ANALYSIS_BUFFERS: RefCell<Option<AnalysisBuffers>> = const { RefCell::new(None) };
}

fn take_buffers<T: Default>(slot: &'static std::thread::LocalKey<RefCell<Option<T>>>) -> T {
    slot.try_with(|slot| slot.borrow_mut().take()).ok().flatten().unwrap_or_default()
}

fn save_buffers<T>(slot: &'static std::thread::LocalKey<RefCell<Option<T>>>, buffers: T) {
    let _ = slot.try_with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(buffers);
        }
    });
}

fn retain_vec<T>(vec: &mut Vec<T>, max_capacity: usize) -> Vec<T> {
    let mut vec = std::mem::take(vec);
    if vec.capacity() > max_capacity {
        return Vec::new();
    }
    vec.clear();
    vec
}

impl Drop for ScopeTable<'_> {
    fn drop(&mut self) {
        if self.funcs.capacity() == 0 {
            return;
        }
        let mut blocks = std::mem::take(&mut self.blocks);
        if blocks.capacity() > 128 {
            blocks = FastMap::default();
        } else {
            blocks.clear();
        }
        // Only store buffers with no source/arena borrows. Keep retained pools compact
        // so compiling a small file after `fork()` touches minimal CoW pages.
        save_buffers(&SCOPE_BUFFERS, ScopeBuffers {
            funcs: retain_vec(&mut self.funcs, 64),
            spans: [
                self.refs.recycle(1024),
                self.func_of.recycle(256),
                self.decls.recycle(256),
                self.constant_reads.recycle(128),
                self.private_refs.recycle(128),
                self.templates.recycle(128),
                self.new_targets.recycle(128),
            ],
            blocks,
        });
    }
}

impl ScopeTable<'_> {
    fn with_buffers() -> Self {
        let mut table = Self::default();
        ScopeBuffers {
            funcs: table.funcs,
            spans: [
                table.refs,
                table.func_of,
                table.decls,
                table.constant_reads,
                table.private_refs,
                table.templates,
                table.new_targets,
            ],
            blocks: table.blocks,
        } = take_buffers(&SCOPE_BUFFERS);
        table
    }

    /// The value of the `const enum` member `object.member`, when `object` names a
    /// `const enum` directly or through namespace exports (`E`, `NS.E`, `A.B.E`).
    pub fn const_enum_member(&self, object: &Expr, member: &str) -> Option<&EnumValue> {
        if self.const_enums.is_empty() {
            return None;
        }
        let binding = self.static_binding(object)?;
        self.const_enums.get(&binding)?.get(member)
    }

    /// The declaration binding `expr` statically denotes: a resolved identifier, or an
    /// enum or namespace export of a namespace it denotes.
    fn static_binding(&self, expr: &Expr) -> Option<BindingId> {
        match expr {
            Expr::Ident(_, span) => self.refs.get(span.start),
            Expr::Member {
                object,
                prop: MemberProp::Ident(name),
                optional: false,
                ..
            } => {
                let namespace = self.static_binding(object)?;
                self.ns_members.get(&namespace)?.get(*name).copied()
            }
            _ => None,
        }
    }

    /// The function `this` resolves to inside `func`, when it has one.
    pub fn this_of(&self, func: FuncId) -> Option<BindingId> {
        let mut current = func;
        loop {
            let scope = &self.funcs[current];
            if scope.kind.is_transparent() {
                current = scope.parent?;
            } else if scope.kind.provides_this() {
                return scope.this_binding;
            } else {
                return None;
            }
        }
    }
}

/// Whether `name` is one of the wrapper names the CommonJS prologue binds in a module's
/// globals (`internal:commonjs`), so it is not an unresolvable reference.
pub(crate) fn is_commonjs_wrapper_name(name: &str) -> bool {
    matches!(name, "exports" | "require" | "module" | "__filename" | "__dirname")
}

/// Analyzes `program`.
pub fn analyze<'p>(program: &Program<'p>, mode: Mode) -> Result<ScopeTable<'p>, CompileError> {
    let mut analyzer = Analyzer::new(mode == Mode::Script || !program.is_module, false);
    analyzer.module(program);
    if let Some(error) = analyzer.error.take() {
        return Err(error);
    }
    Ok(analyzer.finish())
}

/// The analysis of a lazily compiled JS function.
pub(crate) struct LazyScope<'p> {
    /// The scope table, with synthetic outer scope `0` and the target function at `func`.
    pub table: ScopeTable<'p>,
    /// The target function's [`FuncId`].
    pub func: FuncId,
}

/// Analyzes one lazily compiled JS function seeded with its enclosing closure captures
/// (in exact closure slot order `0..N`) and any folded module-level primitive constants.
pub(crate) fn analyze_lazy<'p>(
    kind: FuncKind,
    span_start: u32,
    params: &'p [Param<'p>],
    body: LazyBody<'p>,
    is_async: bool,
    is_generator: bool,
    captures: &'p [crate::LazyCapture],
    module_constants: &'p [(Box<str>, Constant)],
) -> Result<LazyScope<'p>, CompileError> {
    let mut analyzer = Analyzer::new(false, false);
    analyzer.preserve_module_constants = !module_constants.is_empty();
    let outer = analyzer.new_func(FuncKind::Module, false, false);
    analyzer.func = outer;
    analyzer.push_frame(FrameKey::Func(outer), ExportTarget::None);
    let mut capture_bindings = Vec::with_capacity(captures.len());
    for capture in captures {
        let binding = analyzer.new_binding(&*capture.name, capture.kind, outer);
        if let Some(import) = &capture.import_name {
            analyzer.t.import_values.insert(binding, import.clone());
        }
        if !capture.mirrors.is_empty() {
            analyzer.t.bindings[binding].mirrors = capture.mirrors.to_vec();
        }
        let at = analyzer.binding_entry(0, (&*capture.name).into(), binding);
        analyzer.shadows[at].binding = binding;
        capture_bindings.push(binding);
    }
    for (name, constant) in module_constants {
        let binding = analyzer.new_binding(&**name, BindKind::Const, outer);
        analyzer.t.module_constants.insert(binding, constant.clone());
        let at = analyzer.binding_entry(0, (&**name).into(), binding);
        analyzer.shadows[at].binding = binding;
    }
    let fn_body = match body {
        LazyBody::Stmts(stmts) => FnBody::Stmts(stmts),
        LazyBody::Expr(expr) => FnBody::Expr(expr),
    };
    let func = analyzer.function(kind, span_start, params, fn_body, is_async, is_generator);
    analyzer.pop_frame();
    if let Some(error) = analyzer.error.take() {
        return Err(error);
    }
    let mut table = analyzer.finish();
    debug_assert!(
        table.funcs[func]
            .free
            .iter()
            .all(|binding| capture_bindings.contains(binding)),
        "lazy function discovered unexpected outer capture"
    );
    for (&binding, capture) in capture_bindings.iter().zip(captures) {
        table.bindings[binding].by_value = capture.by_value;
    }
    if captures.iter().zip(0..).any(|(capture, position)| capture.index != position) {
        table.funcs[func].free_index = captures.iter().map(|capture| capture.index).collect();
    }
    for &binding in &capture_bindings {
        if table.bindings[binding].capture.is_none() {
            table.capture_count = table.capture_count.checked_add(1).expect("capture index fits u32");
            table.bindings[binding].capture = std::num::NonZeroU32::new(table.capture_count);
            table.funcs[outer].captured_locals += 1;
        }
    }
    table.funcs[func].free = capture_bindings;
    Ok(LazyScope { table, func })
}

/// Body passed to [`analyze_lazy`].
#[derive(Clone, Copy)]
pub(crate) enum LazyBody<'p> {
    /// Block statement list body.
    Stmts(&'p [Stmt<'p>]),
    /// Concise arrow expression body.
    Expr(&'p Expr<'p>),
}

/// Where an `export` in the current function's top scope sends the binding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExportTarget {
    /// Exports are not allowed here.
    None,
    /// A module global.
    Global,
    /// A property of the namespace object in this binding.
    Namespace(BindingId),
}

/// Where a frame records the bindings it declares.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameKey {
    /// A function's top scope.
    Func(FuncId),
    /// A block-like scope.
    Block(BlockKey),
    /// Not recorded (a named function expression's name scope).
    None,
}

#[derive(Debug)]
struct Frame {
    func: FuncId,
    key: FrameKey,
    first_name: Option<usize>,
    class: Option<BindingId>,
    export: ExportTarget,
    /// Whether the scope is entered once per iteration of a loop of `func`.
    in_loop: bool,
}

/// An installed name: its outer shadow and the next name to undo on frame exit.
struct Shadow {
    frame: usize,
    binding: BindingId,
    outer: Option<usize>,
    next_in_frame: Option<usize>,
}

/// A derived class's explicit constructor being analyzed: what its instance initialization
/// (fields, then parameter properties), which `super(…)` runs, reads.
struct DerivedCtor {
    /// The constructor scope.
    func: FuncId,
    /// The uses recorded while analyzing the instance field initializers.
    field_uses: std::ops::Range<usize>,
    /// The bindings declared while analyzing them (class expressions' inner names).
    field_bindings: std::ops::Range<usize>,
    /// The arrows that call `super(…)`: they run the instance initialization themselves.
    arrows: Vec<FuncId>,
}

#[derive(Default)]
struct AnalysisBuffers {
    frames: Vec<Frame>,
    shadows: Vec<Shadow>,
    uses: Vec<(FuncId, BindingId)>,
    per_iter: Vec<(u32, std::ops::Range<BindingId>)>,
    deferred_const_uses: Vec<(u32, FuncId, BindingId)>,
    derived_ctors: Vec<DerivedCtor>,
}

struct Analyzer<'p> {
    t: ScopeTable<'p>,
    frames: Vec<Frame>,
    names: FastMap<Cow<'p, str>, usize>,
    shadows: Vec<Shadow>,
    uses: Vec<(FuncId, BindingId)>,
    per_iter: Vec<(u32, std::ops::Range<BindingId>)>,
    func: FuncId,
    script: bool,
    deferred_const_uses: Vec<(u32, FuncId, BindingId)>,
    /// Every name something may write, with the function writing it: assignment and
    /// update targets, loop heads and declarations other than parameters (by name, so
    /// shadowing over-approximates). A parameter none of whose function's code writes it
    /// is captured by value.
    writes: Vec<(FuncId, Cow<'p, str>)>,
    /// Hoisting the declarations of a `switch`'s cases.
    hoisting_cases: bool,
    /// Binding the names of a declaration: its pattern's identifiers are not references.
    declaring: bool,
    /// The block enclosing each block scope in the same function, `None` directly in the
    /// function's top scope.
    block_parents: FastMap<BlockKey, Option<BlockKey>>,
    /// How many loops of each function enclose the code being analyzed.
    loops: Vec<u32>,
    error: Option<CompileError>,
    /// The exported member names of every block of each namespace binding: a block reads
    /// and writes the other blocks' exports as properties of the namespace object.
    ns_exports: FastMap<BindingId, Vec<&'p str>>,
    /// The member names of every declaration of each enum binding, in scope (as
    /// properties of the enum object) in member initializers.
    enum_members: FastMap<BindingId, Vec<&'p str>>,
    /// The enclosing derived class constructors, innermost last.
    derived_ctors: Vec<DerivedCtor>,
    /// The class constructor whose instance field initializers are being analyzed: they run
    /// in its frame but, as methods would, see `new.target` as `undefined`.
    field_initializers: Option<FuncId>,
    /// For `eval` code, whether its caller is inside a non-arrow function: `new.target`
    /// reaching scope [`MODULE`] (the caller's environment) without the caller's binding is
    /// then `undefined` rather than a syntax error.
    eval_in_function: bool,
    /// When `true` ([`analyze_lazy`]), seeded `module_constants` were already verified
    /// constant by full module analysis and must stay foldable even for inner hoisted functions.
    preserve_module_constants: bool,
}

impl Drop for Analyzer<'_> {
    fn drop(&mut self) {
        save_buffers(&ANALYSIS_BUFFERS, AnalysisBuffers {
            frames: retain_vec(&mut self.frames, 64),
            shadows: retain_vec(&mut self.shadows, 512),
            uses: retain_vec(&mut self.uses, 1024),
            per_iter: retain_vec(&mut self.per_iter, 64),
            deferred_const_uses: retain_vec(&mut self.deferred_const_uses, 128),
            derived_ctors: retain_vec(&mut self.derived_ctors, 16),
        });
    }
}

/// The body of a function being analyzed.
#[derive(Clone, Copy)]
enum FnBody<'p> {
    Stmts(&'p [Stmt<'p>]),
    Expr(&'p Expr<'p>),
}

impl<'p> Analyzer<'p> {
    fn new(script: bool, eval_in_function: bool) -> Self {
        let AnalysisBuffers { frames, shadows, uses, per_iter, deferred_const_uses, derived_ctors } =
            take_buffers(&ANALYSIS_BUFFERS);
        Self {
            t: ScopeTable::with_buffers(),
            frames,
            names: FastMap::default(),
            shadows,
            uses,
            per_iter,
            func: MODULE,
            script,
            deferred_const_uses,
            writes: Vec::new(),
            hoisting_cases: false,
            declaring: false,
            block_parents: FastMap::default(),
            loops: Vec::new(),
            error: None,
            ns_exports: FastMap::default(),
            enum_members: FastMap::default(),
            derived_ctors,
            field_initializers: None,
            eval_in_function,
            preserve_module_constants: false,
        }
    }

    /// Marks `flag` on `start` and its enclosing function scopes up to (excluding) `stop`.
    fn mark_lazy_ancestors(&mut self, start: FuncId, stop: FuncId, flag: u8) {
        let mut current = start;
        while current != stop {
            self.t.funcs[current].lazy_flags |= flag;
            match self.t.funcs[current].parent {
                Some(parent) => current = parent,
                None => break,
            }
        }
    }

    // ── scopes and declarations ─────────────────────────────────────────────────

    fn new_func(&mut self, kind: FuncKind, is_async: bool, is_generator: bool) -> FuncId {
        let parent = (!self.t.funcs.is_empty()).then_some(self.func);
        self.t.funcs.push(FuncScope {
            kind,
            parent,
            is_async,
            is_generator,
            keep_all_locals: false,
            closure_free_params: false,
            start: 0,
            hoisted: false,
            this_binding: None,
            arguments: None,
            arguments_refs: 0,
            arguments_length_reads: 0,
            arguments_length_misused: false,
            argc_only: false,
            new_target: None,
            params: Vec::new(),
            rest: None,
            super_state: None,
            body_bindings: Vec::new(),
            slots: Vec::new(),
            captured_locals: 0,
            free: Vec::new(),
            free_index: Vec::new(),
            env: None,
            env_layout: Vec::new(),
            shares_env: false,
            lazy_flags: 0,
            module_const_refs: Vec::new(),
        });
        self.loops.push(0);
        self.t.funcs.len() - 1
    }

    /// Whether the code being analyzed is inside a loop of `func`.
    fn in_loop(&self, func: FuncId) -> bool {
        self.loops.get(func).is_some_and(|&depth| depth != 0)
    }

    fn push_frame(&mut self, key: FrameKey, export: ExportTarget) {
        if let FrameKey::Block(block) = key {
            let mut parent = None;
            for frame in self.frames.iter().rev() {
                match frame.key {
                    FrameKey::Block(outer) if frame.func == self.func => {
                        parent = Some(outer);
                        break;
                    }
                    FrameKey::Block(_) | FrameKey::Func(_) => break,
                    FrameKey::None => {}
                }
            }
            self.block_parents.entry(block).or_insert(parent);
        }
        self.frames.push(Frame {
            func: self.func,
            key,
            first_name: None,
            class: None,
            export,
            in_loop: !matches!(key, FrameKey::Func(_)) && self.in_loop(self.func),
        });
    }

    fn pop_frame(&mut self) {
        let frame = self.frames.pop().expect("a frame to leave");
        if self.frames.is_empty() {
            // The analyzer won't look up another name after the outermost scope.
            return;
        }
        let mut index = frame.first_name;
        while let Some(at) = index {
            let entry = &self.shadows[at];
            let name = &*self.t.bindings[entry.binding].name;
            if let Some(outer) = entry.outer {
                *self.names.get_mut(name).expect("the current binding") = outer;
            } else {
                self.names.remove(name);
            }
            index = entry.next_in_frame;
        }
    }

    /// Finds the declaration in one particular frame, not an outer one with the same name.
    fn lookup_in(&self, frame: usize, name: &str) -> Option<BindingId> {
        let mut at = *self.names.get(name)?;
        loop {
            let entry = &self.shadows[at];
            if entry.frame <= frame {
                return (entry.frame == frame).then_some(entry.binding);
            }
            at = entry.outer?;
        }
    }

    /// Finds a name's shadow entry in `frame`, installing `vacant` if absent.
    /// A hoisted `var` may need to be spliced below a closer binding.
    fn binding_entry(&mut self, frame: usize, name: Cow<'p, str>, vacant: BindingId) -> usize {
        use std::collections::hash_map::Entry;

        let entry = self.names.entry(name);
        let mut outer = match &entry {
            Entry::Occupied(entry) => Some(*entry.get()),
            Entry::Vacant(_) => None,
        };
        let mut closer = None;
        while let Some(at) = outer {
            let shadow = &self.shadows[at];
            if shadow.frame < frame {
                break;
            }
            if shadow.frame == frame {
                return at;
            }
            closer = Some(at);
            outer = shadow.outer;
        }
        let at = self.shadows.len();
        self.shadows.push(Shadow {
            frame,
            binding: vacant,
            outer,
            next_in_frame: self.frames[frame].first_name.replace(at),
        });
        if let Some(closer) = closer {
            self.shadows[closer].outer = Some(at);
        } else {
            entry.insert_entry(at);
        }
        at
    }

    /// Makes `func` current with a new top frame; returns the previous function.
    fn enter_func(&mut self, func: FuncId, export: ExportTarget) -> FuncId {
        let saved = self.func;
        self.func = func;
        self.push_frame(FrameKey::Func(func), export);
        saved
    }

    fn leave_func(&mut self, saved: FuncId) {
        self.pop_frame();
        self.func = saved;
    }

    /// The module-scope binding caching the template object of the tagged template site
    /// ending at `end`: every evaluation of a site passes the same object, distinct per site.
    fn template_site(&mut self, end: u32) -> BindingId {
        self.mark_lazy_ancestors(self.func, MODULE, LAZY_USES_TAGGED_TEMPLATE);
        if let Some(binding) = self.t.templates.get(end) {
            return binding;
        }
        let binding = self.new_binding(".template", BindKind::Var, MODULE);
        self.t.funcs[MODULE].body_bindings.push(binding);
        self.t.templates.insert(end, binding);
        binding
    }

    fn new_binding(&mut self, name: impl Into<Cow<'p, str>>, kind: BindKind, owner: FuncId) -> BindingId {
        self.t.bindings.push(Binding {
            name: name.into(),
            kind,
            owner,
            slot: u32::MAX, // unassigned until finish lays out fixed slots
            capture: None,
            lazy_cell: false,
            by_value: false,
            init_end: 0,
            settled_end: 0,
            global: false,
            mirrors: Vec::new(),
            ns_mirror: None,
            referenced: false,
            in_loop: self.in_loop(owner),
        });
        self.t.bindings.len() - 1
    }

    /// Declares `name` in frame `index`, merging with a mergeable earlier declaration.
    fn declare_in(&mut self, index: usize, name: Cow<'p, str>, kind: BindKind, exported: bool) -> BindingId {
        if kind != BindKind::Param {
            self.note_write(name.clone());
        }
        let next = self.t.bindings.len();
        let at = self.binding_entry(index, name.clone(), next);
        let existing = self.shadows[at].binding;
        let binding = if existing != next && self.t.bindings[existing].kind.merges_with(kind) {
            let current = &mut self.t.bindings[existing];
            current.kind = current.kind.max(kind);
            existing
        } else {
            if existing != next && self.t.bindings[existing].kind.conflicts_with(kind) {
                self.fail(
                    &format!("Identifier '{name}' has already been declared"),
                    crate::token::Span::default(),
                );
            }
            self.shadows[at].binding = next;
            let frame = &self.frames[index];
            let (func, key, in_loop) = (frame.func, frame.key, frame.in_loop);
            let binding = self.new_binding(name, kind, func);
            self.t.bindings[binding].in_loop = in_loop;
            match key {
                FrameKey::Func(func) if !matches!(kind, BindKind::Param | BindKind::This) => {
                    self.t.funcs[func].body_bindings.push(binding);
                }
                FrameKey::Func(_) => {}
                FrameKey::Block(key) => self.t.blocks.entry(key).or_default().push(binding),
                FrameKey::None => {}
            }
            if key == FrameKey::Func(MODULE) && self.script && kind != BindKind::Import {
                self.t.bindings[binding].global = true;
            }
            binding
        };
        if exported {
            match self.frames[index].export {
                ExportTarget::Global => self.t.bindings[binding].global = true,
                ExportTarget::Namespace(ns) => self.t.bindings[binding].ns_mirror = Some(ns),
                ExportTarget::None => {}
            }
        }
        let entry = &self.t.bindings[binding];
        if entry.global {
            self.t.needs_commonjs_wrapper |= is_commonjs_wrapper_name(&entry.name);
        }
        binding
    }

    /// Binds `name` in the current frame to the property `name` of the object in `object`
    /// (another namespace block's export, an enum member), unless the frame declares it.
    fn declare_member(&mut self, name: &'p str, kind: BindKind, object: BindingId) {
        let frame = self.frames.len() - 1;
        let next = self.t.bindings.len();
        let at = self.binding_entry(frame, name.into(), next);
        if self.shadows[at].binding == next {
            let binding = self.new_binding(name, kind, self.frames[frame].func);
            self.t.bindings[binding].ns_mirror = Some(object);
        }
    }

    fn declare(&mut self, name: &'p str, kind: BindKind, exported: bool) -> BindingId {
        let index = self.frames.len() - 1;
        self.declare_in(index, name.into(), kind, exported)
    }

    /// Declares a `var` in the current function's top scope.
    fn declare_var(&mut self, name: &'p str, exported: bool) -> BindingId {
        let func = self.func;
        let index = self
            .frames
            .iter()
            .rposition(|frame| frame.key == FrameKey::Func(func))
            .expect("every function has a top frame");
        self.declare_in(index, name.into(), BindKind::Var, exported)
    }

    fn lookup(&self, name: &str) -> Option<BindingId> {
        self.names.get(name).map(|&at| self.shadows[at].binding)
    }

    fn use_binding(&mut self, binding: BindingId) {
        let entry = &mut self.t.bindings[binding];
        if entry.owner == self.func && entry.ns_mirror.is_none() && self.field_initializers.is_none() {
            // Already local. Constructor field initializers are the exception: an
            // arrow's super() may need to replay their reads in a different frame.
            entry.referenced = true;
        } else {
            self.uses.push((self.func, binding));
        }
    }

    /// The binding a reference to `name` reads or writes: the nearest lexical
    /// declaration, or the implicit `arguments` object of the nearest enclosing
    /// function that owns one.
    fn lookup_reference(&mut self, name: &str) -> Option<BindingId> {
        if name == "arguments" {
            self.resolve_arguments()
        } else {
            self.lookup(name)
        }
    }

    /// Notes that code of the current function may write `name` ([`Analyzer::writes`]).
    fn note_write(&mut self, name: Cow<'p, str>) {
        self.writes.push((self.func, name));
    }

    /// Notes every name `pat` binds as written.
    fn note_pattern_writes(&mut self, pat: &'p Pattern<'p>) {
        visit_pattern_names(pat, &mut |name| self.note_write(Cow::Borrowed(name)));
    }

    /// Notes a reference at `start` that can run before `binding`'s declaration finishes.
    fn note_reference(&mut self, binding: BindingId, start: u32) {
        let entry = &mut self.t.bindings[binding];
        if start < entry.settled_end {
            entry.settled_end = 0;
        }
    }

    fn resolve(&mut self, name: &str, start: u32) {
        if let Some(binding) = self.lookup_reference(name) {
            if !self.declaring {
                self.note_reference(binding, start);
            }
            self.t.refs.insert(start, binding);
            let entry = &self.t.bindings[binding];
            if entry.global && entry.kind.is_read_only() && entry.owner != self.func {
                self.mark_lazy_ancestors(self.func, MODULE, LAZY_WRITES_READONLY_GLOBAL);
            }
            self.use_binding(binding);
        } else {
            self.note_global_name(name);
        }
    }

    fn note_global_name(&mut self, name: &str) {
        self.t.names_require |= name == "require";
        self.t.needs_commonjs_wrapper |= is_commonjs_wrapper_name(name);
    }

    fn resolve_arguments(&mut self) -> Option<BindingId> {
        let explicit = self.names.get("arguments").map(|&at| &self.shadows[at]);
        for (index, frame) in self.frames.iter().enumerate().rev() {
            if let Some(entry) = explicit.filter(|entry| entry.frame == index) {
                return Some(entry.binding);
            }
            if let FrameKey::Func(func) = frame.key
                && self.t.funcs[func].kind.provides_this()
                && self.t.funcs[func].kind != FuncKind::StaticInit
            {
                let binding = self.t.funcs[func].arguments.unwrap_or_else(|| {
                    self.new_binding("arguments", BindKind::Hidden, func)
                });
                self.t.funcs[func].arguments = Some(binding);
                self.t.funcs[func].arguments_refs += 1;
                return Some(binding);
            }
        }
        None
    }

    /// The `new.target` binding of `func`, a constructible function or class constructor,
    /// created on first use (with the constructor's `this`, which its entry passes).
    fn ensure_new_target(&mut self, func: FuncId) -> BindingId {
        if let Some(binding) = self.t.funcs[func].new_target {
            return binding;
        }
        let binding = self.new_binding(".new.target", BindKind::Hidden, func);
        self.t.funcs[func].new_target = Some(binding);
        self.t.funcs[func].body_bindings.push(binding);
        if self.t.funcs[func].kind == FuncKind::Constructor {
            // The constructor's own entry reads it, wherever `new.target` appears.
            let this = self.ensure_this(func);
            self.uses.push((func, this));
        }
        binding
    }

    /// The `new.target` binding of the non-arrow function `func`: the one it has, else for a
    /// constructible function (not a generator or async function) or class constructor a new
    /// one; none for a constructor's instance field initializers. The environment of `eval`
    /// code (scope [`MODULE`], whose kind stands for the caller's) only has the binding its
    /// caller passed.
    fn new_target_of(&mut self, func: FuncId) -> Option<BindingId> {
        if self.field_initializers == Some(func) {
            return None;
        }
        let scope = &self.t.funcs[func];
        if scope.new_target.is_some() {
            return scope.new_target;
        }
        let constructible = scope.kind == FuncKind::Constructor
            || (scope.kind == FuncKind::Function && !scope.is_async && !scope.is_generator);
        (func != MODULE && constructible).then(|| self.ensure_new_target(func))
    }

    /// The binding `new.target` reads here, by the nearest non-arrow function: a
    /// constructible one's, `None` (always `undefined`) for a generator, async function,
    /// method, accessor or static initializer; outside any function, a syntax error.
    fn resolve_new_target(&mut self, span: crate::token::Span) -> Option<BindingId> {
        let mut current = self.func;
        loop {
            let scope = &self.t.funcs[current];
            if scope.kind.is_transparent() {
                match scope.parent {
                    Some(parent) => current = parent,
                    None => break,
                }
                continue;
            }
            let undefined = if current == MODULE { self.eval_in_function } else { scope.kind.provides_this() };
            if let Some(binding) = self.new_target_of(current) {
                self.use_binding(binding);
                return Some(binding);
            }
            if undefined {
                return None;
            }
            break;
        }
        self.fail("new.target expression is not allowed here", span);
        None
    }

    fn ensure_this(&mut self, func: FuncId) -> BindingId {
        if let Some(binding) = self.t.funcs[func].this_binding {
            return binding;
        }
        let binding = self.new_binding("this", BindKind::This, func);
        self.t.funcs[func].this_binding = Some(binding);
        binding
    }

    fn resolve_this(&mut self) {
        let mut current = self.func;
        loop {
            let scope = &mut self.t.funcs[current];
            if scope.kind.is_transparent() {
                scope.lazy_flags |= LAZY_USES_THIS;
                match scope.parent {
                    Some(parent) => current = parent,
                    None => return,
                }
            } else if scope.kind.provides_this() {
                let binding = self.ensure_this(current);
                self.use_binding(binding);
                return;
            } else {
                // Codegen reads CommonJS's global `this` when no scope supplies it.
                self.t.needs_commonjs_wrapper = true;
                return;
            }
        }
    }

    /// Resolves a `super` reference: the enclosing class and `this`. The operand of
    /// `delete` (`deleting`) only evaluates `this` before it throws, so it needs no home
    /// object and is valid in object-literal methods as well.
    fn resolve_super(&mut self, span: crate::token::Span, deleting: bool) {
        // The nearest class, unless an object literal method is nearer: `Some(None)`.
        let home = self.frames.iter().rev().find_map(|frame| {
            if frame.class.is_some() {
                return Some(frame.class);
            }
            match frame.key {
                FrameKey::Func(func) if self.t.funcs[func].kind == FuncKind::ObjectMethod => {
                    Some(None)
                }
                _ => None,
            }
        });
        match home {
            Some(Some(class)) => {
                let owner = self.t.bindings[class].owner;
                self.mark_lazy_ancestors(self.func, owner, LAZY_USES_SUPER);
                self.use_binding(class);
                self.resolve_this();
            }
            Some(None) if deleting => {
                let mut current = self.func;
                loop {
                    self.t.funcs[current].lazy_flags |= LAZY_USES_SUPER;
                    if self.t.funcs[current].kind == FuncKind::ObjectMethod {
                        break;
                    }
                    match self.t.funcs[current].parent {
                        Some(parent) => current = parent,
                        None => break,
                    }
                }
                self.resolve_this();
            }
            Some(None) => {
                self.fail("'super' in an object literal method is not supported", span);
            }
            None => self.fail("'super' keyword unexpected here", span),
        }
    }

    fn fail(&mut self, message: &str, span: crate::token::Span) {
        if self.error.is_none() {
            self.error = Some(CompileError::at(message, span));
        }
    }

    // ── hoisting ───────────────────────────────────────────────────────────────

    /// Declares every `var` of `stmts` (not inside nested functions) in the current
    /// function's top scope.
    fn hoist_vars(&mut self, stmts: &'p [Stmt<'p>], exported: bool) {
        for stmt in stmts {
            self.hoist_vars_stmt(stmt, exported);
        }
    }

    fn hoist_var_pattern(&mut self, pat: &'p Pattern<'p>, exported: bool) {
        visit_pattern_names(pat, &mut |name| {
            self.declare_var(name, exported);
        });
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn hoist_vars_stmt(&mut self, stmt: &'p Stmt<'p>, exported: bool) {
        match stmt {
            Stmt::VarDecl {
                kind: VarKind::Var,
                decls,
                ..
            } => {
                for decl in *decls {
                    self.hoist_var_pattern(&decl.pat, exported);
                }
            }
            Stmt::Block(body, _) => self.hoist_vars(body, false),
            Stmt::Labeled { body, .. } => self.hoist_vars_stmt(body, false),
            Stmt::If {
                consequent,
                alternate,
                ..
            } => {
                self.hoist_vars_stmt(consequent, false);
                if let Some(alternate) = alternate {
                    self.hoist_vars_stmt(alternate, false);
                }
            }
            Stmt::While { body, .. } | Stmt::DoWhile { body, .. } => {
                self.hoist_vars_stmt(body, false);
            }
            Stmt::For { init, body, .. } => {
                if let Some(ForInit::VarDecl {
                    kind: VarKind::Var,
                    decls,
                    ..
                }) = init
                {
                    for decl in *decls {
                        self.hoist_var_pattern(&decl.pat, false);
                    }
                }
                self.hoist_vars_stmt(body, false);
            }
            Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
                if let ForEachLeft::VarDecl {
                    kind: VarKind::Var,
                    pat,
                    ..
                } = left
                {
                    self.hoist_var_pattern(pat, false);
                }
                self.hoist_vars_stmt(body, false);
            }
            Stmt::Switch { cases, .. } => {
                for case in *cases {
                    self.hoist_vars(case.body, false);
                }
            }
            Stmt::Try {
                block,
                handler,
                finalizer,
                ..
            } => {
                self.hoist_vars(block, false);
                if let Some(handler) = handler {
                    self.hoist_vars(handler.body, false);
                }
                if let Some(finalizer) = finalizer {
                    self.hoist_vars(finalizer, false);
                }
            }
            Stmt::Export(
                ExportDecl::Named {
                    decl: Some(decl), ..
                },
                _,
            ) => self.hoist_vars_stmt(decl, true),
            _ => {}
        }
    }

    /// Declares the lexical declarations (and block-level functions) directly in `stmts`
    /// in the current frame.
    fn hoist_lexical(&mut self, stmts: &'p [Stmt<'p>]) {
        for stmt in stmts {
            self.hoist_lexical_stmt(stmt, false);
        }
    }

    fn hoist_lexical_stmt(&mut self, stmt: &'p Stmt<'p>, exported: bool) {
        match stmt {
            Stmt::VarDecl { kind, decls, span } if *kind != VarKind::Var => {
                let var_kind = *kind;
                let kind = if kind.is_const() {
                    BindKind::Const
                } else {
                    BindKind::Let
                };
                let init_end = if kind == BindKind::Const && !self.hoisting_cases { span.end } else { 0 };
                let plain = matches!(var_kind, VarKind::Let | VarKind::Const) && !self.hoisting_cases;
                for decl in *decls {
                    let settled_end = if plain { decl.span.end } else { 0 };
                    visit_pattern_names(&decl.pat, &mut |name| {
                        let binding = self.declare(name, kind, exported);
                        let entry = &mut self.t.bindings[binding];
                        entry.init_end = init_end;
                        entry.settled_end = settled_end;
                    });
                }
            }
            Stmt::FuncDecl(decl) => {
                let binding = self.declare(decl.name, BindKind::Function, exported);
                self.t.decls.insert(decl.span.start, binding);
            }
            Stmt::ClassDecl(decl) => {
                let binding = self.declare(decl.name, BindKind::Class, exported);
                self.t.decls.insert(decl.span.start, binding);
            }
            Stmt::EnumDecl { name, span, .. } => {
                let binding = self.declare(name, BindKind::Enum, exported);
                self.t.decls.insert(span.start, binding);
                self.collect_members(stmt, binding);
            }
            Stmt::NamespaceDecl { name, span, .. } => {
                let binding = self.declare(name, BindKind::Namespace, exported);
                self.t.decls.insert(span.start, binding);
                self.collect_members(stmt, binding);
            }
            Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _) => {
                self.hoist_lexical_stmt(decl, true);
            }
            Stmt::Export(ExportDecl::Declare(names), _) => {
                let export = self.frames.last().expect("a frame").export;
                if let ExportTarget::Namespace(object) = export {
                    for (name, _) in *names {
                        self.declare_member(name, BindKind::Var, object);
                    }
                }
            }
            Stmt::Export(ExportDecl::DefaultFunc(func), _) => {
                if let Some(name) = &func.name {
                    let binding = self.declare(name, BindKind::Function, false);
                    self.t.decls.insert(func.span.start, binding);
                }
            }
            Stmt::Export(ExportDecl::DefaultClass(class), _) => {
                if let Some(name) = &class.name {
                    let binding = self.declare(name, BindKind::Class, false);
                    self.t.decls.insert(class.span.start, binding);
                }
            }
            _ => {}
        }
    }

    /// Records the names a namespace block exports, or an enum declaration's members, for
    /// every declaration merged into `binding`.
    fn collect_members(&mut self, stmt: &'p Stmt<'p>, binding: BindingId) {
        match stmt {
            Stmt::EnumDecl { members, .. } => {
                let names = self.enum_members.entry(binding).or_default();
                for member in *members {
                    if !names.contains(&member.name) {
                        names.push(member.name);
                    }
                }
            }
            Stmt::NamespaceDecl { body, .. } => {
                let mut exported = Vec::new();
                for stmt in *body {
                    match stmt {
                        Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _) => {
                            declared_names(decl, &mut exported);
                        }
                        Stmt::Export(ExportDecl::Declare(names), _) => {
                            exported.extend(names.iter().map(|(name, _)| &**name));
                        }
                        _ => {}
                    }
                }
                let names = self.ns_exports.entry(binding).or_default();
                for name in exported {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
            _ => {}
        }
    }

    // ── module and functions ────────────────────────────────────────────────────

    /// Registers the primitive `const`s of the module's inert prefix: those initialized
    /// before any statement that can run code. The hoisted functions exist by then, but
    /// nothing has called one (the caller rules out exported ones, which an import cycle
    /// reaches before the body runs), so their reads fold like the reads that follow the
    /// declaration: none can observe the temporal dead zone.
    fn prefix_constants(&mut self, body: &'p [Stmt<'p>]) {
        for stmt in body {
            match stmt {
                Stmt::FuncDecl(_) | Stmt::Import(_) | Stmt::Empty(_) | Stmt::Expr(Expr::Str(..), _) => {}
                Stmt::VarDecl { kind: VarKind::Const, decls, .. } => {
                    for decl in *decls {
                        let (Pattern::Ident(name, _), Some(constant)) =
                            (&decl.pat, decl.init.as_ref().and_then(primitive_constant))
                        else {
                            return;
                        };
                        let Some(binding) = self.lookup(name) else { return };
                        self.t.module_constants.insert(binding, constant);
                    }
                }
                _ => return,
            }
        }
    }

    fn module(&mut self, program: &Program<'p>) {
        // The resolved references table is populated once and queried throughout
        // lowering. Use a bounded source-size hint rather than repeatedly rehashing
        // it; large comments, literals and synthetic JSX spans must remain cheap.
        if let (Some(first), Some(last)) = (program.body.first(), program.body.last()) {
            let bytes = last.span().end.saturating_sub(first.span().start) as usize;
            self.t.refs.reserve((bytes / 20).min(2048));
            let declarations = (bytes / 80).min(256);
            self.t.bindings.reserve(declarations);
            self.names.reserve(declarations);
            self.shadows.reserve(declarations);
            let functions = (bytes / 160).min(128);
            self.t.funcs.reserve(functions.max(1));
            self.t.func_of.reserve(functions);
            self.t.decls.reserve(functions);
        }
        let module = self.new_func(FuncKind::Module, false, false);
        let export = if self.script {
            ExportTarget::None
        } else {
            ExportTarget::Global
        };
        self.func = module;
        self.push_frame(FrameKey::Func(module), export);
        for stmt in program.body {
            if let Stmt::Import(decl) = stmt {
                let mut bindings = Vec::with_capacity(decl.specifiers.len());
                use crate::ast::ImportSpecifier;
                for specifier in decl.specifiers {
                    let (local, value) = match specifier {
                        ImportSpecifier::Namespace(local) => (local, None),
                        ImportSpecifier::Default(local) => (local, Some("default")),
                        ImportSpecifier::Named { local, imported } => (local, Some(*imported)),
                    };
                    let binding = self.declare(local, BindKind::Import, false);
                    if let Some(value) = value {
                        self.t.import_values.insert(binding, value.into());
                    }
                    bindings.push(binding);
                }
                self.t.imports.insert(decl.span.start, bindings);
            }
        }
        self.hoist_vars(program.body, false);
        self.hoist_lexical(program.body);
        if !self.script && !program.body.iter().any(exports_function) {
            self.prefix_constants(program.body);
        }
        // Hoisted functions already exist before any lexical initializer runs. Analyze
        // their bodies at that point, not at the source position of their declarations.
        for stmt in program.body.iter().filter(|stmt| module_hoisted(stmt)) {
            self.stmt(stmt);
        }
        for stmt in program.body.iter().filter(|stmt| !module_hoisted(stmt)) {
            if !self.script && let Stmt::VarDecl { kind: VarKind::Const, decls, .. } = stmt {
                for decl in *decls {
                    self.var_decls(std::slice::from_ref(decl));
                    if let (Pattern::Ident(_, span), Some(init)) = (&decl.pat, &decl.init)
                        && let Some(binding) = self.t.refs.get(span.start)
                        && let Some(constant) = primitive_constant(init)
                    {
                        self.t.module_constants.insert(binding, constant);
                    }
                }
            } else {
                self.stmt(stmt);
            }
        }
        self.pop_frame();
    }

    fn params(&mut self, func: FuncId, params: &'p [Param<'p>]) {
        let funcs = self.t.funcs.len();
        self.bind_params(func, params);
        self.t.funcs[func].closure_free_params = self.t.funcs.len() == funcs;
    }

    fn bind_params(&mut self, func: FuncId, params: &'p [Param<'p>]) {
        let mut patterns = Vec::new();
        let mut has_initializers = false;
        self.t.funcs[func].params.reserve(params.len() - usize::from(params.last().is_some_and(|p| p.is_rest)));
        for (index, param) in params.iter().enumerate() {
            has_initializers |= param.default.is_some();
            let binding = if let Pattern::Ident(name, span) = &param.pat {
                let binding = self.declare(name, BindKind::Param, false);
                self.t.refs.insert(span.start, binding);
                self.use_binding(binding);
                binding
            } else {
                patterns.push(&param.pat);
                self.new_binding(format!(".arg{index}"), BindKind::Hidden, func)
            };
            let scope = &mut self.t.funcs[func];
            if param.is_rest {
                scope.rest = Some(binding);
            } else {
                scope.params.push(binding);
            }
        }
        if patterns.is_empty() && !has_initializers {
            return;
        }
        for pat in &patterns {
            visit_pattern_names(pat, &mut |name| {
                // The prologue creates captured parameter cells before destructuring.
                let binding = self.declare(name, BindKind::Param, false);
                let body = &mut self.t.funcs[func].body_bindings;
                if !body.contains(&binding) {
                    body.push(binding);
                }
            });
        }
        for param in params {
            if let Some(default) = &param.default {
                self.expr(default);
            }
            if !matches!(param.pat, Pattern::Ident(..)) {
                self.pattern(&param.pat);
            }
        }
    }

    /// Analyzes a function whose scope `func` is current with its top frame pushed.
    fn function_body(&mut self, func: FuncId, params: &'p [Param<'p>], body: FnBody<'p>) {
        self.params(func, params);
        match body {
            FnBody::Stmts(stmts) => {
                self.hoist_vars(stmts, false);
                self.hoist_lexical(stmts);
                self.stmts(stmts);
            }
            FnBody::Expr(expr) => self.expr(expr),
        }
    }

    fn function(
        &mut self,
        kind: FuncKind,
        key: u32,
        params: &'p [Param<'p>],
        body: FnBody<'p>,
        is_async: bool,
        is_generator: bool,
    ) -> FuncId {
        let func = self.new_func(kind, is_async, is_generator);
        self.t.funcs[func].start = key;
        self.t.func_of.insert(key, func);
        if kind.always_this() {
            self.ensure_this(func);
        }
        let saved = self.enter_func(func, ExportTarget::None);
        self.function_body(func, params, body);
        self.leave_func(saved);
        func
    }

    // ── classes ─────────────────────────────────────────────────────────────────

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn class(
        &mut self,
        span_start: u32,
        name: Option<&'p str>,
        super_class: Option<&'p Expr<'p>>,
        members: &'p [ClassMember<'p>],
    ) {
        if let Some(super_class) = super_class {
            self.expr(super_class);
        }
        let derived = super_class.is_some();
        self.push_frame(FrameKey::Block(BlockKey::Class(span_start)), ExportTarget::None);
        let inner = self.declare(name.unwrap_or(".class"), BindKind::ClassInner, false);
        self.frames.last_mut().expect("the class frame").class = Some(inner);
        let (privates, private_fns) = self.declare_privates(span_start, members);
        // Static private methods and accessors are installed on the class where it is
        // created.
        for member in members {
            if let ClassMember::Method {
                key: PropKey::Private(name),
                is_static: true,
                span,
                ..
            } = member
            {
                self.use_private(name);
                self.use_binding(private_fns.at(span.start));
            }
        }

        let body = self.new_func(FuncKind::ClassBody, false, false);
        let saved = self.enter_func(body, ExportTarget::None);
        for member in members {
            if let ClassMember::Method {
                key: PropKey::Computed(key),
                ..
            } = member
            {
                self.expr(key);
            }
        }
        let (ctor, computed_fields) = self.constructor(members, derived, &private_fns);
        for member in members {
            if let ClassMember::Method {
                kind,
                is_static,
                is_async,
                is_generator,
                params,
                body,
                span,
                ..
            } = member
            {
                if let Some(function) = private_fns.get(span.start) {
                    self.use_binding(function);
                }
                let kind = match (is_static, kind) {
                    (true, _) => FuncKind::StaticMethod,
                    (false, MethodKind::Method) => FuncKind::Method,
                    (false, MethodKind::Get) => FuncKind::Getter,
                    (false, MethodKind::Set) => FuncKind::Setter,
                };
                self.function(
                    kind,
                    span.start,
                    params,
                    FnBody::Stmts(body),
                    *is_async,
                    *is_generator,
                );
            }
        }
        self.leave_func(saved);

        let has_static = members.iter().any(|member| {
            matches!(
                member,
                ClassMember::Field {
                    is_static: true,
                    ..
                } | ClassMember::StaticBlock(..)
            )
        });
        let static_init = has_static.then(|| {
            let func = self.new_func(FuncKind::StaticInit, false, false);
            self.ensure_this(func);
            let saved = self.enter_func(func, ExportTarget::None);
            for member in members {
                match member {
                    ClassMember::Field {
                        key,
                        is_static: true,
                        value,
                        ..
                    } => {
                        match key {
                            PropKey::Computed(key) => self.expr(key),
                            PropKey::Private(name) => {
                                self.use_private(name);
                            }
                            _ => {}
                        }
                        if let Some(value) = value {
                            self.expr(value);
                        }
                    }
                    ClassMember::StaticBlock(body, span) => {
                        self.hoist_vars(body, false);
                        self.push_frame(
                            FrameKey::Block(BlockKey::Static(span.start)),
                            ExportTarget::None,
                        );
                        self.hoist_lexical(body);
                        self.stmts(body);
                        self.pop_frame();
                    }
                    _ => {}
                }
            }
            self.leave_func(saved);
            func
        });
        self.pop_frame();
        self.t.classes.insert(
            span_start,
            ClassInfo {
                body,
                ctor,
                static_init,
                computed_fields,
                binding: inner,
                privates,
                private_fns,
            },
        );
    }

    /// Declares the private names of class `members` in the class frame (class at
    /// `span_start`), and a hidden binding for each private method or accessor function.
    /// A name may be declared once, or as a getter and setter of the same placement.
    fn declare_privates(
        &mut self,
        span_start: u32,
        members: &[ClassMember],
    ) -> (Vec<PrivateName>, SpanMap) {
        let mut privates: Vec<PrivateName> = Vec::new();
        // Each name's placement and the accessor halves declared so far (`None`: a field
        // or method, which never pairs).
        let mut declared: Vec<(Box<str>, bool, Option<MethodKind>, bool)> = Vec::new();
        let mut private_fns = SpanMap::default();
        for member in members {
            let (name, is_static, kind, span) = match member {
                ClassMember::Field {
                    key: PropKey::Private(name),
                    is_static,
                    span,
                    ..
                } => (name, *is_static, None, *span),
                ClassMember::Method {
                    key: PropKey::Private(name),
                    is_static,
                    kind,
                    span,
                    ..
                } => (name, *is_static, Some(*kind), *span),
                _ => continue,
            };
            if &**name == "constructor" {
                self.fail("Classes may not have a private field named '#constructor'", span);
            }
            let accessor = kind.filter(|kind| *kind != MethodKind::Method);
            match declared.iter_mut().find(|(known, ..)| **known == **name) {
                Some((_, known_static, Some(half), paired))
                    if *known_static == is_static
                        && !*paired
                        && accessor.is_some_and(|kind| kind != *half) =>
                {
                    *paired = true;
                }
                Some(_) => {
                    self.fail(&format!("Identifier '#{name}' has already been declared"), span);
                }
                None => {
                    declared.push(((*name).into(), is_static, accessor, false));
                    let frame = self.frames.len() - 1;
                    let binding = self.declare_in(frame, format!("#{name}").into(), BindKind::Hidden, false);
                    let slot = privates.iter().filter(|private| private.is_static == is_static).count();
                    let (get, set) = match kind {
                        None => (JsPrivateOp::GetData, JsPrivateOp::SetField),
                        Some(MethodKind::Method) => (JsPrivateOp::GetData, JsPrivateOp::SetMethod),
                        Some(MethodKind::Get | MethodKind::Set) => (JsPrivateOp::GetAccessor, JsPrivateOp::SetAccessor),
                    };
                    self.t.private_slots.insert(binding, PrivateSlot { index: slot as u32, get, set });
                    privates.push(PrivateName { name: (*name).into(), binding, is_static });
                }
            }
            if kind.is_some() {
                let function = self.new_binding(format!("#{name}"), BindKind::Hidden, self.func);
                self.t
                    .blocks
                    .entry(BlockKey::Class(span_start))
                    .or_default()
                    .push(function);
                private_fns.insert(span.start, function);
            }
        }
        (privates, private_fns)
    }

    /// Records a use of the private name `#name` (declared by an enclosing class) by the
    /// current function, returning its binding.
    fn use_private(&mut self, name: &str) -> Option<BindingId> {
        let binding = self.lookup(&format!("#{name}"));
        if let Some(binding) = binding {
            self.use_binding(binding);
        }
        binding
    }

    /// Resolves the private reference `#name` at `span` (recorded under `key`).
    fn resolve_private(&mut self, name: &str, key: u32, span: crate::token::Span) {
        match self.use_private(name) {
            Some(binding) => {
                let owner = self.t.bindings[binding].owner;
                self.mark_lazy_ancestors(self.func, owner, LAZY_USES_PRIVATE);
                self.t.private_refs.insert(key, binding);
            }
            None => self.fail(
                &format!("Private field '#{name}' must be declared in an enclosing class"),
                span,
            ),
        }
    }

    /// The constructor scope: instance field initializers first (they see neither the
    /// parameters nor the body's declarations), then the parameters and body.
    fn constructor(
        &mut self,
        members: &'p [ClassMember<'p>],
        derived: bool,
        private_fns: &SpanMap,
    ) -> (FuncId, u8) {
        let explicit = members.iter().find_map(|member| match member {
            ClassMember::Constructor { params, body, span } => Some((params, body, span)),
            _ => None,
        });
        let func = self.new_func(FuncKind::Constructor, false, false);
        self.ensure_this(func);
        if let Some((_, _, span)) = explicit {
            self.t.func_of.insert(span.start, func);
        }
        let saved = self.enter_func(func, ExportTarget::None);
        let (uses, bindings) = (self.uses.len(), self.t.bindings.len());
        // Instance private methods and accessors are installed on each instance first.
        for member in members {
            if let ClassMember::Method {
                key: PropKey::Private(name),
                is_static: false,
                span,
                ..
            } = member
            {
                self.use_private(name);
                self.use_binding(private_fns.at(span.start));
            }
        }
        let outer_fields = self.field_initializers.replace(func);
        let mut computed_fields = 0u8;
        for member in members {
            if let ClassMember::Field {
                key,
                is_static: false,
                value,
                ..
            } = member
            {
                let name = match key {
                    PropKey::Ident(name) | PropKey::Str(name) => Some(attribute_name(name)),
                    PropKey::Private(name) => {
                        self.use_private(name);
                        None
                    }
                    PropKey::Num(value) => Some(attribute_name(&number_key(*value))),
                    PropKey::Computed(key) => {
                        self.expr(key);
                        let name = literal_attribute_name(key);
                        if name.is_none() { computed_fields = computed_fields.saturating_add(1); }
                        name
                    }
                };
                if let Some(name) = name {
                    self.instance_attribute(name);
                }
                if let Some(value) = value {
                    self.expr(value);
                }
            }
        }
        self.field_initializers = outer_fields;
        match explicit {
            Some((params, body, _)) => {
                for name in params.iter().filter_map(|param| param.prop_assign) {
                    self.instance_attribute(attribute_name(name));
                }
                if derived {
                    self.derived_ctors.push(DerivedCtor {
                        func,
                        field_uses: uses..self.uses.len(),
                        field_bindings: bindings..self.t.bindings.len(),
                        arrows: Vec::new(),
                    });
                }
                self.function_body(func, params, FnBody::Stmts(body));
                if derived {
                    let ctor = self.derived_ctors.pop().expect("pushed above");
                    self.arrow_super_calls(&ctor, params);
                }
            }
            None if derived => {
                let args = self.new_binding(".args", BindKind::Hidden, func);
                self.t.funcs[func].rest = Some(args);
                let class = self.frames.iter().rev().find_map(|frame| frame.class);
                if let Some(class) = class {
                    self.use_binding(class);
                }
                self.resolve_this();
            }
            None => {}
        }
        self.leave_func(saved);
        (func, computed_fields)
    }

    /// Notes a `super(…)` call: one in an arrow of a derived constructor runs the instance
    /// initialization in that arrow.
    fn note_super_call(&mut self) {
        let mut current = self.func;
        while self.t.funcs[current].kind == FuncKind::Arrow {
            match self.t.funcs[current].parent {
                Some(parent) => current = parent,
                None => return,
            }
        }
        if current == self.func {
            return;
        }
        let arrow = self.func;
        if let Some(ctor) = self.derived_ctors.last_mut()
            && ctor.func == current
            && !ctor.arrows.contains(&arrow)
        {
            ctor.arrows.push(arrow);
        }
    }

    /// Makes what an arrow's `super(…)` needs reachable from that arrow: the receiver and
    /// running flag it shares with the constructor ([`FuncScope::super_state`]), the field
    /// initializers' bindings of the constructor and its enclosing functions, and the
    /// parameter properties' parameters. The constructor creates the cells of bindings its
    /// field initializers declare at entry.
    fn arrow_super_calls(&mut self, ctor: &DerivedCtor, params: &'p [Param<'p>]) {
        if ctor.arrows.is_empty() {
            return;
        }
        // The arrows run the `super(…)` call in their own frames, so the receiver `new`
        // allocated and the running flag live in cells the constructor shares with them;
        // the constructor's own copies stay in its frame's registers. Creating the cells
        // at entry is what the arrow's later capture needs.
        let initial = self.new_binding(".initial", BindKind::Hidden, ctor.func);
        let called = self.new_binding(".called", BindKind::Hidden, ctor.func);
        self.t.funcs[ctor.func].super_state = Some((initial, called));
        self.t.funcs[ctor.func].body_bindings.push(initial);
        self.t.funcs[ctor.func].body_bindings.push(called);
        let mut reached: Vec<BindingId> = vec![initial, called];
        for index in ctor.field_uses.clone() {
            let binding = self.uses[index].1;
            let mut owner = Some(ctor.func);
            while let Some(func) = owner {
                if func == self.t.bindings[binding].owner {
                    reached.push(binding);
                    break;
                }
                owner = self.t.funcs[func].parent;
            }
        }
        for binding in ctor.field_bindings.clone() {
            if self.t.bindings[binding].owner == ctor.func {
                reached.push(binding);
                self.t.funcs[ctor.func].body_bindings.push(binding);
            }
        }
        let scope = &self.t.funcs[ctor.func];
        reached.extend(
            params
                .iter()
                .zip(&scope.params)
                .filter(|(param, _)| param.prop_assign.is_some())
                .map(|(_, &binding)| binding),
        );
        // The field initializers were analyzed in the constructor but can execute in
        // the arrow's frame. Propagate any dynamic-access exclusion to that frame.
        let keep_all_locals = scope.keep_all_locals;
        for &arrow in &ctor.arrows {
            self.t.funcs[arrow].keep_all_locals |= keep_all_locals;
            for &binding in &reached {
                self.uses.push((arrow, binding));
            }
        }
    }

    // ── statements ──────────────────────────────────────────────────────────────

    fn stmts(&mut self, stmts: &'p [Stmt<'p>]) {
        for stmt in stmts {
            self.stmt(stmt);
        }
    }

    fn block(&mut self, key: BlockKey, stmts: &'p [Stmt<'p>]) {
        self.push_frame(FrameKey::Block(key), ExportTarget::None);
        self.hoist_lexical(stmts);
        self.stmts(stmts);
        self.pop_frame();
    }

    fn var_decls(&mut self, decls: &'p [crate::ast::VarDeclarator<'p>]) {
        for decl in decls {
            if let Some(init) = &decl.init {
                self.expr(init);
            }
            let declaring = std::mem::replace(&mut self.declaring, true);
            self.pattern(&decl.pat);
            self.declaring = declaring;
        }
    }

    /// An expression inside a pattern (a default or a computed key): its identifiers are
    /// references even while the pattern declares names.
    fn pattern_expr(&mut self, expr: &'p Expr<'p>) {
        let declaring = std::mem::take(&mut self.declaring);
        self.expr(expr);
        self.declaring = declaring;
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn stmt(&mut self, stmt: &'p Stmt<'p>) {
        match stmt {
            Stmt::Block(body, span) => self.block(BlockKey::Block(span.start), body),
            Stmt::VarDecl { kind, decls, .. } => {
                if *kind == VarKind::AwaitUsing {
                    self.note_await();
                }
                self.var_decls(decls);
            }
            Stmt::FuncDecl(decl) => {
                let func = self.function(
                    FuncKind::Function,
                    decl.span.start,
                    decl.params,
                    FnBody::Stmts(decl.body),
                    decl.is_async,
                    decl.is_generator,
                );
                self.t.funcs[func].hoisted = true;
            }
            Stmt::ClassDecl(decl) => self.class(
                decl.span.start,
                Some(decl.name),
                decl.super_class,
                decl.members,
            ),
            Stmt::EnumDecl {
                name,
                is_const,
                members,
                span,
            } => self.enum_decl(name, *is_const, members, span.start),
            Stmt::NamespaceDecl { name, body, span } => {
                let func = self.new_func(FuncKind::Namespace, false, false);
                self.t.func_of.insert(span.start, func);
                let saved = self.func;
                self.func = func;
                self.push_frame(FrameKey::Func(func), ExportTarget::None);
                let param = self.declare(name, BindKind::Param, false);
                self.t.funcs[func].params.push(param);
                self.frames.last_mut().expect("the namespace frame").export =
                    ExportTarget::Namespace(param);
                self.hoist_vars(body, false);
                self.hoist_lexical(body);
                let merged = self
                    .t
                    .decls
                    .get(span.start)
                    .and_then(|binding| self.ns_exports.get(&binding))
                    .cloned()
                    .unwrap_or_default();
                for name in &merged {
                    self.declare_member(name, BindKind::Var, param);
                }
                self.stmts(body);
                self.note_ns_members(func, param, span.start);
                self.leave_func(saved);
            }
            Stmt::Debugger(_) => self.t.funcs[self.func].keep_all_locals = true,
            Stmt::Import(_)
            | Stmt::Empty(_)
            | Stmt::Break(..)
            | Stmt::Continue(..) => {}
            Stmt::Export(decl, _) => self.export(decl),
            Stmt::Expr(expr, _) | Stmt::Throw(expr, _) => self.expr(expr),
            Stmt::Return(expr, _) => {
                if let Some(expr) = expr {
                    self.expr(expr);
                }
            }
            Stmt::Labeled { body, .. } => self.stmt(body),
            Stmt::If {
                test,
                consequent,
                alternate,
                ..
            } => {
                self.expr(test);
                self.stmt(consequent);
                if let Some(alternate) = alternate {
                    self.stmt(alternate);
                }
            }
            Stmt::While { test, body, .. } | Stmt::DoWhile { body, test, .. } => {
                self.loops[self.func] += 1;
                self.expr(test);
                self.stmt(body);
                self.loops[self.func] -= 1;
            }
            Stmt::For {
                init,
                test,
                update,
                body,
                span,
            } => {
                self.loops[self.func] += 1;
                self.push_frame(FrameKey::Block(BlockKey::For(span.start)), ExportTarget::None);
                match init {
                    Some(ForInit::VarDecl { kind, decls, .. }) => {
                        if *kind == VarKind::AwaitUsing {
                            self.note_await();
                        }
                        if *kind != VarKind::Var {
                            let before = self.t.bindings.len();
                            let kind = if kind.is_const() {
                                BindKind::Const
                            } else {
                                BindKind::Let
                            };
                            for decl in *decls {
                                visit_pattern_names(&decl.pat, &mut |name| {
                                    self.declare(name, kind, false);
                                });
                            }
                            if kind == BindKind::Let {
                                let head = before..self.t.bindings.len();
                                for binding in &mut self.t.bindings[head.clone()] {
                                    binding.lazy_cell = true;
                                }
                                self.per_iter.push((span.start, head));
                            }
                        }
                        self.var_decls(decls);
                    }
                    Some(ForInit::Expr(expr)) => self.expr(expr),
                    None => {}
                }
                if let Some(test) = test {
                    self.expr(test);
                }
                if let Some(update) = update {
                    self.expr(update);
                }
                self.stmt(body);
                self.pop_frame();
                self.loops[self.func] -= 1;
            }
            Stmt::ForIn {
                left, right, body, span,
            } => self.for_each(left, right, body, span.start),
            Stmt::ForOf {
                is_await,
                left,
                right,
                body,
                span,
            } => {
                if *is_await {
                    self.note_await();
                }
                self.for_each(left, right, body, span.start);
            }
            Stmt::Switch {
                discriminant,
                cases,
                span,
            } => {
                self.expr(discriminant);
                self.push_frame(
                    FrameKey::Block(BlockKey::Switch(span.start)),
                    ExportTarget::None,
                );
                // A case can run without the declarations of the cases before it.
                self.hoisting_cases = true;
                for case in *cases {
                    self.hoist_lexical(case.body);
                }
                self.hoisting_cases = false;
                for case in *cases {
                    if let Some(test) = &case.test {
                        self.expr(test);
                    }
                    self.stmts(case.body);
                }
                self.pop_frame();
            }
            Stmt::Try {
                block,
                handler,
                finalizer,
                span,
            } => {
                self.block(BlockKey::Try(span.start), block);
                if let Some(handler) = handler {
                    self.push_frame(
                        FrameKey::Block(BlockKey::Catch(handler.span.start)),
                        ExportTarget::None,
                    );
                    if let Some(param) = &handler.param {
                        visit_pattern_names(param, &mut |name| {
                            self.declare(name, BindKind::Let, false);
                        });
                        self.pattern(param);
                    }
                    self.hoist_lexical(handler.body);
                    self.stmts(handler.body);
                    self.pop_frame();
                }
                if let Some(finalizer) = finalizer {
                    self.block(BlockKey::Finally(span.start), finalizer);
                }
            }
        }
    }

    fn for_each(&mut self, left: &'p ForEachLeft<'p>, right: &'p Expr<'p>, body: &'p Stmt<'p>, start: u32) {
        self.loops[self.func] += 1;
        self.push_frame(FrameKey::Block(BlockKey::ForEach(start)), ExportTarget::None);
        if let ForEachLeft::VarDecl { kind, .. } = left
            && *kind == VarKind::AwaitUsing
        {
            self.note_await();
        }
        if let ForEachLeft::VarDecl { kind, pat, .. } = left
            && *kind != VarKind::Var
        {
            let kind = if kind.is_const() { BindKind::Const } else { BindKind::Let };
            visit_pattern_names(pat, &mut |name| {
                let binding = self.declare(name, kind, false);
                self.t.bindings[binding].lazy_cell = true;
            });
        }
        // In a lexical loop, the header binding shadows even the iterable expression.
        self.expr(right);
        let (ForEachLeft::VarDecl { pat, .. } | ForEachLeft::Pattern(pat)) = left;
        self.note_pattern_writes(pat);
        self.pattern(pat);
        self.stmt(body);
        self.pop_frame();
        self.loops[self.func] -= 1;
    }

    fn export(&mut self, decl: &'p ExportDecl<'p>) {
        match decl {
            ExportDecl::Named {
                decl: Some(decl), ..
            } => self.stmt(decl),
            ExportDecl::Named {
                decl: None,
                specifiers,
                source: None,
                ..
            } => {
                for specifier in *specifiers {
                    let Some(binding) = self.lookup_in(0, specifier.local) else {
                        continue;
                    };
                    self.use_binding(binding);
                    let entry = &mut self.t.bindings[binding];
                    // A re-exported import is an indirect export: the namespace resolves it
                    // through the imported module, live, with no store of its own.
                    if entry.kind == BindKind::Import {
                        continue;
                    }
                    if !((entry.global && *entry.name == *specifier.exported)
                        || entry.mirrors.iter().any(|name| &**name == specifier.exported))
                    {
                        entry.mirrors.push(specifier.exported.into());
                    }
                }
            }
            ExportDecl::Named { .. } | ExportDecl::All { .. } | ExportDecl::Declare(_) => {}
            ExportDecl::DefaultExpr(expr) => self.expr(expr),
            ExportDecl::DefaultFunc(func) => {
                let func = self.function(
                    FuncKind::Function,
                    func.span.start,
                    func.params,
                    FnBody::Stmts(func.body),
                    func.is_async,
                    func.is_generator,
                );
                // Made on entry to the module, as a declaration is.
                self.t.funcs[func].hoisted = true;
            }
            ExportDecl::DefaultClass(class) => self.class(
                class.span.start,
                class.name,
                class.super_class,
                class.members,
            ),
        }
    }

    /// Records the enum and namespace declarations namespace block `func` (parameter
    /// `param`, declaration at `start`) exports, under both namespace bindings.
    fn note_ns_members(&mut self, func: FuncId, param: BindingId, start: u32) {
        let exports: Vec<_> = self.t.funcs[func]
            .body_bindings
            .iter()
            .filter(|&&binding| {
                let entry = &self.t.bindings[binding];
                entry.ns_mirror == Some(param)
                    && matches!(entry.kind, BindKind::Enum | BindKind::Namespace)
            })
            .map(|&binding| (self.t.bindings[binding].name.clone(), binding))
            .collect();
        if exports.is_empty() {
            return;
        }
        let outer = self.t.decls.get(start);
        for namespace in outer.into_iter().chain([param]) {
            self.t
                .ns_members
                .entry(namespace)
                .or_default()
                .extend(exports.iter().cloned());
        }
    }

    fn enum_decl(
        &mut self,
        name: &str,
        is_const: bool,
        members: &'p [crate::ast::EnumMember<'p>],
        start: u32,
    ) {
        let mut known: FastMap<Box<str>, EnumValue> = FastMap::default();
        let mut values = Vec::with_capacity(members.len());
        let mut next = Some(0.0_f64);
        // Initializers see every member of the merged enum, closer bindings first, as a
        // property of the enum object.
        let object = self.t.decls.get(start);
        self.push_frame(FrameKey::None, ExportTarget::None);
        if let Some(object) = object {
            let names = self.enum_members.get(&object).cloned().unwrap_or_default();
            for name in &names {
                self.declare_member(name, BindKind::Const, object);
            }
        }
        for member in members {
            let value = match &member.init {
                Some(init) => {
                    self.expr(init);
                    eval_enum(init, &known, name, &self.t)
                }
                None => next.map(EnumValue::Num),
            };
            if value.is_none() {
                if member.init.is_none() {
                    self.fail("Enum member must have an initializer", member.span);
                } else if is_const {
                    self.fail("Const enum member initializer must be a constant expression", member.span);
                }
            }
            next = match &value {
                Some(EnumValue::Num(value)) => Some(value + 1.0),
                _ => None,
            };
            if let Some(value) = &value {
                known.insert(member.name.into(), value.clone());
            }
            values.push(value);
        }
        self.pop_frame();
        self.t.enum_values.insert(start, values);
        if is_const && let Some(binding) = self.t.decls.get(start) {
            self.t
                .const_enums
                .entry(binding)
                .or_default()
                .extend(known);
        }
    }

    fn note_await(&mut self) {
        if self.func == MODULE {
            self.t.funcs[MODULE].is_async = true;
        }
    }

    // ── expressions and patterns ────────────────────────────────────────────────

    fn pattern(&mut self, pat: &'p Pattern<'p>) {
        match pat {
            Pattern::Ident(name, span) => self.resolve(name, span.start),
            Pattern::Array { elems, .. } => {
                for elem in elems.iter().flatten() {
                    match elem {
                        ArrayPatElem::Elem { pat, default } => {
                            if let Some(default) = default {
                                self.pattern_expr(default);
                            }
                            self.pattern(pat);
                        }
                        ArrayPatElem::Rest(pat) => self.pattern(pat),
                    }
                }
            }
            Pattern::Object { props, rest, .. } => {
                for prop in *props {
                    if let PropKey::Computed(key) = &prop.key {
                        self.pattern_expr(key);
                    }
                    if let Some(default) = &prop.default {
                        self.pattern_expr(default);
                    }
                    self.pattern(&prop.value);
                }
                if let Some(rest) = rest {
                    self.pattern(rest);
                }
            }
            Pattern::Member(expr, _) => self.member_write(expr),
        }
    }

    /// Record a write to an instance's `this`, not a static method's or nested function's.
    fn instance_attribute(&mut self, name: PyString) {
        let Some(class) = self.instance_class() else { return };
        let attributes = self.t.static_attributes.entry(class).or_default();
        if !attributes.contains(&name) {
            attributes.push(name);
        }
    }

    /// The class body of the instance function this code writes `this` in, not a static
    /// method's or nested function's.
    fn instance_class(&self) -> Option<FuncId> {
        let mut owner = self.func;
        while self.t.funcs[owner].kind.is_transparent() {
            owner = self.t.funcs[owner].parent?;
        }
        let scope = &self.t.funcs[owner];
        matches!(
            scope.kind,
            FuncKind::Constructor | FuncKind::Method | FuncKind::Getter | FuncKind::Setter
        )
        .then(|| scope.parent.expect("instance function has a class body"))
    }

    /// Notes `this[key] = …` with a key that is a module-level binding or a member of one
    /// (`kType`, `symbols.kState`): almost always a symbol, unlike a parameter or local.
    fn computed_instance_attribute(&mut self, key: &Expr) {
        let (base, spelling) = match key {
            Expr::Ident(name, _) => (*name, Cow::Borrowed(*name)),
            Expr::Member { object, prop: MemberProp::Ident(member), optional: false, .. }
                if let Expr::Ident(name, _) = &**object =>
            {
                (*name, Cow::Owned(format!("{name}.{member}")))
            }
            _ => return,
        };
        if self.lookup(base).is_some_and(|binding| self.t.bindings[binding].owner != MODULE) {
            return;
        }
        let Some(class) = self.instance_class() else { return };
        let keys = self.t.computed_attributes.entry(class).or_default();
        if keys.len() < MAX_COMPUTED_THIS_KEYS && !keys.iter().any(|known| **known == *spelling) {
            keys.push(spelling.into());
        }
    }

    /// The function whose implicit `arguments` binding `expr` reads `length` of
    /// (`arguments.length`, not optional), once `expr`'s object has been resolved.
    fn arguments_length_owner(&self, expr: &Expr<'p>) -> Option<FuncId> {
        let Expr::Member { object, prop: MemberProp::Ident(member), optional: false, .. } = expr else {
            return None;
        };
        let Expr::Ident(name, span) = &**object else { return None };
        if &**name != "arguments" || &**member != "length" {
            return None;
        }
        let binding = self.t.refs.get(span.start)?;
        let owner = self.t.bindings[binding].owner;
        (self.t.funcs[owner].arguments == Some(binding)).then_some(owner)
    }

    /// Visits `expr` where it is not a plain read (an assignment target, a `delete` operand,
    /// a callee or a tag): an `arguments.length` there needs the arguments object.
    fn non_read(&mut self, expr: &'p Expr<'p>) {
        self.expr(expr);
        if let Some(owner) = self.arguments_length_owner(expr) {
            self.t.funcs[owner].arguments_length_misused = true;
        }
    }

    fn member_write(&mut self, expr: &'p Expr<'p>) {
        if let Expr::Member { object, prop, .. } = expr
            && matches!(&**object, Expr::This(_))
        {
            let name = match prop {
                MemberProp::Ident(name) => Some(attribute_name(name)),
                MemberProp::Private(_) => None,
                MemberProp::Computed(key) => {
                    let name = literal_attribute_name(key);
                    if name.is_none() {
                        self.computed_instance_attribute(key);
                    }
                    name
                }
            };
            if let Some(name) = name {
                self.instance_attribute(name);
            }
        }
        self.non_read(expr);
    }

    fn args(&mut self, args: &'p [CallArg<'p>]) {
        for arg in args {
            match arg {
                CallArg::Expr(expr) | CallArg::Spread(expr) => self.expr(expr),
            }
        }
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn expr(&mut self, expr: &'p Expr<'p>) {
        match expr {
            Expr::Null(_)
            | Expr::Undefined(_)
            | Expr::Bool(..)
            | Expr::Int(..)
            | Expr::Float(..)
            | Expr::BigInt(..)
            | Expr::Str(..)
            | Expr::Regex { .. }
            | Expr::ImportMeta(_) => {}
            Expr::NewTarget(span) => {
                if let Some(binding) = self.resolve_new_target(*span) {
                    self.t.new_targets.insert(span.start, binding);
                }
            }
            Expr::Ident(name, span) => {
                if let Some(binding) = self.lookup_reference(name) {
                    self.note_reference(binding, span.start);
                    self.t.refs.insert(span.start, binding);
                    if self.t.module_constants.contains_key(&binding) {
                        self.deferred_const_uses.push((span.start, self.func, binding));
                    } else {
                        self.use_binding(binding);
                    }
                } else {
                    self.note_global_name(name);
                }
            }
            Expr::This(_) => self.resolve_this(),
            Expr::Super(span) => self.resolve_super(*span, false),
            Expr::Array(elems, _) => {
                for elem in *elems {
                    match elem {
                        ArrayElem::Expr(expr) | ArrayElem::Spread(expr) => self.expr(expr),
                        ArrayElem::Hole => {}
                    }
                }
            }
            Expr::Object(props, _) => {
                let mut has_proto = false;
                for prop in *props {
                    if let Some(span) = prop.proto_setter_span()
                        && std::mem::replace(&mut has_proto, true)
                    {
                        self.fail("Duplicate __proto__ fields are not allowed in object literals", span);
                    }
                    match prop {
                        ObjectProp::KeyValue { key, value, .. } => {
                            if let PropKey::Computed(key) = key {
                                self.expr(key);
                            }
                            self.expr(value);
                        }
                        ObjectProp::Method {
                            key,
                            is_async,
                            is_generator,
                            params,
                            body,
                            span,
                            ..
                        } => {
                            if let PropKey::Computed(key) = key {
                                self.expr(key);
                            }
                            self.function(
                                FuncKind::ObjectMethod,
                                span.start,
                                params,
                                FnBody::Stmts(body),
                                *is_async,
                                *is_generator,
                            );
                        }
                        ObjectProp::Spread(expr, _) => self.expr(expr),
                    }
                }
            }
            Expr::Template { exprs, tag, span, .. } => {
                if let Some(tag) = tag {
                    self.non_read(tag);
                    let site = self.template_site(span.end);
                    self.use_binding(site);
                }
                for expr in *exprs {
                    self.expr(expr);
                }
            }
            Expr::Unary { op, arg, .. } => {
                if *op == UnaryOp::Delete
                    && let Expr::Member { object, prop, .. } = &**arg
                    && let Expr::Super(span) = &**object
                {
                    self.resolve_super(*span, true);
                    if let MemberProp::Computed(key) = prop {
                        self.expr(key);
                    }
                } else if *op == UnaryOp::Delete {
                    self.non_read(arg);
                } else {
                    self.expr(arg);
                }
            }
            Expr::Update { arg, .. } => {
                if let Expr::Ident(name, _) = &**arg {
                    self.note_write(Cow::Borrowed(name));
                }
                self.member_write(arg);
                if let Expr::Ident(_, span) = &**arg
                    && let Some(binding) = self.t.refs.get(span.start)
                {
                    let entry = &self.t.bindings[binding];
                    if entry.global && entry.kind.is_read_only() && entry.owner != self.func {
                        self.mark_lazy_ancestors(self.func, MODULE, LAZY_WRITES_READONLY_GLOBAL);
                    }
                }
            }
            Expr::Binary { left, right, .. } | Expr::Logical { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Conditional {
                test,
                consequent,
                alternate,
                ..
            } => {
                self.expr(test);
                self.expr(consequent);
                self.expr(alternate);
            }
            Expr::Assign { left, right, .. } => {
                match left {
                    AssignTarget::Ident(name, span) => {
                        self.note_write(Cow::Borrowed(name));
                        self.resolve(name, span.start);
                    }
                    AssignTarget::Member(expr) => self.member_write(expr),
                    AssignTarget::Pattern(pat) => {
                        self.note_pattern_writes(pat);
                        self.pattern(pat);
                    }
                }
                self.expr(right);
            }
            Expr::Member { object, prop, span, .. } => {
                self.expr(object);
                match prop {
                    MemberProp::Computed(key) => self.expr(key),
                    MemberProp::Private(name) => {
                        if matches!(**object, Expr::Super(_)) {
                            self.fail("Unexpected private field", *span);
                        }
                        self.resolve_private(name, span.end, *span);
                    }
                    MemberProp::Ident(_) => {}
                }
                if let Some(owner) = self.arguments_length_owner(expr) {
                    self.t.funcs[owner].arguments_length_reads += 1;
                }
            }
            Expr::Call { callee, args, .. } | Expr::New { callee, args, .. } => {
                self.non_read(callee);
                if matches!(expr, Expr::Call { .. }) && matches!(**callee, Expr::Super(_)) {
                    self.note_super_call();
                }
                self.args(args);
                self.note_direct_eval(expr);
            }
            Expr::FuncExpr(func) => {
                let named = func.name.is_some();
                if let Some(name) = &func.name {
                    self.push_frame(FrameKey::None, ExportTarget::None);
                    let binding = self.declare(name, BindKind::FuncName, false);
                    self.t.decls.insert(func.span.start, binding);
                }
                self.function(
                    FuncKind::Function,
                    func.span.start,
                    func.params,
                    FnBody::Stmts(func.body),
                    func.is_async,
                    func.is_generator,
                );
                if named {
                    self.pop_frame();
                }
            }
            Expr::Arrow {
                params,
                body,
                is_async,
                span,
            } => {
                let body = match body {
                    ArrowBody::Expr(expr) => FnBody::Expr(expr),
                    ArrowBody::Block(stmts) => FnBody::Stmts(stmts),
                };
                self.function(FuncKind::Arrow, span.start, params, body, *is_async, false);
            }
            Expr::ClassExpr(class) => self.class(
                class.span.start,
                class.name,
                class.super_class,
                class.members,
            ),
            Expr::Sequence(exprs, _) => {
                for expr in *exprs {
                    self.expr(expr);
                }
            }
            Expr::Await(arg, _) => {
                self.note_await();
                self.expr(arg);
            }
            Expr::Yield { arg, .. } => {
                if let Some(arg) = arg {
                    self.expr(arg);
                }
            }
            Expr::OptionalChain(expr, _) => self.expr(expr),
            Expr::ImportCall(expr, options, _) => {
                self.t.needs_commonjs_wrapper = true;
                self.expr(expr);
                if let Some(options) = options {
                    self.expr(options);
                }
            }
            Expr::PrivateIn { name, right, span } => {
                self.resolve_private(name, span.start, *span);
                self.expr(right);
            }
        }
    }

    // ── captures and slots ──────────────────────────────────────────────────────

    /// Marks the captured bindings closures may hold by value ([`Binding::by_value`]), of a
    /// function without code that inspects locals dynamically anywhere in it:
    /// - a parameter declared once that no code of the function or of a function nested in it
    ///   may write ([`Analyzer::writes`]), when the function has no `arguments` (whose
    ///   elements alias the parameters) and makes no closure while binding them;
    /// - a `const` ([`Binding::init_end`]) whose capturing closures, the functions nested
    ///   directly in its owner that capture it, all start after its declaration and none is a
    ///   hoisted function declaration: each is made after the value is there.
    fn settle_by_value(&mut self) {
        let dynamic = self.dynamic_funcs();
        let funcs = &self.t.funcs;
        let eligible = |binding: &Binding<'p>| {
            binding.capture.is_some()
                && !binding.lazy_cell
                && !binding.global
                && binding.mirrors.is_empty()
                && binding.ns_mirror.is_none()
                && !dynamic[binding.owner]
        };
        let mut candidates: FastMap<(FuncId, &str), BindingId> = FastMap::default();
        for (id, scope) in funcs.iter().enumerate() {
            if !scope.closure_free_params || (scope.arguments.is_some() && !scope.argc_only) || dynamic[id] {
                continue;
            }
            for &param in &scope.params {
                let entry = &self.t.bindings[param];
                if entry.kind == BindKind::Param
                    && eligible(entry)
                    && scope.params.iter().filter(|&&other| other == param).count() == 1
                {
                    candidates.insert((id, entry.name.as_ref()), param);
                }
            }
        }
        for (func, name) in &self.writes {
            let mut current = Some(*func);
            while let Some(func) = current {
                candidates.remove(&(func, name.as_ref()));
                current = funcs[func].parent;
            }
        }
        let mut chosen: Vec<BindingId> = candidates.into_values().collect();
        let mut consts: FastMap<BindingId, bool> = FastMap::default();
        for scope in funcs {
            let Some(parent) = scope.parent else { continue };
            for &binding in &scope.free {
                let entry = &self.t.bindings[binding];
                if entry.owner != parent || entry.kind != BindKind::Const || entry.init_end == 0 || !eligible(entry) {
                    continue;
                }
                let after = !scope.hoisted && scope.start >= entry.init_end;
                consts.entry(binding).and_modify(|ok| *ok &= after).or_insert(after);
            }
        }
        chosen.extend(consts.into_iter().filter_map(|(binding, ok)| ok.then_some(binding)));
        for binding in chosen {
            self.t.bindings[binding].by_value = true;
        }
    }

    /// Settles [`FuncScope::argc_only`]: every reference to a function's implicit `arguments`
    /// reads `arguments.length`, and neither the function nor code nested in it can inspect
    /// its locals dynamically (`debugger`; a direct `eval` references `arguments` itself).
    fn settle_argc_only(&mut self) {
        let dynamic = self.dynamic_funcs();
        for (id, scope) in self.t.funcs.iter_mut().enumerate() {
            scope.argc_only = scope.arguments.is_some()
                && !dynamic[id]
                && !scope.arguments_length_misused
                && scope.arguments_refs == scope.arguments_length_reads;
        }
    }


    /// Lays out the shared closure environments ([`FuncScope::env`]). A function shares its
    /// parent's when every binding it captures has one instance per activation of the
    /// parent and keeps the cell (or value) the parent first stores for it: the parent
    /// captures it itself, so its own closure holds it, or owns it outside every loop
    /// ([`Binding::in_loop`]; a closure per iteration must hold that iteration's binding).
    /// Neither may inspect locals dynamically. A parent with fewer than two such children
    /// keeps private tuples: one environment would only replace one tuple.
    fn settle_environments(&mut self) {
        let dynamic = self.dynamic_funcs();
        let mut sharers = vec![0_u32; self.t.funcs.len()];
        let mut shares = vec![false; self.t.funcs.len()];
        for (id, scope) in self.t.funcs.iter().enumerate() {
            let Some(parent) = scope.parent else { continue };
            if scope.free.is_empty() || dynamic[id] || dynamic[parent] {
                continue;
            }
            shares[id] = scope.free.iter().all(|&binding| {
                let entry = &self.t.bindings[binding];
                entry.owner != parent || !(entry.in_loop || entry.lazy_cell)
            });
            sharers[parent] += u32::from(shares[id]);
        }
        for id in 0..self.t.funcs.len() {
            let Some(parent) = self.t.funcs[id].parent.filter(|&parent| shares[id] && sharers[parent] > 1)
            else {
                continue;
            };
            self.t.funcs[id].shares_env = true;
            for index in 0..self.t.funcs[id].free.len() {
                let binding = self.t.funcs[id].free[index];
                let layout = &mut self.t.funcs[parent].env_layout;
                let next = u32::try_from(layout.len()).expect("environment index fits u32");
                if !self.t.env_index.contains_key(&(parent, binding)) {
                    self.t.env_index.insert((parent, binding), next);
                    layout.push(binding);
                }
            }
            if self.t.funcs[parent].env.is_none() {
                // Not a body binding: nothing initializes the slot, which `ENTER` leaves
                // unbound, and no code can name it.
                let env = self.new_binding(".env", BindKind::Hidden, parent);
                self.t.bindings[env].in_loop = false;
                self.t.funcs[parent].env = Some(env);
            }
        }
    }

    /// The functions with code that inspects locals dynamically anywhere in them.
    fn dynamic_funcs(&self) -> Vec<bool> {
        let funcs = &self.t.funcs;
        let mut dynamic = vec![false; funcs.len()];
        for (id, scope) in funcs.iter().enumerate() {
            let mut current = scope.keep_all_locals.then_some(id);
            while let Some(func) = current.filter(|&func| !dynamic[func]) {
                dynamic[func] = true;
                current = funcs[func].parent;
            }
        }
        dynamic
    }

    /// The block and position in it of every binding that shares its slot: a `let` or
    /// `const` nothing can find uninitialized ([`Binding::settled_end`]) that lives in a
    /// plain register of a function without dynamic access to its locals. With them, how
    /// many each block holds.
    fn shared_bindings(&self) -> (Vec<Option<(BlockKey, u32)>>, FastMap<BlockKey, u32>) {
        let dynamic = self.dynamic_funcs();
        let mut shared = vec![None; self.t.bindings.len()];
        let mut counts = FastMap::default();
        for (&key, bindings) in &self.t.blocks {
            let mut count = 0;
            for &id in bindings {
                let binding = &self.t.bindings[id];
                if binding.slot == u32::MAX
                    && binding.settled_end != 0
                    && !dynamic[binding.owner]
                    && (binding.capture.is_none() || binding.by_value)
                    && !binding.global
                    && binding.ns_mirror.is_none()
                    && binding.mirrors.is_empty()
                {
                    shared[id] = Some((key, count));
                    count += 1;
                }
            }
            if count != 0 {
                counts.insert(key, count);
            }
        }
        (shared, counts)
    }

    fn finish(mut self) -> ScopeTable<'p> {
        // A cell required by an early closure stays observable through Python's
        // `__closure__`, including writes to `cell_contents`. Don't fold any load of it.
        if !self.t.module_constants.is_empty() && !self.preserve_module_constants {
            for &(func, binding) in &self.uses {
                if func != MODULE {
                    self.t.module_constants.remove(&binding);
                }
            }
        }
        self.t.module_constants.retain(|&binding, _| {
            let entry = &self.t.bindings[binding];
            !entry.global && entry.mirrors.is_empty()
        });
        for (start, func, binding) in self.deferred_const_uses.drain(..) {
            if self.t.module_constants.contains_key(&binding) {
                self.t.constant_reads.insert(start, binding);
                let mut current = func;
                while current != MODULE {
                    let refs = &mut self.t.funcs[current].module_const_refs;
                    if !refs.contains(&binding) {
                        refs.push(binding);
                    }
                    match self.t.funcs[current].parent {
                        Some(parent) => current = parent,
                        None => break,
                    }
                }
            } else {
                self.uses.push((func, binding));
            }
        }
        let mut index = 0;
        while index < self.uses.len() {
            let (func, binding) = self.uses[index];
            index += 1;
            let entry = &mut self.t.bindings[binding];
            entry.referenced = true;
            if let Some(ns) = entry.ns_mirror {
                self.uses.push((func, ns));
                continue;
            }
            if entry.global || entry.owner == func {
                continue;
            }
            if entry.capture.is_none() {
                self.t.capture_count = self.t.capture_count.checked_add(1).expect("capture index fits u32");
                entry.capture = std::num::NonZeroU32::new(self.t.capture_count);
                self.t.funcs[entry.owner].captured_locals += 1;
            }
            let owner = entry.owner;
            let mut current = func;
            while current != owner {
                let scope = &mut self.t.funcs[current];
                if scope.free.contains(&binding) {
                    // Its first use installed the whole chain through its owner.
                    break;
                }
                scope.free.push(binding);
                match scope.parent {
                    Some(parent) => current = parent,
                    None => break,
                }
            }
        }
        self.settle_argc_only();
        self.settle_by_value();
        self.settle_environments();
        // Install the calling-convention prefix first. The remaining bindings
        // already occur in declaration order; append them to their owner directly.
        for scope in &mut self.t.funcs {
            let base = scope.base();
            scope.slots.extend(scope.this_binding);
            scope.slots.extend_from_slice(&scope.params);
            scope.slots.extend(scope.rest);
            scope.slots.extend(scope.arguments);
            for (index, &id) in scope.slots.iter().enumerate() {
                self.t.bindings[id].slot = base + index as u32;
            }
        }
        let (shared, counts) = self.shared_bindings();
        for (id, binding) in self.t.bindings.iter_mut().enumerate() {
            if binding.slot != u32::MAX || shared[id].is_some() {
                continue;
            }
            if binding.global || binding.ns_mirror.is_some() {
                binding.slot = 0; // no frame slot
                continue;
            }
            let scope = &mut self.t.funcs[binding.owner];
            binding.slot = scope.base() + scope.slots.len() as u32;
            scope.slots.push(id);
        }
        // Shared slots follow the dedicated ones. A block starts where the blocks around it
        // end, so only bindings of nested blocks hold slots at the same time; codegen clears
        // a block's registers on every way out of it (`Cx::lexical_scope`).
        let dedicated: Vec<usize> = self.t.funcs.iter().map(|scope| scope.slots.len()).collect();
        for (id, place) in shared.into_iter().enumerate() {
            let Some((key, position)) = place else { continue };
            let mut start = position;
            let mut outer = self.block_parents.get(&key).copied().flatten();
            while let Some(block) = outer {
                start += counts.get(&block).copied().unwrap_or(0);
                outer = self.block_parents.get(&block).copied().flatten();
            }
            let binding = &mut self.t.bindings[id];
            let scope = &mut self.t.funcs[binding.owner];
            let index = dedicated[binding.owner] + start as usize;
            // Enclosing blocks and earlier names of this one were declared first.
            if scope.slots.len() <= index {
                scope.slots.resize(index + 1, id);
            }
            binding.slot = scope.base() + index as u32;
        }
        for (start, head) in self.per_iter.drain(..) {
            let captured: Vec<BindingId> = head
                .filter(|&binding| self.t.bindings[binding].capture.is_some())
                .collect();
            if !captured.is_empty() {
                self.t.per_iter.insert(start, captured);
            }
        }
        std::mem::take(&mut self.t)
    }
}

fn attribute_name(name: &str) -> PyString {
    let mut text = PyString::new();
    text.push_str(name);
    text
}

/// A literal computed key is safe to include without evaluating anything early.
fn literal_attribute_name(expr: &Expr) -> Option<PyString> {
    match expr {
        Expr::Str(value, _) => Some(value.to_py_string()),
        Expr::Int(value, _) => Some(attribute_name(&number_key(*value as f64))),
        Expr::Float(value, _) => Some(attribute_name(&number_key(*value))),
        _ => None,
    }
}

/// Whether codegen creates this module function before evaluating any statements.
const fn module_hoisted(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::FuncDecl(_) | Stmt::Export(ExportDecl::DefaultFunc(_), _) => true,
        Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _) => {
            matches!(&**decl, Stmt::FuncDecl(_))
        }
        _ => false,
    }
}

/// Whether `stmt` exports a function declaration, which importers in a cycle can call
/// before this module's body has run. A local export list counts: it may name one.
const fn exports_function(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Export(ExportDecl::DefaultFunc(_), _) => true,
        Stmt::Export(ExportDecl::Named { decl, specifiers, source: None, .. }, _) => match decl {
            Some(decl) => matches!(&**decl, Stmt::FuncDecl(_)),
            None => !specifiers.is_empty(),
        },
        _ => false,
    }
}

/// Explicit immutable primitives only: no reads of names, calls or user coercion.
pub(crate) fn primitive_constant(expr: &Expr) -> Option<Constant> {
    Some(match expr {
        Expr::Null(_) => Constant::None,
        Expr::Undefined(_) => Constant::Undefined,
        Expr::Bool(value, _) => Constant::Bool(*value),
        Expr::Int(value, _) => number_constant(*value as f64),
        Expr::Float(value, _) => Constant::float(*value),
        Expr::Str(value, _) => Constant::Str(value.to_py_string()),
        Expr::Unary { op: UnaryOp::Minus, arg, .. } => match &**arg {
            Expr::Int(value, _) => number_constant(-(*value as f64)),
            Expr::Float(value, _) => Constant::float(-value),
            _ => return None,
        },
        _ => return None,
    })
}

/// Appends the names a binding pattern declares.
pub fn pattern_names<'p>(pat: &Pattern<'p>, names: &mut Vec<&'p str>) {
    visit_pattern_names(pat, &mut |name| names.push(name));
}

fn visit_pattern_names<'p>(pat: &Pattern<'p>, visit: &mut impl FnMut(&'p str)) {
    match pat {
        Pattern::Ident(name, _) => visit(name),
        Pattern::Array { elems, .. } => {
            for elem in elems.iter().flatten() {
                match elem {
                    ArrayPatElem::Elem { pat, .. } => visit_pattern_names(pat, visit),
                    ArrayPatElem::Rest(pat) => visit_pattern_names(pat, visit),
                }
            }
        }
        Pattern::Object { props, rest, .. } => {
            for prop in *props {
                visit_pattern_names(&prop.value, visit);
            }
            if let Some(rest) = rest {
                visit_pattern_names(rest, visit);
            }
        }
        Pattern::Member(..) => {}
    }
}

/// Appends the names a declaration statement binds (`var`/`let`/`const` patterns,
/// function, class, enum and namespace names).
pub(crate) fn declared_names<'p>(stmt: &'p Stmt<'p>, names: &mut Vec<&'p str>) {
    match stmt {
        Stmt::VarDecl { decls, .. } => {
            for decl in *decls {
                pattern_names(&decl.pat, names);
            }
        }
        Stmt::FuncDecl(decl) => names.push(decl.name),
        Stmt::ClassDecl(decl) => names.push(decl.name),
        Stmt::EnumDecl { name, .. } | Stmt::NamespaceDecl { name, .. } => names.push(name),
        _ => {}
    }
}

/// `ToInt32`.
pub fn to_int32(value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    let truncated = value.trunc();
    let modulo = truncated.rem_euclid(4_294_967_296.0);
    (modulo as u64 as u32) as i32
}

/// `ToUint32`.
pub fn to_uint32(value: f64) -> u32 {
    to_int32(value) as u32
}

/// The compile-time value of an enum member initializer, when it is a constant expression
/// over literals and earlier members (`B = A * 2`, `C = E.A | 4`).
#[allow(
    clippy::cognitive_complexity,
    reason = "one arm per syntax form keeps each construct's lowering in one place"
)]
fn eval_enum(
    expr: &Expr,
    known: &FastMap<Box<str>, EnumValue>,
    name: &str,
    table: &ScopeTable,
) -> Option<EnumValue> {
    let number = |expr: &Expr| match eval_enum(expr, known, name, table)? {
        EnumValue::Num(value) => Some(value),
        EnumValue::Str(_) => None,
    };
    Some(match expr {
        Expr::Int(value, _) => EnumValue::Num(*value as f64),
        Expr::Float(value, _) => EnumValue::Num(*value),
        Expr::Str(value, _) => EnumValue::Str(value.to_py_string()),
        Expr::Template {
            quasis,
            exprs: [],
            tag: None,
            ..
        } => EnumValue::Str(quasis.first()?.cooked?.to_py_string()),
        Expr::Ident(member, _) => known.get(*member)?.clone(),
        Expr::Member {
            object,
            prop: MemberProp::Ident(member),
            optional: false,
            ..
        } => {
            if let Expr::Ident(object, _) = *object
                && *object == name
            {
                known.get(*member)?.clone()
            } else {
                table.const_enum_member(object, member)?.clone()
            }
        }
        Expr::Unary { op, arg, .. } => {
            let value = number(arg)?;
            EnumValue::Num(match op {
                UnaryOp::Plus => value,
                UnaryOp::Minus => -value,
                UnaryOp::BitNot => f64::from(!to_int32(value)),
                _ => return None,
            })
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            if *op == BinaryOp::Add
                && let (Some(EnumValue::Str(left)), Some(EnumValue::Str(right))) = (
                    eval_enum(left, known, name, table),
                    eval_enum(right, known, name, table),
                )
            {
                let mut joined = left;
                joined.push_py_str(right.as_py_str());
                return Some(EnumValue::Str(joined));
            }
            let (a, b) = (number(left)?, number(right)?);
            let shift = to_uint32(b) & 31;
            EnumValue::Num(match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                BinaryOp::Div => a / b,
                BinaryOp::Mod => a % b,
                BinaryOp::Pow => a.powf(b),
                BinaryOp::BitAnd => f64::from(to_int32(a) & to_int32(b)),
                BinaryOp::BitOr => f64::from(to_int32(a) | to_int32(b)),
                BinaryOp::BitXor => f64::from(to_int32(a) ^ to_int32(b)),
                BinaryOp::Shl => f64::from(to_int32(a).wrapping_shl(shift)),
                BinaryOp::Shr => f64::from(to_int32(a).wrapping_shr(shift)),
                BinaryOp::UShr => f64::from(to_uint32(a).wrapping_shr(shift)),
                _ => return None,
            })
        }
        _ => return None,
    })
}
