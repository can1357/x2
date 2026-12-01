//! The frozen module representation shared by every stage of the `WebAssembly` pipeline.
//!
//! - The decoder turns a binary into a [`Module`] (sections, [`FunctionBody`] instruction
//!   streams of [`Op`], the `name` custom section).
//! - The validator checks a [`Module`] and summarises each function in a [`ValidatedModule`].
//! - The backends lower both into a [`CompiledArtifact`] for one [`TargetArch`].
//! - The runtime reports failures as [`Trap`]s; every stage's error converts into [`WasmError`].
//!
//! Index spaces follow the specification: functions, tables, memories and globals each number
//! their imports first, then the module's own definitions in section order.

use core::fmt;

use jit::mcode::McodeError;
use isa::x64::CpuFeatures;

mod simd;

pub use simd::{PREFIX_FD, SimdImm, SimdOp};

// ─────────────────────────────────────────────────────────────────────────────
// Binary format framing
// ─────────────────────────────────────────────────────────────────────────────

/// The first four bytes of every binary (`\0asm`).
pub const MAGIC: [u8; 4] = *b"\0asm";

/// The binary format version that follows [`MAGIC`].
pub const VERSION: [u8; 4] = [1, 0, 0, 0];

/// A section identifier; the discriminant is its binary encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum SectionId {
    /// Custom section (may appear anywhere, any number of times).
    Custom = 0,
    /// Function signatures.
    Type = 1,
    /// Imports.
    Import = 2,
    /// Type indices of defined functions.
    Function = 3,
    /// Defined tables.
    Table = 4,
    /// Defined memories.
    Memory = 5,
    /// Defined globals.
    Global = 6,
    /// Exports.
    Export = 7,
    /// Start function.
    Start = 8,
    /// Element segments.
    Element = 9,
    /// Function bodies.
    Code = 10,
    /// Data segments.
    Data = 11,
    /// Number of data segments (bulk memory), placed between `Element` and `Code`.
    DataCount = 12,
}

impl SectionId {
    /// The section for an identifier byte; `None` for unknown identifiers (`> 12`).
    pub const fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Custom,
            1 => Self::Type,
            2 => Self::Import,
            3 => Self::Function,
            4 => Self::Table,
            5 => Self::Memory,
            6 => Self::Global,
            7 => Self::Export,
            8 => Self::Start,
            9 => Self::Element,
            10 => Self::Code,
            11 => Self::Data,
            12 => Self::DataCount,
            _ => return None,
        })
    }

    /// Position of a non-custom section in the required order (strictly increasing within a
    /// module); `DataCount` ranks between `Element` and `Code`. Custom sections rank 0.
    pub const fn order(self) -> u8 {
        match self {
            Self::Custom => 0,
            Self::Type => 1,
            Self::Import => 2,
            Self::Function => 3,
            Self::Table => 4,
            Self::Memory => 5,
            Self::Global => 6,
            Self::Export => 7,
            Self::Start => 8,
            Self::Element => 9,
            Self::DataCount => 10,
            Self::Code => 11,
            Self::Data => 12,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Value and signature types
// ─────────────────────────────────────────────────────────────────────────────

/// A `WebAssembly` value type; the discriminant is its binary encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum ValType {
    /// 32-bit integer (`0x7F`).
    I32 = 0x7F,
    /// 64-bit integer (`0x7E`).
    I64 = 0x7E,
    /// 32-bit IEEE 754 float (`0x7D`).
    F32 = 0x7D,
    /// 64-bit IEEE 754 float (`0x7C`).
    F64 = 0x7C,
    /// 128-bit vector (`0x7B`), the operand of the `0xFD`-prefixed [`SimdOp`]s.
    V128 = 0x7B,
    /// Nullable function reference (`0x70`); a raw 64-bit handle at run time, `0` is null.
    FuncRef = 0x70,
    /// Nullable opaque host reference (`0x6F`); a raw 64-bit handle at run time, `0` is null.
    ExternRef = 0x6F,
}

impl ValType {
    /// Whether this is `f32` or `f64` (held in FP registers by the backends).
    pub const fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }

    /// Whether the backends keep values of this type in FP/SIMD registers (`f32`, `f64`,
    /// `v128`) rather than general-purpose ones.
    pub const fn in_fpr(self) -> bool {
        matches!(self, Self::F32 | Self::F64 | Self::V128)
    }

    /// Whether this is `funcref` or `externref`.
    pub const fn is_ref(self) -> bool {
        matches!(self, Self::FuncRef | Self::ExternRef)
    }

    /// Whether this is a number or vector type (`i32`, `i64`, `f32`, `f64`, `v128`), the
    /// operands untyped `select` accepts.
    pub const fn is_num(self) -> bool {
        !self.is_ref()
    }

    /// Size in bytes of the value's natural representation: 4 for `i32`/`f32`, 16 for `v128`,
    /// 8 otherwise (references are 64-bit handles).
    pub const fn byte_size(self) -> u32 {
        match self {
            Self::I32 | Self::F32 => 4,
            Self::V128 => 16,
            _ => 8,
        }
    }

    /// Number of 64-bit words a value takes in a raw value array: 2 for `v128` (low word
    /// first), 1 otherwise. Raw arrays (trampoline `args_and_results`, return buffers, host
    /// call buffers, stack arguments) place each value at the sum of the words before it; see
    /// [`raw_words`].
    pub const fn words(self) -> usize {
        match self {
            Self::V128 => 2,
            _ => 1,
        }
    }

    /// Decodes a value type byte; `None` for anything else.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0x7F => Self::I32,
            0x7E => Self::I64,
            0x7D => Self::F32,
            0x7C => Self::F64,
            0x7B => Self::V128,
            0x70 => Self::FuncRef,
            0x6F => Self::ExternRef,
            _ => return None,
        })
    }

    /// The binary encoding of this type.
    pub const fn to_byte(self) -> u8 {
        self as u8
    }

    /// The text-format name (`i32`, `funcref`, ...).
    pub const fn name(self) -> &'static str {
        match self {
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::V128 => "v128",
            Self::FuncRef => "funcref",
            Self::ExternRef => "externref",
        }
    }

    /// A one-element slice holding `self`, for single-value block signatures.
    pub const fn singleton(self) -> &'static [Self] {
        match self {
            Self::I32 => &[Self::I32],
            Self::I64 => &[Self::I64],
            Self::F32 => &[Self::F32],
            Self::F64 => &[Self::F64],
            Self::V128 => &[Self::V128],
            Self::FuncRef => &[Self::FuncRef],
            Self::ExternRef => &[Self::ExternRef],
        }
    }
}

impl fmt::Display for ValType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Number of 64-bit words `types` take in a raw value array (see [`ValType::words`]).
pub fn raw_words(types: &[ValType]) -> usize {
    types.iter().map(|ty| ty.words()).sum()
}

/// A function signature `(params) -> (results)`; multi-value allows any number of results.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct FuncType {
    /// Parameter types, in order.
    pub params: Box<[ValType]>,
    /// Result types, in order.
    pub results: Box<[ValType]>,
}

impl FuncType {
    /// A signature from parameter and result slices.
    pub fn new(params: &[ValType], results: &[ValType]) -> Self {
        Self {
            params: params.into(),
            results: results.into(),
        }
    }
}

impl fmt::Display for FuncType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(")?;
        for (i, ty) in self.params.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{ty}")?;
        }
        f.write_str(") -> (")?;
        for (i, ty) in self.results.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{ty}")?;
        }
        f.write_str(")")
    }
}

/// The signature of a `block`, `loop` or `if`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BlockType {
    /// `[] -> []` (encoded `0x40`).
    Empty,
    /// `[] -> [t]` (encoded as the value type byte).
    Value(ValType),
    /// The parameters and results of a type-section entry (encoded as a non-negative `s33`).
    TypeIdx(u32),
}

/// The immediate of a load or store.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct MemArg {
    /// Alignment hint as a power of two exponent (`2^align` bytes); never above the access
    /// width.
    pub align: u32,
    /// Constant byte offset added (without 32-bit wrap-around) to the dynamic address.
    pub offset: u32,
}

/// Size bounds of a memory (in 64 KiB pages) or a table (in elements).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Limits {
    /// Initial size.
    pub min: u32,
    /// Maximum size, if bounded.
    pub max: Option<u32>,
}

/// The type of a linear memory.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct MemType {
    /// Size bounds in 64 KiB pages.
    pub limits: Limits,
}

/// The type of a table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TableType {
    /// Element type: `funcref` or `externref`.
    pub elem: ValType,
    /// Size bounds in elements.
    pub limits: Limits,
}

/// The type of a global.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct GlobalType {
    /// Type of the stored value.
    pub val_type: ValType,
    /// Whether `global.set` may change it.
    pub mutable: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// Imports, exports, and module-level definitions
// ─────────────────────────────────────────────────────────────────────────────

/// What an import provides.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ImportKind {
    /// A function with the signature at this type index.
    Func(u32),
    /// A table.
    Table(TableType),
    /// A linear memory.
    Memory(MemType),
    /// A global.
    Global(GlobalType),
}

/// One entry of the import section.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Import {
    /// Module name (for example `wasi_snapshot_preview1`).
    pub module: Box<str>,
    /// Field name within the module.
    pub name: Box<str>,
    /// What is imported.
    pub kind: ImportKind,
}

