//! The driver: compilation units, scope entry, structured blocks and the entry point.
//!
//! A [`Compiler`] walks one module. Every code object being built is a [`Unit`] on a stack:
//! its emitter, registers, frame layout and block stack. [`Compiler::nested_unit`] opens a
//! unit for a symbol-table scope, emits the scope entry (`ENTER`, `MAKE_CELL` for cells,
//! `RESUME` for resumable code), runs the caller's lowering, adds the implicit
//! `return None` and finishes the code unit.
//!
//! Frame layout of a unit:
//!
//! ```text
//! [slot 0]           resumable code: the generator object (F8);
//!                      module and class bodies: the namespace mapping LOAD_NAME uses
//! [symbol-table slots] parameters first, then other locals and cells, in symtable order
//! [hidden slots]       class cells (__class__, __classdict__, __conditional_annotations__),
//!                      comprehension variables the symbol table gave no slot, tuple components
//! [temporaries]        the register watermark, from `nlocals` up
//! ```

use std::collections::BTreeSet;
use std::collections::hash_map::Entry;
use std::mem;

use abi::Op;
use frontend::ast::{
    Ast, ConstId, Constant as Literal, Expr, ExprId, List, Mod, Mode, Name, Stmt, StmtId,
};
use fast_hash::FastMap;
use frontend::scope::{
    Scope, ScopeFlags, ScopeId, ScopeKey, ScopeKind, SymbolFlags, SymbolScope, SymbolTable,
};
use frontend::token::Span;
use frontend::{CompileWarning, SyntaxError, SyntaxErrorKind};

use crate::code::{
    CellDesc, CellIdx, CellSource, CodeFlags, CodeUnit, ConstIdx, Location, NameIdx, VirtualTuple,
};
use crate::desc::ExprDesc;
use crate::emit::{Emitter, Region, ScratchStack, UnitMeta};
use crate::flow::SlotSet;
use crate::names::{Access, mangle};
use crate::operand::{Flags, Label, Reg};
use crate::opflags::{MAKE_CELL_KEEP, RESUME_START};
use crate::regs::Registers;
use crate::scan;
use crate::{definition, exception, expr, stmt};

/// Options of one compilation: `compile()`'s `optimize` and the compiler flags it inherits.
///
/// `Default` is a plain `exec`/`eval`/`single` compilation at optimization level 0.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Options {
    /// Optimization level (`-O` count; `compile(optimize=-1)` resolved by the caller): 0 keeps
    /// `assert` and makes `__debug__` `True`; 1 drops `assert` statements and makes
    /// `__debug__` `False`; 2 also drops docstrings.
    pub optimize: u8,
    /// `from __future__ import annotations` inherited from the caller (`CO_FUTURE_ANNOTATIONS`),
    /// OR-ed with the module's own future import.
    pub future_annotations: bool,
    /// `PyCF_ALLOW_TOP_LEVEL_AWAIT`: a module body that awaits compiles to a coroutine.
    pub top_level_await: bool,
    /// Emit Svelte-style `__sui_pub__(name_or_none, target)` notifications after reactive
    /// mutations (opt-in for `.sui` UI scripts; `false` by default for zero non-UI overhead).
    pub ui_pubsub: bool,
}

/// Compiles a module with default [`Options`]; see [`compile_with_options`].
pub fn compile(ast: &Ast, symbols: &SymbolTable, filename: &str) -> Result<CodeUnit, SyntaxError> {
    compile_with_options(ast, symbols, filename, Options::default())
}

/// Compiles a module: `ast` with its symbol table, reporting `filename` in code objects.
///
/// The parse mode decides the module unit's shape (codegen.md §2.1). Returns the module's
/// code unit, or the first `SyntaxError` the compiler raises (errors the symbol table
/// already reported never get here).
pub fn compile_with_options(
    ast: &Ast,
    symbols: &SymbolTable,
    filename: &str,
    options: Options,
) -> Result<CodeUnit, SyntaxError> {
    compile_with_warnings(ast, symbols, filename, options).0
}

/// [`compile_with_options`], also returning the `SyntaxWarning`s code generation issues.
///
/// They come in order; on failure, the ones issued before the error.
pub fn compile_with_warnings(
    ast: &Ast,
    symbols: &SymbolTable,
    filename: &str,
    options: Options,
) -> (Result<CodeUnit, SyntaxError>, Vec<CompileWarning>) {
    let mut cx = Compiler::new(ast, symbols, filename, options);
    let code = cx.nested_unit(ScopeKey::Module, Compiler::module_body);
    #[cfg(debug_assertions)]
    if cx.error.is_none() {
        crate::verify(&code).unwrap_or_else(|error| panic!("{error}"));
    }
    let warnings = mem::take(&mut cx.warnings);
    (cx.error.map_or(Ok(code), Err), warnings)
}

/// Compiles decoded source text with every compile-time warning, as CPython's compiler does.
///
/// The stages are parsing, the AST preprocessing warnings, the symbol table and code
/// generation. Returns the code unit or the first error, with every warning issued before
/// it, in CPython's order.
pub fn compile_source(
    src: &str,
    mode: Mode,
    filename: &str,
    options: Options,
) -> (Result<CodeUnit, SyntaxError>, Vec<CompileWarning>) {
    let (parsed, mut warnings) = frontend::parse::parse_with_warnings(src, mode);
    let result = parsed.and_then(|mut ast| {
        warnings.extend(crate::warnings::preprocess_warnings(&ast));
        let symbols = frontend::symtable::build_with_options(
            &mut ast,
            frontend::symtable::SymtableOptions {
                future_annotations: options.future_annotations,
                top_level_await: options.top_level_await,
            },
        )?;
        let (code, generated) = compile_with_warnings(&ast, &symbols, filename, options);
        warnings.extend(generated);
        code
    });
    (result, warnings)
}

/// The kind of code object a unit builds; decides qualified names and name resolution.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnitKind {
    /// The module body.
    Module,
    /// A class body.
    Class,
    /// A `def`.
    Function,
    /// An `async def`.
    AsyncFunction,
    /// A `lambda`.
    Lambda,
    /// A comprehension or generator expression that is not inlined.
    Comprehension,
    /// An `__annotate__`, type-parameter, type-alias or type-variable scope.
    Annotations,
}

impl UnitKind {
    /// Whether locals live in frame slots: everything but module and class bodies.
    pub const fn is_function_like(self) -> bool {
        !matches!(self, Self::Module | Self::Class)
    }
}

/// What leaving a structured region with `break`, `continue` or `return` must undo.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlockKind {
    /// A `for` or `while` loop.
    Loop {
        /// Where `continue` goes.
        continue_to: Label,
        /// Where `break` goes.
        break_to: Label,
    },
    /// A `try` body or handler protected by a `finally` clause: leaving runs the clause.
    Finally {
        /// The `finally` statements.
        body: List<StmtId>,
    },
    /// The body of a `with` or `async with`: leaving calls the exit with no exception.
    With {
        /// The bound `__exit__`/`__aexit__` callable.
        exit: Reg,
        /// Whether the exit result must be awaited.
        asynchronous: bool,
        /// Location of the context expression, which the exit call is attributed to.
        location: Location,
    },
    /// An `except` clause or a `finally` clause entered by an exception.
    ///
    /// Leaving restores the previously handled exception and unbinds the `as` name.
    Handler {
        /// Register holding the previously handled exception (`EXC_ENTER`'s A).
        saved: Reg,
        /// The `as` name to unbind.
        name: Option<Name>,
    },
}

/// One entry of a unit's block stack.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Block {
    /// What the block is.
    pub kind: BlockKind,
    /// Exception regions active when the block was entered; its cleanup runs with only those.
    pub handlers: usize,
    /// The unit's [`Unit::try_depth`] when the block was entered; its cleanup runs with it.
    pub try_depth: u32,
    /// Whether the block holds `except*` clauses, which `break`, `continue` and `return`
    /// may not leave ([`Compiler::leaves_except_star`]).
    pub except_star: bool,
}

/// A slot's value saved around an inlined comprehension (PEP 709).
#[must_use = "a saved slot must be restored"]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SavedSlot {
    slot: Reg,
    temp: Reg,
    bound: bool,
}

/// A code object under construction.
#[derive(Debug)]
pub struct Unit {
    /// The symbol-table scope it compiles.
    pub scope: ScopeId,
    /// What kind of code object it is.
    pub kind: UnitKind,
    /// Its instructions and tables.
    pub emit: Box<Emitter>,
    /// Its registers.
    pub regs: Registers,
    /// Structured regions open at the current point, innermost last.
    pub blocks: Vec<Block>,
    /// `try` bodies, `except` clauses and exceptional `finally` paths enclosing the current
    /// point: imports there are eager under PEP 810's global lazy mode.
    pub try_depth: u32,
    /// Inlined comprehensions being compiled, innermost last.
    pub inlined: Vec<ScopeId>,
    /// The class name private names are mangled with.
    pub private: Option<Name>,
    /// Frame slot of symbol-table slot 0: 1 for resumable code, else 0.
    pub slot_base: u32,
    /// Hidden slots of comprehension variables the symbol table gave no slot, by name.
    pub hidden: FastMap<Box<str>, Reg>,
    /// Local slots some walrus of the unit assigns; `pin` copies them.
    pub walrus: SlotSet,
    /// `co_name`.
    pub name: Box<str>,
    /// `co_qualname`.
    pub qualname: Box<str>,
    /// `co_firstlineno`.
    pub first_line: u32,
    /// `co_flags`.
    pub flags: CodeFlags,
    argcount: u32,
    posonly: u32,
    kwonly: u32,
    nlocals: u32,
    slot_names: Vec<NameIdx>,
    virtual_tuples: Vec<VirtualTuple>,
    maybe_unbound_tuples: Vec<u32>,
    cells: FastMap<Box<str>, CellIdx>,
    make_cells: Vec<(Reg, u32)>,
    static_attributes: Option<BTreeSet<Box<str>>>,
    docstring: Option<ConstIdx>,
    annotations: Vec<StmtId>,
}

impl Unit {
    /// The cell descriptor of variable `name`.
    ///
    /// Its own cell if it has one, else the closure cell.
    pub fn cell_named(&self, name: &str) -> Option<CellIdx> {
        self.cells.get(name).copied()
    }

    /// `co_argcount`: the positional parameters, positional-only ones included.
    pub const fn argcount(&self) -> u32 {
        self.argcount
    }
}

