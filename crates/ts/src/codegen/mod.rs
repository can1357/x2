//! Code generation: lowers a [`Program`] and its [`ScopeTable`] to verified `CodeUnit`s.
//!
//! Every function-like scope becomes one code unit built with `compiler::build::Emitter`.
//! Frame layout of a unit:
//!
//! ```text
//! [slot 0]          resumable code: the generator object; class bodies: the namespace
//! [this]            methods, constructors, static initializers, `this`-using functions
//! [parameters]      one slot per formal parameter (a hidden one per destructured parameter)
//! [rest]            `...rest`: `CodeFlags::VARARGS` binds the excess arguments as a list
//! [arguments]       when referenced, captures the original explicit call arguments
//! [locals]          every other binding of the function, each block-scoped one in its own
//!                   slot; captured ones hold cells
//! [temporaries]     the register watermark, from `nlocals` up
//! ```
//!
//! Modules compile with `OPTIMIZED | JS` like functions (so the tracing and baseline JITs
//! run top-level loops too): exported bindings live in the module namespace through
//! `STORE_GLOBAL`/`LOAD_GLOBAL`, everything else in frame slots. An assignment to a name no
//! scope declares (`Cx::store_unbound`) writes the global object instead, through
//! `Intrinsic::JsSetGlobal`; only the CommonJS wrapper names the runtime binds in the
//! module's globals keep their namespace storage.
//!
//! Every unit starts with `ENTER`, then `MAKE_CELL` for its captured parameters (keeping
//! their value) and function-scope locals, then `RESUME` when resumable. Block-scoped
//! captured bindings get a fresh cell each time their block is entered, so closures
//! created in different iterations of a loop body see different bindings.

mod class;
pub(crate) mod dynamic;
mod expr;
mod stmt;

use std::sync::Arc;

use abi::Op;
use compiler::build::{Count, Emitter, Flags, Label, Reg, Registers, ScratchStack, SlotSet, UnitMeta};
use compiler::opflags::{JsControlOp, MAKE_CELL_KEEP, MAKE_CELL_LAZY_EMPTY, RESUME_START};
use compiler::{CellDesc, CellIdx, CellSource, CodeFlags, CodeUnit, Constant, Int, Intrinsic, Location, Sites};
use frontend::ast::PyStr;

use crate::ast::{ClassMember, Expr, MethodKind, Param, Program, PropKey, Span, Stmt};
use crate::scope::{self, BindKind, BindingId, FuncId, FuncKind, ScopeTable};
use crate::{CompileError, Mode};

/// Compiles `program`, parsed from `source` read from `filename`, to its module code unit.
pub fn compile_program(
    program: &Program,
    source: &str,
    filename: &str,
    mode: Mode,
) -> Result<CodeUnit, CompileError> {
    let table = scope::analyze(program, mode)?;
    compile_with(program, &table, source, filename, false, mode == Mode::Module)
}

/// Compiles `program`, analyzed into `table` and read from `filename`, to its module code
/// unit.
///
/// A `commonjs` module's unit has `CodeFlags::JS_COMMONJS`. If its code can observe the
/// wrapper, it first calls `JsImport("internal:commonjs", …)` to bind Node's wrapper
/// names (`exports`, `require`, `module`, `__filename`, `__dirname`) and top-level `this`.
pub fn compile_analyzed(
    program: &Program,
    table: &ScopeTable,
    source: &str,
    filename: &str,
    commonjs: bool,
) -> Result<CodeUnit, CompileError> {
    compile_with(program, table, source, filename, commonjs, !commonjs)
}

/// Compiles a [`Mode::Script`] `program`, analyzed into `table` and read from `filename`,
/// returning the value of a trailing expression statement when present.
pub fn compile_script_analyzed(
    program: &Program,
    table: &ScopeTable,
    source: &str,
    filename: &str,
) -> Result<CodeUnit, CompileError> {
    let mut cx = Cx {
        t: table,
        source,
        filename,
        lowered_source_prefix: program.lower_callable_source.then(String::new),
        commonjs: false,
        esm: false,
        base_strict: false,
        active: None,
        cells: vec![(FuncId::MAX, CellIdx::new(0)); table.capture_count as usize],
        outer_cells: Vec::new(),
        scratch: ScratchStack::default(),
        error: None,
        classes: Vec::new(),
        lazy: None,
        root_nested: false,
        root_qualname: None,
    };
    let unit = cx.compile_unit(
        scope::MODULE,
        "<module>",
        Body::Script(program.body),
        Span::new(0, 0, 1, 1),
    );
    match cx.error {
        Some(error) => Err(error),
        None => Ok(unit),
    }
}

/// Minimum source byte length for an inner plain-JS function to be compiled lazily.
const LAZY_MIN_BYTES: u32 = 128;

/// State for collecting deferred inner plain-JS functions during compilation.
pub(crate) struct LazyCx {
    pub source: Option<Arc<str>>,
    pub filename: Option<Arc<str>>,
    pub source_offset: u32,
    pub units: Vec<crate::LazyJsUnit>,
}

/// [`compile_analyzed`], with `esm` saying whether the unit gets the ES module prologue.
fn compile_with(
    program: &Program,
    table: &ScopeTable,
    source: &str,
    filename: &str,
    commonjs: bool,
    esm: bool,
) -> Result<CodeUnit, CompileError> {
    let mut cx = Cx {
        t: table,
        source,
        filename,
        lowered_source_prefix: program.lower_callable_source.then(String::new),
        commonjs,
        esm,
        base_strict: esm,
        active: None,
        cells: vec![(FuncId::MAX, CellIdx::new(0)); table.capture_count as usize],
        outer_cells: Vec::new(),
        scratch: ScratchStack::default(),
        error: None,
        classes: Vec::new(),
        lazy: None,
        root_nested: false,
        root_qualname: None,
    };
    let unit = cx.compile_unit(
        scope::MODULE,
        "<module>",
        Body::Module(program.body),
        Span::new(0, 0, 1, 1),
    );
    match cx.error {
        Some(error) => Err(error),
        None => Ok(unit),
    }
}

/// Compiles `program` with eligible plain-JS inner functions deferred into `LazyModule::lazy_units`.
pub(crate) fn compile_analyzed_lazy(
    program: &Program,
    table: &ScopeTable,
    source: &str,
    filename: &str,
    commonjs: bool,
    allow_lazy: bool,
) -> Result<crate::LazyModule, CompileError> {
    let mut cx = Cx {
        t: table,
        source,
        filename,
        lowered_source_prefix: program.lower_callable_source.then(String::new),
        commonjs,
        esm: !commonjs,
        base_strict: !commonjs,
        active: None,
        cells: vec![(FuncId::MAX, CellIdx::new(0)); table.capture_count as usize],
        outer_cells: Vec::new(),
        scratch: ScratchStack::default(),
        error: None,
        classes: Vec::new(),
        lazy: allow_lazy.then(|| LazyCx {
            source: None,
            filename: None,
            source_offset: 0,
            units: Vec::new(),
        }),
        root_nested: false,
        root_qualname: None,
    };
    let unit = cx.compile_unit(
        scope::MODULE,
        "<module>",
        Body::Module(program.body),
        Span::new(0, 0, 1, 1),
    );
    match cx.error {
        Some(error) => Err(error),
        None => Ok(crate::LazyModule {
            unit,
            lazy_units: cx.lazy.map_or_else(Vec::new, |lazy| lazy.units),
        }),
    }
}

