//! CPython 3.15 bytecode for code objects that foreign tools read (ADR 0181).
//!
//! x2 runs its own register bytecode (ADR 0011). Some tools do not run Python code but read
//! CPython's: numba decodes `co_code`, simulates CPython's stack machine and pattern-matches
//! the instruction shapes CPython's compiler emits. For those, [`emit`] compiles one
//! function-like scope of an x2 [`Ast`] (and every scope nested in it) into the code object
//! CPython 3.15.2 would build from the same source: the same instructions, inline caches,
//! constants, names, local-variable layout, line table and exception table. The runtime
//! attaches the result to a twin of the compiled function's code object (`_x2.cpython_code`);
//! the twin runs x2's instructions and reports these fields.
//!
//! The pipeline is a port of CPython's, stage by stage, so the output matches byte for byte:
//!
//! | Stage | CPython | Here |
//! |---|---|---|
//! | AST to instruction sequence | `Python/codegen.c`, `Python/compile.c` (units, scopes, names, constants) | [`codegen`] |
//! | Instruction sequence | `Python/instruction_sequence.c` | [`seq`] |
//! | Control-flow graph, optimisation, stack depth, pseudo-instruction lowering | `Python/flowgraph.c` | [`flowgraph`] |
//! | Layout, `EXTENDED_ARG`, caches, line and exception tables | `Python/assemble.c` | [`assemble`] |
//! | Opcode metadata | `pycore_opcode_metadata.h` (generated) | [`opcode`] |
//!
//! Constant folding needs Python's arithmetic on constants (`PyNumber_Add`, big integers,
//! float formatting rules); the caller provides it through [`Fold`], so folded values are the
//! runtime's own results, as in CPython where the optimiser calls the object protocol.
//!
//! Constructs outside the ported subset fail with [`EmitError::Unsupported`]; nothing is
//! approximated.

pub mod opcode;

mod assemble;
mod codegen;
mod consts;
mod flowgraph;
pub mod linetable;
mod seq;

pub use consts::{Const, Fold, NoFold, UnaryKind};
pub use flowgraph::stack_effect;

use frontend::ast::Ast;
use frontend::scope::{ScopeId, SymbolTable};

/// `co_flags` bits (`Include/cpython/code.h`).
pub mod flags {
    /// `CO_OPTIMIZED`.
    pub const OPTIMIZED: u32 = 0x1;
    /// `CO_NEWLOCALS`.
    pub const NEWLOCALS: u32 = 0x2;
    /// `CO_VARARGS`.
    pub const VARARGS: u32 = 0x4;
    /// `CO_VARKEYWORDS`.
    pub const VARKEYWORDS: u32 = 0x8;
    /// `CO_NESTED`.
    pub const NESTED: u32 = 0x10;
    /// `CO_GENERATOR`.
    pub const GENERATOR: u32 = 0x20;
    /// `CO_COROUTINE`.
    pub const COROUTINE: u32 = 0x80;
    /// `CO_ASYNC_GENERATOR`.
    pub const ASYNC_GENERATOR: u32 = 0x200;
    /// `CO_HAS_DOCSTRING`.
    pub const HAS_DOCSTRING: u32 = 0x400_0000;
    /// `CO_METHOD`.
    pub const METHOD: u32 = 0x800_0000;
    /// `PyCF_MASK`: the `__future__` feature bits a code object inherits from its compilation.
    pub const FUTURE_MASK: u32 = 0x1fe_0000;
}

/// Kinds of a `localsplus` entry (`CO_FAST_*` in `pycore_code.h`).
pub mod kind {
    /// `CO_FAST_ARG_POS`: positional-only, positional-or-keyword or `*args`.
    pub const ARG_POS: u8 = 0x02;
    /// `CO_FAST_ARG_KW`: keyword-only, positional-or-keyword or `**kwargs`.
    pub const ARG_KW: u8 = 0x04;
    /// `CO_FAST_ARG_VAR`: `*args` or `**kwargs`.
    pub const ARG_VAR: u8 = 0x08;
    /// `CO_FAST_HIDDEN`: a variable of an inlined comprehension (PEP 709).
    pub const HIDDEN: u8 = 0x10;
    /// `CO_FAST_LOCAL`.
    pub const LOCAL: u8 = 0x20;
    /// `CO_FAST_CELL`.
    pub const CELL: u8 = 0x40;
    /// `CO_FAST_FREE`.
    pub const FREE: u8 = 0x80;
}

/// A CPython 3.15 code object as [`emit`] builds it; field names follow `types.CodeType`.
#[derive(Clone, Debug, PartialEq)]
pub struct CodeObject {
    /// `co_argcount`.
    pub argcount: u32,
    /// `co_posonlyargcount`.
    pub posonlyargcount: u32,
    /// `co_kwonlyargcount`.
    pub kwonlyargcount: u32,
    /// `co_stacksize`.
    pub stacksize: u32,
    /// `co_flags`.
    pub flags: u32,
    /// `co_code`: code units (opcode, argument byte), inline `CACHE` units zeroed.
    pub code: Vec<u8>,
    /// `co_consts`; nested code objects are [`Const::Code`].
    pub consts: Vec<Const>,
    /// `co_names`.
    pub names: Vec<Box<str>>,
    /// `co_localsplusnames` with their [`kind`] bits: `co_varnames`, `co_cellvars` and
    /// `co_freevars` derive from it as in CPython.
    pub localsplus: Vec<(Box<str>, u8)>,
    /// `co_filename`.
    pub filename: Box<str>,
    /// `co_name`.
    pub name: Box<str>,
    /// `co_qualname`.
    pub qualname: Box<str>,
    /// `co_firstlineno`.
    pub firstlineno: u32,
    /// `co_linetable` (CPython's location table format, [`linetable`]).
    pub linetable: Vec<u8>,
    /// `co_exceptiontable`.
    pub exceptiontable: Vec<u8>,
}