/// The compilation of one module.
#[derive(Debug)]
pub struct Compiler<'a> {
    /// The tree being compiled.
    pub ast: &'a Ast,
    /// Last source line located; children of an expression usually share it.
    location_line: u32,
    /// Its scopes.
    pub symbols: &'a SymbolTable,
    filename: Box<str>,
    units: Vec<Unit>,
    /// Emitter buffers of closed units, for the next units to open.
    scratch: ScratchStack,
    error: Option<SyntaxError>,
    /// `SyntaxWarning`s issued so far, in code generation order.
    warnings: Vec<CompileWarning>,
    /// Nesting of regions compiled without warnings (CPython's `c_disable_warning`: the
    /// exceptional copy of a `finally` body).
    quiet: u32,
    future_annotations: bool,
    options: Options,
    interactive: bool,
    inlined: FastMap<ScopeId, Vec<ScopeId>>,
    /// The native-stack address nested code may not pass ([`frontend::stack::limit`]).
    stack_limit: usize,
}

/// Hidden cells of a class body and the scope flag that asks for each.
const CLASS_CELLS: [(&str, ScopeFlags); 3] = [
    ("__class__", ScopeFlags::NEEDS_CLASS_CLOSURE),
    ("__classdict__", ScopeFlags::NEEDS_CLASSDICT),
    (
        CONDITIONAL_ANNOTATIONS,
        ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS,
    ),
];

/// The class cell (and its annotate function's free variable) that records which conditional
/// annotations ran.
const CONDITIONAL_ANNOTATIONS: &str = "__conditional_annotations__";

/// A cell of the frame layout before the emitter interns its name.
struct FrameCell<'a> {
    name: &'a str,
    source: CellSource,
    make: Option<u32>,
}

/// Fixed slots and cells of a unit.
struct Frame<'a> {
    names: Vec<&'a str>,
    hidden: FastMap<Box<str>, Reg>,
    cells: Vec<FrameCell<'a>>,
}

impl<'a> Compiler<'a> {
    fn new(ast: &'a Ast, symbols: &'a SymbolTable, filename: &str, options: Options) -> Self {
        let mut inlined: FastMap<ScopeId, Vec<ScopeId>> = FastMap::default();
        for (index, scope) in symbols.scopes.iter().enumerate() {
            if !scope.flags.contains(ScopeFlags::COMP_INLINED) {
                continue;
            }
            let mut owner = scope.parent;
            while let Some(id) = owner
                && symbols[id].flags.contains(ScopeFlags::COMP_INLINED)
            {
                owner = symbols[id].parent;
            }
            if let Some(owner) = owner {
                let id = ScopeId(u32::try_from(index).expect("scope ids fit u32"));
                inlined.entry(owner).or_default().push(id);
            }
        }
        Self {
            ast,
            symbols,
            location_line: 1,
            filename: filename.into(),
            units: Vec::new(),
            scratch: ScratchStack::default(),
            error: None,
            warnings: Vec::new(),
            quiet: 0,
            future_annotations: options.future_annotations || future_annotations(ast),
            options,
            interactive: false,
            inlined,
            stack_limit: frontend::stack::limit(),
        }
    }

    // ── state access ─────────────────────────────────────────────────────────────

    /// The innermost unit.
    pub fn unit(&self) -> &Unit {
        self.units.last().expect("a unit is open")
    }

    /// The innermost unit, mutably.
    pub fn unit_mut(&mut self) -> &mut Unit {
        self.units.last_mut().expect("a unit is open")
    }

    /// The innermost unit's emitter.
    pub fn emit(&mut self) -> &mut Emitter {
        &mut self.unit_mut().emit
    }

    /// The innermost unit's registers.
    pub fn regs(&mut self) -> &mut Registers {
        &mut self.unit_mut().regs
    }