/// The index space an export refers to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ExportKind {
    /// Function index space.
    Func,
    /// Table index space.
    Table,
    /// Memory index space.
    Memory,
    /// Global index space.
    Global,
}

impl ExportKind {
    /// The text-format keyword (`func`, `table`, `memory`, `global`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Func => "func",
            Self::Table => "table",
            Self::Memory => "memory",
            Self::Global => "global",
        }
    }
}

/// One entry of the export section.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Export {
    /// Export name, unique within the module.
    pub name: Box<str>,
    /// Index space of `index`.
    pub kind: ExportKind,
    /// Index into the `kind` index space (imports included).
    pub index: u32,
}

/// A constant expression: global initialisers and segment offsets/items. Exactly one
/// instruction followed by `end`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum InitExpr {
    /// `i32.const`.
    I32Const(i32),
    /// `i64.const`.
    I64Const(i64),
    /// `f32.const`, as raw IEEE 754 bits.
    F32Const(u32),
    /// `f64.const`, as raw IEEE 754 bits.
    F64Const(u64),
    /// `v128.const`, its 16 bytes in memory order.
    V128Const([u8; 16]),
    /// `ref.null t`.
    RefNull(ValType),
    /// `ref.func x` (declares `x` for `ref.func` in function bodies).
    RefFunc(u32),
    /// `global.get x` of an immutable global (imported, per the validator's rules).
    GlobalGet(u32),
}

impl InitExpr {
    /// The equivalent instruction.
    pub const fn to_op(self) -> Op {
        match self {
            Self::I32Const(v) => Op::I32Const(v),
            Self::I64Const(v) => Op::I64Const(v),
            Self::F32Const(v) => Op::F32Const(v),
            Self::F64Const(v) => Op::F64Const(v),
            Self::V128Const(bytes) => Op::Simd(SimdOp::V128Const(bytes)),
            Self::RefNull(t) => Op::RefNull(t),
            Self::RefFunc(x) => Op::RefFunc(x),
            Self::GlobalGet(x) => Op::GlobalGet(x),
        }
    }

    /// The constant expression for `op`, if it is one of the allowed instructions.
    pub const fn from_op(op: &Op) -> Option<Self> {
        Some(match *op {
            Op::I32Const(v) => Self::I32Const(v),
            Op::I64Const(v) => Self::I64Const(v),
            Op::F32Const(v) => Self::F32Const(v),
            Op::F64Const(v) => Self::F64Const(v),
            Op::Simd(SimdOp::V128Const(bytes)) => Self::V128Const(bytes),
            Op::RefNull(t) => Self::RefNull(t),
            Op::RefFunc(x) => Self::RefFunc(x),
            Op::GlobalGet(x) => Self::GlobalGet(x),
            _ => return None,
        })
    }
}

/// A global defined by the module.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct GlobalDef {
    /// Its type.
    pub ty: GlobalType,
    /// Its initial value.
    pub init: InitExpr,
}

/// When and where an element segment is applied.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ElemMode {
    /// Kept for `table.init` until `elem.drop`.
    Passive,
    /// Only declares functions for `ref.func`; dropped at instantiation.
    Declarative,
    /// Copied into a table at instantiation, then dropped.
    Active {
        /// Destination table.
        table_idx: u32,
        /// Destination element index (an `i32` constant expression).
        offset: InitExpr,
    },
}

/// One item of an element segment.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ElemItem {
    /// A function index (the compact encodings, flags 0..=3).
    FuncIdx(u32),
    /// A constant expression yielding a reference (flags 4..=7).
    Expr(InitExpr),
}

/// One entry of the element section.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ElemSegment {
    /// Reference type of every item.
    pub ty: ValType,
    /// When and where the segment is applied.
    pub mode: ElemMode,
    /// The references.
    pub items: Box<[ElemItem]>,
}

/// When and where a data segment is applied.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum DataMode {
    /// Kept for `memory.init` until `data.drop`.
    Passive,
    /// Copied into a memory at instantiation, then dropped.
    Active {
        /// Destination memory.
        mem_idx: u32,
        /// Destination byte address (an `i32` constant expression).
        offset: InitExpr,
    },
}

/// One entry of the data section.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DataSegment {
    /// When and where the segment is applied.
    pub mode: DataMode,
    /// The bytes.
    pub data: Box<[u8]>,
}

/// A run of `count` locals of one type in a function body's local declarations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct LocalGroup {
    /// Number of locals in the run.
    pub count: u32,
    /// Their type.
    pub val_type: ValType,
}

/// One entry of the code section.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct FunctionBody {
    /// Declared locals (after the parameters), as compressed runs.
    pub locals: Box<[LocalGroup]>,
    /// The instructions, including the final `end` that closes the function's implicit block.
    pub ops: Box<[Op]>,
}

/// Local-name entries for one function: `(local index, name)`.
pub type FuncLocalNames = Vec<(u32, Box<str>)>;

/// Subsection 2 of the `name` custom section: `(function index, local names)`.
pub type LocalNameMap = Vec<(u32, FuncLocalNames)>;

/// The `name` custom section (best-effort; absent or malformed sections leave it empty).
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct NameSection {
    /// Subsection 0: the module's name.
    pub module_name: Option<Box<str>>,
    /// Subsection 1: `(function index, name)`, in ascending index order as encoded.
    pub func_names: Vec<(u32, Box<str>)>,
    /// Subsection 2: `(function index, [(local index, name)])`, in ascending order as encoded.
    pub local_names: LocalNameMap,
}

/// A decoded module: every known section, in index-space order.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct Module {
    /// Type section: function signatures.
    pub types: Vec<FuncType>,
    /// Import section.
    pub imports: Vec<Import>,
    /// Function section: the type index of each defined (non-imported) function.
    pub funcs: Vec<u32>,
    /// Table section: defined tables.
    pub tables: Vec<TableType>,
    /// Memory section: defined memories.
    pub memories: Vec<MemType>,
    /// Global section: defined globals.
    pub globals: Vec<GlobalDef>,
    /// Export section.
    pub exports: Vec<Export>,
    /// Start section: function run at the end of instantiation.
    pub start: Option<u32>,
    /// Element section.
    pub elements: Vec<ElemSegment>,
    /// `DataCount` section: the declared number of data segments.
    pub data_count: Option<u32>,
    /// Code section: one body per entry of [`Module::funcs`].
    pub bodies: Vec<FunctionBody>,
    /// Data section.
    pub data: Vec<DataSegment>,
    /// The `name` custom section.
    pub names: NameSection,
}

impl Module {
    /// Number of imported functions (the first indices of the function index space).
    pub fn num_imported_funcs(&self) -> usize {
        self.imports
            .iter()
            .filter(|i| matches!(i.kind, ImportKind::Func(_)))
            .count()
    }

    /// Number of imported tables.
    pub fn num_imported_tables(&self) -> usize {
        self.imports
            .iter()
            .filter(|i| matches!(i.kind, ImportKind::Table(_)))
            .count()
    }

    /// Number of imported memories.
    pub fn num_imported_memories(&self) -> usize {
        self.imports
            .iter()
            .filter(|i| matches!(i.kind, ImportKind::Memory(_)))
            .count()
    }

    /// Number of imported globals.
    pub fn num_imported_globals(&self) -> usize {
        self.imports
            .iter()
            .filter(|i| matches!(i.kind, ImportKind::Global(_)))
            .count()
    }

    /// Size of the function index space (imported plus defined).
    pub fn num_funcs(&self) -> usize {
        self.num_imported_funcs() + self.funcs.len()
    }

    /// Size of the table index space.
    pub fn num_tables(&self) -> usize {
        self.num_imported_tables() + self.tables.len()
    }

    /// Size of the memory index space.
    pub fn num_memories(&self) -> usize {
        self.num_imported_memories() + self.memories.len()
    }

    /// Size of the global index space.
    pub fn num_globals(&self) -> usize {
        self.num_imported_globals() + self.globals.len()
    }

    /// The type index of function `func_idx` (imported or defined); `None` when out of range.
    pub fn func_type_idx(&self, func_idx: u32) -> Option<u32> {
        let mut remaining = func_idx as usize;
        for import in &self.imports {
            if let ImportKind::Func(ty) = import.kind {
                if remaining == 0 {
                    return Some(ty);
                }
                remaining -= 1;
            }
        }
        self.funcs.get(remaining).copied()
    }

    /// The signature of function `func_idx`; `None` when the function or its type index is
    /// out of range.
    pub fn func_type(&self, func_idx: u32) -> Option<&FuncType> {
        self.types.get(self.func_type_idx(func_idx)? as usize)
    }

    /// The defined-function index of `func_idx` (its position in [`Module::funcs`] and
    /// [`Module::bodies`]); `None` for imports and out-of-range indices.
    pub fn defined_func_idx(&self, func_idx: u32) -> Option<usize> {
        let defined = (func_idx as usize).checked_sub(self.num_imported_funcs())?;
        (defined < self.funcs.len()).then_some(defined)
    }

    /// The type of table `table_idx` (imported or defined).
    pub fn table_type(&self, table_idx: u32) -> Option<TableType> {
        let mut remaining = table_idx as usize;
        for import in &self.imports {
            if let ImportKind::Table(ty) = import.kind {
                if remaining == 0 {
                    return Some(ty);
                }
                remaining -= 1;
            }
        }
        self.tables.get(remaining).copied()
    }