impl CodeObject {
    /// `co_varnames`: the entries with [`kind::LOCAL`].
    pub fn varnames(&self) -> impl Iterator<Item = &str> {
        self.names_of(kind::LOCAL)
    }

    /// `co_cellvars`: the entries with [`kind::CELL`].
    pub fn cellvars(&self) -> impl Iterator<Item = &str> {
        self.names_of(kind::CELL)
    }

    /// `co_freevars`: the entries with [`kind::FREE`].
    pub fn freevars(&self) -> impl Iterator<Item = &str> {
        self.names_of(kind::FREE)
    }

    /// `code.__eq__` (`code_richcompare` in `Objects/codeobject.c`): the name, argument
    /// counts, flags, first line, instructions, constants (by [`Const::same_key`]), names,
    /// local variable names, line table and exception table; not the qualified name, file
    /// name or stack size.
    pub fn same_code(&self, other: &Self) -> bool {
        self.name == other.name
            && self.argcount == other.argcount
            && self.posonlyargcount == other.posonlyargcount
            && self.kwonlyargcount == other.kwonlyargcount
            && self.flags == other.flags
            && self.firstlineno == other.firstlineno
            && self.code == other.code
            && self.consts.len() == other.consts.len()
            && self
                .consts
                .iter()
                .zip(&other.consts)
                .all(|(a, b)| a.same_key(b))
            && self.names == other.names
            && self
                .localsplus
                .iter()
                .map(|(name, _)| name)
                .eq(other.localsplus.iter().map(|(name, _)| name))
            && self.linetable == other.linetable
            && self.exceptiontable == other.exceptiontable
    }

    fn names_of(&self, bits: u8) -> impl Iterator<Item = &str> {
        self.localsplus
            .iter()
            .filter(move |(_, kind)| kind & bits != 0)
            .map(|(name, _)| &**name)
    }
}

/// What [`emit`] compiles for: the parts of a compilation that change code generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// The optimisation level (`-O` count, capped at 2): 1 drops `assert` and makes
    /// `__debug__` false, 2 also drops docstrings.
    pub optimize: u32,
    /// `__future__` feature bits ([`flags::FUTURE_MASK`]) in effect for the source.
    pub future: u32,
}

/// Why [`emit`] produced no code object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmitError {
    /// The scope uses a construct the port does not cover yet.
    Unsupported {
        /// The construct, as a short phrase (`"match statement"`).
        what: Box<str>,
        /// Its first line.
        line: u32,
    },
    /// CPython's compiler would reject the code: a `SyntaxError` raised during code
    /// generation, or a limit (too many statically nested blocks).
    Syntax {
        /// CPython's message.
        message: Box<str>,
        /// The offending line.
        line: u32,
    },
}

impl core::fmt::Display for EmitError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unsupported { what, line } => {
                write!(f, "no CPython bytecode for {what} (line {line})")
            }
            Self::Syntax { message, line } => write!(f, "{message} (line {line})"),
        }
    }
}

/// Compiles the function-like scope `scope` of `ast` (a `def`, `lambda` or generator
/// expression, with the scopes nested in it) to CPython 3.15.2's code object.
///
/// `table` is the symbol table built for the whole of `ast`; `filename` becomes `co_filename`.
///
/// # Errors
/// [`EmitError::Unsupported`] for constructs outside the port, [`EmitError::Syntax`] where
/// CPython's code generator raises.
pub fn emit(
    ast: &Ast,
    table: &SymbolTable,
    scope: ScopeId,
    filename: &str,
    options: Options,
    fold: &mut dyn Fold,
) -> Result<CodeObject, EmitError> {
    codegen::compile_scope(ast, table, scope, filename, options, fold)
}

/// The `(co_qualname, co_firstlineno)` CPython gives the code object of scope `scope`.
///
/// Defined for function-like scopes (a `def`/`async def`, `lambda` or generator expression);
/// `None` for modules, classes, annotation and type-parameter scopes and inlined
/// comprehensions.
///
/// Computed by the code generator's own scope entry (`compiler_set_qualname`, the decorator
/// rule for first lines), so it always agrees with [`emit`].
pub fn scope_identity(ast: &Ast, table: &SymbolTable, scope: ScopeId) -> Option<(Box<str>, u32)> {
    codegen::scope_identity(ast, table, scope)
}

/// Optimises and assembles one code unit: `optimize_and_assemble_code_unit` in
/// `Python/compile.c`.
fn optimize_and_assemble(
    unit: seq::UnitMetadata,
    seq: seq::Sequence,
    code_flags: u32,
    nparams: u32,
    filename: &str,
    fold: &mut dyn Fold,
) -> Result<CodeObject, EmitError> {
    let mut metadata = unit;
    let mut consts = core::mem::take(&mut metadata.consts);
    let mut graph = flowgraph::Cfg::from_sequence(seq)?;
    let nlocals = metadata.varnames.len() as u32;
    graph.optimize_code_unit(&mut consts, fold, nlocals, nparams, metadata.firstlineno)?;
    let (instrs, stackdepth, nlocalsplus) = graph.into_instruction_sequence(&metadata)?;
    Ok(assemble::make_code_object(
        &metadata,
        consts,
        stackdepth,
        instrs,
        nlocalsplus,
        code_flags,
        filename,
    ))
}