    /// The scope the innermost unit compiles.
    pub fn scope(&self) -> &'a Scope {
        let symbols = self.symbols;
        &symbols[self.unit().scope]
    }

    /// Whether `from __future__ import annotations` is in effect.
    pub const fn future_annotations(&self) -> bool {
        self.future_annotations
    }

    /// The optimization level ([`Options::optimize`]).
    pub const fn optimize(&self) -> u8 {
        self.options.optimize
    }

    /// Whether Svelte-style UI pub/sub bytecode emission is enabled ([`Options::ui_pubsub`]).
    pub const fn ui_pubsub(&self) -> bool {
        self.options.ui_pubsub
    }

    /// The docstring of `body` (see [`docstring`]), or `None` at optimization level 2, which
    /// drops docstrings: the statement then lowers as a plain constant expression statement.
    pub fn docstring(&self, body: List<StmtId>) -> Option<(StmtId, ConstId)> {
        if self.options.optimize >= 2 {
            return None;
        }
        docstring(self.ast, body)
    }

    /// Whether the module is compiled in `single` (interactive) mode, where expression statements display their value.
    pub const fn interactive(&self) -> bool {
        self.interactive
    }

    /// Issues a `SyntaxWarning` at `span`, unless an error already stopped code generation
    /// or a quiet region is open.
    pub fn warn(&mut self, span: Span, message: &str) {
        if self.error.is_none() && self.quiet == 0 {
            let line = self.ast.line(span.lo);
            self.warnings
                .push(CompileWarning::new(message, line, span, false));
        }
    }

    /// Opens a region compiled without warnings; see [`Compiler::end_quiet`].
    pub const fn begin_quiet(&mut self) {
        self.quiet += 1;
    }

    /// Closes the innermost region [`Compiler::begin_quiet`] opened.
    pub const fn end_quiet(&mut self) {
        self.quiet -= 1;
    }

    /// Records a compile-time `SyntaxError` at `span`; the first one recorded is reported.
    pub fn fail(&mut self, span: Span, message: &str) {
        if self.error.is_none() {
            let line = self.ast.line(span.lo);
            self.error = Some(
                SyntaxError::new(SyntaxErrorKind::Syntax, message, line, span)
                    .without_source_text(),
            );
        }
    }

    /// Whether the caller is past the native-stack limit of this compile
    /// ([`frontend::stack::below`]).
    #[inline(always)]
    pub fn stack_exhausted(&self) -> bool {
        frontend::stack::below(self.stack_limit)
    }

    /// Records the `RecursionError` of code nested past the native-stack limit
    /// ([`frontend::stack::exhausted`]); the first error recorded is reported.
    pub fn overflow(&mut self) {
        if self.error.is_none() {
            self.error = Some(frontend::stack::compile_overflow());
        }
    }

    // ── positions, labels and regions ────────────────────────────────────────────

    /// Attributes the following instructions to `span`; returns the previous location.
    pub fn set_location(&mut self, span: Span) -> Location {
        let (start, end) = self.ast.lines().byte_positions_near(span, self.location_line);
        self.location_line = start.line;
        let location = Location {
            line: start.line,
            end_line: end.line,
            col: start.col,
            end_col: end.col,
        };
        self.emit().set_location(location)
    }

    /// Restores a location returned by [`Compiler::set_location`].
    pub fn restore_location(&mut self, location: Location) {
        self.emit().set_location(location);
    }

    /// A new forward label.
    pub fn label(&mut self) -> Label {
        self.emit().label()
    }

    /// A new loop header, the target of back edges; create it where the loop is entered.
    pub fn loop_label(&mut self) -> Label {
        self.emit().loop_label()
    }

    /// Binds `label` here.
    pub fn bind(&mut self, label: Label) {
        self.emit().bind(label);
    }

    /// Jumps to `target`.
    pub fn jump(&mut self, target: Label) {
        self.emit().jump(target);
    }

    /// Opens an exception region whose handler is `target`, receiving the exception in `exc`.
    pub fn push_handler(&mut self, target: Label, exc: Reg) -> Region {
        self.emit().push_handler(target, exc)
    }

    /// Closes the innermost exception region.
    pub fn pop_handler(&mut self, region: Region) {
        self.emit().pop_handler(region);
    }

    // ── blocks ───────────────────────────────────────────────────────────────────

    /// Enters a structured region.
    pub fn push_block(&mut self, kind: BlockKind) {
        let handlers = self.unit().emit.handler_depth();
        let try_depth = self.unit().try_depth;
        self.unit_mut().blocks.push(Block {
            kind,
            handlers,
            try_depth,
            except_star: false,
        });
    }

    /// Marks the innermost block as holding `except*` clauses.
    pub fn mark_except_star(&mut self) {
        if let Some(block) = self.unit_mut().blocks.last_mut() {
            block.except_star = true;
        }
    }

    /// Whether leaving the blocks from index `keep` up crosses `except*` clauses: CPython's
    /// `compiler_unwind_fblock_stack` then rejects the `break`, `continue` or `return`.
    pub fn leaves_except_star(&self, keep: usize) -> bool {
        self.unit()
            .blocks
            .get(keep..)
            .is_some_and(|blocks| blocks.iter().any(|block| block.except_star))
    }

    /// Leaves the innermost structured region.
    pub fn pop_block(&mut self) -> BlockKind {
        self.unit_mut().blocks.pop().expect("a block is open").kind
    }

    /// The open structured regions, innermost last.
    pub fn blocks(&self) -> &[Block] {
        &self.unit().blocks
    }

    /// Emits the cleanups of the blocks from index `keep` up, innermost first.
    ///
    /// A `break`, `continue` or `return` leaving them calls this. Each cleanup runs with the
    /// exception regions and blocks that were active outside its block.
    ///
    /// Stops as soon as control cannot continue (a cleanup ended in `RETURN`, `RAISE`, …):
    /// the caller then skips its own jump or return when [`Compiler::is_reachable`] is false.
    /// The block stack is restored to what it was on entry whatever a cleanup does to it.
    pub fn leave_blocks(&mut self, keep: usize) {
        let mut index = self.unit().blocks.len();
        while index > keep && self.is_reachable() {
            index -= 1;
            let Some(&block) = self.unit().blocks.get(index) else {
                continue;
            };
            if matches!(block.kind, BlockKind::Loop { .. }) {
                continue;
            }
            let suspended = self.emit().suspend_handlers(block.handlers);
            let inner = self.unit_mut().blocks.split_off(index);
            let try_depth = core::mem::replace(&mut self.unit_mut().try_depth, block.try_depth);
            exception::exit_block(self, block.kind);
            self.unit_mut().try_depth = try_depth;
            let blocks = &mut self.unit_mut().blocks;
            blocks.truncate(index);
            blocks.extend(inner);
            self.emit().resume_handlers(suspended);
        }
    }

    /// Whether control can reach the next instruction: false after an unconditional `JMP`,
    /// `RETURN`, `RETURN_NONE`, `RAISE`, `RERAISE` or `ASSERT_FAIL` until a label that is
    /// jumped to is bound.
    ///
    /// Instructions emitted while unreachable are dropped by the emitter; lowering never
    /// tests this to skip code (diagnostics in dead code must fire).
    pub fn is_reachable(&self) -> bool {
        self.unit().emit.is_reachable()
    }

    // ── inlined comprehensions ───────────────────────────────────────────────────

    /// Starts compiling inlined comprehension `scope` in the current unit.
    pub fn push_inlined(&mut self, scope: ScopeId) {
        self.unit_mut().inlined.push(scope);
    }

    /// Finishes the innermost inlined comprehension.
    pub fn pop_inlined(&mut self) {
        self.unit_mut()
            .inlined
            .pop()
            .expect("an inlined comprehension is open");
    }

    /// Saves `slot`, which may be unbound, in a new temporary.
    ///
    /// An inlined comprehension then reuses the slot. The copy is a raw `MOVE` and is never
    /// read as a Python value.
    pub fn save_slot(&mut self, slot: Reg) -> SavedSlot {
        let bound = self.unit().emit.is_bound(slot);
        let temp = self.regs().alloc();
        self.emit().ad(Op::MOVE, temp, slot);
        SavedSlot { slot, temp, bound }
    }

    /// Restores a slot saved by [`Compiler::save_slot`] and releases its temporary.
    pub fn restore_slot(&mut self, saved: SavedSlot) {
        self.reload_slot(&saved);
        self.regs().free(saved.temp);
    }

    /// Copies a saved value back into its slot without releasing the temporary: the
    /// exceptional path of an inlined comprehension, which then re-raises.
    pub fn reload_slot(&mut self, saved: &SavedSlot) {
        self.emit().ad(Op::MOVE, saved.slot, saved.temp);
        if !saved.bound {
            self.emit().unbind(saved.slot);
        }
    }

    /// Renames fixed slot `slot` in the code unit's slot names, e.g. `.format` → `format`
    /// for an `__annotate__` function's parameter.
    pub fn set_slot_name(&mut self, slot: Reg, name: &str) {
        let name = self.emit().name(name);
        self.unit_mut().slot_names[slot.index() as usize] = name;
    }

    // ── unit metadata hooks ──────────────────────────────────────────────────────

    /// The cell of variable `name` in the current unit.
    pub fn cell(&self, name: &str) -> Option<CellIdx> {
        self.unit().cell_named(name)
    }

    /// Records the docstring constant of the current function.
    pub fn set_docstring(&mut self, docstring: ConstIdx) {
        self.unit_mut().docstring = Some(docstring);
    }

    /// Records `self.<attr>` stores for the nearest enclosing class's `__static_attributes__`.
    ///
    /// Call it for every attribute store target except augmented assignment.
    pub fn note_attribute_store(&mut self, value: ExprId, attr: Name) {
        let ast = self.ast;
        if !matches!(ast[value], Expr::Name { id, .. } if &ast[id] == "self") {
            return;
        }
        // Like CPython, only enclosing units are searched: a store written directly in a class
        // body belongs to the class around it, not to that class.
        if let Some(attributes) = self
            .units
            .iter_mut()
            .rev()
            .skip(1)
            .find_map(|unit| unit.static_attributes.as_mut())
        {
            attributes.insert(ast[attr].into());
        }
    }

    /// The simple-name annotated assignments of the current module or class body, in the
    /// order that numbers them for `__conditional_annotations__`.
    pub fn annotated_statements(&self) -> &[StmtId] {
        &self.unit().annotations
    }

    /// The `__conditional_annotations__` index of annotated assignment `stmt` in the current
    /// module or class body.
    pub fn annotation_index(&self, stmt: StmtId) -> Option<u32> {
        let position = self.unit().annotations.iter().position(|&s| s == stmt)?;
        Some(u32::try_from(position).expect("annotation indices fit u32"))
    }

    /// The current class body's `__static_attributes__`, sorted.
    pub fn take_static_attributes(&mut self) -> Vec<Box<str>> {
        self.unit_mut()
            .static_attributes
            .take()
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    // ── units ────────────────────────────────────────────────────────────────────

    /// Compiles a function, keeping only tuple locals the emitter proves bound at every read.
    pub(crate) fn nested_function(
        &mut self,
        stmt: StmtId,
        stmts: List<StmtId>,
        mut body: impl FnMut(&mut Self),
    ) -> CodeUnit {
        let key = ScopeKey::Function(stmt);
        let id = self.symbols.scope_for(key).expect("a function has a scope");
        let private = self.unit().private.map(|name| &self.ast[name]);
        let scope = &self.symbols[id];
        let eligible = |name| {
            self.inlined_comprehensions(id).all(|comp| {
                self.symbols[comp].lookup(name).is_none_or(|symbol| {
                    !matches!(symbol.scope, SymbolScope::Local | SymbolScope::Cell | SymbolScope::Free)
                })
            })
        };
        let mut tuples = scan::virtual_tuples(self.ast, scope, private, stmts, self.stack_limit, eligible);
        let warnings = self.warnings.len();
        let location_line = self.location_line;
        let had_error = self.error.is_some();
        while !tuples.is_empty() {
            let mut unit = self.lower_unit(key, &tuples, &mut body);
            unit.emit.note_framesize(unit.regs.framesize());
            if unit.maybe_unbound_tuples.is_empty() && unit.emit.limit().is_none() {
                return self.close_unit(unit);
            }
            if unit.emit.limit().is_some() {
                tuples.clear();
            } else {
                tuples.retain(|&(slot, _)| {
                    !unit.maybe_unbound_tuples.contains(&(unit.slot_base + slot))
                });
            }
            self.warnings.truncate(warnings);
            self.location_line = location_line;
            if !had_error {
                self.error = None;
            }
        }
        self.nested_unit(key, body)
    }

    /// The scalar representation of a local used by the current scope.
    pub(crate) fn virtual_tuple(&self, name: Name) -> Option<VirtualTuple> {
        let unit = self.unit();
        if unit.virtual_tuples.is_empty() || !unit.inlined.is_empty() {
            return None;
        }
        let Access::Fast(slot) = self.resolve(name).access else {
            return None;
        };
        unit.virtual_tuples
            .binary_search_by_key(&slot.index(), |tuple| tuple.slot)
            .ok()
            .map(|index| unit.virtual_tuples[index])
    }

    /// Records that a virtual read may precede the local's first tuple assignment.
    pub(crate) fn check_virtual_read(&mut self, tuple: VirtualTuple) {
        if !self.emit().is_bound(Reg::new(tuple.first))
            && !self.unit().maybe_unbound_tuples.contains(&tuple.slot)
        {
            self.unit_mut().maybe_unbound_tuples.push(tuple.slot);
        }
    }

    /// Compiles the scope `key` opens into a nested code unit.
    ///
    /// Scope entry, then `body`, then `return None` if control can fall off the end.
    pub fn nested_unit(&mut self, key: ScopeKey, body: impl FnOnce(&mut Self)) -> CodeUnit {
        let unit = self.lower_unit(key, &[], body);
        self.close_unit(unit)
    }

    fn lower_unit(
        &mut self,
        key: ScopeKey,
        tuples: &[(u32, u32)],
        body: impl FnOnce(&mut Self),
    ) -> Unit {
        let unit = self.open_unit(key, tuples);
        self.units.push(unit);
        self.prologue();
        body(self);
        if self.is_reachable() {
            self.emit().implicit_return();
        }
        self.units.pop().expect("the unit opened above")
    }

    fn open_unit(&mut self, key: ScopeKey, tuples: &[(u32, u32)]) -> Unit {
        let ast = self.ast;
        let symbols = self.symbols;
        let id = symbols
            .scope_for(key)
            .unwrap_or_else(|| panic!("the symbol table has no scope for {key:?}"));
        let scope = &symbols[id];
        let kind = unit_kind(ast, key);
        let name = unit_name(ast, key);
        // A function's `__annotate__` is compiled beside the function, which names it
        // (`ste_function_name`): `Outer.method.__annotate__`.
        let function = match key {
            ScopeKey::Annotations(stmt)
                if matches!(
                    ast[stmt],
                    Stmt::FunctionDef { .. } | Stmt::AsyncFunctionDef { .. }
                ) =>
            {
                Some(&ast[defined_name(ast, stmt)])
            }
            _ => None,
        };
        let qualname = self.qualname(kind, &name, function);
        let private = match key {
            ScopeKey::Class(stmt) => Some(defined_name(ast, stmt)),
            ScopeKey::TypeParams(stmt) if matches!(ast[stmt], Stmt::ClassDef { .. }) => {
                Some(defined_name(ast, stmt))
            }
            _ => self.units.last().and_then(|unit| unit.private),
        };
        let flags = self.unit_flags(scope);
        // Slot 0 holds the generator object of resumable code; the locals mapping of a module
        // or class body follows it (slot 1 in a top-level-await module, else slot 0).
        let base = u32::from(flags.is_resumable()) + u32::from(!kind.is_function_like());
        let frame = self.frame_layout(key, id, kind, base);
        let mut nlocals = u32::try_from(frame.names.len()).expect("fixed slots fit u32");
        let virtual_tuples: Vec<_> = tuples
            .iter()
            .map(|&(slot, len)| {
                let first = nlocals;
                nlocals += len;
                VirtualTuple { slot: base + slot, first, len }
            })
            .collect();
        let params = u32::try_from(scope.varnames.len()).expect("parameters fit u32");
        let mut bound = SlotSet::empty(nlocals);
        bound.insert_range(0, base + params);
        let (stable, walrus) = self.slot_sets(id, private, base, &frame, nlocals);
        let mut emit = self.scratch.open(bound, stable, nlocals as usize);
        let mut slot_names = Vec::with_capacity(nlocals as usize);
        slot_names.extend(frame.names.iter().map(|name| emit.name(name)));
        for tuple in &virtual_tuples {
            let name = frame.names[tuple.slot as usize];
            for index in 0..tuple.len {
                slot_names.push(emit.name(&format!(".{name}{index}")));
            }
        }
        let mut cells: FastMap<Box<str>, CellIdx> = FastMap::default();
        let mut make_cells = Vec::new();
        for cell in frame.cells {
            let name = emit.name(cell.name);
            let index = emit.add_cell(CellDesc {
                name,
                source: cell.source,
                constant: false,
            });
            if let (Some(flags), CellSource::Slot(slot)) = (cell.make, cell.source) {
                make_cells.push((Reg::new(slot), flags));
            }
            cells.entry(cell.name.into()).or_insert(index);
        }
        let (argcount, posonly, kwonly) = arg_counts(ast, key, scope);
        Unit {
            scope: id,
            kind,
            emit,
            regs: Registers::new(nlocals),
            blocks: Vec::new(),
            try_depth: 0,
            inlined: Vec::new(),
            private,
            slot_base: base,
            hidden: frame.hidden,
            walrus,
            name: name.into(),
            qualname: qualname.into(),
            first_line: first_line(ast, key, scope),
            flags,
            argcount,
            posonly,
            kwonly,
            nlocals,
            slot_names,
            virtual_tuples,
            maybe_unbound_tuples: Vec::new(),
            cells,
            make_cells,
            static_attributes: (kind == UnitKind::Class).then(BTreeSet::new),
            docstring: None,
            annotations: unit_annotations(ast, key),
        }
    }

    /// The stable slots (no statement of the unit unbinds them) and slots a walrus assigns.
    fn slot_sets(
        &self,
        id: ScopeId,
        private: Option<Name>,
        base: u32,
        frame: &Frame<'_>,
        nlocals: u32,
    ) -> (SlotSet, SlotSet) {
        let ast = self.ast;
        let scope = &self.symbols[id];
        let local_slot = |name: Name| {
            let text = mangle(private.map(|private| &ast[private]), &ast[name]);
            let symbol = ast.lookup_name(&text).and_then(|name| scope.lookup(name))?;
            symbol.slot.map(|slot| base + slot)
        };
        let mut stable = SlotSet::full(nlocals);
        for slot in scope.unbinds.iter().filter_map(|&name| local_slot(name)) {
            stable.remove(slot);
        }
        let comprehension_slots = self
            .inlined_comprehensions(id)
            .flat_map(|comprehension| self.symbols[comprehension].symbols())
            .filter(|symbol| matches!(symbol.scope, SymbolScope::Local | SymbolScope::Cell))
            .filter_map(|symbol| scope.lookup(symbol.name).and_then(|own| own.slot));
        for slot in comprehension_slots {
            stable.remove(base + slot);
        }
        for slot in frame.hidden.values() {
            stable.remove(slot.index());
        }
        let mut walrus = SlotSet::empty(nlocals);
        for slot in scope.walrus_targets.iter().filter_map(|&name| local_slot(name)) {
            walrus.insert(slot);
        }
        (stable, walrus)
    }

    /// The inlined comprehensions compiled as part of the unit for scope `id`.
    fn inlined_comprehensions(&self, id: ScopeId) -> impl Iterator<Item = ScopeId> + '_ {
        self.inlined.get(&id).into_iter().flatten().copied()
    }

    /// Fixed slots and cells: symbol-table slots, hidden slots, then closure cells.
    fn frame_layout(&self, key: ScopeKey, id: ScopeId, kind: UnitKind, base: u32) -> Frame<'a> {
        let ast = self.ast;
        let scope = &self.symbols[id];
        let mut frame = Frame {
            names: vec![""; (base + scope.slot_count) as usize],
            hidden: FastMap::default(),
            cells: Vec::new(),
        };
        if !kind.is_function_like() {
            frame.names[base as usize - 1] = ".locals";
        }
        if base > u32::from(!kind.is_function_like()) {
            frame.names[0] = ".generator";
        }
        for symbol in scope.symbols() {
            let Some(slot) = symbol.slot else { continue };
            let slot = base + slot;
            frame.names[slot as usize] = &ast[symbol.name];
            if symbol.scope == SymbolScope::Cell
                || symbol.flags.contains(SymbolFlags::DEF_COMP_CELL)
            {
                let keep = if symbol.flags.contains(SymbolFlags::DEF_PARAM) {
                    MAKE_CELL_KEEP
                } else {
                    0
                };
                let make =
                    (kind.is_function_like() && symbol.scope == SymbolScope::Cell).then_some(keep);
                frame.cells.push(FrameCell {
                    name: &ast[symbol.name],
                    source: CellSource::Slot(slot),
                    make,
                });
            }
        }
        self.hidden_slots(id, &mut frame);
        if kind == UnitKind::Class {
            for (name, flag) in CLASS_CELLS {
                if scope.flags.contains(flag) {
                    let slot = u32::try_from(frame.names.len()).expect("fixed slots fit u32");
                    frame.cells.push(FrameCell {
                        name,
                        source: CellSource::Slot(slot),
                        make: Some(0),
                    });
                    frame.names.push(name);
                }
            }
        }
        let mut free: Vec<&'a str> = scope
            .symbols()
            .iter()
            .filter(|symbol| {
                symbol.scope == SymbolScope::Free
                    || symbol.flags.contains(SymbolFlags::DEF_FREE_CLASS)
            })
            .map(|symbol| &ast[symbol.name])
            .collect();
        // CPython orders `co_freevars` by name (`dictbytype` sorts its keys).
        free.sort_unstable();
        if self.closes_over_conditional_annotations(key) {
            free.push(CONDITIONAL_ANNOTATIONS);
        }
        for (closure, name) in (0..).zip(free) {
            let source = CellSource::Closure(closure);
            frame.cells.push(FrameCell {
                name,
                source,
                make: None,
            });
        }
        frame
    }

    /// Whether `key` is a class's `__annotate__` that reads the class's
    /// `__conditional_annotations__` cell. The symbol table has no such symbol; like CPython's
    /// compiler, the core appends the free variable after the sorted ones (CPython:
    /// `co_freevars == ('__classdict__', '__conditional_annotations__')`).
    fn closes_over_conditional_annotations(&self, key: ScopeKey) -> bool {
        let ScopeKey::Annotations(owner) = key else {
            return false;
        };
        !self.future_annotations
            && matches!(self.ast[owner], Stmt::ClassDef { .. })
            && self
                .symbols
                .scope_for(ScopeKey::Class(owner))
                .is_some_and(|class| {
                    self.symbols[class]
                        .flags
                        .contains(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS)
                })
    }

    /// Hidden slots for variables of inlined comprehensions that have no slot of their own in the unit's scope.
    fn hidden_slots(&self, id: ScopeId, frame: &mut Frame<'a>) {
        let ast = self.ast;
        let scope = &self.symbols[id];
        for comprehension in self.inlined_comprehensions(id) {
            for symbol in self.symbols[comprehension].symbols() {
                let local = matches!(symbol.scope, SymbolScope::Local | SymbolScope::Cell)
                    && !symbol.flags.contains(SymbolFlags::DEF_PARAM);
                // A comprehension variable that has a slot in the unit uses it. A captured one
                // (a cell) whose name is a free variable of the unit uses the closure cell:
                // CPython reuses the free variable's cell, so the comprehension rebinds it. An
                // uncaptured one with a free namesake still gets its own hidden fast slot.
                let own = scope.lookup(symbol.name);
                let has_home = own.is_some_and(|own| {
                    own.slot.is_some()
                        || (symbol.scope == SymbolScope::Cell
                            && (own.scope == SymbolScope::Free
                                || own.flags.contains(SymbolFlags::DEF_FREE_CLASS)))
                });
                if !local || has_home {
                    continue;
                }
                let name = &ast[symbol.name];
                if let Entry::Vacant(entry) = frame.hidden.entry(Box::from(name)) {
                    let slot =
                        Reg::new(u32::try_from(frame.names.len()).expect("fixed slots fit u32"));
                    if symbol.scope == SymbolScope::Cell {
                        let source = CellSource::Slot(slot.index());
                        frame.cells.push(FrameCell {
                            name,
                            source,
                            make: None,
                        });
                    }
                    frame.names.push(name);
                    entry.insert(slot);
                }
            }
        }
    }

    /// `co_flags`, as CPython's `compute_code_flags` derives them from the scope.
    fn unit_flags(&self, scope: &Scope) -> CodeFlags {
        let generator = scope.flags.contains(ScopeFlags::GENERATOR);
        let coroutine = scope.flags.contains(ScopeFlags::COROUTINE);
        let mut flags = CodeFlags::empty();
        if !matches!(scope.kind, ScopeKind::Module | ScopeKind::Class) {
            flags |= CodeFlags::OPTIMIZED | CodeFlags::NEWLOCALS;
            if scope.nested {
                flags |= CodeFlags::NESTED;
            }
            if generator {
                flags |= if coroutine {
                    CodeFlags::ASYNC_GENERATOR
                } else {
                    CodeFlags::GENERATOR
                };
            }
            for (scope_flag, code_flag) in [
                (ScopeFlags::VARARGS, CodeFlags::VARARGS),
                (ScopeFlags::VARKEYWORDS, CodeFlags::VARKEYWORDS),
                (ScopeFlags::METHOD, CodeFlags::METHOD),
            ] {
                if scope.flags.contains(scope_flag) {
                    flags |= code_flag;
                }
            }
            // Optimization level 2 drops docstrings (`Compiler::docstring`).
            if scope.flags.contains(ScopeFlags::HAS_DOCSTRING) && self.options.optimize < 2 {
                flags |= CodeFlags::HAS_DOCSTRING;
            }
        }
        // A module is a coroutine only under `PyCF_ALLOW_TOP_LEVEL_AWAIT` (CPython's
        // `compute_code_flags`); the symbol table rejects module-level `await` otherwise.
        if coroutine
            && !generator
            && (scope.kind != ScopeKind::Module || self.options.top_level_await)
        {
            flags |= CodeFlags::COROUTINE;
        }
        if self.future_annotations {
            flags |= CodeFlags::FUTURE_ANNOTATIONS;
        }
        flags
    }

    /// CPython's `compiler_set_qualname` for a unit about to be pushed; `function` is the
    /// name of the function whose annotations the unit computes.
    fn qualname(&self, kind: UnitKind, name: &str, function: Option<&str>) -> String {
        let depth = self.units.len();
        if depth <= 1 {
            return match function {
                Some(function) => format!("{function}.{name}"),
                None => name.to_owned(),
            };
        }
        let mut parent = &self.units[depth - 1];
        if parent.kind == UnitKind::Annotations {
            if depth == 2 {
                return name.to_owned();
            }
            parent = &self.units[depth - 2];
        }
        if matches!(
            kind,
            UnitKind::Function | UnitKind::AsyncFunction | UnitKind::Class
        ) {
            let ast = self.ast;
            let mangled = mangle(parent.private.map(|private| &ast[private]), name);
            let global = ast
                .lookup_name(&mangled)
                .and_then(|symbol| self.symbols[parent.scope].lookup(symbol))
                .is_some_and(|symbol| symbol.scope == SymbolScope::GlobalExplicit);
            if global {
                return name.to_owned();
            }
        }
        let base = if matches!(
            parent.kind,
            UnitKind::Function | UnitKind::AsyncFunction | UnitKind::Lambda
        ) {
            format!("{}.<locals>", parent.qualname)
        } else {
            parent.qualname.to_string()
        };
        match function {
            Some(function) => format!("{base}.{function}.{name}"),
            None => format!("{base}.{name}"),
        }
    }

    fn prologue(&mut self) {
        // A module's prologue (and the implicit return of an empty one) is at line 0, as
        // CPython places a module's `RESUME`: `co_lines()` starts with line 0 and the frame's
        // `call` event shows it.
        let location = if self.unit().kind == UnitKind::Module {
            Location::MODULE_PROLOGUE
        } else {
            Location::line(self.unit().first_line)
        };
        let resumable = self.unit().flags.is_resumable();
        let cells = mem::take(&mut self.unit_mut().make_cells);
        let emit = self.emit();
        emit.set_location(location);
        emit.ad(Op::ENTER, (), ());
        for (slot, flags) in cells {
            emit.ad(Op::MAKE_CELL, slot, Flags(flags));
        }
        if resumable {
            let sent = self.regs().alloc();
            self.emit().ad(Op::RESUME, sent, Flags(RESUME_START));
            self.regs().free(sent);
        }
    }

    fn close_unit(&mut self, mut unit: Unit) -> CodeUnit {
        assert!(unit.blocks.is_empty(), "structured blocks left open");
        assert!(unit.inlined.is_empty(), "inlined comprehensions left open");
        unit.emit.note_framesize(unit.regs.framesize());
        if let Some(limit) = unit.emit.limit()
            && self.error.is_none()
        {
            let message = limit.to_string();
            self.error = Some(
                SyntaxError::new(
                    SyntaxErrorKind::Syntax,
                    message,
                    unit.first_line,
                    Span::default(),
                )
                .without_source_text(),
            );
        }
        let meta = UnitMeta {
            name: unit.name,
            qualname: unit.qualname,
            filename: self.filename.clone(),
            first_line: unit.first_line,
            flags: unit.flags,
            argcount: unit.argcount,
            posonly: unit.posonly,
            kwonly: unit.kwonly,
            nlocals: unit.nlocals,
            framesize: unit.regs.framesize(),
            slot_names: unit.slot_names,
            virtual_tuples: unit.virtual_tuples,
            docstring: unit.docstring,
            js_length: 0,
            js_source: None,
        };
        self.scratch.finish(unit.emit, meta)
    }

    /// The module unit's body for each parse mode.
    fn module_body(&mut self) {
        let ast = self.ast;
        match ast.root() {
            Mod::Module { body } => {
                // CPython sets up annotations (`__annotate__` / `__conditional_annotations__`,
                // or `__annotations__` under `from __future__ import annotations`) before
                // `__doc__`; the order is visible in the module namespace.
                definition::annotations_prelude(self, ScopeKey::ModuleAnnotations, body);
                if let Some((stmt, doc)) = self.docstring(body) {
                    self.set_location(ast.span(stmt));
                    // CPython 3.13+ cleans docstrings at compile time (`_PyCompile_CleanDoc`).
                    let value = ExprDesc::Const(definition::doc_constant(self, doc));
                    let value = self.materialize_any_reg(value);
                    self.release(value);
                    let name = self.emit().name("__doc__");
                    self.emit().ad(Op::STORE_NAME, value.reg(), name);
                }
                stmt::unit_body(self, body, docstring(ast, body).is_some());
            }
            Mod::Interactive { body } => {
                // `single` mode: no docstring, but annotations are set up as in a module.
                self.interactive = true;
                definition::annotations_prelude(self, ScopeKey::ModuleAnnotations, body);
                stmt::body(self, body);
            }
            Mod::Expression { body } => {
                self.set_location(ast.span(body));
                let value = expr::expr(self, body);
                self.return_value(value);
            }
            Mod::FunctionType { returns, .. } => {
                self.fail(
                    ast.span(returns),
                    "function type signatures can only be parsed, not compiled",
                );
            }
        }
    }
}