    /// The type of memory `mem_idx` (imported or defined).
    pub fn memory_type(&self, mem_idx: u32) -> Option<MemType> {
        let mut remaining = mem_idx as usize;
        for import in &self.imports {
            if let ImportKind::Memory(ty) = import.kind {
                if remaining == 0 {
                    return Some(ty);
                }
                remaining -= 1;
            }
        }
        self.memories.get(remaining).copied()
    }

    /// The type of global `global_idx` (imported or defined).
    pub fn global_type(&self, global_idx: u32) -> Option<GlobalType> {
        let mut remaining = global_idx as usize;
        for import in &self.imports {
            if let ImportKind::Global(ty) = import.kind {
                if remaining == 0 {
                    return Some(ty);
                }
                remaining -= 1;
            }
        }
        self.globals.get(remaining).map(|g| g.ty)
    }

    /// The export called `name`.
    pub fn export(&self, name: &str) -> Option<&Export> {
        self.exports.iter().find(|e| &*e.name == name)
    }

    /// The `name`-section name of function `func_idx`.
    pub fn func_name(&self, func_idx: u32) -> Option<&str> {
        self.names
            .func_names
            .iter()
            .find(|(idx, _)| *idx == func_idx)
            .map(|(_, name)| &**name)
    }

    /// The `name`-section name of local `local_idx` (parameters first) of function
    /// `func_idx`.
    pub fn local_name(&self, func_idx: u32, local_idx: u32) -> Option<&str> {
        let (_, locals) = self
            .names
            .local_names
            .iter()
            .find(|(idx, _)| *idx == func_idx)?;
        locals
            .iter()
            .find(|(idx, _)| *idx == local_idx)
            .map(|(_, name)| &**name)
    }