/// Compiles one deferred plain-JS function on first invocation.
pub(crate) fn compile_lazy_unit<'a>(
    lazy: &'a crate::LazyJsUnit,
    table: &'a ScopeTable<'a>,
    func: FuncId,
    body: Body<'a>,
    span: Span,
) -> Result<crate::LazyModule, CompileError> {
    let slice = lazy.source_slice();
    let mut cx = Cx {
        t: table,
        source: slice,
        filename: &lazy.filename,
        lowered_source_prefix: None,
        commonjs: lazy.commonjs,
        esm: false,
        base_strict: lazy.strict,
        active: None,
        cells: vec![(FuncId::MAX, CellIdx::new(0)); table.capture_count as usize],
        outer_cells: Vec::new(),
        scratch: ScratchStack::default(),
        error: None,
        classes: Vec::new(),
        lazy: Some(LazyCx {
            source: Some(Arc::clone(&lazy.source)),
            filename: Some(Arc::clone(&lazy.filename)),
            source_offset: lazy.start,
            units: Vec::new(),
        }),
        root_nested: lazy.is_nested,
        root_qualname: Some(&lazy.qualname),
    };
    let unit = cx.compile_unit(func, &lazy.name, body, span);
    match cx.error {
        Some(error) => Err(error),
        None => Ok(crate::LazyModule {
            unit,
            lazy_units: cx.lazy.map_or_else(Vec::new, |lazy| lazy.units),
        }),
    }
}

/// A value in a register: a temporary to release, or a fixed slot read in place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Val {
    /// The register.
    pub reg: Reg,
    /// Whether it is a temporary owned by the caller.
    pub temp: bool,
}

impl Val {
    const fn temp(reg: Reg) -> Self {
        Self { reg, temp: true }
    }

    const fn slot(reg: Reg) -> Self {
        Self { reg, temp: false }
    }
}

/// Where a binding lives, seen from the unit being compiled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Storage {
    /// A fast local slot.
    Slot(Reg),
    /// A cell (owned or from the closure).
    Cell(CellIdx),
    /// A module global, by the binding's name.
    Global,
    /// A live property of a namespace object.
    Namespace(BindingId),
}

/// A class being compiled, as the class's units see it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClassRef<'a> {
    /// The class's span (its key in the scope table).
    pub span: Span,
    /// The class name (`""` for an anonymous class without a name hint).
    pub name: &'a str,
    /// The explicitly declared name, absent for an anonymous class expression.
    pub source_name: Option<&'a str>,
    /// The `extends` expression.
    pub super_class: Option<&'a Expr<'a>>,
    /// The members in source order.
    pub members: &'a [ClassMember<'a>],
}

/// Source spelling of a callable with a block body, before its runtime name is inferred.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FunctionHead<'a> {
    Function(Option<&'a str>),
    Method(&'a PropKey<'a>, MethodKind),
    Arrow,
}

/// What a code unit's body is.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Body<'a> {
    /// A module body.
    Module(&'a [Stmt<'a>]),
    /// A script body, returning the value of a trailing expression statement when present.
    Script(&'a [Stmt<'a>]),
    /// A function with a statement body.
    Function {
        head: FunctionHead<'a>,
        /// The formal parameters.
        params: &'a [Param<'a>],
        /// The statements.
        body: &'a [Stmt<'a>],
    },
    /// An arrow function with an expression body.
    Arrow {
        /// The formal parameters.
        params: &'a [Param<'a>],
        /// The returned expression.
        body: &'a Expr<'a>,
    },
    /// A class constructor (`__init__`), explicit or synthesized.
    Ctor {
        /// The class.
        class: ClassRef<'a>,
        /// The explicit constructor's parameters and body.
        explicit: Option<(&'a [Param<'a>], &'a [Stmt<'a>])>,
    },
    /// A class body run by `__build_class__`.
    Class(ClassRef<'a>),
    /// A class's static field initializers and static blocks.
    StaticInit(ClassRef<'a>),
    /// A namespace body.
    Namespace(&'a [Stmt<'a>]),
}

/// What leaving a structured statement with `break`, `continue` or `return` involves.
#[derive(Clone, Debug)]
pub(crate) enum BlockKind<'a> {
    /// Uncaptured lexicals belonging to a block that an abrupt jump can leave.
    Lexical(scope::BlockKey),
    /// A loop.
    Loop {
        /// Where `continue` goes.
        cont: Label,
        /// Where `break` goes.
        brk: Label,
        /// The labels naming the loop.
        labels: Vec<&'a str>,
    },
    /// A `switch` or a labelled non-loop statement.
    Breakable {
        /// Where `break` goes.
        brk: Label,
        /// The labels naming it.
        labels: Vec<&'a str>,
        /// Whether an unlabelled `break` leaves it (a `switch`).
        switch: bool,
    },
    /// A `try` protected by a `finally`: leaving runs the clause.
    Finally {
        /// The `finally` statements.
        body: &'a [Stmt<'a>],
        /// The `try` statement's `span.start` (the clause's scope key).
        key: u32,
    },
    /// An exception handler: leaving restores the previously handled exception.
    Handler {
        /// The register holding the previously handled exception.
        saved: Reg,
        /// A `catch` clause's uncaptured identifier parameter, emptied on every way out of
        /// the clause ([`Cx::leave_handler`]).
        param: Option<Reg>,
    },
    /// A scope with `using` declarations: leaving disposes its resources.
    Dispose {
        /// The scope's disposal stack (`Intrinsic::JsAddDisposable`'s list).
        stack: Reg,
        /// Whether the scope has `await using` declarations.
        is_async: bool,
    },
    /// A `for…of`/`for await…of` loop's iterator, beneath the loop's [`BlockKind::Loop`]:
    /// leaving the loop other than by `continue` or exhaustion closes it
    /// (`Intrinsic::JsCloseIterator`); the loop's `break` target closes it too.
    Iterator {
        /// The iterator.
        iterator: Reg,
        /// Whether it is a `for await…of` loop's async iterator.
        is_async: bool,
    },
}

/// One entry of a unit's block stack.
#[derive(Clone, Debug)]
pub(crate) struct Block<'a> {
    /// What the block is.
    pub kind: BlockKind<'a>,
    /// Exception regions active outside the block.
    pub handlers: usize,
}