/// The simple-name annotated assignments of a module or class unit (empty for others).
fn unit_annotations(ast: &Ast, key: ScopeKey) -> Vec<StmtId> {
    match key {
        ScopeKey::Module => match ast.root() {
            Mod::Module { body } | Mod::Interactive { body } => scan::annotations(ast, body),
            Mod::Expression { .. } | Mod::FunctionType { .. } => Vec::new(),
        },
        ScopeKey::Class(stmt) => match ast[stmt] {
            Stmt::ClassDef { body, .. } => scan::annotations(ast, body),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The docstring of a body: its first statement, when that is a string literal.
pub fn docstring(ast: &Ast, body: List<StmtId>) -> Option<(StmtId, ConstId)> {
    let &first = ast[body].first()?;
    let Stmt::Expr { value } = ast[first] else {
        return None;
    };
    let Expr::Constant { value, .. } = ast[value] else {
        return None;
    };
    matches!(ast.constant(value), Literal::Str(_)).then_some((first, value))
}

/// Whether the module starts with `from __future__ import annotations`.
fn future_annotations(ast: &Ast) -> bool {
    let (Mod::Module { body } | Mod::Interactive { body }) = ast.root() else {
        return false;
    };
    let skip = usize::from(docstring(ast, body).is_some());
    for &stmt in &ast[body][skip..] {
        let Stmt::ImportFrom {
            module: Some(module),
            names,
            ..
        } = ast[stmt]
        else {
            break;
        };
        if &ast[module] != "__future__" {
            break;
        }
        if ast[names]
            .iter()
            .any(|alias| &ast[alias.name] == "annotations")
        {
            return true;
        }
    }
    false
}

/// The name a `def`, `class` or `type` statement binds.
fn defined_name(ast: &Ast, stmt: StmtId) -> Name {
    match ast[stmt] {
        Stmt::FunctionDef { name, .. }
        | Stmt::AsyncFunctionDef { name, .. }
        | Stmt::ClassDef { name, .. } => name,
        Stmt::TypeAlias { name, .. } => match ast[name] {
            Expr::Name { id, .. } => id,
            other => panic!("a type alias is named by a Name, not {other:?}"),
        },
        other => panic!("{other:?} defines no name"),
    }
}

fn unit_kind(ast: &Ast, key: ScopeKey) -> UnitKind {
    match key {
        ScopeKey::Module => UnitKind::Module,
        ScopeKey::Function(stmt) if matches!(ast[stmt], Stmt::AsyncFunctionDef { .. }) => {
            UnitKind::AsyncFunction
        }
        ScopeKey::Function(_) => UnitKind::Function,
        ScopeKey::Class(_) => UnitKind::Class,
        ScopeKey::Lambda(_) => UnitKind::Lambda,
        ScopeKey::Comprehension(_) => UnitKind::Comprehension,
        ScopeKey::TypeParams(_)
        | ScopeKey::TypeAlias(_)
        | ScopeKey::ModuleAnnotations
        | ScopeKey::Annotations(_)
        | ScopeKey::TypeParamBound { .. }
        | ScopeKey::TypeParamDefault { .. } => UnitKind::Annotations,
    }
}

/// `co_name` of the unit for `key`.
fn unit_name(ast: &Ast, key: ScopeKey) -> String {
    match key {
        ScopeKey::Module => "<module>".to_owned(),
        ScopeKey::Function(stmt) | ScopeKey::Class(stmt) | ScopeKey::TypeAlias(stmt) => {
            ast[defined_name(ast, stmt)].to_owned()
        }
        ScopeKey::Lambda(_) => "<lambda>".to_owned(),
        ScopeKey::Comprehension(expr) => {
            let name = match ast[expr] {
                Expr::ListComp { .. } => "<listcomp>",
                Expr::SetComp { .. } => "<setcomp>",
                Expr::DictComp { .. } => "<dictcomp>",
                _ => "<genexpr>",
            };
            name.to_owned()
        }
        ScopeKey::TypeParams(stmt) => {
            format!("<generic parameters of {}>", &ast[defined_name(ast, stmt)])
        }
        ScopeKey::ModuleAnnotations | ScopeKey::Annotations(_) => "__annotate__".to_owned(),
        ScopeKey::TypeParamBound { owner, index } | ScopeKey::TypeParamDefault { owner, index } => {
            let params = match ast[owner] {
                Stmt::FunctionDef { type_params, .. }
                | Stmt::AsyncFunctionDef { type_params, .. }
                | Stmt::ClassDef { type_params, .. }
                | Stmt::TypeAlias { type_params, .. } => type_params,
                other => panic!("{other:?} has no type parameters"),
            };
            ast[ast[params][index as usize].name()].to_owned()
        }
    }
}

/// `co_firstlineno`: a decorated definition starts at its first decorator.
fn first_line(ast: &Ast, key: ScopeKey, scope: &Scope) -> u32 {
    match key {
        ScopeKey::Module => 1,
        // A generic definition's hidden type-parameter unit starts where the definition does.
        ScopeKey::Function(stmt) | ScopeKey::Class(stmt) | ScopeKey::TypeParams(stmt) => {
            let decorators = match ast[stmt] {
                Stmt::FunctionDef { decorator_list, .. }
                | Stmt::AsyncFunctionDef { decorator_list, .. }
                | Stmt::ClassDef { decorator_list, .. } => decorator_list,
                _ => List::EMPTY,
            };
            let start = ast[decorators]
                .first()
                .map_or_else(|| ast.span(stmt).lo, |&decorator| ast.span(decorator).lo);
            ast.line(start)
        }
        ScopeKey::Lambda(expr) | ScopeKey::Comprehension(expr) => ast.line(ast.span(expr).lo),
        _ => scope.lineno,
    }
}

/// `(co_argcount, co_posonlyargcount, co_kwonlyargcount)`.
fn arg_counts(ast: &Ast, key: ScopeKey, scope: &Scope) -> (u32, u32, u32) {
    let arguments = match key {
        ScopeKey::Function(stmt) => match ast[stmt] {
            Stmt::FunctionDef { args, .. } | Stmt::AsyncFunctionDef { args, .. } => Some(args),
            _ => None,
        },
        ScopeKey::Lambda(expr) => match ast[expr] {
            Expr::Lambda { args, .. } => Some(args),
            _ => None,
        },
        _ => None,
    };
    let count = |n: usize| u32::try_from(n).expect("parameter counts fit u32");
    match arguments {
        Some(args) => {
            let args = ast[args];
            let posonly = count(args.posonlyargs.len());
            (
                posonly + count(args.args.len()),
                posonly,
                count(args.kwonlyargs.len()),
            )
        }
        // `__annotate__` and the lazily evaluated type-parameter and alias units take
        // `(format, /)` (CPython: `f.__annotate__(format=1)` is a `TypeError`).
        None if matches!(
            key,
            ScopeKey::ModuleAnnotations
                | ScopeKey::Annotations(_)
                | ScopeKey::TypeAlias(_)
                | ScopeKey::TypeParamBound { .. }
                | ScopeKey::TypeParamDefault { .. }
        ) =>
        {
            let params = count(scope.varnames.len());
            (params, params, 0)
        }
        None => (count(scope.varnames.len()), 0, 0),
    }
}

#[cfg(test)]
mod tests {
    //! The call sites the core API was shaped by, lowered by hand: each test lowers one
    //! construct the way the lowering modules do and checks the emitted code.

    use abi::{BranchSense, Ins, Op};
    use frontend::ast::{Ast, Expr, ExprId, List, Mod, Mode, Name, PyStr, Stmt, StmtId};
    use frontend::parse::parse;
    use frontend::scope::{ScopeFlags, ScopeKey, SymbolTable};
    use frontend::symtable::build;

    use super::{BlockKind, Compiler, Options, compile, compile_with_options};
    use crate::code::{
        CallSite, CellDesc, CellSource, CodeFlags, CodeUnit, ConstIdx, Constant, ExceptionEntry,
        Int, Intrinsic, IterSite,
    };
    use crate::desc::ExprDesc;
    use crate::names::Access;
    use crate::operand::{Flags, Reg};

    fn front(src: &str) -> (Ast, SymbolTable) {
        front_in(src, Mode::Module)
    }

    fn front_in(src: &str, mode: Mode) -> (Ast, SymbolTable) {
        let mut ast = parse(src, mode).expect("source parses");
        let symbols = build(&mut ast).expect("symbol table builds");
        (ast, symbols)
    }

    fn optimized(src: &str, optimize: u8) -> CodeUnit {
        let (ast, symbols) = front(src);
        let options = Options {
            optimize,
            ..Options::default()
        };
        compile_with_options(&ast, &symbols, "m.py", options).expect("compiles")
    }

    fn statements(ast: &Ast) -> List<StmtId> {
        let Mod::Module { body } = ast.root() else {
            panic!("exec mode")
        };
        body
    }

    fn name_of(ast: &Ast, expr: ExprId) -> Name {
        let Expr::Name { id, .. } = ast[expr] else {
            panic!("{:?} is not a name", ast[expr])
        };
        id
    }

    fn def_body(ast: &Ast, def: StmtId) -> List<StmtId> {
        let Stmt::FunctionDef { body, .. } = ast[def] else {
            panic!("{:?} is not a def", ast[def])
        };
        body
    }

    /// Compiles the first statement of `src`, a `def`, lowering its body with `lower`.
    fn function(src: &str, lower: impl FnOnce(&mut Compiler<'_>, List<StmtId>)) -> CodeUnit {
        let (ast, symbols) = front(src);
        let def = ast[statements(&ast)][0];
        let mut cx = Compiler::new(&ast, &symbols, "t.py", Options::default());
        let mut code = None;
        cx.nested_unit(ScopeKey::Module, |cx| {
            code =
                Some(cx.nested_unit(ScopeKey::Function(def), |cx| lower(cx, def_body(&ast, def))));
        });
        assert_eq!(cx.error, None);
        code.expect("the def was compiled")
    }

    /// The opcodes of `code` in order, skipping X words.
    fn ops(code: &CodeUnit) -> Vec<Op> {
        let mut ops = Vec::new();
        let mut pc = 0;
        while pc < code.code.len() {
            let op = code.code[pc].op().expect("an opcode");
            assert_ne!(op, Op::WIDE, "no operand here needs WIDE");
            ops.push(op);
            pc += op.words();
        }
        ops
    }

    #[test]
    fn assignment_of_an_attribute_plus_a_keyword_call() {
        let code = function(
            "def f(a, c):\n    x = a.b + f(c, d=1)\n    return x\n",
            |cx, body| {
                let ast = cx.ast;
                let Stmt::Assign { targets, value } = ast[ast[body][0]] else {
                    panic!("assignment")
                };
                let Expr::BinOp { left, op, right } = ast[value] else {
                    panic!("binary operation")
                };
                let Expr::Attribute {
                    value: object,
                    attr,
                    ..
                } = ast[left]
                else {
                    panic!("attribute")
                };
                let left = cx.load_name(name_of(ast, object));
                let left = cx.load_attr(left, attr);
                let left = cx.pin(left);
                let Expr::Call {
                    func,
                    args,
                    keywords,
                } = ast[right]
                else {
                    panic!("call")
                };
                let mut call = cx.open_call();
                let callee = cx.load_name(name_of(ast, func));
                cx.materialize_reg(callee, call.callee());
                let slot = cx.call_arg(&mut call);
                let argument = cx.load_name(name_of(ast, ast[args][0]));
                cx.materialize_reg(argument, slot);
                let keyword = ast[keywords][0];
                let slot = cx.call_arg(&mut call);
                let Expr::Constant { value: one, .. } = ast[keyword.value] else {
                    panic!("literal")
                };
                let one = cx.literal(one);
                cx.materialize_reg(one, slot);
                let right = cx.finish_call(call, &[keyword.arg.expect("a named keyword")]);
                let sum = cx.binary(op, left, right);
                cx.store_name(name_of(ast, ast[targets][0]), sum);
                let Stmt::Return {
                    value: Some(result),
                } = ast[ast[body][1]]
                else {
                    panic!("return")
                };
                let result = cx.load_name(name_of(ast, result));
                cx.return_value(result);
            },
        );
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::LOAD_ATTR, 3, 0, 0),
                Ins::ad(Op::LOAD_GLOBAL, 6, 0),
                Ins::ad(Op::MOVE, 8, 1),
                Ins::aj(Op::LOAD_SMALLINT, 9, 1),
                Ins::abc(Op::CALL_KW, 4, 8, 2),
                Ins::x(0),
                Ins::abc(Op::ADDVV, 2, 3, 4),
                Ins::ad(Op::RETURN, 2, 0),
            ]
        );
        assert_eq!(code.framesize, 10);
        assert_eq!(code.nlocals, 3);
        assert_eq!(code.name(code.sites.attr[0]), "b");
        assert_eq!(code.name(code.sites.global[0]), "f");
        let Constant::KwNames(names) = &code.consts[0] else {
            panic!("keyword names first")
        };
        assert_eq!(
            names
                .iter()
                .map(|&name| code.name(name))
                .collect::<Vec<_>>(),
            ["d"]
        );
        assert_eq!(
            code.sites.call,
            [CallSite {
                kwnames: Some(ConstIdx::new(0))
            }]
        );
        assert_eq!(
            (code.argcount, code.flags),
            (2, CodeFlags::OPTIMIZED | CodeFlags::NEWLOCALS)
        );
    }

    #[test]
    fn a_walrus_on_the_right_snapshots_the_left_local() {
        fn lower(cx: &mut Compiler<'_>, body: List<StmtId>) {
            let ast = cx.ast;
            let Stmt::Return { value: Some(sum) } = ast[ast[body][0]] else {
                panic!("return")
            };
            let Expr::BinOp { left, op, right } = ast[sum] else {
                panic!("binary operation")
            };
            let left = cx.load_name(name_of(ast, left));
            let left = cx.pin(left);
            let right = match ast[right] {
                Expr::NamedExpr { target, value } => {
                    let Expr::Constant { value, .. } = ast[value] else {
                        panic!("literal")
                    };
                    let value = cx.literal(value);
                    cx.store_name(name_of(ast, target), value);
                    cx.load_name(name_of(ast, target))
                }
                Expr::Constant { value, .. } => cx.literal(value),
                other => panic!("unexpected {other:?}"),
            };
            let sum = cx.binary(op, left, right);
            cx.return_value(sum);
        }
        let code = function("def f(x):\n    return x + (x := 2)\n", lower);
        assert_eq!(
            ops(&code),
            [
                Op::ENTER,
                Op::MOVE,
                Op::LOAD_SMALLINT,
                Op::ADDVV,
                Op::RETURN
            ]
        );
        assert_eq!(code.code[1], Ins::ad(Op::MOVE, 1, 0));
        assert_eq!(code.code[3], Ins::abc(Op::ADDVV, 1, 1, 0));
        let code = function("def f(x):\n    return x + 1\n", lower);
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::ADDVK, 1, 0, 0),
                Ins::ad(Op::RETURN, 1, 0)
            ]
        );
        assert_eq!(code.consts, [Constant::Int(Int::Small(1))]);
    }

    #[test]
    fn or_carries_its_operand_through_a_join() {
        let code = function("def f(a, b):\n    return a or b\n", |cx, body| {
            let ast = cx.ast;
            let Stmt::Return {
                value: Some(either),
            } = ast[ast[body][0]]
            else {
                panic!("return")
            };
            let Expr::BoolOp { values, .. } = ast[either] else {
                panic!("bool op")
            };
            let join = cx.begin_join();
            let first = cx.load_name(name_of(ast, ast[values][0]));
            cx.join_if(&join, first, BranchSense::IfTrue);
            let last = cx.load_name(name_of(ast, ast[values][1]));
            let either = cx.end_join(join, last);
            cx.return_value(either);
        });
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::MOVE, 2, 0),
                Ins::aj(Op::BR_TRUE, 2, 1),
                Ins::ad(Op::MOVE, 2, 1),
                Ins::ad(Op::RETURN, 2, 0),
            ]
        );
    }

    #[test]
    fn leaving_blocks_stops_once_control_cannot_continue() {
        let code = function("def f():\n    pass\n", |cx, _| {
            let top = cx.loop_label();
            let exit = cx.label();
            cx.bind(top);
            cx.push_block(BlockKind::Loop {
                continue_to: top,
                break_to: exit,
            });
            cx.push_block(BlockKind::Finally { body: List::EMPTY });
            cx.emit().ad(Op::RETURN_NONE, (), ());
            assert!(!cx.is_reachable());
            cx.leave_blocks(0);
            assert_eq!(cx.blocks().len(), 2, "the block stack is unchanged");
            cx.pop_block();
            cx.pop_block();
            cx.bind(exit);
        });
        assert_eq!(
            ops(&code),
            [Op::ENTER, Op::RETURN_NONE],
            "no cleanup was emitted after the return"
        );
        assert!(
            code.loops.is_empty(),
            "a header no backward jump reaches is not a loop"
        );
    }

    #[test]
    fn dead_code_is_lowered_for_diagnostics_but_not_emitted() {
        let src = "def f(a):\n    while True:\n        return\n    for x in a:\n        pass\n    try:\n        g()\n    except E:\n        pass\n    def h(): return 1\n    break\n";
        let (ast, symbols) = front(src);
        let def = ast[statements(&ast)][0];
        let body = def_body(&ast, def);
        let mut cx = Compiler::new(&ast, &symbols, "t.py", Options::default());
        let mut code = None;
        cx.nested_unit(ScopeKey::Module, |cx| {
            code = Some(cx.nested_unit(ScopeKey::Function(def), |cx| {
                let stmts = &ast[body];
                // while True: return
                let top = cx.loop_label();
                let exit = cx.label();
                cx.bind(top);
                cx.push_block(BlockKind::Loop {
                    continue_to: top,
                    break_to: exit,
                });
                cx.return_value(ExprDesc::None);
                cx.pop_block();
                cx.jump(top);
                cx.bind(exit);
                assert!(
                    !cx.is_reachable(),
                    "nothing reaches the code after `while True: return`"
                );
                // for x in a: pass
                let Stmt::For { target, iter, .. } = ast[stmts[1]] else {
                    panic!("for")
                };
                let iterable = cx.load_name(name_of(&ast, iter));
                let iterator = cx.get_iter(iterable, IterSite::For);
                let Access::Fast(slot) = cx.resolve(name_of(&ast, target)).access else {
                    panic!("fast")
                };
                let l = cx.begin_for(iterator, slot);
                cx.end_for(l);
                cx.regs().free(iterator.reg);
                // try: g() except E: pass
                let Stmt::Try {
                    body: protected, ..
                } = ast[stmts[2]]
                else {
                    panic!("try")
                };
                let Stmt::Expr { value } = ast[ast[protected][0]] else {
                    panic!("call")
                };
                let Expr::Call { func, .. } = ast[value] else {
                    panic!("call")
                };
                let exc = cx.regs().alloc();
                let handler = cx.label();
                let done = cx.label();
                let region = cx.push_handler(handler, exc);
                let call = cx.open_call();
                let callee = cx.load_name(name_of(&ast, func));
                cx.materialize_reg(callee, call.callee());
                let result = cx.finish_call(call, &[]);
                cx.discard(result);
                cx.pop_handler(region);
                cx.jump(done);
                cx.bind(handler);
                cx.emit().ad(Op::RERAISE, exc, Flags(0));
                cx.bind(done);
                cx.regs().free(exc);
                // def h(): return 1
                let h = stmts[3];
                let function = cx.begin_function();
                let child = cx.nested_unit(ScopeKey::Function(h), |cx| {
                    let one = cx.int(Int::Small(1));
                    cx.return_value(one);
                });
                assert_eq!(child.code.len(), 3, "the dead definition is still compiled");
                let value = cx.finish_function(function, child);
                let Stmt::FunctionDef { name, .. } = ast[h] else {
                    panic!("def")
                };
                cx.store_name(name, value);
                // break
                cx.fail(ast.span(stmts[4]), "'break' outside loop");
            }));
        });
        let error = cx.error.expect("the dead `break` is still reported");
        assert_eq!((&*error.message, error.line), ("'break' outside loop", 11));
        let code = code.expect("compiled");
        assert_eq!(
            code.code,
            [Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)]
        );
        assert!(code.loops.is_empty() && code.exceptions.is_empty() && code.children.is_empty());
    }

    #[test]
    fn a_captured_comprehension_variable_reuses_the_free_cell() {
        // Oracle: outer()() returns (1, [1, 1]): the comprehension rebinds outer's cell `x`.
        let src = "def outer():\n    x = 0\n    def inner():\n        r = [lambda: x for x in range(2)]\n        return x, [q() for q in r]\n    return inner\n";
        let (ast, symbols) = front(src);
        let module = compile(&ast, &symbols, "m.py").expect("compiles");
        let outer = &module.children[0];
        let inner = outer
            .children
            .iter()
            .find(|child| &*child.name == "inner")
            .expect("inner");
        let x_cells: Vec<_> = inner
            .cells
            .iter()
            .filter(|cell| inner.name(cell.name) == "x")
            .collect();
        assert_eq!(x_cells.len(), 1, "one cell named x: {:?}", inner.cells);
        assert!(matches!(x_cells[0].source, CellSource::Closure(_)));
        assert!(
            !inner.slot_names.iter().any(|&name| inner.name(name) == "x"),
            "no hidden slot for x"
        );
    }

    /// The child of `code` named `name`.
    fn child<'c>(code: &'c CodeUnit, name: &str) -> &'c CodeUnit {
        code.children
            .iter()
            .find(|child| &*child.name == name)
            .unwrap_or_else(|| panic!("no child {name}"))
    }

    #[test]
    fn free_variables_are_ordered_by_name() {
        // Oracle: the inner function's co_freevars == ('Z', 'a', 'b').
        let (ast, symbols) =
            front("def o():\n    b = a = Z = 1\n    def f(): return b, a, Z\n    return f\n");
        let module = compile(&ast, &symbols, "m.py").expect("compiles");
        let f = child(child(&module, "o"), "f");
        assert_eq!(f.free_vars().collect::<Vec<_>>(), ["Z", "a", "b"]);
    }

    #[test]
    fn a_class_annotate_closes_over_its_conditional_annotations() {
        // Oracle: C.__annotate__.__code__.co_freevars == ('__classdict__', '__conditional_annotations__'),
        // and with `aa`, `zz` free in the class ('__classdict__', 'aa', 'zz', '__conditional_annotations__').
        let (ast, symbols) = front("class C:\n    x: int\n    if x: y: int\n");
        let module = compile(&ast, &symbols, "m.py").expect("compiles");
        let annotate = child(child(&module, "C"), "__annotate__");
        assert_eq!(
            annotate.free_vars().collect::<Vec<_>>(),
            ["__classdict__", "__conditional_annotations__"]
        );

        let src = "def g():\n    zz = aa = 1\n    class C:\n        x: zz\n        if x: y: aa\n    return C\n";
        let (ast, symbols) = front(src);
        let module = compile(&ast, &symbols, "m.py").expect("compiles");
        let annotate = child(child(child(&module, "g"), "C"), "__annotate__");
        let free: Vec<_> = annotate.free_vars().collect();
        assert_eq!(
            free,
            ["__classdict__", "aa", "zz", "__conditional_annotations__"]
        );

        // Oracle: under `from __future__ import annotations` the class has no __annotate__.
        let (ast, symbols) =
            front("from __future__ import annotations\nclass C:\n    x: int\n    if x: y: int\n");
        let module = compile(&ast, &symbols, "m.py").expect("compiles");
        assert!(
            child(&module, "C")
                .children
                .iter()
                .all(|child| &*child.name != "__annotate__")
        );
    }

    #[test]
    fn annotate_takes_format_positionally() {
        let (ast, symbols) = front("def f(a: int) -> int: pass\n");
        let module = compile(&ast, &symbols, "m.py").expect("compiles");
        let annotate = module
            .children
            .iter()
            .find(|child| &*child.name == "__annotate__")
            .expect("__annotate__");
        assert_eq!((annotate.argcount, annotate.posonly), (1, 1));
    }

    /// The names `code` stores with `STORE_NAME`, in code order.
    fn stored_names(code: &CodeUnit) -> Vec<&str> {
        let mut names = Vec::new();
        let mut pc = 0;
        while pc < code.code.len() {
            let ins = code.code[pc];
            let op = ins.op().expect("an opcode");
            if op == Op::STORE_NAME {
                names.push(&*code.names[ins.d()]);
            }
            pc += op.words();
        }
        names
    }

    #[test]
    fn debug_is_a_constant_of_the_optimization_level() {
        // Oracle: `z = __debug__` stores True at optimize 0 and False at 1 and 2, with no name
        // lookup; `if __debug__:` at optimize 1 keeps only the else branch.
        for (optimize, value) in [(0, 1), (1, 0), (2, 0)] {
            let code = optimized("z = __debug__\n", optimize);
            assert!(!code.names.iter().any(|name| &**name == "__debug__"));
            assert_eq!(
                (code.code[1].op(), code.code[1].d()),
                (Some(Op::LOAD_BOOL), value)
            );
        }
        let code = optimized("if __debug__:\n    a = 1\nelse:\n    b = 2\n", 1);
        assert_eq!(stored_names(&code), ["b"]);
    }

    #[test]
    fn optimization_level_two_drops_docstrings() {
        // Oracle (optimize=2): no module `__doc__` store; `f.__doc__` and `C.__doc__` are None
        // and `f.__code__.co_flags` lacks CO_HAS_DOCSTRING. At optimize 1 they are kept.
        let src = "\"\"\"mod\"\"\"\ndef f():\n    \"fdoc\"\nclass C:\n    \"cdoc\"\n";
        let code = optimized(src, 2);
        assert!(
            !stored_names(&code).contains(&"__doc__"),
            "{:?}",
            stored_names(&code)
        );
        let f = child(&code, "f");
        assert_eq!(f.docstring, None);
        assert!(!f.flags.contains(CodeFlags::HAS_DOCSTRING));
        assert!(!stored_names(child(&code, "C")).contains(&"__doc__"));

        let code = optimized(src, 1);
        assert!(stored_names(&code).contains(&"__doc__"));
        let f = child(&code, "f");
        assert!(f.docstring.is_some() && f.flags.contains(CodeFlags::HAS_DOCSTRING));
        assert!(stored_names(child(&code, "C")).contains(&"__doc__"));
    }

    #[test]
    fn the_three_modes_compile_their_module_shapes() {
        // `eval`: the expression's value is returned.
        let (ast, symbols) = front_in("a + 1", Mode::Expression);
        let code = compile(&ast, &symbols, "<string>").expect("compiles");
        assert_eq!(ops(&code).last(), Some(&Op::RETURN));
        // `single`: an expression statement is displayed through `PrintExpr`, a leading
        // string is not a docstring, and annotations are set up as in a module (oracle:
        // `x: int = 1` in single mode leaves `__annotate__` in the namespace).
        let (ast, symbols) = front_in("\"doc\"\n", Mode::Interactive);
        let code = compile(&ast, &symbols, "<stdin>").expect("compiles");
        assert!(
            code.consts
                .contains(&Constant::Intrinsic(Intrinsic::PrintExpr))
        );
        assert!(!stored_names(&code).contains(&"__doc__"));
        let (ast, symbols) = front_in("x: int = 1\n", Mode::Interactive);
        let code = compile(&ast, &symbols, "<stdin>").expect("compiles");
        assert!(
            stored_names(&code).contains(&"__annotate__"),
            "{:?}",
            stored_names(&code)
        );
    }

    #[test]
    fn top_level_await_makes_the_module_a_coroutine() {
        // Oracle: compile("await x", "m", "exec", flags=PyCF_ALLOW_TOP_LEVEL_AWAIT) has
        // CO_COROUTINE; the module's slot 0 is the coroutine and slot 1 its locals mapping.
        // The module scope is marked as the symbol table marks a module that awaits when
        // top-level await is allowed.
        let (ast, mut symbols) = front("x = 1\n");
        let module = symbols.scope_for(ScopeKey::Module).expect("module scope");
        symbols.scopes[module.0 as usize].flags |= ScopeFlags::COROUTINE;
        let options = Options {
            top_level_await: true,
            ..Options::default()
        };
        let code = compile_with_options(&ast, &symbols, "m.py", options).expect("compiles");
        assert!(code.flags.contains(CodeFlags::COROUTINE));
        assert_eq!(code.param_base(), 2);
        assert_eq!(
            [code.name(code.slot_names[0]), code.name(code.slot_names[1])],
            [".generator", ".locals"]
        );
        assert!(ops(&code).contains(&Op::RESUME));
    }

    #[test]
    fn module_annotations_are_set_up_before_the_docstring() {
        // Oracle: exec of '"""doc"""\nx: int = 1\n' leaves the namespace keys
        // ['__annotate__', '__conditional_annotations__', '__doc__', 'x'], and with
        // `from __future__ import annotations` after the docstring
        // ['__conditional_annotations__', '__annotations__', '__doc__', 'annotations', 'x'].
        for src in [
            "\"\"\"doc\"\"\"\nx: int = 1\n",
            "\"\"\"doc\"\"\"\nfrom __future__ import annotations\nx: int = 1\n",
        ] {
            let (ast, symbols) = front(src);
            let code = compile(&ast, &symbols, "m.py").expect("compiles");
            let names = stored_names(&code);
            let doc = names
                .iter()
                .position(|&name| name == "__doc__")
                .expect("__doc__ stored");
            let annotations = names
                .iter()
                .position(|&name| matches!(name, "__annotate__" | "__annotations__"))
                .expect("annotations set up");
            assert!(annotations < doc, "{names:?}");
            assert!(
                names[..doc].contains(&"__conditional_annotations__"),
                "{names:?}"
            );
        }
    }

    #[test]
    fn the_module_docstring_is_cleaned() {
        // Oracle: a module whose source is the docstring """mod / "   doc" / "\t  more" / ""
        // gets __doc__ == 'mod\ndoc\n       more\n' (tab expanded to 8 columns, margin 3).
        let (ast, symbols) = front("\"\"\"mod\n   doc\n\t  more\n\"\"\"\n");
        let code = compile(&ast, &symbols, "m.py").expect("compiles");
        let cleaned = Constant::str(PyStr::new("mod\ndoc\n       more\n"));
        let raw = Constant::str(PyStr::new("mod\n   doc\n\t  more\n"));
        assert!(code.consts.contains(&cleaned), "{:?}", code.consts);
        assert!(!code.consts.contains(&raw));
        assert_eq!(ops(&code)[..3], [Op::ENTER, Op::LOAD_CONST, Op::STORE_NAME]);
    }

    #[test]
    fn a_for_loop_iterates_into_its_target_slot() {
        let code = function(
            "def f(xs):\n    for i in xs:\n        pass\n",
            |cx, body| {
                let ast = cx.ast;
                let Stmt::For { target, iter, .. } = ast[ast[body][0]] else {
                    panic!("for")
                };
                let iterable = cx.load_name(name_of(ast, iter));
                let iterator = cx.get_iter(iterable, IterSite::For);
                let Expr::Name { id, .. } = ast[target] else {
                    panic!("a name target")
                };
                let Access::Fast(slot) = cx.resolve(id).access else {
                    panic!("a fast local")
                };
                let l = cx.begin_for(iterator, slot);
                assert!(
                    cx.emit().is_bound(Reg::new(1)),
                    "each item arrives in `i` before the body"
                );
                cx.end_for(l);
                assert!(
                    !cx.emit().is_bound(Reg::new(1)),
                    "after zero iterations `i` is unbound"
                );
                cx.regs().free(iterator.reg);
            },
        );
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::GET_ITER, 2, 0),
                Ins::x(0),
                // The entry `JMP` to the bottom ITER_NEXT is a jump to the next instruction
                // when the body is empty, so the emitter drops it.
                Ins::abc(Op::ITER_NEXT, 1, 2, 0),
                Ins::x_jump(-2),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ]
        );
        assert_eq!(code.loops, [3]);
        assert_eq!(code.sites.iter, [IterSite::For]);
    }

    #[test]
    fn a_closure_captures_its_parameter_cell() {
        let (ast, symbols) =
            front("def outer(y):\n    def inner():\n        return y\n    return inner\n");
        let mut cx = Compiler::new(&ast, &symbols, "t.py", Options::default());
        let module = cx.nested_unit(ScopeKey::Module, |cx| {
            let outer = ast[statements(&ast)][0];
            let function = cx.begin_function();
            let code = cx.nested_unit(ScopeKey::Function(outer), |cx| {
                let body = def_body(&ast, outer);
                let inner = ast[body][0];
                let function = cx.begin_function();
                let code = cx.nested_unit(ScopeKey::Function(inner), |cx| {
                    let Stmt::Return { value: Some(y) } = ast[ast[def_body(&ast, inner)][0]] else {
                        panic!("return")
                    };
                    let y = cx.load_name(name_of(&ast, y));
                    cx.return_value(y);
                });
                let value = cx.finish_function(function, code);
                let Stmt::FunctionDef { name, .. } = ast[inner] else {
                    panic!("def")
                };
                cx.store_name(name, value);
                let Stmt::Return {
                    value: Some(result),
                } = ast[ast[body][1]]
                else {
                    panic!("return")
                };
                let result = cx.load_name(name_of(&ast, result));
                cx.return_value(result);
            });
            let value = cx.finish_function(function, code);
            let Stmt::FunctionDef { name, .. } = ast[outer] else {
                panic!("def")
            };
            cx.store_name(name, value);
        });
        assert_eq!(cx.error, None);
        assert_eq!(
            ops(&module),
            [
                Op::ENTER,
                Op::MAKE_FUNCTION,
                Op::STORE_NAME,
                Op::RETURN_NONE
            ]
        );
        let outer = &module.children[0];
        assert_eq!(&*outer.qualname, "outer");
        assert_eq!(
            outer.cells,
            [CellDesc {
                name: outer.slot_names[0],
                source: CellSource::Slot(0),
                constant: false,
            }]
        );
        assert_eq!(
            outer.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::MAKE_CELL, 0, 1),
                Ins::ad(Op::CELL_REF, 2, 0),
                Ins::abc(Op::MAKE_FUNCTION, 1, 0, 1),
                Ins::ad(Op::RETURN, 1, 0),
            ]
        );
        let Constant::Function(spec) = &outer.consts[1] else {
            panic!("function spec")
        };
        assert_eq!(
            (spec.base, spec.cells, spec.inputs.is_empty()),
            (2, 1, true)
        );
        let inner = &outer.children[0];
        assert_eq!(&*inner.qualname, "outer.<locals>.inner");
        assert!(inner.flags.contains(CodeFlags::NESTED));
        assert_eq!(inner.free_vars().collect::<Vec<_>>(), ["y"]);
        assert_eq!(
            inner.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_CELL, 0, 0),
                Ins::ad(Op::RETURN, 0, 0)
            ]
        );
    }

    #[test]
    fn try_except_routes_through_one_region() {
        let code = function(
            "def f():\n    try:\n        g()\n    except E as e:\n        pass\n",
            |cx, body| {
                let ast = cx.ast;
                let Stmt::Try {
                    body: protected,
                    handlers,
                    ..
                } = ast[ast[body][0]]
                else {
                    panic!("try")
                };
                let handler = cx.label();
                let done = cx.label();
                let exc = cx.regs().alloc();
                let region = cx.push_handler(handler, exc);
                let Stmt::Expr { value } = ast[ast[protected][0]] else {
                    panic!("expression statement")
                };
                let Expr::Call { func, .. } = ast[value] else {
                    panic!("call")
                };
                let call = cx.open_call();
                let callee = cx.load_name(name_of(ast, func));
                cx.materialize_reg(callee, call.callee());
                let result = cx.finish_call(call, &[]);
                cx.discard(result);
                cx.pop_handler(region);
                cx.jump(done);
                cx.bind(handler);
                let saved = cx.regs().alloc();
                cx.emit().ad(Op::EXC_ENTER, saved, exc);
                let clause = ast[handlers][0];
                let no_match = cx.label();
                let class = cx.load_name(name_of(ast, clause.type_.expect("a class")));
                let class = cx.materialize_any_reg(class);
                cx.release(class);
                let matched = cx.emit().abc(Op::EXC_MATCH, Reg::PENDING, exc, class.reg());
                cx.branch_truth(ExprDesc::Reloc(matched), BranchSense::IfFalse, no_match);
                let name = clause.name.expect("an `as` name");
                cx.store_name(name, ExprDesc::Slot(exc));
                cx.push_block(BlockKind::Handler {
                    saved,
                    name: Some(name),
                });
                assert_eq!(
                    cx.pop_block(),
                    BlockKind::Handler {
                        saved,
                        name: Some(name)
                    }
                );
                cx.emit().ad(Op::EXC_LEAVE, saved, ());
                cx.delete_name(name);
                cx.jump(done);
                cx.bind(no_match);
                cx.emit().ad(Op::RERAISE, exc, Flags(0));
                cx.bind(done);
                assert!(
                    !cx.emit().is_bound(Reg::new(0)),
                    "`e` is unbound after the handler"
                );
                cx.regs().free(saved);
                cx.regs().free(exc);
            },
        );
        assert_eq!(
            ops(&code),
            [
                Op::ENTER,
                Op::LOAD_GLOBAL,
                Op::CALL,
                // Both jumps to the implicit `return None` became copies of it; the original,
                // unreachable after the RERAISE, is gone.
                Op::RETURN_NONE,
                Op::EXC_ENTER,
                Op::LOAD_GLOBAL,
                Op::EXC_MATCH,
                Op::BR_FALSE,
                Op::MOVE,
                Op::EXC_LEAVE,
                Op::DELETE_LOCAL,
                Op::RETURN_NONE,
                Op::RERAISE,
            ]
        );
        assert_eq!(
            code.exceptions,
            [ExceptionEntry {
                start: 1,
                end: 4,
                target: 5,
                exc_dst: 1
            }]
        );
        assert_eq!(code.code[2], Ins::abc(Op::CALL, 2, 6, 0));
        assert_eq!(code.code[9], Ins::ad(Op::MOVE, 0, 1));
    }
}