    /// The `(params, results)` of a block type; `None` when a type index is out of range.
    pub fn block_signature(&self, bt: BlockType) -> Option<(&[ValType], &[ValType])> {
        const NONE: &[ValType] = &[];
        match bt {
            BlockType::Empty => Some((NONE, NONE)),
            BlockType::Value(ty) => Some((NONE, ty.singleton())),
            BlockType::TypeIdx(idx) => {
                let ty = self.types.get(idx as usize)?;
                Some((&ty.params[..], &ty.results[..]))
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Instructions
// ─────────────────────────────────────────────────────────────────────────────

/// One decoded instruction with its immediates. Covers the 1.0 MVP plus sign extension,
/// non-trapping float-to-int, multi-value, bulk memory, basic reference types and fixed-width
/// SIMD ([`Op::Simd`]).
///
/// Float constants keep their raw IEEE 754 bits so NaN payloads survive and `Eq`/`Hash` hold.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Op {
    // ── Control ──────────────────────────────────────────────────────────────
    /// `unreachable` (`0x00`): traps with [`TrapCode::Unreachable`].
    Unreachable,
    /// `nop` (`0x01`).
    Nop,
    /// `block bt` (`0x02`).
    Block(BlockType),
    /// `loop bt` (`0x03`): branches to it jump back to its start.
    Loop(BlockType),
    /// `if bt` (`0x04`): pops an `i32` condition.
    If(BlockType),
    /// `else` (`0x05`).
    Else,
    /// `end` (`0x0B`): closes a block, loop, if, or the function body.
    End,
    /// `br l` (`0x0C`): branch to the label `l` levels out.
    Br(u32),
    /// `br_if l` (`0x0D`): branch if the popped `i32` is non-zero.
    BrIf(u32),
    /// `br_table l* l_default` (`0x0E`).
    BrTable {
        /// Labels selected by in-range indices.
        targets: Box<[u32]>,
        /// Label taken for out-of-range indices.
        default: u32,
    },
    /// `return` (`0x0F`).
    Return,
    /// `call f` (`0x10`).
    Call(u32),
    /// `call_indirect type table` (`0x11`).
    CallIndirect {
        /// Expected signature.
        type_idx: u32,
        /// Table holding the callee.
        table_idx: u32,
    },

    // ── Reference ────────────────────────────────────────────────────────────
    /// `ref.null t` (`0xD0`).
    RefNull(ValType),
    /// `ref.is_null` (`0xD1`).
    RefIsNull,
    /// `ref.func f` (`0xD2`).
    RefFunc(u32),

    // ── Parametric ───────────────────────────────────────────────────────────
    /// `drop` (`0x1A`).
    Drop,
    /// Untyped `select` (`0x1B`): number operands only.
    Select,
    /// Typed `select t` (`0x1C`, exactly one type).
    SelectTyped(ValType),

    // ── Variable ─────────────────────────────────────────────────────────────
    /// `local.get x` (`0x20`).
    LocalGet(u32),
    /// `local.set x` (`0x21`).
    LocalSet(u32),
    /// `local.tee x` (`0x22`).
    LocalTee(u32),
    /// `global.get x` (`0x23`).
    GlobalGet(u32),
    /// `global.set x` (`0x24`).
    GlobalSet(u32),

    // ── Table ────────────────────────────────────────────────────────────────
    /// `table.get x` (`0x25`).
    TableGet(u32),
    /// `table.set x` (`0x26`).
    TableSet(u32),
    /// `table.init elem table` (`0xFC 12`).
    TableInit {
        /// Source element segment.
        elem_idx: u32,
        /// Destination table.
        table_idx: u32,
    },
    /// `elem.drop x` (`0xFC 13`).
    ElemDrop(u32),
    /// `table.copy dst src` (`0xFC 14`).
    TableCopy {
        /// Destination table.
        dst: u32,
        /// Source table.
        src: u32,
    },
    /// `table.grow x` (`0xFC 15`).
    TableGrow(u32),
    /// `table.size x` (`0xFC 16`).
    TableSize(u32),
    /// `table.fill x` (`0xFC 17`).
    TableFill(u32),

    // ── Memory ───────────────────────────────────────────────────────────────
    /// `i32.load` (`0x28`).
    I32Load(MemArg),
    /// `i64.load` (`0x29`).
    I64Load(MemArg),
    /// `f32.load` (`0x2A`).
    F32Load(MemArg),
    /// `f64.load` (`0x2B`).
    F64Load(MemArg),
    /// `i32.load8_s` (`0x2C`).
    I32Load8S(MemArg),
    /// `i32.load8_u` (`0x2D`).
    I32Load8U(MemArg),
    /// `i32.load16_s` (`0x2E`).
    I32Load16S(MemArg),
    /// `i32.load16_u` (`0x2F`).
    I32Load16U(MemArg),
    /// `i64.load8_s` (`0x30`).
    I64Load8S(MemArg),
    /// `i64.load8_u` (`0x31`).
    I64Load8U(MemArg),
    /// `i64.load16_s` (`0x32`).
    I64Load16S(MemArg),
    /// `i64.load16_u` (`0x33`).
    I64Load16U(MemArg),
    /// `i64.load32_s` (`0x34`).
    I64Load32S(MemArg),
    /// `i64.load32_u` (`0x35`).
    I64Load32U(MemArg),
    /// `i32.store` (`0x36`).
    I32Store(MemArg),
    /// `i64.store` (`0x37`).
    I64Store(MemArg),
    /// `f32.store` (`0x38`).
    F32Store(MemArg),
    /// `f64.store` (`0x39`).
    F64Store(MemArg),
    /// `i32.store8` (`0x3A`).
    I32Store8(MemArg),
    /// `i32.store16` (`0x3B`).
    I32Store16(MemArg),
    /// `i64.store8` (`0x3C`).
    I64Store8(MemArg),
    /// `i64.store16` (`0x3D`).
    I64Store16(MemArg),
    /// `i64.store32` (`0x3E`).
    I64Store32(MemArg),
    /// `memory.size m` (`0x3F`): size in pages.
    MemorySize(u32),
    /// `memory.grow m` (`0x40`): previous size in pages, or `-1`.
    MemoryGrow(u32),
    /// `memory.init data mem` (`0xFC 8`).
    MemoryInit {
        /// Source data segment.
        data_idx: u32,
        /// Destination memory.
        mem_idx: u32,
    },
    /// `data.drop x` (`0xFC 9`).
    DataDrop(u32),
    /// `memory.copy dst src` (`0xFC 10`).
    MemoryCopy {
        /// Destination memory.
        dst: u32,
        /// Source memory.
        src: u32,
    },
    /// `memory.fill m` (`0xFC 11`).
    MemoryFill(u32),

    // ── Constants ────────────────────────────────────────────────────────────
    /// `i32.const` (`0x41`).
    I32Const(i32),
    /// `i64.const` (`0x42`).
    I64Const(i64),
    /// `f32.const` (`0x43`), raw IEEE 754 bits.
    F32Const(u32),
    /// `f64.const` (`0x44`), raw IEEE 754 bits.
    F64Const(u64),

    // ── i32 comparison ───────────────────────────────────────────────────────
    /// `i32.eqz` (`0x45`).
    I32Eqz,
    /// `i32.eq` (`0x46`).
    I32Eq,
    /// `i32.ne` (`0x47`).
    I32Ne,
    /// `i32.lt_s` (`0x48`).
    I32LtS,
    /// `i32.lt_u` (`0x49`).
    I32LtU,
    /// `i32.gt_s` (`0x4A`).
    I32GtS,
    /// `i32.gt_u` (`0x4B`).
    I32GtU,
    /// `i32.le_s` (`0x4C`).
    I32LeS,
    /// `i32.le_u` (`0x4D`).
    I32LeU,
    /// `i32.ge_s` (`0x4E`).
    I32GeS,
    /// `i32.ge_u` (`0x4F`).
    I32GeU,

    // ── i64 comparison ───────────────────────────────────────────────────────
    /// `i64.eqz` (`0x50`).
    I64Eqz,
    /// `i64.eq` (`0x51`).
    I64Eq,
    /// `i64.ne` (`0x52`).
    I64Ne,
    /// `i64.lt_s` (`0x53`).
    I64LtS,
    /// `i64.lt_u` (`0x54`).
    I64LtU,
    /// `i64.gt_s` (`0x55`).
    I64GtS,
    /// `i64.gt_u` (`0x56`).
    I64GtU,
    /// `i64.le_s` (`0x57`).
    I64LeS,
    /// `i64.le_u` (`0x58`).
    I64LeU,
    /// `i64.ge_s` (`0x59`).
    I64GeS,
    /// `i64.ge_u` (`0x5A`).
    I64GeU,

    // ── f32 comparison ───────────────────────────────────────────────────────
    /// `f32.eq` (`0x5B`).
    F32Eq,
    /// `f32.ne` (`0x5C`).
    F32Ne,
    /// `f32.lt` (`0x5D`).
    F32Lt,
    /// `f32.gt` (`0x5E`).
    F32Gt,
    /// `f32.le` (`0x5F`).
    F32Le,
    /// `f32.ge` (`0x60`).
    F32Ge,

    // ── f64 comparison ───────────────────────────────────────────────────────
    /// `f64.eq` (`0x61`).
    F64Eq,
    /// `f64.ne` (`0x62`).
    F64Ne,
    /// `f64.lt` (`0x63`).
    F64Lt,
    /// `f64.gt` (`0x64`).
    F64Gt,
    /// `f64.le` (`0x65`).
    F64Le,
    /// `f64.ge` (`0x66`).
    F64Ge,

    // ── i32 arithmetic ───────────────────────────────────────────────────────
    /// `i32.clz` (`0x67`).
    I32Clz,
    /// `i32.ctz` (`0x68`).
    I32Ctz,
    /// `i32.popcnt` (`0x69`).
    I32Popcnt,
    /// `i32.add` (`0x6A`).
    I32Add,
    /// `i32.sub` (`0x6B`).
    I32Sub,
    /// `i32.mul` (`0x6C`).
    I32Mul,
    /// `i32.div_s` (`0x6D`): traps on zero divisor and `INT_MIN / -1`.
    I32DivS,
    /// `i32.div_u` (`0x6E`): traps on zero divisor.
    I32DivU,
    /// `i32.rem_s` (`0x6F`): traps on zero divisor; `INT_MIN % -1 == 0`.
    I32RemS,
    /// `i32.rem_u` (`0x70`): traps on zero divisor.
    I32RemU,
    /// `i32.and` (`0x71`).
    I32And,
    /// `i32.or` (`0x72`).
    I32Or,
    /// `i32.xor` (`0x73`).
    I32Xor,
    /// `i32.shl` (`0x74`): count taken modulo 32.
    I32Shl,
    /// `i32.shr_s` (`0x75`).
    I32ShrS,
    /// `i32.shr_u` (`0x76`).
    I32ShrU,
    /// `i32.rotl` (`0x77`).
    I32Rotl,
    /// `i32.rotr` (`0x78`).
    I32Rotr,

    // ── i64 arithmetic ───────────────────────────────────────────────────────
    /// `i64.clz` (`0x79`).
    I64Clz,
    /// `i64.ctz` (`0x7A`).
    I64Ctz,
    /// `i64.popcnt` (`0x7B`).
    I64Popcnt,
    /// `i64.add` (`0x7C`).
    I64Add,
    /// `i64.sub` (`0x7D`).
    I64Sub,
    /// `i64.mul` (`0x7E`).
    I64Mul,
    /// `i64.div_s` (`0x7F`): traps on zero divisor and `INT_MIN / -1`.
    I64DivS,
    /// `i64.div_u` (`0x80`): traps on zero divisor.
    I64DivU,
    /// `i64.rem_s` (`0x81`): traps on zero divisor; `INT_MIN % -1 == 0`.
    I64RemS,
    /// `i64.rem_u` (`0x82`): traps on zero divisor.
    I64RemU,
    /// `i64.and` (`0x83`).
    I64And,
    /// `i64.or` (`0x84`).
    I64Or,
    /// `i64.xor` (`0x85`).
    I64Xor,
    /// `i64.shl` (`0x86`): count taken modulo 64.
    I64Shl,
    /// `i64.shr_s` (`0x87`).
    I64ShrS,
    /// `i64.shr_u` (`0x88`).
    I64ShrU,
    /// `i64.rotl` (`0x89`).
    I64Rotl,
    /// `i64.rotr` (`0x8A`).
    I64Rotr,

    // ── f32 arithmetic ───────────────────────────────────────────────────────
    /// `f32.abs` (`0x8B`).
    F32Abs,
    /// `f32.neg` (`0x8C`).
    F32Neg,
    /// `f32.ceil` (`0x8D`).
    F32Ceil,
    /// `f32.floor` (`0x8E`).
    F32Floor,
    /// `f32.trunc` (`0x8F`).
    F32Trunc,
    /// `f32.nearest` (`0x90`): round half to even.
    F32Nearest,
    /// `f32.sqrt` (`0x91`).
    F32Sqrt,
    /// `f32.add` (`0x92`).
    F32Add,
    /// `f32.sub` (`0x93`).
    F32Sub,
    /// `f32.mul` (`0x94`).
    F32Mul,
    /// `f32.div` (`0x95`).
    F32Div,
    /// `f32.min` (`0x96`): NaN-propagating, `-0.0 < +0.0`.
    F32Min,
    /// `f32.max` (`0x97`): NaN-propagating, `-0.0 < +0.0`.
    F32Max,
    /// `f32.copysign` (`0x98`).
    F32Copysign,

    // ── f64 arithmetic ───────────────────────────────────────────────────────
    /// `f64.abs` (`0x99`).
    F64Abs,
    /// `f64.neg` (`0x9A`).
    F64Neg,
    /// `f64.ceil` (`0x9B`).
    F64Ceil,
    /// `f64.floor` (`0x9C`).
    F64Floor,
    /// `f64.trunc` (`0x9D`).
    F64Trunc,
    /// `f64.nearest` (`0x9E`): round half to even.
    F64Nearest,
    /// `f64.sqrt` (`0x9F`).
    F64Sqrt,
    /// `f64.add` (`0xA0`).
    F64Add,
    /// `f64.sub` (`0xA1`).
    F64Sub,
    /// `f64.mul` (`0xA2`).
    F64Mul,
    /// `f64.div` (`0xA3`).
    F64Div,
    /// `f64.min` (`0xA4`): NaN-propagating, `-0.0 < +0.0`.
    F64Min,
    /// `f64.max` (`0xA5`): NaN-propagating, `-0.0 < +0.0`.
    F64Max,
    /// `f64.copysign` (`0xA6`).
    F64Copysign,

    // ── Conversions ──────────────────────────────────────────────────────────
    /// `i32.wrap_i64` (`0xA7`).
    I32WrapI64,
    /// `i32.trunc_f32_s` (`0xA8`): traps on NaN and out-of-range values.
    I32TruncF32S,
    /// `i32.trunc_f32_u` (`0xA9`).
    I32TruncF32U,
    /// `i32.trunc_f64_s` (`0xAA`).
    I32TruncF64S,
    /// `i32.trunc_f64_u` (`0xAB`).
    I32TruncF64U,
    /// `i64.extend_i32_s` (`0xAC`).
    I64ExtendI32S,
    /// `i64.extend_i32_u` (`0xAD`).
    I64ExtendI32U,
    /// `i64.trunc_f32_s` (`0xAE`).
    I64TruncF32S,
    /// `i64.trunc_f32_u` (`0xAF`).
    I64TruncF32U,
    /// `i64.trunc_f64_s` (`0xB0`).
    I64TruncF64S,
    /// `i64.trunc_f64_u` (`0xB1`).
    I64TruncF64U,
    /// `f32.convert_i32_s` (`0xB2`).
    F32ConvertI32S,
    /// `f32.convert_i32_u` (`0xB3`).
    F32ConvertI32U,
    /// `f32.convert_i64_s` (`0xB4`).
    F32ConvertI64S,
    /// `f32.convert_i64_u` (`0xB5`).
    F32ConvertI64U,
    /// `f32.demote_f64` (`0xB6`).
    F32DemoteF64,
    /// `f64.convert_i32_s` (`0xB7`).
    F64ConvertI32S,
    /// `f64.convert_i32_u` (`0xB8`).
    F64ConvertI32U,
    /// `f64.convert_i64_s` (`0xB9`).
    F64ConvertI64S,
    /// `f64.convert_i64_u` (`0xBA`).
    F64ConvertI64U,
    /// `f64.promote_f32` (`0xBB`).
    F64PromoteF32,
    /// `i32.reinterpret_f32` (`0xBC`).
    I32ReinterpretF32,
    /// `i64.reinterpret_f64` (`0xBD`).
    I64ReinterpretF64,
    /// `f32.reinterpret_i32` (`0xBE`).
    F32ReinterpretI32,
    /// `f64.reinterpret_i64` (`0xBF`).
    F64ReinterpretI64,

    // ── Sign extension ───────────────────────────────────────────────────────
    /// `i32.extend8_s` (`0xC0`).
    I32Extend8S,
    /// `i32.extend16_s` (`0xC1`).
    I32Extend16S,
    /// `i64.extend8_s` (`0xC2`).
    I64Extend8S,
    /// `i64.extend16_s` (`0xC3`).
    I64Extend16S,
    /// `i64.extend32_s` (`0xC4`).
    I64Extend32S,

    // ── Saturating float-to-int (0xFC prefix) ────────────────────────────────
    /// `i32.trunc_sat_f32_s` (`0xFC 0`): NaN → 0, clamps out-of-range values.
    I32TruncSatF32S,
    /// `i32.trunc_sat_f32_u` (`0xFC 1`).
    I32TruncSatF32U,
    /// `i32.trunc_sat_f64_s` (`0xFC 2`).
    I32TruncSatF64S,
    /// `i32.trunc_sat_f64_u` (`0xFC 3`).
    I32TruncSatF64U,
    /// `i64.trunc_sat_f32_s` (`0xFC 4`).
    I64TruncSatF32S,
    /// `i64.trunc_sat_f32_u` (`0xFC 5`).
    I64TruncSatF32U,
    /// `i64.trunc_sat_f64_s` (`0xFC 6`).
    I64TruncSatF64S,
    /// `i64.trunc_sat_f64_u` (`0xFC 7`).
    I64TruncSatF64U,

    // ── Fixed-width SIMD (0xFD prefix) ───────────────────────────────────────
    /// A `0xFD`-prefixed `v128` instruction.
    Simd(SimdOp),
}

/// The prefix byte of the bulk-memory, table and saturating-truncation instructions, whose
/// sub-opcode follows as a `u32` LEB128.
pub const PREFIX_FC: u8 = 0xFC;

/// Generates the opcode tables of [`Op`] from one list per encoding shape, so the decoder,
/// the encoder and diagnostics agree byte for byte.
macro_rules! op_tables {
    (
        plain { $($pv:ident = $pb:literal => $pn:literal,)* }
        mem { $($mv:ident = $mb:literal, $mw:literal => $mn:literal,)* }
        prefixed { $($fv:ident = $fb:literal => $fname:literal,)* }
    ) => {
        impl Op {
            /// The instruction for a single-byte opcode that takes no immediates
            /// (`nop`, `end`, `i32.add`, ...); `None` for every other byte.
            pub const fn from_plain_opcode(byte: u8) -> Option<Self> {
                match byte {
                    $($pb => Some(Self::$pv),)*
                    _ => None,
                }
            }

            /// The opcode byte of an instruction without immediates; `None` for instructions
            /// with immediates or behind the `0xFC` prefix.
            pub const fn plain_opcode(&self) -> Option<u8> {
                match self {
                    $(Self::$pv => Some($pb),)*
                    _ => None,
                }
            }

            /// The load or store for opcode `byte` (`0x28..=0x3E`) with immediate `memarg`.
            pub const fn from_mem_opcode(byte: u8, memarg: MemArg) -> Option<Self> {
                match byte {
                    $($mb => Some(Self::$mv(memarg)),)*
                    _ => None,
                }
            }

            /// The opcode byte and immediate of a load or store.
            pub const fn mem_opcode(&self) -> Option<(u8, MemArg)> {
                match *self {
                    $(Self::$mv(memarg) => Some(($mb, memarg)),)*
                    _ => None,
                }
            }

            /// Bytes a load or store accesses (its natural alignment is this width, so a
            /// valid `memarg.align` satisfies `1 << align <= width`).
            pub const fn access_width(&self) -> Option<u32> {
                match self {
                    $(Self::$mv(_) => Some($mw),)*
                    _ => None,
                }
            }

            /// The `0xFC`-prefixed instruction without immediates for sub-opcode `sub`
            /// (the saturating truncations `0..=7`).
            pub const fn from_prefixed_opcode(sub: u32) -> Option<Self> {
                match sub {
                    $($fb => Some(Self::$fv),)*
                    _ => None,
                }
            }

            /// The `0xFC` sub-opcode of an instruction without immediates.
            pub const fn prefixed_opcode(&self) -> Option<u32> {
                match self {
                    $(Self::$fv => Some($fb),)*
                    _ => None,
                }
            }

            /// The text-format mnemonic (`i32.add`, `br_table`, ...).
            pub const fn name(&self) -> &'static str {
                match self {
                    $(Self::$pv => $pn,)*
                    $(Self::$mv(_) => $mn,)*
                    $(Self::$fv => $fname,)*
                    Self::Block(_) => "block",
                    Self::Loop(_) => "loop",
                    Self::If(_) => "if",
                    Self::Br(_) => "br",
                    Self::BrIf(_) => "br_if",
                    Self::BrTable { .. } => "br_table",
                    Self::Call(_) => "call",
                    Self::CallIndirect { .. } => "call_indirect",
                    Self::RefNull(_) => "ref.null",
                    Self::RefFunc(_) => "ref.func",
                    Self::SelectTyped(_) => "select",
                    Self::LocalGet(_) => "local.get",
                    Self::LocalSet(_) => "local.set",
                    Self::LocalTee(_) => "local.tee",
                    Self::GlobalGet(_) => "global.get",
                    Self::GlobalSet(_) => "global.set",
                    Self::TableGet(_) => "table.get",
                    Self::TableSet(_) => "table.set",
                    Self::TableInit { .. } => "table.init",
                    Self::ElemDrop(_) => "elem.drop",
                    Self::TableCopy { .. } => "table.copy",
                    Self::TableGrow(_) => "table.grow",
                    Self::TableSize(_) => "table.size",
                    Self::TableFill(_) => "table.fill",
                    Self::MemorySize(_) => "memory.size",
                    Self::MemoryGrow(_) => "memory.grow",
                    Self::MemoryInit { .. } => "memory.init",
                    Self::DataDrop(_) => "data.drop",
                    Self::MemoryCopy { .. } => "memory.copy",
                    Self::MemoryFill(_) => "memory.fill",
                    Self::I32Const(_) => "i32.const",
                    Self::I64Const(_) => "i64.const",
                    Self::F32Const(_) => "f32.const",
                    Self::F64Const(_) => "f64.const",
                    Self::Simd(op) => op.name(),
                }
            }
        }
    };
}

op_tables! {
    plain {
        Unreachable = 0x00 => "unreachable",
        Nop = 0x01 => "nop",
        Else = 0x05 => "else",
        End = 0x0B => "end",
        Return = 0x0F => "return",
        Drop = 0x1A => "drop",
        Select = 0x1B => "select",
        RefIsNull = 0xD1 => "ref.is_null",
        I32Eqz = 0x45 => "i32.eqz",
        I32Eq = 0x46 => "i32.eq",
        I32Ne = 0x47 => "i32.ne",
        I32LtS = 0x48 => "i32.lt_s",
        I32LtU = 0x49 => "i32.lt_u",
        I32GtS = 0x4A => "i32.gt_s",
        I32GtU = 0x4B => "i32.gt_u",
        I32LeS = 0x4C => "i32.le_s",
        I32LeU = 0x4D => "i32.le_u",
        I32GeS = 0x4E => "i32.ge_s",
        I32GeU = 0x4F => "i32.ge_u",
        I64Eqz = 0x50 => "i64.eqz",
        I64Eq = 0x51 => "i64.eq",
        I64Ne = 0x52 => "i64.ne",
        I64LtS = 0x53 => "i64.lt_s",
        I64LtU = 0x54 => "i64.lt_u",
        I64GtS = 0x55 => "i64.gt_s",
        I64GtU = 0x56 => "i64.gt_u",
        I64LeS = 0x57 => "i64.le_s",
        I64LeU = 0x58 => "i64.le_u",
        I64GeS = 0x59 => "i64.ge_s",
        I64GeU = 0x5A => "i64.ge_u",
        F32Eq = 0x5B => "f32.eq",
        F32Ne = 0x5C => "f32.ne",
        F32Lt = 0x5D => "f32.lt",
        F32Gt = 0x5E => "f32.gt",
        F32Le = 0x5F => "f32.le",
        F32Ge = 0x60 => "f32.ge",
        F64Eq = 0x61 => "f64.eq",
        F64Ne = 0x62 => "f64.ne",
        F64Lt = 0x63 => "f64.lt",
        F64Gt = 0x64 => "f64.gt",
        F64Le = 0x65 => "f64.le",
        F64Ge = 0x66 => "f64.ge",
        I32Clz = 0x67 => "i32.clz",
        I32Ctz = 0x68 => "i32.ctz",
        I32Popcnt = 0x69 => "i32.popcnt",
        I32Add = 0x6A => "i32.add",
        I32Sub = 0x6B => "i32.sub",
        I32Mul = 0x6C => "i32.mul",
        I32DivS = 0x6D => "i32.div_s",
        I32DivU = 0x6E => "i32.div_u",
        I32RemS = 0x6F => "i32.rem_s",
        I32RemU = 0x70 => "i32.rem_u",
        I32And = 0x71 => "i32.and",
        I32Or = 0x72 => "i32.or",
        I32Xor = 0x73 => "i32.xor",
        I32Shl = 0x74 => "i32.shl",
        I32ShrS = 0x75 => "i32.shr_s",
        I32ShrU = 0x76 => "i32.shr_u",
        I32Rotl = 0x77 => "i32.rotl",
        I32Rotr = 0x78 => "i32.rotr",
        I64Clz = 0x79 => "i64.clz",
        I64Ctz = 0x7A => "i64.ctz",
        I64Popcnt = 0x7B => "i64.popcnt",
        I64Add = 0x7C => "i64.add",
        I64Sub = 0x7D => "i64.sub",
        I64Mul = 0x7E => "i64.mul",
        I64DivS = 0x7F => "i64.div_s",
        I64DivU = 0x80 => "i64.div_u",
        I64RemS = 0x81 => "i64.rem_s",
        I64RemU = 0x82 => "i64.rem_u",
        I64And = 0x83 => "i64.and",
        I64Or = 0x84 => "i64.or",
        I64Xor = 0x85 => "i64.xor",
        I64Shl = 0x86 => "i64.shl",
        I64ShrS = 0x87 => "i64.shr_s",
        I64ShrU = 0x88 => "i64.shr_u",
        I64Rotl = 0x89 => "i64.rotl",
        I64Rotr = 0x8A => "i64.rotr",
        F32Abs = 0x8B => "f32.abs",
        F32Neg = 0x8C => "f32.neg",
        F32Ceil = 0x8D => "f32.ceil",
        F32Floor = 0x8E => "f32.floor",
        F32Trunc = 0x8F => "f32.trunc",
        F32Nearest = 0x90 => "f32.nearest",
        F32Sqrt = 0x91 => "f32.sqrt",
        F32Add = 0x92 => "f32.add",
        F32Sub = 0x93 => "f32.sub",
        F32Mul = 0x94 => "f32.mul",
        F32Div = 0x95 => "f32.div",
        F32Min = 0x96 => "f32.min",
        F32Max = 0x97 => "f32.max",
        F32Copysign = 0x98 => "f32.copysign",
        F64Abs = 0x99 => "f64.abs",
        F64Neg = 0x9A => "f64.neg",
        F64Ceil = 0x9B => "f64.ceil",
        F64Floor = 0x9C => "f64.floor",
        F64Trunc = 0x9D => "f64.trunc",
        F64Nearest = 0x9E => "f64.nearest",
        F64Sqrt = 0x9F => "f64.sqrt",
        F64Add = 0xA0 => "f64.add",
        F64Sub = 0xA1 => "f64.sub",
        F64Mul = 0xA2 => "f64.mul",
        F64Div = 0xA3 => "f64.div",
        F64Min = 0xA4 => "f64.min",
        F64Max = 0xA5 => "f64.max",
        F64Copysign = 0xA6 => "f64.copysign",
        I32WrapI64 = 0xA7 => "i32.wrap_i64",
        I32TruncF32S = 0xA8 => "i32.trunc_f32_s",
        I32TruncF32U = 0xA9 => "i32.trunc_f32_u",
        I32TruncF64S = 0xAA => "i32.trunc_f64_s",
        I32TruncF64U = 0xAB => "i32.trunc_f64_u",
        I64ExtendI32S = 0xAC => "i64.extend_i32_s",
        I64ExtendI32U = 0xAD => "i64.extend_i32_u",
        I64TruncF32S = 0xAE => "i64.trunc_f32_s",
        I64TruncF32U = 0xAF => "i64.trunc_f32_u",
        I64TruncF64S = 0xB0 => "i64.trunc_f64_s",
        I64TruncF64U = 0xB1 => "i64.trunc_f64_u",
        F32ConvertI32S = 0xB2 => "f32.convert_i32_s",
        F32ConvertI32U = 0xB3 => "f32.convert_i32_u",
        F32ConvertI64S = 0xB4 => "f32.convert_i64_s",
        F32ConvertI64U = 0xB5 => "f32.convert_i64_u",
        F32DemoteF64 = 0xB6 => "f32.demote_f64",
        F64ConvertI32S = 0xB7 => "f64.convert_i32_s",
        F64ConvertI32U = 0xB8 => "f64.convert_i32_u",
        F64ConvertI64S = 0xB9 => "f64.convert_i64_s",
        F64ConvertI64U = 0xBA => "f64.convert_i64_u",
        F64PromoteF32 = 0xBB => "f64.promote_f32",
        I32ReinterpretF32 = 0xBC => "i32.reinterpret_f32",
        I64ReinterpretF64 = 0xBD => "i64.reinterpret_f64",
        F32ReinterpretI32 = 0xBE => "f32.reinterpret_i32",
        F64ReinterpretI64 = 0xBF => "f64.reinterpret_i64",
        I32Extend8S = 0xC0 => "i32.extend8_s",
        I32Extend16S = 0xC1 => "i32.extend16_s",
        I64Extend8S = 0xC2 => "i64.extend8_s",
        I64Extend16S = 0xC3 => "i64.extend16_s",
        I64Extend32S = 0xC4 => "i64.extend32_s",
    }
    mem {
        I32Load = 0x28, 4 => "i32.load",
        I64Load = 0x29, 8 => "i64.load",
        F32Load = 0x2A, 4 => "f32.load",
        F64Load = 0x2B, 8 => "f64.load",
        I32Load8S = 0x2C, 1 => "i32.load8_s",
        I32Load8U = 0x2D, 1 => "i32.load8_u",
        I32Load16S = 0x2E, 2 => "i32.load16_s",
        I32Load16U = 0x2F, 2 => "i32.load16_u",
        I64Load8S = 0x30, 1 => "i64.load8_s",
        I64Load8U = 0x31, 1 => "i64.load8_u",
        I64Load16S = 0x32, 2 => "i64.load16_s",
        I64Load16U = 0x33, 2 => "i64.load16_u",
        I64Load32S = 0x34, 4 => "i64.load32_s",
        I64Load32U = 0x35, 4 => "i64.load32_u",
        I32Store = 0x36, 4 => "i32.store",
        I64Store = 0x37, 8 => "i64.store",
        F32Store = 0x38, 4 => "f32.store",
        F64Store = 0x39, 8 => "f64.store",
        I32Store8 = 0x3A, 1 => "i32.store8",
        I32Store16 = 0x3B, 2 => "i32.store16",
        I64Store8 = 0x3C, 1 => "i64.store8",
        I64Store16 = 0x3D, 2 => "i64.store16",
        I64Store32 = 0x3E, 4 => "i64.store32",
    }
    prefixed {
        I32TruncSatF32S = 0 => "i32.trunc_sat_f32_s",
        I32TruncSatF32U = 1 => "i32.trunc_sat_f32_u",
        I32TruncSatF64S = 2 => "i32.trunc_sat_f64_s",
        I32TruncSatF64U = 3 => "i32.trunc_sat_f64_u",
        I64TruncSatF32S = 4 => "i64.trunc_sat_f32_s",
        I64TruncSatF32U = 5 => "i64.trunc_sat_f32_u",
        I64TruncSatF64S = 6 => "i64.trunc_sat_f64_s",
        I64TruncSatF64U = 7 => "i64.trunc_sat_f64_u",
    }
}

impl Op {
    /// The immediate of a load or store.
    pub const fn memarg(&self) -> Option<MemArg> {
        match self.mem_opcode() {
            Some((_, memarg)) => Some(memarg),
            None => None,
        }
    }

    /// Whether this is a load (`0x28..=0x35`).
    pub const fn is_load(&self) -> bool {
        matches!(self.mem_opcode(), Some((0x28..=0x35, _)))
    }

    /// Whether this is a store (`0x36..=0x3E`).
    pub const fn is_store(&self) -> bool {
        matches!(self.mem_opcode(), Some((0x36..=0x3E, _)))
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        match self {
            Self::Block(bt) | Self::Loop(bt) | Self::If(bt) => match bt {
                BlockType::Empty => Ok(()),
                BlockType::Value(ty) => write!(f, " (result {ty})"),
                BlockType::TypeIdx(idx) => write!(f, " (type {idx})"),
            },
            Self::Br(x)
            | Self::BrIf(x)
            | Self::Call(x)
            | Self::RefFunc(x)
            | Self::LocalGet(x)
            | Self::LocalSet(x)
            | Self::LocalTee(x)
            | Self::GlobalGet(x)
            | Self::GlobalSet(x)
            | Self::TableGet(x)
            | Self::TableSet(x)
            | Self::ElemDrop(x)
            | Self::TableGrow(x)
            | Self::TableSize(x)
            | Self::TableFill(x)
            | Self::MemorySize(x)
            | Self::MemoryGrow(x)
            | Self::DataDrop(x)
            | Self::MemoryFill(x) => write!(f, " {x}"),
            Self::BrTable { targets, default } => {
                for target in targets {
                    write!(f, " {target}")?;
                }
                write!(f, " {default}")
            }
            Self::CallIndirect {
                type_idx,
                table_idx,
            } => write!(f, " {table_idx} (type {type_idx})"),
            Self::RefNull(ty) | Self::SelectTyped(ty) => write!(f, " {ty}"),
            Self::TableInit {
                elem_idx,
                table_idx,
            } => write!(f, " {table_idx} {elem_idx}"),
            Self::MemoryInit { data_idx, mem_idx } => write!(f, " {mem_idx} {data_idx}"),
            Self::TableCopy { dst, src } | Self::MemoryCopy { dst, src } => {
                write!(f, " {dst} {src}")
            }
            Self::I32Const(v) => write!(f, " {v}"),
            Self::I64Const(v) => write!(f, " {v}"),
            Self::F32Const(bits) => write!(f, " {}", f32::from_bits(*bits)),
            Self::F64Const(bits) => write!(f, " {}", f64::from_bits(*bits)),
            Self::Simd(op) => op.fmt_immediates(f),
            _ => match self.memarg() {
                Some(memarg) => fmt_memarg(f, memarg),
                None => Ok(()),
            },
        }
    }
}

/// Writes ` offset=N align=N` (the offset only when non-zero), as the text format prints a
/// load or store's immediate.
fn fmt_memarg(f: &mut fmt::Formatter<'_>, MemArg { align, offset }: MemArg) -> fmt::Result {
    if offset != 0 {
        write!(f, " offset={offset}")?;
    }
    write!(f, " align={}", 1u64 << align.min(63))
}

// ─────────────────────────────────────────────────────────────────────────────
// Validation output
// ─────────────────────────────────────────────────────────────────────────────

/// What the validator learned about one defined function; the backends size frames from it
/// before emitting a single instruction.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct ValidatedFunc {
    /// Maximum operand-stack height reached anywhere in the body.
    pub max_stack_depth: u32,
    /// Parameters plus declared locals.
    pub total_locals: u32,
    /// Type of every local, parameters first (`local_types.len() == total_locals`).
    pub local_types: Box<[ValType]>,
    /// True when the body must be assumed to make a call for frame-elision purposes.
    /// Includes optional runtime helper fallbacks, but not out-of-line trap stubs.
    pub has_calls: bool,
    /// True when a parameter, local or operand of the body is `v128`: the backends then give
    /// every local and operand a 16-byte frame slot.
    pub uses_v128: bool,
}

/// The validator's summary of a whole module.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct ValidatedModule {
    /// One entry per defined function, in [`Module::funcs`] order.
    pub funcs: Box<[ValidatedFunc]>,
    /// Per function index (imports included): whether it is declared for `ref.func` (it
    /// appears in an element segment, a global initialiser, or an export).
    pub declared_funcs: Box<[bool]>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Traps
// ─────────────────────────────────────────────────────────────────────────────

/// Why execution trapped. The discriminant is ABI: AOT code passes it to `wasm_raise_trap`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u32)]
pub enum TrapCode {
    /// `unreachable` executed.
    Unreachable = 1,
    /// Integer division or remainder by zero.
    IntDivideByZero = 2,
    /// Signed division overflow (`INT_MIN / -1`) or out-of-range trapping float-to-int.
    IntOverflow = 3,
    /// Trapping float-to-int conversion of NaN.
    InvalidConversionToInt = 4,
    /// Memory access, `memory.init`/`copy`/`fill` or active data segment out of bounds.
    MemoryOutOfBounds = 5,
    /// Table access, `table.*` bulk op, active element segment or `call_indirect` index out
    /// of bounds.
    TableOutOfBounds = 6,
    /// `call_indirect` callee signature differs from the expected type.
    IndirectCallTypeMismatch = 7,
    /// `call_indirect` through a null table slot.
    IndirectCallNull = 8,
    /// The native stack limit was reached.
    StackOverflow = 9,
    /// A host function failed (a host exception may be pending).
    HostError = 10,
    /// WASI `proc_exit`; the exit code travels in [`Trap::detail`].
    ProcExit = 11,
}

impl TrapCode {
    /// The trap code for a raw ABI value; `None` for unknown values (including `0`, which
    /// means "no trap").
    pub const fn from_u32(code: u32) -> Option<Self> {
        Some(match code {
            1 => Self::Unreachable,
            2 => Self::IntDivideByZero,
            3 => Self::IntOverflow,
            4 => Self::InvalidConversionToInt,
            5 => Self::MemoryOutOfBounds,
            6 => Self::TableOutOfBounds,
            7 => Self::IndirectCallTypeMismatch,
            8 => Self::IndirectCallNull,
            9 => Self::StackOverflow,
            10 => Self::HostError,
            11 => Self::ProcExit,
            _ => return None,
        })
    }