/// One code unit being built.
pub(crate) struct Unit<'a> {
    /// Its scope.
    pub func: FuncId,
    /// The emitter.
    pub emit: Box<Emitter>,
    /// The register allocator.
    pub regs: Registers,
    /// The structured-statement stack.
    pub blocks: Vec<Block<'a>>,
    /// Fixed lexical slots introduced below the current JS exception landing pad.
    pub unwind_slots: Option<Vec<u32>>,
    /// The short-circuit labels of the enclosing optional chains, innermost last.
    pub chains: Vec<Label>,
    /// A derived constructor's class and parameters: its fields and parameter properties
    /// initialize right after `super(…)` returns.
    pub ctor_class: Option<(ClassRef<'a>, &'a [Param<'a>], FuncId)>,
    /// The derived instance allocated by `new` and whether `super()` has already bound `this`.
    pub ctor_initial: Option<(Reg, Reg)>,
    /// The cells a derived constructor shares with the arrows that call `super(…)`: the
    /// raw receiver and whether `super()` has run (the scope's `super_state`). Set on the
    /// constructor's unit and inherited by its arrows.
    pub ctor_state: Option<(BindingId, BindingId)>,
    /// Whether this unit is strict-mode code (ECMA-262 §11.2.1): module code, a class body
    /// or member, a function whose body opens with `"use strict"`, or code nested in one.
    pub strict: bool,
    /// `co_qualname`.
    pub qualname: Box<str>,
    /// The entries of the unit's shared environment (`FuncScope::env_layout`) that every
    /// path to the next instruction has stored, while the code since `env_mark` is
    /// straight-line: a creation site stores only the others.
    pub env_stored: Vec<u32>,
    /// The emitter position `env_stored` was last brought up to date at.
    pub env_mark: u32,
}

/// The code generator. Recursive child compilation saves the parent on the Rust stack.
pub(crate) struct Cx<'a> {
    /// The scope analysis.
    pub t: &'a ScopeTable<'a>,
    /// The source text the program was parsed from (function source for `toString`).
    pub source: &'a str,
    /// `None` for verbatim callable source; for lowered source, the shared generated-name
    /// prefix (empty until the first callable needs a generated name).
    lowered_source_prefix: Option<String>,
    /// `co_filename`.
    pub filename: &'a str,
    /// Whether the module is a CommonJS module ([`compile_analyzed`]).
    pub commonjs: bool,
    /// Whether the unit is an ES module, whose body starts with the module record's prologue
    /// ([`Cx::module_prologue`]); scripts and CommonJS modules have none.
    pub esm: bool,
    /// Whether the code enclosing the root unit is strict: ES module code is, a script or
    /// CommonJS module is not without its own `"use strict"` directive (checked per unit).
    /// A lazily compiled unit carries the strictness of the function that declared it.
    pub base_strict: bool,
    /// The active frame. All emission and register allocation address it directly,
    /// independent of nesting depth. `None` only before/after the outermost unit.
    active: Option<Unit<'a>>,
    /// The active cell layout, indexed by the capture ID assigned in analysis.
    /// A function tag rejects stale entries for locals of already finished units.
    cells: Vec<(FuncId, CellIdx)>,
    /// When entering a child only its free bindings can shadow a parent layout.
    /// Saved in closure order and restored when the child finishes.
    outer_cells: Vec<(FuncId, CellIdx)>,
    /// Emitter buffers of finished units.
    pub scratch: ScratchStack,
    /// The first error.
    pub error: Option<CompileError>,
    /// The inner name bindings of the classes being compiled, innermost last (the home
    /// objects `super` uses).
    pub classes: Vec<BindingId>,
    /// Lazy inner-function state when compiling with lazy plain-JS codegen enabled.
    pub lazy: Option<LazyCx>,
    /// Whether the root unit being compiled carries `CodeFlags::NESTED` (for lazy functions).
    pub root_nested: bool,
    /// Explicit `co_qualname` for the root unit being compiled (for lazy functions).
    pub root_qualname: Option<&'a str>,
}

/// The source location of `span` (0-based byte-ish columns, one line).
pub(crate) fn location(span: Span) -> Location {
    let col = span.col.saturating_sub(1);
    Location {
        line: span.line,
        end_line: span.line,
        col,
        end_col: col + span.end.saturating_sub(span.start).min(240),
    }
}

/// The largest magnitude an integer constant may have to stay a small `Value::INT`.
const SMALL_INT: i64 = (1 << 46) - 1;

/// A `JavaScript` number as a constant: an exact int when it is integral, in the small-int
/// range and not `-0`, else a float.
pub(crate) fn number_constant(value: f64) -> Constant {
    if value.fract() == 0.0
        && value.abs() <= SMALL_INT as f64
        && !(value == 0.0 && value.is_sign_negative())
    {
        Constant::Int(Int::Small(value as i64))
    } else {
        Constant::float(value)
    }
}

/// The `length` of a function with `body`: its parameters before the first one with a
/// default or the rest parameter.
fn js_length(body: Body<'_>) -> u32 {
    let params = match body {
        Body::Function { params, .. } | Body::Arrow { params, .. } => params,
        Body::Ctor {
            explicit: Some((params, _)),
            ..
        } => params,
        Body::Ctor { explicit: None, .. }
        | Body::Module(_)
        | Body::Script(_)
        | Body::Class(_)
        | Body::StaticInit(_)
        | Body::Namespace(_) => return 0,
    };
    params
        .iter()
        .take_while(|param| !param.is_rest && param.default.is_none())
        .count() as u32
}

/// Whether the statement list `body`, read from `source`, opens with an exact `"use strict"`
/// directive (ECMA-262 §11.2.1): the leading expression statements that are bare string
/// literals, up to the first other statement.
pub(crate) fn has_use_strict(source: &str, body: &[Stmt<'_>]) -> bool {
    for stmt in body {
        let Stmt::Expr(Expr::Str(_, literal), statement) = stmt else {
            return false;
        };
        // A parenthesized string (`("use strict")`) is not a directive and ends the
        // prologue; an escaped one (`"use\u0020strict"`) spells something else.
        if statement.start != literal.start {
            return false;
        }
        let text = source.get(literal.start as usize..literal.end as usize).unwrap_or("");
        if text == "\"use strict\"" || text == "'use strict'" {
            return true;
        }
    }
    false
}

/// Whether the directive prologue of `body`'s statements holds `"use strict"`: function
/// bodies and module (script) bodies have one, class bodies, static initializers, namespace
/// bodies and expression-bodied arrows have none.
fn body_has_use_strict(source: &str, body: Body<'_>) -> bool {
    match body {
        Body::Module(stmts) | Body::Script(stmts) | Body::Function { body: stmts, .. } => {
            has_use_strict(source, stmts)
        }
        Body::Ctor {
            explicit: Some((_, stmts)),
            ..
        } => has_use_strict(source, stmts),
        Body::Ctor { explicit: None, .. }
        | Body::Arrow { .. }
        | Body::Class(_)
        | Body::StaticInit(_)
        | Body::Namespace(_) => false,
    }
}

/// `Number::toString()` of a finite or special `f64`, as a property key.
pub(crate) fn number_key(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return "0".into();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific notation always has an exponent");
    let exponent: i32 = exponent.parse().expect("scientific exponents are integers");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i32;
    let n = exponent + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let exponent = n - 1;
        let sign = if exponent < 0 { '-' } else { '+' };
        let mantissa = if k == 1 {
            digits
        } else {
            format!("{}.{}", &digits[..1], &digits[1..])
        };
        format!("{mantissa}e{sign}{}", exponent.abs())
    };
    format!("{sign}{body}")
}

impl<'a> Cx<'a> {
    // ── access ─────────────────────────────────────────────────────────────────