    /// The raw ABI value.
    pub const fn to_u32(self) -> u32 {
        self as u32
    }

    /// The message the specification's test suite expects for this trap.
    pub const fn message(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::IntDivideByZero => "integer divide by zero",
            Self::IntOverflow => "integer overflow",
            Self::InvalidConversionToInt => "invalid conversion to integer",
            Self::MemoryOutOfBounds => "out of bounds memory access",
            Self::TableOutOfBounds => "out of bounds table access",
            Self::IndirectCallTypeMismatch => "indirect call type mismatch",
            Self::IndirectCallNull => "uninitialized element",
            Self::StackOverflow => "call stack exhausted",
            Self::HostError => "host function error",
            Self::ProcExit => "process exit",
        }
    }
}

impl fmt::Display for TrapCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// A runtime trap: the reason, a code-specific payload, and a human-readable message.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Trap {
    /// Why execution trapped.
    pub code: TrapCode,
    /// Code-specific payload: the exit code for [`TrapCode::ProcExit`], otherwise usually 0.
    pub detail: u32,
    /// Human-readable description (defaults to [`TrapCode::message`]).
    pub message: Box<str>,
}

impl Trap {
    /// A trap with the default message and no detail.
    pub fn new(code: TrapCode) -> Self {
        Self::with_detail(code, 0)
    }

    /// A trap with the default message and a payload; [`TrapCode::ProcExit`] mentions the
    /// exit code in its message.
    pub fn with_detail(code: TrapCode, detail: u32) -> Self {
        let message: Box<str> = match code {
            TrapCode::ProcExit => format!("process exited with code {}", detail as i32).into(),
            _ => code.message().into(),
        };
        Self {
            code,
            detail,
            message,
        }
    }

    /// A trap with a custom message.
    pub fn with_message(code: TrapCode, detail: u32, message: impl Into<Box<str>>) -> Self {
        Self {
            code,
            detail,
            message: message.into(),
        }
    }

    /// The trap recorded in a `TrapBuf` (`trap_code`, `trap_detail`); unknown codes become
    /// [`TrapCode::HostError`] with a message naming the raw value.
    pub fn from_raw(code: u32, detail: u32) -> Self {
        match TrapCode::from_u32(code) {
            Some(code) => Self::with_detail(code, detail),
            None => Self::with_message(
                TrapCode::HostError,
                detail,
                format!("unknown trap code {code}"),
            ),
        }
    }

    /// The WASI exit code if this trap is a `proc_exit`.
    pub const fn exit_code(&self) -> Option<i32> {
        match self.code {
            TrapCode::ProcExit => Some(self.detail as i32),
            _ => None,
        }
    }
}