    pub(crate) const fn u(&mut self) -> &mut Unit<'a> {
        self.active.as_mut().expect("a unit is being built")
    }

    pub(crate) const fn unit(&self) -> &Unit<'a> {
        self.active.as_ref().expect("a unit is being built")
    }

    pub(crate) fn e(&mut self) -> &mut Emitter {
        &mut self.u().emit
    }

    pub(crate) const fn regs(&mut self) -> &mut Registers {
        &mut self.u().regs
    }

    pub(crate) const fn func(&self) -> FuncId {
        self.unit().func
    }

    pub(crate) fn kind(&self) -> FuncKind {
        self.t.funcs[self.func()].kind
    }

    pub(crate) fn alloc(&mut self) -> Reg {
        self.regs().alloc()
    }

    pub(crate) fn free_reg(&mut self, reg: Reg) {
        self.regs().free(reg);
    }

    pub(crate) fn free(&mut self, val: Val) {
        if val.temp {
            self.regs().free(val.reg);
        }
    }

    pub(crate) fn label(&mut self) -> Label {
        self.e().label()
    }

    pub(crate) fn bind(&mut self, label: Label) {
        self.e().bind(label);
    }

    pub(crate) fn jump(&mut self, label: Label) {
        self.e().jump(label);
    }

    pub(crate) fn is_reachable(&self) -> bool {
        self.unit().emit.is_reachable()
    }

    pub(crate) fn fail(&mut self, message: impl Into<Box<str>>, span: Span) {
        if self.error.is_none() {
            self.error = Some(CompileError::at(message, span));
        }
    }

    pub(crate) fn set_loc(&mut self, span: Span) -> Location {
        self.e().set_location(location(span))
    }

    // ── constants ───────────────────────────────────────────────────────────────

    pub(crate) fn load_const(&mut self, dst: Reg, constant: Constant) {
        let index = self.e().constant(constant);
        self.e().ad(Op::LOAD_CONST, dst, index);
    }

    pub(crate) fn load_undefined(&mut self, dst: Reg) {
        self.load_const(dst, Constant::Undefined);
    }

    pub(crate) fn load_str(&mut self, dst: Reg, text: &str) {
        self.load_const(dst, Constant::str(PyStr::new(text)));
    }

    pub(crate) fn str_const(&mut self, text: &str) -> compiler::ConstIdx {
        self.e().constant(Constant::str(PyStr::new(text)))
    }

    /// `R[dst]` = the int `value`.
    pub(crate) fn load_int(&mut self, dst: Reg, value: i64) {
        match i32::try_from(value) {
            Ok(small) => {
                self.e()
                    .ad(Op::LOAD_SMALLINT, dst, compiler::build::Imm(small));
            }
            Err(_) => self.load_const(dst, number_constant(value as f64)),
        }
    }

    /// `R[dst]` = the global `name` (module namespace, then the `JavaScript` builtins).
    pub(crate) fn load_global(&mut self, dst: Reg, name: &str) {
        let site = self.e().global_site(name);
        self.e().ad(Op::LOAD_GLOBAL, dst, site);
    }

    /// Stores `R[value]` into the module-namespace global `name` (`STORE_GLOBAL`).
    pub(crate) fn store_global(&mut self, value: Reg, name: &str) {
        let site = self.e().global_site(name);
        self.e().ad(Op::STORE_GLOBAL, value, site);
    }

    /// Stores `R[value]` into the unresolvable name `name`: the store ECMAScript `PutValue`
    /// performs on a reference no enclosing scope resolves.
    ///
    /// The runtime writes the realm's global object (`globalThis`) through its property
    /// protocol, so an accessor's setter runs, sloppy code creates a missing property and
    /// strict code throws `ReferenceError` for one. The CommonJS wrapper names the runtime
    /// binds in a module's globals keep their module-namespace storage.
    pub(crate) fn store_unbound(&mut self, value: Reg, name: &str) {
        if self.commonjs && scope::is_commonjs_wrapper_name(name) {
            self.store_global(value, name);
            return;
        }
        let name_reg = self.alloc();
        self.load_str(name_reg, name);
        let strict = self.unit().strict;
        let strict_reg = self.alloc();
        self.e().ad(Op::LOAD_BOOL, strict_reg, Flags(u32::from(strict)));
        let result = self.alloc();
        self.call_with(
            Callee::Intrinsic(Intrinsic::JsSetGlobal),
            &[name_reg, value, strict_reg],
            result,
        );
        self.free_reg(result);
        self.free_reg(strict_reg);
        self.free_reg(name_reg);
    }

    /// `R[dst] = R[object].name` (`JS_GET_PROP`).
    pub(crate) fn get_prop(&mut self, dst: Reg, object: Reg, name: &str) {
        let site = self.e().attr_site(name);
        self.e().abc(Op::JS_GET_PROP, dst, object, site);
    }

    /// `R[object].name = R[value]` (`JS_SET_PROP`).
    pub(crate) fn set_prop(&mut self, value: Reg, object: Reg, name: &str) {
        let site = self.e().attr_site(name);
        self.e().abc(Op::JS_SET_PROP, value, object, site);
    }

    /// Defines class field `name` of `R[object]` as `R[value]`: `JS_SET_PROP` on a field site
    /// (`compiler::Sites::fields`), which no accessor or read-only member intercepts.
    pub(crate) fn define_field(&mut self, value: Reg, object: Reg, name: &str) {
        let site = self.e().field_site(name);
        self.e().abc(Op::JS_SET_PROP, value, object, site);
    }

    /// `R[dst] = R[object][R[key]]` (`JS_GET_ELEM`).
    pub(crate) fn get_elem(&mut self, dst: Reg, object: Reg, key: Reg) {
        let site = self.e().item_site();
        self.e().abcx(Op::JS_GET_ELEM, dst, object, key, site);
    }

    /// `R[object][R[key]] = R[value]` (`JS_SET_ELEM`).
    pub(crate) fn set_elem(&mut self, value: Reg, object: Reg, key: Reg) {
        let site = self.e().item_site();
        self.e().abcx(Op::JS_SET_ELEM, value, object, key, site);
    }

    /// Jumps to `target` when `R[value]` is (`if_nullish`) or is not `null`/`undefined`.
    pub(crate) fn branch_nullish(&mut self, value: Reg, if_nullish: bool, target: Label) {
        use compiler::opflags::{JS_BR_CMP_AEQ, JS_BR_CMP_CONST};

        let none = self.e().constant(Constant::None);
        let flags = (JS_BR_CMP_AEQ << 1) | u32::from(if_nullish) | JS_BR_CMP_CONST;
        self.e().abcx(Op::JS_BR_CMP, value, none, Flags(flags), target);
    }

    /// Jumps to `target` when `R[value]` is (`if_undefined`) or is not `undefined`.
    pub(crate) fn branch_undefined(&mut self, value: Reg, if_undefined: bool, target: Label) {
        use compiler::opflags::{JS_BR_CMP_CONST, JS_BR_CMP_SEQ};

        let undefined = self.e().constant(Constant::Undefined);
        let flags = (JS_BR_CMP_SEQ << 1) | u32::from(if_undefined) | JS_BR_CMP_CONST;
        self.e().abcx(Op::JS_BR_CMP, value, undefined, Flags(flags), target);
    }

    // ── calls ─────────────────────────────────────────────────────────────────

    /// `R[dst] = callee(args…)` with the callee loaded by `load` into the window.
    pub(crate) fn call_with(&mut self, load: Callee<'_>, args: &[Reg], dst: Reg) {
        let mut window = self.regs().open_call();
        let callee = window.callee();
        match load {
            Callee::Intrinsic(intrinsic) => self.load_const(callee, Constant::Intrinsic(intrinsic)),
            Callee::Global(name) => self.load_global(callee, name),
            Callee::Reg(reg) => {
                self.e().ad(Op::MOVE, callee, reg);
            }
        }
        for &arg in args {
            let slot = self.regs().call_arg(&mut window);
            self.e().ad(Op::MOVE, slot, arg);
        }
        let site = self.e().call_site(None);
        let base = window.base();
        self.e()
            .abcx(Op::CALL, dst, base, Count(args.len() as u32), site);
        self.regs().close_call(window);
    }

    // ── bindings ───────────────────────────────────────────────────────────────

    pub(crate) fn storage(&mut self, binding: BindingId) -> Storage {
        let entry = &self.t.bindings[binding];
        if let Some(namespace) = entry.ns_mirror {
            return Storage::Namespace(namespace);
        }
        if entry.global {
            return Storage::Global;
        }
        // A binding captured by value stays in its owner's slot.
        if (entry.capture.is_none() || entry.by_value) && entry.owner == self.func() {
            return Storage::Slot(Reg::new(entry.slot));
        }
        if let Some(cell) = self.cell_of(binding) {
            return Storage::Cell(cell);
        }
        let name = &entry.name;
        self.fail(
            format!("internal error: `{name}` is not reachable from this function"),
            Span::default(),
        );
        Storage::Global
    }

    /// The cell of a captured binding (owned or free) in the current unit.
    pub(crate) fn cell_of(&self, binding: BindingId) -> Option<CellIdx> {
        let capture = self.t.bindings[binding].capture?;
        let (func, cell) = self.cells[capture.get() as usize - 1];
        (func == self.func()).then_some(cell)
    }

    fn bound_storage_slot(&mut self, binding: BindingId) -> Option<Reg> {
        match self.storage(binding) {
            Storage::Slot(slot) if self.unit().emit.is_bound(slot) => Some(slot),
            _ => None,
        }
    }

    /// The bound fast local's value may be used directly, except for a live import.
    pub(crate) fn bound_binding_slot(&mut self, binding: BindingId) -> Option<Reg> {
        if self.t.import_values.contains_key(&binding) {
            None
        } else {
            self.bound_storage_slot(binding)
        }
    }

    /// Reads `binding`: a bound local in place, anything else into a new temporary.
    pub(crate) fn load_binding(&mut self, binding: BindingId) -> Val {
        if let Some(slot) = self.bound_binding_slot(binding) {
            return Val::slot(slot);
        }
        let dst = self.alloc();
        self.load_binding_to(binding, dst);
        Val::temp(dst)
    }

    /// `R[dst]` = `binding` (an unbound local raises, as the temporal dead zone does).
    pub(crate) fn load_binding_to(&mut self, binding: BindingId, dst: Reg) {
        let t = self.t;
        match t.import_values.get(&binding) {
            Some(name) => {
                let module = self.bound_storage_slot(binding).unwrap_or_else(|| {
                    self.load_binding_storage_to(binding, dst);
                    dst
                });
                self.get_prop(dst, module, name);
            }
            None => self.load_binding_storage_to(binding, dst),
        }
    }

    fn load_binding_storage_to(&mut self, binding: BindingId, dst: Reg) {
        match self.storage(binding) {
            Storage::Slot(slot) => {
                if self.unit().emit.is_bound(slot) {
                    if slot != dst {
                        self.e().ad(Op::MOVE, dst, slot);
                    }
                } else {
                    self.e().ad(Op::LOAD_LOCAL, dst, slot);
                }
            }
            Storage::Cell(cell) => {
                self.e().ad(Op::LOAD_CELL, dst, cell);
            }
            Storage::Global => {
                self.load_global(dst, &self.t.bindings[binding].name);
            }
            Storage::Namespace(namespace) => {
                let object = self.load_binding(namespace);
                let name = &self.t.bindings[binding].name;
                self.get_prop(dst, object.reg, name);
                self.free(object);
            }
        }
    }

    /// Stores `R[value]` into `binding` and its module export aliases.
    pub(crate) fn store_binding(&mut self, binding: BindingId, value: Reg) {
        self.store_binding_storage(binding, value);
        self.store_mirrors(binding, value);
    }

    fn store_binding_storage(&mut self, binding: BindingId, value: Reg) {
        match self.storage(binding) {
            Storage::Slot(slot) => {
                if slot != value {
                    self.e().ad(Op::MOVE, slot, value);
                }
            }
            Storage::Cell(cell) => {
                self.e().ad(Op::STORE_CELL, cell, value);
            }
            Storage::Global => {
                self.store_global(value, &self.t.bindings[binding].name);
            }
            Storage::Namespace(namespace) => {
                let object = self.load_binding(namespace);
                let name = &self.t.bindings[binding].name;
                self.set_prop(value, object.reg, name);
                self.free(object);
            }
        }
    }

    /// The extra stores for module export aliases.
    pub(crate) fn store_mirrors(&mut self, binding: BindingId, value: Reg) {
        let t = self.t;
        let entry = &t.bindings[binding];
        for name in &entry.mirrors {
            self.store_global(value, name);
        }
    }

    /// Evaluates `expr` into `binding` (straight into a local's slot when the last
    /// instruction can write it).
    pub(crate) fn assign_binding(&mut self, binding: BindingId, expr: &'a Expr<'a>, name: Option<&'a str>) {
        let temp = self.alloc();
        self.expr_named(expr, temp, name);
        if let Storage::Slot(slot) = self.storage(binding) {
            if !self.e().retarget(temp, slot) {
                self.e().ad(Op::MOVE, slot, temp);
            }
            self.store_mirrors(binding, slot);
        } else {
            self.store_binding(binding, temp);
        }
        self.free_reg(temp);
    }

    /// Stores `undefined` into `binding`.
    pub(crate) fn init_undefined(&mut self, binding: BindingId) {
        if let Storage::Slot(slot) = self.storage(binding) {
            self.load_undefined(slot);
            self.store_mirrors(binding, slot);
        } else {
            let temp = self.alloc();
            self.load_undefined(temp);
            self.store_binding(binding, temp);
            self.free_reg(temp);
        }
    }

    /// Gives every captured binding of `bindings` owned here a fresh, empty cell (none for
    /// one captured by value, which stays in its slot).
    pub(crate) fn fresh_cells(&mut self, bindings: &[BindingId]) {
        for &binding in bindings {
            let entry = &self.t.bindings[binding];
            if entry.capture.is_some() && !entry.by_value && !entry.global && entry.owner == self.func() {
                let slot = Reg::new(entry.slot);
                let flags = if entry.lazy_cell { MAKE_CELL_LAZY_EMPTY } else { 0 };
                self.e().ad(Op::MAKE_CELL, slot, Flags(flags));
                // The shared environment, if it has the binding, holds the old cell.
                if let Some(&index) = self.t.env_index.get(&(entry.owner, binding)) {
                    self.u().env_stored.retain(|&stored| stored != index);
                }
            }
        }
    }

    // ── units ──────────────────────────────────────────────────────────────────

    /// Whether the unit compiled for the function-like scope `kind` with `body` is
    /// strict-mode code: strict mode is inherited, forced by a class body or member
    /// (ECMA-262 §11.2.1: every part of a class is strict), and turned on by a function
    /// body's own `"use strict"` directive.
    fn unit_strict(&self, kind: FuncKind, body: Body<'a>) -> bool {
        self.active
            .as_ref()
            .map_or(self.base_strict, |parent| parent.strict)
            || matches!(
                kind,
                FuncKind::Method
                    | FuncKind::Getter
                    | FuncKind::Setter
                    | FuncKind::Constructor
                    | FuncKind::StaticMethod
                    | FuncKind::ClassBody
                    | FuncKind::StaticInit
            )
            || body_has_use_strict(self.source, body)
    }

    fn unit_flags(&self, func: FuncId) -> CodeFlags {
        let scope = &self.t.funcs[func];
        let mut flags = CodeFlags::JS;
        match scope.kind {
            FuncKind::ClassBody => return flags,
            FuncKind::Module => {
                flags |= CodeFlags::OPTIMIZED;
                if self.commonjs {
                    flags |= CodeFlags::JS_COMMONJS;
                }
                if scope.is_async {
                    flags |= CodeFlags::COROUTINE;
                }
                return flags;
            }
            _ => {}
        }
        flags |= CodeFlags::OPTIMIZED | CodeFlags::NEWLOCALS;
        // Keep module/class bodies (above) and TS namespace environments conservative.
        // Class *members* use explicit operands for `this`/`super`, like other functions.
        // `with` is rejected; captures are kept by the cell slots or the closure tuple.
        if scope.kind != FuncKind::Namespace
            && !scope.is_resumable()
            && !scope.keep_all_locals
            && (scope.arguments.is_none() || scope.argc_only)
        {
            flags |= CodeFlags::JS_LIVE_LOCALS;
        }
        if scope
            .parent
            .is_some_and(|parent| self.t.funcs[parent].kind != FuncKind::Module)
            || (self.active.is_none() && self.root_nested)
        {
            flags |= CodeFlags::NESTED;
        }
        if scope.is_generator {
            flags |= if scope.is_async {
                CodeFlags::ASYNC_GENERATOR
            } else {
                CodeFlags::GENERATOR
            };
        } else if scope.is_async {
            flags |= CodeFlags::COROUTINE;
        } else if scope.kind == FuncKind::Function {
            flags |= CodeFlags::JS_CONSTRUCTABLE;
        }
        if scope.rest.is_some() {
            flags |= CodeFlags::VARARGS;
        }
        if scope.arguments.is_some() {
            // `arguments` read only as `arguments.length`: the binder stores the count.
            flags |= if scope.argc_only { CodeFlags::JS_ARGC } else { CodeFlags::JS_ARGUMENTS };
        }
        if scope.this_binding.is_some() {
            // `JS_THIS`: a JS call without a receiver binds `undefined` as `this`
            // (`const f = obj.m; f(x)`). `METHOD`: Python code and natives pass the receiver
            // first, as Python's attribute protocol and `property` do; constructors and
            // static initializers get it no other way.
            flags |= match scope.kind {
                FuncKind::Function | FuncKind::ObjectMethod => CodeFlags::JS_THIS,
                FuncKind::Method | FuncKind::Getter | FuncKind::Setter | FuncKind::StaticMethod => {
                    CodeFlags::METHOD | CodeFlags::JS_THIS
                }
                _ => CodeFlags::METHOD,
            };
        }
        if scope.new_target.is_some() {
            flags |= CodeFlags::JS_NEW_TARGET;
        }
        flags
    }

    /// Stores the running function's `new.target` in its binding, first in its body
    /// (before parameter defaults can run code): `JsControl(NewTarget, this)` takes what the
    /// construct that entered the function offered it, else for a class constructor the
    /// class of its receiver, else `undefined` (`docs/contracts/vm.md`).
    pub(crate) fn bind_new_target(&mut self, func: FuncId) {
        let t = self.t;
        let Some(binding) = t.funcs[func].new_target else { return };
        let value = self.alloc();
        match t.this_of(func).filter(|_| t.funcs[func].kind == FuncKind::Constructor) {
            Some(this) => self.load_binding_to(this, value),
            None => self.load_undefined(value),
        }
        self.control(JsControlOp::NewTarget, &[value], value);
        self.store_binding(binding, value);
        self.free_reg(value);
    }

    fn qualname(&self, name: &str) -> Box<str> {
        let Some(parent) = self.active.as_ref() else {
            return self.root_qualname.unwrap_or(name).into();
        };
        let separator = match self.t.funcs[parent.func].kind {
            FuncKind::Module => return name.into(),
            FuncKind::ClassBody => ".",
            _ => ".<locals>.",
        };
        let mut result = String::with_capacity(parent.qualname.len() + separator.len() + name.len());
        result.push_str(&parent.qualname);
        result.push_str(separator);
        result.push_str(name);
        result.into_boxed_str()
    }

    /// If `func` is eligible for lazy plain-JS codegen, records its [`crate::LazyJsUnit`]
    /// and returns a zero-allocation stub `CodeUnit` (`code.is_empty()`, `framesize = index`).
    #[allow(
        clippy::cognitive_complexity,
        reason = "straight-line eligibility checks and capture packing for lazy JS functions"
    )]
    pub(crate) fn try_make_lazy(
        &mut self,
        func: FuncId,
        name: &str,
        body: Body<'a>,
        span: Span,
        env: Option<FuncId>,
    ) -> Option<CodeUnit> {
        if self.lazy.is_none() || self.lowered_source_prefix.is_some() {
            return None;
        }
        if span.end <= span.start
            || span.end - span.start < LAZY_MIN_BYTES
            || (span.end as usize) > self.source.len()
        {
            return None;
        }
        let t = self.t;
        let scope = &t.funcs[func];
        let form = match (scope.kind, body) {
            (FuncKind::Function, Body::Function { .. }) => crate::LazyFuncForm::Function,
            (FuncKind::Arrow, Body::Function { .. } | Body::Arrow { .. }) => {
                crate::LazyFuncForm::Arrow
            }
            (
                FuncKind::Method | FuncKind::Getter | FuncKind::Setter | FuncKind::StaticMethod,
                Body::Function {
                    head: FunctionHead::Method(key, _),
                    ..
                },
            ) if !matches!(key, PropKey::Computed(_) | PropKey::Private(_)) => {
                crate::LazyFuncForm::ClassMethod
            }
            (
                FuncKind::ObjectMethod,
                Body::Function {
                    head: FunctionHead::Method(key, _),
                    ..
                },
            ) if !matches!(key, PropKey::Computed(_) | PropKey::Private(_)) => {
                crate::LazyFuncForm::ObjectMethod
            }
            _ => return None,
        };
        let forbidden = scope::LAZY_USES_SUPER
            | scope::LAZY_USES_PRIVATE
            | scope::LAZY_USES_DIRECT_EVAL
            | scope::LAZY_USES_TAGGED_TEMPLATE
            | scope::LAZY_WRITES_READONLY_GLOBAL
            | if scope.kind == FuncKind::Arrow {
                scope::LAZY_USES_THIS
            } else {
                0
            };
        if (scope.lazy_flags & forbidden) != 0 {
            return None;
        }
        for (i, &binding) in scope.free.iter().enumerate() {
            let entry = &t.bindings[binding];
            if entry.ns_mirror.is_some()
                || matches!(entry.kind, BindKind::Hidden | BindKind::This | BindKind::ClassInner)
            {
                return None;
            }
            for &other in &scope.free[..i] {
                if t.bindings[other].name == entry.name {
                    return None;
                }
            }
        }
        for &binding in &scope.module_const_refs {
            if !t.module_constants.contains_key(&binding) {
                return None;
            }
            let const_name = &t.bindings[binding].name;
            if scope
                .free
                .iter()
                .any(|&cap| &t.bindings[cap].name == const_name)
            {
                return None;
            }
        }

        let flags = self.unit_flags(func) | CodeFlags::JS_FUNCTION_METADATA;
        let strict = self.unit_strict(scope.kind, body);
        let argcount = scope.argcount();
        let js_length = js_length(body);
        let qualname = self.qualname(name);
        let is_nested = scope
            .parent
            .is_some_and(|parent| t.funcs[parent].kind != FuncKind::Module);

        let captures: Box<[crate::LazyCapture]> = if scope.free.is_empty() {
            Box::default()
        } else {
            scope
                .free
                .iter()
                .zip(0..)
                .map(|(&binding, position)| {
                    let entry = &t.bindings[binding];
                    crate::LazyCapture {
                        index: match env {
                            Some(env) => t.env_index[&(env, binding)],
                            None => position,
                        },
                        name: entry.name.as_ref().into(),
                        kind: entry.kind,
                        import_name: t.import_values.get(&binding).cloned(),
                        mirrors: if entry.mirrors.is_empty() {
                            Box::default()
                        } else {
                            entry.mirrors.as_slice().into()
                        },
                        by_value: entry.by_value,
                    }
                })
                .collect()
        };

        let module_constants: Box<[(Box<str>, Constant)]> = if scope.module_const_refs.is_empty() {
            Box::default()
        } else {
            scope
                .module_const_refs
                .iter()
                .map(|&binding| {
                    (
                        t.bindings[binding].name.as_ref().into(),
                        t.module_constants[&binding].clone(),
                    )
                })
                .collect()
        };

        let source_slice = self.source;
        let filename_slice = self.filename;
        let commonjs = self.commonjs;
        let lazy = self.lazy.as_mut().expect("checked above");
        let source = Arc::clone(
            lazy.source
                .get_or_insert_with(|| Arc::from(source_slice)),
        );
        let filename = Arc::clone(
            lazy.filename
                .get_or_insert_with(|| Arc::from(filename_slice)),
        );
        let lazy_index = u32::try_from(lazy.units.len()).expect("lazy unit count fits u32");
        lazy.units.push(crate::LazyJsUnit {
            source,
            start: lazy.source_offset + span.start,
            end: lazy.source_offset + span.end,
            first_line: span.line,
            first_col: span.col,
            name: name.into(),
            qualname,
            filename,
            argcount,
            flags,
            js_length,
            kind: scope.kind,
            form,
            commonjs,
            strict,
            is_nested,
            captures,
            module_constants,
        });

        Some(CodeUnit {
            name: Box::default(),
            qualname: Box::default(),
            filename: Box::default(),
            first_line: 0,
            flags: CodeFlags::empty(),
            argcount: 0,
            posonly: 0,
            kwonly: 0,
            nlocals: 0,
            framesize: lazy_index,
            code: Vec::new(),
            consts: Vec::new(),
            children: Vec::new(),
            names: Vec::new(),
            slot_names: Vec::new(),
            virtual_tuples: Vec::new(),
            membership: Vec::new(),
            cells: Vec::new(),
            sites: Sites::default(),
            exceptions: Vec::new(),
            positions: Vec::new(),
            loops: Vec::new(),
            docstring: None,
            live_tops: Vec::new(),
        })
    }

    /// Compiles scope `func` with `body` to a code unit named `name`, starting at the line
    /// of `span`. A function's `span` is its source text (a constructor's that of its class).
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn compile_unit(
        &mut self,
        func: FuncId,
        name: &str,
        body: Body<'a>,
        span: Span,
    ) -> CodeUnit {
        self.compile_unit_in(func, name, body, span, None)
    }

    /// [`Cx::compile_unit`] of a function whose closure is the shared environment of
    /// `env`, the function creating it, when given: it reads its free variables at that
    /// layout's indices.
    pub(crate) fn compile_unit_in(
        &mut self,
        func: FuncId,
        name: &str,
        body: Body<'a>,
        span: Span,
        env: Option<FuncId>,
    ) -> CodeUnit {
        let first_line = span.line;
        let t = self.t;
        let scope = &t.funcs[func];
        let flags = self.unit_flags(func);
        let base = scope.base();
        let nlocals = scope.nlocals();
        let argcount = scope.argcount();
        let params = flags.param_count(argcount, 0);
        let mut bound = SlotSet::empty(nlocals);
        bound.insert_range(0, base + params);
        let stable = SlotSet::full(nlocals);
        let mut emit = self.scratch.open_allocated(bound, stable, nlocals as usize);
        let mut slot_names = Vec::with_capacity(nlocals as usize);
        if scope.kind == FuncKind::ClassBody {
            slot_names.push(emit.name(".locals"));
        } else if base == 1 {
            slot_names.push(emit.name(".generator"));
        }
        let cell_count = scope.captured_locals + scope.free.len();
        emit.reserve_cells(cell_count);
        let outer_top = self.outer_cells.len();
        for &binding in &scope.slots {
            let entry = &t.bindings[binding];
            let name = emit.name(&entry.name);
            slot_names.push(name);
            if let Some(capture) = entry.capture
                && !entry.by_value
            {
                let cell = emit.add_cell(CellDesc {
                    name,
                    source: if entry.lazy_cell {
                        CellSource::LazySlot(entry.slot)
                    } else {
                        CellSource::Slot(entry.slot)
                    },
                    constant: entry.kind == BindKind::Const,
                });
                self.cells[capture.get() as usize - 1] = (func, cell);
            }
        }
        for (index, &binding) in scope.free.iter().enumerate() {
            let name = emit.name(&t.bindings[binding].name);
            let index = match env {
                Some(env) => t.env_index[&(env, binding)],
                None => scope.free_index.get(index).copied().unwrap_or(index as u32),
            };
            let cell = emit.add_cell(CellDesc {
                name,
                source: if t.bindings[binding].by_value {
                    CellSource::Value(index)
                } else {
                    CellSource::Closure(index)
                },
                constant: t.bindings[binding].kind == BindKind::Const,
            });
            let capture = t.bindings[binding].capture.expect("free binding is captured");
            self.outer_cells.push(std::mem::replace(&mut self.cells[capture.get() as usize - 1], (func, cell)));
        }
        let qualname = self.qualname(name);
        // Arrows inherit their nearest non-arrow constructor's lexical super state;
        // all other scopes start their own. No child ever needs the parent frame itself.
        let enclosing = self.active.as_ref().filter(|_| scope.kind == FuncKind::Arrow);
        let ctor_class = enclosing.and_then(|parent| parent.ctor_class);
        let ctor_state = enclosing.and_then(|parent| parent.ctor_state);
        let strict = self.unit_strict(scope.kind, body);
        let parent = self.active.replace(Unit {
            func,
            emit,
            regs: Registers::new(nlocals),
            blocks: Vec::new(),
            unwind_slots: None,
            chains: Vec::new(),
            ctor_class,
            ctor_initial: None,
            ctor_state,
            strict,
            qualname,
            env_stored: Vec::new(),
            env_mark: 0,
        });
        self.prologue(func, first_line, matches!(body, Body::Module(_) | Body::Script(_)));
        self.body(func, body);
        if self.is_reachable() {
            self.epilogue(func);
        }
        let unit = std::mem::replace(&mut self.active, parent).expect("the active unit");
        for (&binding, outer) in scope.free.iter().zip(self.outer_cells.drain(outer_top..)) {
            let capture = t.bindings[binding].capture.expect("free binding is captured");
            self.cells[capture.get() as usize - 1] = outer;
        }
        let mut emit = unit.emit;
        emit.note_framesize(unit.regs.framesize());
        if let Some(limit) = emit.limit() {
            self.fail(limit.to_string(), Span::new(0, 0, first_line, 1));
        }
        let meta = UnitMeta {
            name: name.into(),
            qualname: unit.qualname,
            filename: self.filename.into(),
            first_line,
            flags,
            argcount,
            posonly: 0,
            kwonly: 0,
            nlocals,
            framesize: unit.regs.framesize(),
            slot_names,
            virtual_tuples: Vec::new(),
            docstring: None,
            js_length: js_length(body),
            js_source: self.js_source(func, body, span),
        };
        self.scratch.finish(emit, meta)
    }

    /// The source text `Function.prototype.toString` shows for a unit with `body` and
    /// `span`: a function's or arrow's own text as parsed, a constructor's class text;
    /// `None` for module, class body, static initializer and namespace code and for
    /// synthetic units without source (an empty `span`, like eval code's).
    fn js_source(&mut self, func: FuncId, body: Body<'a>, span: Span) -> Option<String> {
        let span = match body {
            Body::Function { .. } | Body::Arrow { .. } => span,
            Body::Ctor { class, .. } => class.span,
            Body::Module(_)
            | Body::Script(_)
            | Body::Class(_)
            | Body::StaticInit(_)
            | Body::Namespace(_) => {
                return None;
            }
        };
        let raw = self.source.get(span.start as usize..span.end as usize).filter(|text| !text.is_empty())?;
        Some(if let Some(prefix) = &mut self.lowered_source_prefix {
            crate::emit_js::callable_source(self.source, raw.len(), self.t, func, body, prefix)
        } else {
            raw.to_owned()
        })
    }

    /// `ENTER`, the function-scope cells, `RESUME`, and the ordinary `this` binding.
    fn prologue(&mut self, func: FuncId, first_line: u32, module: bool) {
        let t = self.t;
        let scope = &t.funcs[func];
        let location = if module {
            Location::MODULE_PROLOGUE
        } else {
            Location::line(first_line)
        };
        self.e().set_location(location);
        self.e().ad(Op::ENTER, (), ());
        // Bind once, before parameter defaults or a capturing arrow can see `this`.
        // Functions that never use the receiver have no binding and emit nothing here.
        let sloppy_this = scope.this_binding.filter(|_| !self.unit().strict);
        if !scope.is_resumable() && let Some(binding) = sloppy_this {
            let slot = Reg::new(t.bindings[binding].slot);
            self.bind_sloppy_this(slot);
        }
        let keep = scope
            .this_binding
            .iter()
            .chain(&scope.params)
            .chain(&scope.rest)
            .chain(&scope.arguments);
        for &binding in keep {
            if t.bindings[binding].capture.is_some() && !t.bindings[binding].by_value {
                let slot = Reg::new(t.bindings[binding].slot);
                self.e().ad(Op::MAKE_CELL, slot, Flags(MAKE_CELL_KEEP));
            }
        }
        self.fresh_cells(&scope.body_bindings);
        if scope.is_resumable() {
            let sent = self.alloc();
            self.e().ad(Op::RESUME, sent, Flags(RESUME_START));
            self.free_reg(sent);
            if let Some(binding) = sloppy_this {
                let receiver = self.load_binding(binding);
                self.bind_sloppy_this(receiver.reg);
                self.store_binding(binding, receiver.reg);
                self.free(receiver);
            }
        }
    }

    fn bind_sloppy_this(&mut self, slot: Reg) {
        self.e().abc(Op::JS_UNARY, slot, slot, Flags(compiler::opflags::JS_UNARY_SLOPPY_THIS));
    }

    fn body(&mut self, func: FuncId, body: Body<'a>) {
        match body {
            Body::Module(stmts) => {
                self.function_entry(func, &[]);
                let requests = self.module_requests(stmts);
                if self.commonjs && self.t.needs_commonjs_wrapper {
                    let bound = self.alloc();
                    self.import_module("internal:commonjs", bound);
                    self.free_reg(bound);
                } else if self.esm || !requests.is_empty() {
                    self.module_prologue(stmts, &requests);
                }
                // Function declarations exist before any import runs, so a module in an
                // import cycle can call them (they are initialized at instantiation).
                self.hoist_functions(stmts);
                self.module_imports(requests);
                self.stmts(stmts);
            }
            Body::Script(stmts) => {
                self.function_entry(func, &[]);
                let requests = self.module_requests(stmts);
                if !requests.is_empty() {
                    self.module_prologue(stmts, &requests);
                }
                self.hoist_functions(stmts);
                self.module_imports(requests);
                if let Some((Stmt::Expr(expr, span), init)) = stmts.split_last() {
                    self.stmts(init);
                    if self.is_reachable() {
                        self.set_loc(*span);
                        let value = self.expr(expr);
                        self.e().ad(Op::RETURN, value.reg, ());
                        self.free(value);
                    }
                } else {
                    self.stmts(stmts);
                }
            }
            Body::Function { params, body, .. } => {
                self.bind_new_target(func);
                self.function_entry(func, params);
                self.hoist_functions(body);
                self.stmts(body);
            }
            Body::Namespace(body) => {
                self.function_entry(func, &[]);
                self.hoist_functions(body);
                self.stmts(body);
            }
            Body::Arrow { params, body } => {
                self.function_entry(func, params);
                let value = self.expr(body);
                self.e().ad(Op::RETURN, value.reg, ());
                self.free(value);
            }
            Body::Ctor { class, explicit } => self.ctor_body(func, class, explicit),
            Body::Class(class) => self.class_body(class),
            Body::StaticInit(class) => self.static_init_body(class),
        }
    }

    /// The implicit return at the end of a body.
    fn epilogue(&mut self, func: FuncId) {
        match self.t.funcs[func].kind {
            FuncKind::Constructor if self.unit().ctor_initial.is_some() => self.ctor_return(None),
            FuncKind::Module
            | FuncKind::ClassBody
            | FuncKind::Constructor
            | FuncKind::StaticInit
            | FuncKind::Namespace => {
                self.e().implicit_return();
            }
            _ => {
                let value = self.alloc();
                self.load_undefined(value);
                self.e().ad(Op::RETURN, value, ());
                self.free_reg(value);
            }
        }
    }

    /// Parameter defaults and destructuring, `var` initialization, enum and namespace
    /// bindings, in the function's top scope.
    pub(crate) fn function_entry(&mut self, func: FuncId, params: &'a [Param<'a>]) {
        let t = self.t;
        let scope = &t.funcs[func];
        let mut slots = scope.params.iter().chain(&scope.rest);
        for param in params {
            let Some(&binding) = slots.next() else { break };
            if let Some(default) = &param.default {
                self.set_loc(param.span);
                let skip = self.label();
                let value = self.load_binding(binding);
                self.branch_undefined(value.reg, false, skip);
                self.free(value);
                let name = match &param.pat {
                    crate::ast::Pattern::Ident(name, _) => Some(&**name),
                    _ => None,
                };
                self.assign_binding(binding, default, name);
                self.bind(skip);
            }
            if !matches!(param.pat, crate::ast::Pattern::Ident(..)) {
                self.set_loc(param.span);
                let value = self.load_binding(binding);
                self.bind_pattern(&param.pat, value.reg, true);
                self.free(value);
            }
        }
        self.init_scope_bindings(&scope.body_bindings);
    }

    /// `undefined` for `var`s and the bindings an `enum` or `namespace` merges into. A
    /// namespace's exported members are left alone: they are properties of the (possibly
    /// merged) namespace object, which another block may already have set.
    pub(crate) fn init_scope_bindings(&mut self, bindings: &[BindingId]) {
        for &binding in bindings {
            let entry = &self.t.bindings[binding];
            if entry.ns_mirror.is_none()
                && matches!(entry.kind, BindKind::Var | BindKind::Enum | BindKind::Namespace)
            {
                self.init_undefined(binding);
            }
        }
    }

    /// Calls `Intrinsic::JsImport` for `specifier` into `dst`. A module with a top-level
    /// await passes `true` as the third argument and awaits the promise it gets: the
    /// dependency's evaluation is left pending instead of waited for, and the delegation
    /// (Python `await` semantics, first sent value `None`) suspends only while that
    /// evaluation is pending, so a dependency without a pending top-level await costs no
    /// job.
    pub(crate) fn import_module(&mut self, specifier: &str, dst: Reg) {
        self.import_module_with(specifier, None, dst);
    }

    /// [`Cx::import_module`] with the `type` import attribute, passed as the fourth argument.
    pub(crate) fn import_module_with(&mut self, specifier: &str, with_type: Option<&str>, dst: Reg) {
        let scope = &self.t.funcs[self.func()];
        let awaits = scope.kind == FuncKind::Module && scope.is_async;
        let target = if awaits { self.alloc() } else { dst };
        let args = self.regs().reserve(4);
        self.load_str(args, specifier);
        self.load_const(args.offset(1), Constant::Filename);
        let regs = [args, args.offset(1), args.offset(2), args.offset(3)];
        let count = if awaits || with_type.is_some() {
            self.e().ad(Op::LOAD_BOOL, args.offset(2), Flags(u32::from(awaits)));
            if let Some(with_type) = with_type {
                self.load_str(args.offset(3), with_type);
                4
            } else {
                3
            }
        } else {
            2
        };
        self.call_with(Callee::Intrinsic(Intrinsic::JsImport), &regs[..count], target);
        self.regs().release_to(args);
        if awaits {
            self.delegate(target);
            self.e().ad(Op::MOVE, dst, target);
            self.free_reg(target);
        }
    }
}

/// How [`Cx::call_with`] loads the callee.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Callee<'s> {
    /// A runtime intrinsic.
    Intrinsic(Intrinsic),
    /// A global (or `JavaScript` builtin) by name.
    Global(&'s str),
    /// A register.
    Reg(Reg),
}