impl From<TrapCode> for Trap {
    fn from(code: TrapCode) -> Self {
        Self::new(code)
    }
}

impl fmt::Display for Trap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Trap {}

// ─────────────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────────────

/// A malformed binary.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DecodeError {
    /// Byte offset in the binary where decoding failed.
    pub offset: usize,
    /// What was wrong (for example `unexpected end`, `integer representation too long`).
    pub message: Box<str>,
}

impl DecodeError {
    /// An error at `offset`.
    pub fn new(offset: usize, message: impl Into<Box<str>>) -> Self {
        Self {
            offset,
            message: message.into(),
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed module at byte {:#x}: {}", self.offset, self.message)
    }
}

impl std::error::Error for DecodeError {}

/// A well-formed but invalid module.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ValidateError {
    /// Function index (imports included) whose body is invalid; `None` for module-level
    /// errors.
    pub func: Option<u32>,
    /// Index into that function's [`FunctionBody::ops`] of the offending instruction.
    pub op_index: Option<usize>,
    /// What was wrong (for example `type mismatch`, `unknown local 7`).
    pub message: Box<str>,
}

impl ValidateError {
    /// A module-level error.
    pub fn new(message: impl Into<Box<str>>) -> Self {
        Self {
            func: None,
            op_index: None,
            message: message.into(),
        }
    }

    /// An error at instruction `op_index` of function `func`.
    pub fn in_func(func: u32, op_index: usize, message: impl Into<Box<str>>) -> Self {
        Self {
            func: Some(func),
            op_index: Some(op_index),
            message: message.into(),
        }
    }
}

impl fmt::Display for ValidateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid module")?;
        if let Some(func) = self.func {
            write!(f, " in function {func}")?;
        }
        if let Some(op) = self.op_index {
            write!(f, " at instruction {op}")?;
        }
        write!(f, ": {}", self.message)
    }
}

impl std::error::Error for ValidateError {}

/// Code generation or executable-memory failure.
#[derive(Debug)]
pub enum CompileError {
    /// An arm64 encoder rejected an operand.
    Arm64Emit {
        /// Function index being compiled, if any.
        func: Option<u32>,
        /// The encoder's error.
        error: isa::arm64::EmitError,
    },
    /// An x86-64 encoder rejected an operand.
    X64Emit {
        /// Function index being compiled, if any.
        func: Option<u32>,
        /// The encoder's error.
        error: isa::x64::EmitError,
    },
    /// A function or the whole module exceeds the reach of branches or the executable area.
    CodeTooLarge {
        /// Function index whose code is too large; `None` for the module as a whole.
        func: Option<u32>,
    },
    /// A construct the backend or the host does not support.
    Unsupported {
        /// Function index being compiled, if any.
        func: Option<u32>,
        /// What is unsupported.
        message: Box<str>,
    },
    /// Executable memory could not be mapped, written or protected.
    Mcode(McodeError),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn in_func(f: &mut fmt::Formatter<'_>, func: Option<u32>) -> fmt::Result {
            match func {
                Some(func) => write!(f, " in function {func}"),
                None => Ok(()),
            }
        }
        match self {
            Self::Arm64Emit { func, error } => {
                f.write_str("arm64 code generation failed")?;
                in_func(f, *func)?;
                write!(f, ": {error:?}")
            }
            Self::X64Emit { func, error } => {
                f.write_str("x86-64 code generation failed")?;
                in_func(f, *func)?;
                write!(f, ": {error:?}")
            }
            Self::CodeTooLarge { func } => {
                f.write_str("code too large")?;
                in_func(f, *func)
            }
            Self::Unsupported { func, message } => {
                f.write_str("unsupported")?;
                in_func(f, *func)?;
                write!(f, ": {message}")
            }
            Self::Mcode(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CompileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mcode(error) => Some(error),
            _ => None,
        }
    }
}

impl From<McodeError> for CompileError {
    fn from(error: McodeError) -> Self {
        Self::Mcode(error)
    }
}

/// Instantiation failure: imports that are missing or do not match, or resources that could
/// not be provided.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum LinkError {
    /// No value was provided for an import.
    MissingImport {
        /// Import module name.
        module: Box<str>,
        /// Import field name.
        name: Box<str>,
    },
    /// The provided value has the wrong kind or an incompatible type.
    IncompatibleImport {
        /// Import module name.
        module: Box<str>,
        /// Import field name.
        name: Box<str>,
        /// What does not match (for example `expected (i32) -> (), got () -> ()`).
        reason: Box<str>,
    },
    /// Memory, tables or other instance resources could not be allocated.
    ResourceExhausted(Box<str>),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingImport { module, name } => write!(f, "unknown import {module}.{name}"),
            Self::IncompatibleImport {
                module,
                name,
                reason,
            } => write!(f, "incompatible import type for {module}.{name}: {reason}"),
            Self::ResourceExhausted(what) => write!(f, "cannot allocate {what}"),
        }
    }
}

impl std::error::Error for LinkError {}

/// Any failure of the `WebAssembly` pipeline.
#[derive(Debug)]
pub enum WasmError {
    /// Malformed binary.
    Decode(DecodeError),
    /// Invalid module.
    Validate(ValidateError),
    /// Code generation failure.
    Compile(CompileError),
    /// Instantiation failure.
    Link(LinkError),
    /// Runtime trap (including traps of the start function).
    Trap(Trap),
    /// I/O failure (reading a `.wasm` file).
    Io(std::io::Error),
}

impl fmt::Display for WasmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(f, "{error}"),
            Self::Validate(error) => write!(f, "{error}"),
            Self::Compile(error) => write!(f, "{error}"),
            Self::Link(error) => write!(f, "{error}"),
            Self::Trap(trap) => write!(f, "wasm trap: {trap}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for WasmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Validate(error) => Some(error),
            Self::Compile(error) => Some(error),
            Self::Link(error) => Some(error),
            Self::Trap(trap) => Some(trap),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<DecodeError> for WasmError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

impl From<ValidateError> for WasmError {
    fn from(error: ValidateError) -> Self {
        Self::Validate(error)
    }
}

impl From<CompileError> for WasmError {
    fn from(error: CompileError) -> Self {
        Self::Compile(error)
    }
}

impl From<LinkError> for WasmError {
    fn from(error: LinkError) -> Self {
        Self::Link(error)
    }
}

impl From<Trap> for WasmError {
    fn from(trap: Trap) -> Self {
        Self::Trap(trap)
    }
}

impl From<std::io::Error> for WasmError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Compilation target and output
// ─────────────────────────────────────────────────────────────────────────────

/// The instruction set a module is compiled for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TargetArch {
    /// `AArch64` (AAPCS64, Darwin and Linux).
    Arm64,
    /// x86-64 (System V).
    X64,
}

impl TargetArch {
    /// The architecture of the running process (arm64 on hosts that are not x86-64).
    pub const fn host() -> Self {
        if cfg!(target_arch = "x86_64") {
            Self::X64
        } else {
            Self::Arm64
        }
    }

    /// Short name (`arm64`, `x86-64`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X64 => "x86-64",
        }
    }
}

impl Default for TargetArch {
    /// [`TargetArch::host`].
    fn default() -> Self {
        Self::host()
    }
}

impl fmt::Display for TargetArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The target architecture plus the optional extensions code may use.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ArchFeatures {
    /// Baseline `AArch64` (NEON is architectural).
    Arm64,
    /// x86-64 with these extensions (SSE2 is architectural).
    X64(CpuFeatures),
}

impl ArchFeatures {
    /// The features of the running CPU.
    pub fn host() -> Self {
        match TargetArch::host() {
            TargetArch::Arm64 => Self::Arm64,
            TargetArch::X64 => Self::X64(CpuFeatures::detect()),
        }
    }

    /// The architecture these features belong to.
    pub const fn arch(self) -> TargetArch {
        match self {
            Self::Arm64 => TargetArch::Arm64,
            Self::X64(_) => TargetArch::X64,
        }
    }
}

/// A backend's output: position-independent machine code for every defined function and
/// export trampoline, ready to be copied into executable memory in one piece.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct CompiledArtifact {
    /// Contiguous machine code for all defined functions, trampolines, jump tables and
    /// constant pools; each function starts 16-byte aligned.
    pub code: Vec<u8>,
    /// Byte offset in `code` of defined function `i` (indexed like [`Module::funcs`]).
    pub func_offsets: Vec<usize>,
    /// Byte length of defined function `i` (for disassembly and the perf map).
    pub func_sizes: Vec<usize>,
    /// Byte offset in `code` of the export trampoline (`WasmTrampolineFn`) for type index
    /// `t` of [`Module::types`]; one per type, so `trampoline_offsets.len() == types.len()`.
    pub trampoline_offsets: Vec<usize>,
    /// Architecture the code was generated for.
    pub arch: TargetArch,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_opcode_table_round_trips() {
        let mut count = 0;
        for byte in 0..=u8::MAX {
            if let Some(op) = Op::from_plain_opcode(byte) {
                assert_eq!(op.plain_opcode(), Some(byte), "{op:?}");
                count += 1;
            }
        }
        // 8 control/parametric/reference + 128 numeric (0x45..=0xC4).
        assert_eq!(count, 136);
    }

    #[test]
    fn memory_and_prefixed_tables_round_trip() {
        let memarg = MemArg {
            align: 1,
            offset: 7,
        };
        let mut count = 0;
        for byte in 0..=u8::MAX {
            if let Some(op) = Op::from_mem_opcode(byte, memarg) {
                assert_eq!(op.mem_opcode(), Some((byte, memarg)));
                assert_ne!(op.is_load(), op.is_store());
                count += 1;
            }
        }
        assert_eq!(count, 23);
        for sub in 0..8 {
            let op = Op::from_prefixed_opcode(sub).expect("saturating truncation");
            assert_eq!(op.prefixed_opcode(), Some(sub));
        }
        assert_eq!(Op::from_prefixed_opcode(8), None);
    }

    #[test]
    fn val_type_bytes_round_trip() {
        for ty in [
            ValType::I32,
            ValType::I64,
            ValType::F32,
            ValType::F64,
            ValType::FuncRef,
            ValType::ExternRef,
        ] {
            assert_eq!(ValType::from_byte(ty.to_byte()), Some(ty));
            assert_eq!(ty.singleton(), &[ty]);
        }
        assert_eq!(ValType::from_byte(0x40), None);
    }

    #[test]
    fn trap_codes_round_trip() {
        assert_eq!(TrapCode::from_u32(0), None);
        for raw in 1..=11 {
            let code = TrapCode::from_u32(raw).expect("known code");
            assert_eq!(code.to_u32(), raw);
        }
        assert_eq!(TrapCode::from_u32(12), None);
        assert_eq!(Trap::from_raw(11, 42).exit_code(), Some(42));
        assert_eq!(Trap::from_raw(99, 0).code, TrapCode::HostError);
    }

    #[test]
    fn module_index_spaces_count_imports_first() {
        let module = Module {
            types: vec![
                FuncType::new(&[ValType::I32], &[]),
                FuncType::new(&[], &[ValType::I64, ValType::F32]),
            ],
            imports: vec![
                Import {
                    module: "env".into(),
                    name: "g".into(),
                    kind: ImportKind::Global(GlobalType {
                        val_type: ValType::I32,
                        mutable: false,
                    }),
                },
                Import {
                    module: "env".into(),
                    name: "f".into(),
                    kind: ImportKind::Func(0),
                },
            ],
            funcs: vec![1],
            bodies: vec![FunctionBody::default()],
            ..Module::default()
        };
        assert_eq!(module.num_imported_funcs(), 1);
        assert_eq!(module.num_funcs(), 2);
        assert_eq!(module.func_type_idx(0), Some(0));
        assert_eq!(module.func_type_idx(1), Some(1));
        assert_eq!(module.func_type_idx(2), None);
        assert_eq!(module.defined_func_idx(0), None);
        assert_eq!(module.defined_func_idx(1), Some(0));
        assert_eq!(
            module.block_signature(BlockType::TypeIdx(1)),
            Some((&[][..], &[ValType::I64, ValType::F32][..]))
        );
        assert_eq!(
            module.block_signature(BlockType::Value(ValType::F64)),
            Some((&[][..], &[ValType::F64][..]))
        );
    }
}
