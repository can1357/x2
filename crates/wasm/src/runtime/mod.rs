//! The embedding API: compile a binary with an [`Engine`] into a [`CompiledModule`], link it
//! against [`Imports`] into an [`Instance`], and call its exports.
//!
//! - [`Engine::compile`] decodes, validates and compiles for the host CPU, then commits the
//!   whole module's machine code into one executable `jit::mcode::McodeArea` owned by the
//!   [`CompiledModule`] (shared by every instance of it).
//! - [`Instance::new`] type-checks every import, allocates the module's own memories, tables
//!   and globals, builds the instance's [`helpers::InstanceRuntime`] (whose `VmCtx` the
//!   compiled code pins), applies active element and data segments and runs the start
//!   function.
//! - [`Instance::call`] takes `&self`: nothing is borrowed across the call into
//!   `WebAssembly`, so a host function may re-enter the same instance (host → `WebAssembly`
//!   → host → same `WebAssembly` instance) without any `RefCell` conflict.
//!
//! Signatures are compared by canonical ids from one process-wide [`TypeRegistry`], so
//! `call_indirect` across instances of different modules (even from different engines)
//! matches structurally equal types.

pub mod helpers;
pub mod memory;
pub mod table;
pub mod vmctx;

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr::{self, NonNull};
use std::collections::HashMap;
use std::io;
use std::rc::Rc;
use std::sync::{LazyLock, Mutex, PoisonError};

use jit::mcode::{CODE_ALIGN, McodeArea};

pub use self::memory::LinearMemory;
pub use self::table::Table;
pub use self::vmctx::{HostCallback, HostCaller, HostFuncEntry, HostTrap, TableEntry, VmCtx, WasmVal};

use self::helpers::InstanceRuntime;
use self::vmctx::{ImportFunc, low_word};
use crate::compile;
use crate::decode::decode_module;
use crate::trap::{self, WasmTrampolineFn};
use crate::types::{
    ArchFeatures, CompileError, CompiledArtifact, DataMode, ElemItem, ElemMode, ElemSegment, Export,
    ExportKind, FuncType, GlobalType, Import, ImportKind, InitExpr, Limits, LinkError, Module,
    TargetArch, Trap, TrapCode, ValidatedModule, WasmError, raw_words,
};
use crate::validate::validate_module;
use crate::wasi::{self, WasiCtx};

/// Smallest executable area mapped for a module (one area per [`CompiledModule`]).
const MIN_CODE_AREA: usize = 64 << 10;

/// An embedder misuse (wrong argument count or type, unknown export, immutable global),
/// reported as [`WasmError::Io`] with [`io::ErrorKind::InvalidInput`].
fn invalid_input(message: String) -> WasmError {
    WasmError::Io(io::Error::new(io::ErrorKind::InvalidInput, message))
}

// ─────────────────────────────────────────────────────────────────────────────
// Canonical signature ids
// ─────────────────────────────────────────────────────────────────────────────

/// Structural [`FuncType`] interning: equal signatures get the same canonical `u32` id, the
/// value `call_indirect` compares against [`TableEntry::type_id`].
///
/// There is one registry per process ([`TypeRegistry::global`]), so ids agree across every
/// engine, module and host function. Ids start at 1; 0 never names a signature.
#[derive(Debug)]
pub struct TypeRegistry {
    ids: Mutex<HashMap<FuncType, u32>>,
}

impl TypeRegistry {
    /// The process-wide registry.
    pub fn global() -> &'static Self {
        static GLOBAL: LazyLock<TypeRegistry> = LazyLock::new(|| TypeRegistry {
            ids: Mutex::new(HashMap::new()),
        });
        &GLOBAL
    }

    /// The canonical id of `ty`, assigning the next free one on first sight.
    pub fn intern(&self, ty: &FuncType) -> u32 {
        let mut ids = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(&id) = ids.get(ty) {
            return id;
        }
        let id = u32::try_from(ids.len() + 1).unwrap_or(u32::MAX);
        ids.insert(ty.clone(), id);
        id
    }

    /// Number of distinct signatures interned so far.
    pub fn len(&self) -> usize {
        self.ids.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether no signature was interned yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Engine
// ─────────────────────────────────────────────────────────────────────────────

/// Compiles `WebAssembly` binaries; cheap to create and copy.
#[derive(Clone, Copy, Debug)]
pub struct Engine {
    types: &'static TypeRegistry,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// An engine compiling for the running CPU.
    pub fn new() -> Self {
        Self {
            types: TypeRegistry::global(),
        }
    }

    /// The registry that canonicalises signatures.
    pub const fn types(&self) -> &'static TypeRegistry {
        self.types
    }

    /// Decodes, validates and compiles `bytes` for the host, committing the code to
    /// executable memory.
    ///
    /// # Errors
    /// [`WasmError::Decode`], [`WasmError::Validate`] or [`WasmError::Compile`].
    pub fn compile(&self, bytes: &[u8]) -> Result<CompiledModule, WasmError> {
        let module = decode_module(bytes)?;
        let validated = validate_module(&module)?;
        let artifact = compile::compile_host(&module, &validated)?;
        CompiledModule::commit(self, module, validated, &artifact)
    }

    /// Decodes, validates and compiles `bytes` for any target without making the code
    /// executable (cross-architecture code generation and disassembly).
    ///
    /// # Errors
    /// [`WasmError::Decode`], [`WasmError::Validate`] or [`WasmError::Compile`].
    pub fn compile_for(
        &self,
        bytes: &[u8],
        arch: TargetArch,
        features: ArchFeatures,
    ) -> Result<(Module, CompiledArtifact), WasmError> {
        let module = decode_module(bytes)?;
        let validated = validate_module(&module)?;
        let artifact = compile::compile_for_target(&module, &validated, arch, features)?;
        Ok((module, artifact))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CompiledModule
// ─────────────────────────────────────────────────────────────────────────────

struct CompiledModuleInner {
    module: Module,
    validated: ValidatedModule,
    /// Canonical signature id per type index.
    type_ids: Box<[u32]>,
    artifact_func_offsets: Box<[usize]>,
    artifact_func_sizes: Box<[usize]>,
    artifact_trampoline_offsets: Box<[usize]>,
    /// Owns the executable code (`None` for a module without any code).
    mcode: Option<McodeArea>,
    /// First byte of the committed code inside `mcode` (null when there is none).
    code_base: *const u8,
    code_len: usize,
    arch: TargetArch,
}

/// A compiled module whose code is executable on this host. Clones share the code; every
/// [`Instance`] keeps it alive.
#[derive(Clone)]
pub struct CompiledModule {
    inner: Rc<CompiledModuleInner>,
}

impl CompiledModule {
    /// Copies `artifact`'s code into a fresh executable area and registers its functions
    /// with the profiler.
    fn commit(
        engine: &Engine,
        module: Module,
        validated: ValidatedModule,
        artifact: &CompiledArtifact,
    ) -> Result<Self, WasmError> {
        let code = &artifact.code;
        let (mcode, code_base) = if code.is_empty() {
            (None, ptr::null())
        } else {
            // `CODE_ALIGN` spare bytes let the code start be aligned down.
            // Serialise `McodeArea::new` across threads so concurrent compilations on macOS
            // do not race over each other's unmapped `MAP_JIT` reservation hint.
            static MCODE_NEW_LOCK: Mutex<()> = Mutex::new(());
            let needed = code.len() + CODE_ALIGN;
            let area_size = needed.max(MIN_CODE_AREA);
            let mut area = {
                let _guard = MCODE_NEW_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                let mut attempts = 0;
                loop {
                    match McodeArea::new(area_size) {
                        Ok(area) => break area,
                        Err(_) if attempts < 4 => attempts += 1,
                        Err(err) => return Err(CompileError::from(err).into()),
                    }
                }
            };
            let mut reservation = area.reserve_for(needed).map_err(CompileError::from)?;
            let buffer = reservation.buffer();
            // Functions are 16-byte aligned relative to the code start; keep them aligned in
            // absolute terms too.
            let start = (buffer.len() - code.len()) / CODE_ALIGN * CODE_ALIGN;
            buffer[start..start + code.len()].copy_from_slice(code);
            let base = reservation.commit(start).map_err(CompileError::from)?;
            (Some(area), base)
        };
        let type_ids = module.types.iter().map(|ty| engine.types.intern(ty)).collect();
        let compiled = Self {
            inner: Rc::new(CompiledModuleInner {
                module,
                validated,
                type_ids,
                artifact_func_offsets: artifact.func_offsets.clone().into_boxed_slice(),
                artifact_func_sizes: artifact.func_sizes.clone().into_boxed_slice(),
                artifact_trampoline_offsets: artifact.trampoline_offsets.clone().into_boxed_slice(),
                mcode,
                code_base,
                code_len: code.len(),
                arch: artifact.arch,
            }),
        };
        if jit::perf::enabled() {
            compiled.register_perf();
        }
        Ok(compiled)
    }

    /// Tells the profiler about every function and trampoline.
    fn register_perf(&self) {
        let inner = &*self.inner;
        let code = self.code();
        let num_imported = inner.module.num_imported_funcs();
        for (defined, (&offset, &size)) in inner
            .artifact_func_offsets
            .iter()
            .zip(&inner.artifact_func_sizes)
            .enumerate()
        {
            let func_idx = (num_imported + defined) as u32;
            let name = match inner.module.func_name(func_idx) {
                Some(name) => format!("wasm::{name}"),
                None => format!("wasm::func_{func_idx}"),
            };
            jit::perf::code_loaded_bare(&name, &code[offset..offset + size]);
        }
        for (type_idx, &offset) in inner.artifact_trampoline_offsets.iter().enumerate() {
            let end = inner
                .artifact_func_offsets
                .iter()
                .chain(inner.artifact_trampoline_offsets.iter())
                .copied()
                .filter(|&start| start > offset)
                .min()
                .unwrap_or(code.len());
            jit::perf::code_loaded_bare(&format!("wasm::trampoline_{type_idx}"), &code[offset..end]);
        }
    }

    /// The committed machine code.
    fn code(&self) -> &[u8] {
        if self.inner.mcode.is_none() {
            return &[];
        }
        // SAFETY: `code_base .. code_base + code_len` was committed into `mcode`, which stays
        // mapped (and readable) as long as `self.inner` lives.
        unsafe { core::slice::from_raw_parts(self.inner.code_base, self.inner.code_len) }
    }

    /// The decoded module.
    pub fn module(&self) -> &Module {
        &self.inner.module
    }

    /// The validator's summary.
    pub fn validated(&self) -> &ValidatedModule {
        &self.inner.validated
    }

    /// The module's imports, in index-space order.
    pub fn imports(&self) -> &[Import] {
        &self.inner.module.imports
    }

    /// The module's exports.
    pub fn exports(&self) -> &[Export] {
        &self.inner.module.exports
    }

    /// Architecture the code was compiled for (always the host's).
    pub fn arch(&self) -> TargetArch {
        self.inner.arch
    }

    /// The assembly listing of every function and trampoline (`x2 --wasm-dump=asm`).
    pub fn dump_asm(&self) -> String {
        let inner = &*self.inner;
        compile::disassemble_code(
            &inner.module,
            self.code(),
            &inner.artifact_func_offsets,
            &inner.artifact_func_sizes,
            &inner.artifact_trampoline_offsets,
            inner.arch,
            inner.code_base.addr() as u64,
        )
    }

    /// Bytes of machine code.
    pub fn code_size(&self) -> usize {
        self.inner.code_len
    }

    /// The canonical signature id of type index `type_idx`.
    pub fn type_id(&self, type_idx: usize) -> u32 {
        self.inner.type_ids[type_idx]
    }

    /// The canonical signature id of every type index.
    pub fn type_ids(&self) -> &[u32] {
        &self.inner.type_ids
    }

    /// The native entry of defined function `defined_idx` (internal calling convention).
    pub fn func_ptr(&self, defined_idx: usize) -> *const u8 {
        self.inner
            .code_base
            .wrapping_add(self.inner.artifact_func_offsets[defined_idx])
    }

    /// The export trampoline for type index `type_idx` (see [`crate::trap::enter_wasm`]):
    /// `args_and_results[..params]` in, `args_and_results[max(params, results)]` = callee
    /// entry, `args_and_results[..results]` out.
    pub fn trampoline_ptr(&self, type_idx: usize) -> WasmTrampolineFn {
        let offset = self.inner.artifact_trampoline_offsets[type_idx];
        assert!(offset < self.inner.code_len, "trampoline outside the module's code");
        let addr = self.inner.code_base.wrapping_add(offset);
        // SAFETY: `addr` lies inside the committed, executable code of a host-architecture
        // artifact, where the backend placed a function with the `WasmTrampolineFn` ABI.
        unsafe { core::mem::transmute::<*const u8, WasmTrampolineFn>(addr) }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Globals and external values
// ─────────────────────────────────────────────────────────────────────────────

/// A global's shared value cell: the handle exported by an instance, or created by the host
/// to be imported. Clones refer to the same cell.
#[derive(Clone, Debug)]
pub struct Global {
    ty: GlobalType,
    cell: Rc<Cell<u128>>,
}

impl Global {
    /// A new global of type `ty` holding `val`.
    ///
    /// # Errors
    /// When `val` is not of `ty.val_type`.
    pub fn new(ty: GlobalType, val: WasmVal) -> Result<Self, WasmError> {
        if val.val_type() != ty.val_type {
            return Err(invalid_input(format!(
                "global of type {} cannot hold a {} value",
                ty.val_type,
                val.val_type()
            )));
        }
        Ok(Self {
            ty,
            cell: Rc::new(Cell::new(val.to_bits())),
        })
    }

    /// Its type.
    pub const fn ty(&self) -> GlobalType {
        self.ty
    }

    /// The current value.
    pub fn get(&self) -> WasmVal {
        WasmVal::from_bits(self.ty.val_type, self.cell.get())
    }

    /// Stores `val`.
    ///
    /// # Errors
    /// When the global is immutable or `val` has another type.
    pub fn set(&self, val: WasmVal) -> Result<(), WasmError> {
        if !self.ty.mutable {
            return Err(invalid_input("cannot set an immutable global".into()));
        }
        if val.val_type() != self.ty.val_type {
            return Err(invalid_input(format!(
                "global of type {} cannot hold a {} value",
                self.ty.val_type,
                val.val_type()
            )));
        }
        self.cell.set(val.to_bits());
        Ok(())
    }

    /// The 16-byte value cell compiled code reads and writes (layout: [`VmCtx::globals`]).
    pub fn as_ptr(&self) -> *mut u128 {
        self.cell.as_ptr()
    }
}

/// A function compiled from `WebAssembly`, as exported by an instance. Holding it keeps that
/// instance alive.
#[derive(Clone)]
pub struct WasmFunc {
    code_ptr: *const u8,
    vmctx: *mut VmCtx,
    type_id: u32,
    func_type: FuncType,
    trampoline: WasmTrampolineFn,
    owner: Rc<InstanceInner>,
}

impl WasmFunc {
    /// Native entry (internal calling convention).
    pub const fn code_ptr(&self) -> *const u8 {
        self.code_ptr
    }

    /// The owning instance's context.
    pub const fn vmctx(&self) -> *mut VmCtx {
        self.vmctx
    }

    /// Canonical signature id.
    pub const fn type_id(&self) -> u32 {
        self.type_id
    }

    /// Signature.
    pub const fn func_type(&self) -> &FuncType {
        &self.func_type
    }

    /// The owning module's export trampoline for this signature.
    pub const fn trampoline(&self) -> WasmTrampolineFn {
        self.trampoline
    }

    /// The owning instance.
    pub fn instance(&self) -> Instance {
        Instance {
            inner: Rc::clone(&self.owner),
        }
    }
}

/// A function that can be imported or exported.
#[derive(Clone)]
pub enum ExportedFunc {
    /// A `WebAssembly` function of some instance.
    Wasm(WasmFunc),
    /// A host function.
    Host(Rc<HostFuncEntry>),
}

impl ExportedFunc {
    /// A host function with signature `ty`.
    pub fn host(ty: FuncType, callback: HostCallback) -> Self {
        Self::Host(Rc::new(HostFuncEntry { ty, callback }))
    }

    /// Its signature.
    pub fn func_type(&self) -> &FuncType {
        match self {
            Self::Wasm(func) => &func.func_type,
            Self::Host(entry) => &entry.ty,
        }
    }
}

/// A value an import can be satisfied with, or an export yields.
#[derive(Clone)]
pub enum ExternVal {
    /// A function.
    Func(ExportedFunc),
    /// A linear memory.
    Memory(Rc<RefCell<LinearMemory>>),
    /// A table.
    Table(Rc<RefCell<Table>>),
    /// A global.
    Global(Global),
}

impl ExternVal {
    /// The kind keyword (`func`, `memory`, `table`, `global`).
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Func(_) => "func",
            Self::Memory(_) => "memory",
            Self::Table(_) => "table",
            Self::Global(_) => "global",
        }
    }
}

/// The kind keyword of an import.
const fn import_kind_name(kind: ImportKind) -> &'static str {
    match kind {
        ImportKind::Func(_) => "func",
        ImportKind::Table(_) => "table",
        ImportKind::Memory(_) => "memory",
        ImportKind::Global(_) => "global",
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Imports
// ─────────────────────────────────────────────────────────────────────────────

/// The values available to satisfy imports, by `(module, name)`.
#[derive(Clone, Default)]
pub struct Imports {
    map: HashMap<(String, String), ExternVal>,
}

impl Imports {
    /// No values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Provides `val` as `module.name`, replacing any previous value.
    pub fn define(&mut self, module: &str, name: &str, val: ExternVal) {
        self.map.insert((module.to_owned(), name.to_owned()), val);
    }

    /// Provides the host function `callback` with signature `ty` as `module.name`.
    pub fn define_func(&mut self, module: &str, name: &str, ty: FuncType, callback: HostCallback) {
        self.define(module, name, ExternVal::Func(ExportedFunc::host(ty, callback)));
    }

    /// Provides every WASI preview1 function bound to `ctx`.
    pub fn define_wasi(&mut self, ctx: &WasiCtx) {
        for (module, name, ty, callback) in wasi::wasi_imports(ctx) {
            self.define_func(module, name, ty, callback);
        }
    }

    /// The value provided as `module.name`.
    pub fn get(&self, module: &str, name: &str) -> Option<&ExternVal> {
        self.map.get(&(module.to_owned(), name.to_owned()))
    }

    /// Number of values provided.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether no value is provided.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Instance
// ─────────────────────────────────────────────────────────────────────────────

struct InstanceInner {
    module: CompiledModule,
    /// From `Box::into_raw`; freed in `Drop`. Accessed only through short-lived references,
    /// never held across a call into `WebAssembly` (runtime helpers take their own).
    runtime: NonNull<InstanceRuntime>,
    /// The runtime's `VmCtx` (its own heap allocation, never moved).
    vmctx: *mut VmCtx,
    /// What each imported function resolved to; keeps exporting instances alive.
    imported_funcs: Box<[ExportedFunc]>,
}

impl Drop for InstanceInner {
    fn drop(&mut self) {
        // SAFETY: `runtime` came from `Box::into_raw` and is freed only here; no compiled code
        // of this instance runs (every running call holds a reference to the instance).
        drop(unsafe { Box::from_raw(self.runtime.as_ptr()) });
    }
}

/// A live instance: its memories, tables, globals and the context its compiled code runs
/// with. Clones refer to the same instance.
#[derive(Clone)]
pub struct Instance {
    inner: Rc<InstanceInner>,
}

/// Evaluates a constant expression against a runtime whose function records and globals
/// (at least those the expression may reference) are in place, to the bit pattern of its
/// value ([`WasmVal::to_bits`]).
fn eval_const(expr: InitExpr, rt: &InstanceRuntime) -> u128 {
    match expr {
        InitExpr::I32Const(v) => WasmVal::I32(v).to_bits(),
        InitExpr::I64Const(v) => WasmVal::I64(v).to_bits(),
        InitExpr::F32Const(bits) => u128::from(bits),
        InitExpr::F64Const(bits) => u128::from(bits),
        InitExpr::V128Const(bytes) => u128::from_le_bytes(bytes),
        InitExpr::RefNull(_) => 0,
        InitExpr::RefFunc(func_idx) => u128::from(func_handle(rt, func_idx)),
        InitExpr::GlobalGet(global_idx) => rt
            .owned_globals
            .get(global_idx as usize)
            .map_or(0, |cell| cell.get()),
    }
}

/// The funcref handle of function `func_idx`: the address of its canonical record (the
/// value [`InstanceRuntime::sync_vmctx`] stores in the record's `extern_val`).
fn func_handle(rt: &InstanceRuntime, func_idx: u32) -> u64 {
    rt.func_refs
        .get(func_idx as usize)
        .map_or(0, |record| ptr::from_ref(record) as u64)
}

/// The table slots of an element segment's items.
fn elem_entries(segment: &ElemSegment, rt: &InstanceRuntime) -> Box<[TableEntry]> {
    segment
        .items
        .iter()
        .map(|item| {
            let raw = match *item {
                ElemItem::FuncIdx(func_idx) => func_handle(rt, func_idx),
                ElemItem::Expr(expr) => low_word(eval_const(expr, rt)),
            };
            // SAFETY: a non-zero funcref is the handle of one of `rt`'s records (or one held by
            // an imported global, alive while its instance is), so it addresses a live record.
            unsafe { TableEntry::from_raw(segment.ty, raw) }
        })
        .collect()
}

/// Checks provided `(min, max)` sizes against required limits (import subtyping).
fn check_limits(what: &str, required: Limits, min: u32, max: Option<u32>) -> Result<(), String> {
    if min < required.min {
        return Err(format!(
            "{what} of size {min} is smaller than the required minimum {}",
            required.min
        ));
    }
    match (required.max, max) {
        (None, _) => Ok(()),
        (Some(required_max), Some(max)) if max <= required_max => Ok(()),
        (Some(required_max), Some(max)) => Err(format!(
            "{what} maximum {max} exceeds the required maximum {required_max}"
        )),
        (Some(required_max), None) => Err(format!(
            "{what} has no maximum but at most {required_max} is required"
        )),
    }
}

/// A memory or table the embedder still borrows during instantiation.
fn borrowed(what: &str) -> WasmError {
    Trap::with_message(TrapCode::HostError, 0, format!("{what} is borrowed by the host")).into()
}

/// Checks `args` against the parameter types of `ty`.
fn check_args(ty: &FuncType, args: &[WasmVal]) -> Result<(), WasmError> {
    if args.len() != ty.params.len() {
        return Err(invalid_input(format!(
            "expected {} arguments for {ty}, got {}",
            ty.params.len(),
            args.len()
        )));
    }
    for (i, (arg, &expected)) in args.iter().zip(ty.params.iter()).enumerate() {
        if arg.val_type() != expected {
            return Err(invalid_input(format!(
                "argument {i} must be {expected}, got {}",
                arg.val_type()
            )));
        }
    }
    Ok(())
}

impl Instance {
    /// Instantiates `module`: links its imports from `imports`, allocates its memories,
    /// tables and globals, applies active element and data segments and runs its start
    /// function.
    ///
    /// # Errors
    /// [`WasmError::Link`] for missing or incompatible imports and unallocatable resources;
    /// [`WasmError::Trap`] when a segment is out of bounds or the start function traps.
    pub fn new(module: &CompiledModule, imports: &Imports) -> Result<Self, WasmError> {
        let m = module.module();
        let mut rt = Box::new(InstanceRuntime::default());
        let vmctx: *mut VmCtx = &raw mut *rt.vmctx;

        let mut imported_funcs = Vec::new();
        let mut import_slots = Vec::new();
        let mut func_refs = Vec::with_capacity(m.num_funcs());
        for import in &m.imports {
            let incompatible = |reason: String| -> WasmError {
                LinkError::IncompatibleImport {
                    module: import.module.clone(),
                    name: import.name.clone(),
                    reason: reason.into(),
                }
                .into()
            };
            let Some(val) = imports.get(&import.module, &import.name) else {
                return Err(LinkError::MissingImport {
                    module: import.module.clone(),
                    name: import.name.clone(),
                }
                .into());
            };
            match (import.kind, val) {
                (ImportKind::Func(type_idx), ExternVal::Func(func)) => {
                    let expected = &m.types[type_idx as usize];
                    if func.func_type() != expected {
                        return Err(incompatible(format!(
                            "expected {expected}, got {}",
                            func.func_type()
                        )));
                    }
                    let type_id = module.type_id(type_idx as usize);
                    match func {
                        ExportedFunc::Wasm(wasm) => {
                            import_slots.push(ImportFunc {
                                code_ptr: wasm.code_ptr,
                                callee_ctx: wasm.vmctx.cast::<c_void>(),
                                type_id,
                                is_host: 0,
                            });
                            func_refs.push(TableEntry {
                                code_ptr: wasm.code_ptr,
                                vmctx: wasm.vmctx,
                                type_id,
                                is_host: 0,
                                extern_val: 0,
                            });
                        }
                        ExportedFunc::Host(entry) => {
                            let host_idx = rt.host_funcs.len();
                            rt.host_funcs.push(Rc::clone(entry));
                            // Host ABI shared with the backends: an import slot names the host
                            // function by index in `callee_ctx`; a funcref record by
                            // `is_host = index + 1`, with this instance's context (owning
                            // `host_funcs`) and a non-null, never-executed `code_ptr`.
                            import_slots.push(ImportFunc {
                                code_ptr: ptr::null(),
                                callee_ctx: ptr::without_provenance_mut(host_idx),
                                type_id,
                                is_host: 1,
                            });
                            func_refs.push(TableEntry {
                                code_ptr: NonNull::<u8>::dangling().as_ptr(),
                                vmctx,
                                type_id,
                                is_host: host_idx as u32 + 1,
                                extern_val: 0,
                            });
                        }
                    }
                    imported_funcs.push(func.clone());
                }
                (ImportKind::Memory(ty), ExternVal::Memory(memory)) => {
                    {
                        let mem = memory.try_borrow().map_err(|_| borrowed("imported memory"))?;
                        check_limits("memory", ty.limits, mem.size_pages(), mem.max_pages())
                            .map_err(incompatible)?;
                    }
                    rt.memories.push(Rc::clone(memory));
                }
                (ImportKind::Table(ty), ExternVal::Table(table)) => {
                    {
                        let tab = table.try_borrow().map_err(|_| borrowed("imported table"))?;
                        if tab.elem_type() != ty.elem {
                            return Err(incompatible(format!(
                                "expected a table of {}, got one of {}",
                                ty.elem,
                                tab.elem_type()
                            )));
                        }
                        check_limits("table", ty.limits, tab.len(), tab.max()).map_err(incompatible)?;
                    }
                    rt.tables.push(Rc::clone(table));
                }
                (ImportKind::Global(ty), ExternVal::Global(global)) => {
                    if global.ty != ty {
                        let describe = |ty: GlobalType| {
                            format!("{} {}", if ty.mutable { "mut" } else { "const" }, ty.val_type)
                        };
                        return Err(incompatible(format!(
                            "expected global {}, got {}",
                            describe(ty),
                            describe(global.ty)
                        )));
                    }
                    rt.owned_globals.push(Rc::clone(&global.cell));
                }
                (kind, val) => {
                    return Err(incompatible(format!(
                        "expected a {}, got a {}",
                        import_kind_name(kind),
                        val.kind_name()
                    )));
                }
            }
        }

        rt.imported_tables = u32::try_from(rt.tables.len()).expect("validated table count");

        // Defined functions.
        let defined_funcs: Box<[*const u8]> = (0..m.funcs.len()).map(|i| module.func_ptr(i)).collect();
        for (&code_ptr, &type_idx) in defined_funcs.iter().zip(&m.funcs) {
            func_refs.push(TableEntry {
                code_ptr,
                vmctx,
                type_id: module.type_id(type_idx as usize),
                is_host: 0,
                extern_val: 0,
            });
        }
        rt.func_refs = func_refs.into_boxed_slice();
        rt.defined_funcs = defined_funcs;
        rt.imported_funcs = import_slots.into_boxed_slice();
        rt.type_ids = module.type_ids().into();

        // Defined memories, tables and globals.
        for ty in &m.memories {
            let memory = LinearMemory::new(ty.limits.min, ty.limits.max)?;
            rt.memories.push(Rc::new(RefCell::new(memory)));
        }
        for &ty in &m.tables {
            rt.tables.push(Rc::new(RefCell::new(Table::new(ty)?)));
        }
        for global in &m.globals {
            let raw = eval_const(global.init, &rt);
            rt.owned_globals.push(Rc::new(Cell::new(raw)));
        }
        rt.global_ptrs = rt.owned_globals.iter().map(|cell| cell.as_ptr()).collect();

        // Segments kept for `memory.init` / `table.init`; active and declarative ones count as
        // dropped once instantiation applied them.
        rt.data_segments = m
            .data
            .iter()
            .map(|segment| matches!(segment.mode, DataMode::Passive).then(|| segment.data.clone()))
            .collect();
        let elem_segments = m
            .elements
            .iter()
            .map(|segment| matches!(segment.mode, ElemMode::Passive).then(|| elem_entries(segment, &rt)))
            .collect();
        rt.elem_segments = elem_segments;

        rt.sync_vmctx();
        let instance = Self {
            inner: Rc::new_cyclic(|owner| {
                rt.owner = owner.clone();
                InstanceInner {
                    module: module.clone(),
                    // Freed by `InstanceInner::drop`.
                    runtime: Box::into_non_null(rt),
                    vmctx,
                    imported_funcs: imported_funcs.into_boxed_slice(),
                }
            }),
        };
        // A failure from here on drops `instance`, but an imported table may keep it: element
        // segments and the start function store before the failure persist.
        instance.apply_active_segments()?;
        if let Some(start) = m.start {
            instance.call_func_idx(start, &[], ptr::null_mut())?;
        }
        Ok(instance)
    }

    /// The runtime state, shared.
    fn runtime(&self) -> &InstanceRuntime {
        // SAFETY: the runtime lives as long as `self.inner`; mutable references to it exist
        // only inside runtime helpers and `refresh_*`, never while embedder code (which is
        // where `&self` methods run) executes.
        unsafe { self.inner.runtime.as_ref() }
    }

    /// Writes active element segments into their tables, then active data segments into
    /// their memories, in order; the first out-of-bounds segment traps (earlier writes
    /// stay).
    fn apply_active_segments(&self) -> Result<(), WasmError> {
        let m = self.inner.module.module();
        let rt = self.runtime();
        for segment in &m.elements {
            if let ElemMode::Active { table_idx, offset } = segment.mode {
                let entries = elem_entries(segment, rt);
                let dst = eval_const(offset, rt) as u32;
                let table = rt
                    .tables
                    .get(table_idx as usize)
                    .ok_or_else(|| Trap::new(TrapCode::TableOutOfBounds))?;
                let mut table = table.try_borrow_mut().map_err(|_| borrowed("table"))?;
                table.init(dst, 0, entries.len() as u32, &entries)?;
                rt.retain_in(table_idx, &mut table);
            }
        }
        for segment in &m.data {
            if let DataMode::Active { mem_idx, offset } = segment.mode {
                let dst = eval_const(offset, rt) as u32;
                let memory = rt
                    .memories
                    .get(mem_idx as usize)
                    .ok_or_else(|| Trap::new(TrapCode::MemoryOutOfBounds))?;
                memory
                    .try_borrow_mut()
                    .map_err(|_| borrowed("memory"))?
                    .init(dst, 0, segment.data.len() as u32, &segment.data)?;
            }
        }
        Ok(())
    }

    /// Re-reads memory 0's base and size into the `VmCtx` (after the embedder grew it).
    pub fn refresh_memory(&self) {
        // SAFETY: the runtime is live (see `runtime`) and no other reference to it is in use
        // while embedder code runs.
        unsafe { (*self.inner.runtime.as_ptr()).refresh_memory() }
    }

    /// Re-reads every table's descriptor into the `VmCtx` (after the embedder grew one).
    pub fn refresh_tables(&self) {
        // SAFETY: as in `refresh_memory`.
        unsafe { (*self.inner.runtime.as_ptr()).refresh_tables() }
    }

    /// The compiled module this is an instance of.
    pub fn module(&self) -> &CompiledModule {
        &self.inner.module
    }

    /// The instance's context (pinned by its compiled code).
    pub fn vmctx(&self) -> *mut VmCtx {
        self.inner.vmctx
    }

    /// The module's exports.
    pub fn exports(&self) -> &[Export] {
        self.inner.module.exports()
    }

    /// Every export name, in export-section order.
    pub fn export_names(&self) -> Vec<&str> {
        self.exports().iter().map(|export| &*export.name).collect()
    }

    /// The export called `name` of kind `kind`.
    fn export_of(&self, name: &str, kind: ExportKind) -> Option<u32> {
        self.inner
            .module
            .module()
            .export(name)
            .filter(|export| export.kind == kind)
            .map(|export| export.index)
    }

    /// The exported memory `name`.
    pub fn memory(&self, name: &str) -> Option<Rc<RefCell<LinearMemory>>> {
        let idx = self.export_of(name, ExportKind::Memory)?;
        self.runtime().memories.get(idx as usize).cloned()
    }

    /// The memory exported as `memory`, else the first exported memory, else memory 0.
    pub fn default_memory(&self) -> Option<Rc<RefCell<LinearMemory>>> {
        self.memory("memory")
            .or_else(|| {
                let export = self.exports().iter().find(|e| e.kind == ExportKind::Memory)?;
                self.runtime().memories.get(export.index as usize).cloned()
            })
            .or_else(|| self.runtime().memories.first().cloned())
    }

    /// The exported table `name`.
    pub fn table(&self, name: &str) -> Option<Rc<RefCell<Table>>> {
        let idx = self.export_of(name, ExportKind::Table)?;
        self.runtime().tables.get(idx as usize).cloned()
    }

    /// The exported global `name`.
    pub fn global(&self, name: &str) -> Option<Global> {
        let idx = self.export_of(name, ExportKind::Global)?;
        self.global_at(idx)
    }

    /// Global `global_idx` (imports included).
    fn global_at(&self, global_idx: u32) -> Option<Global> {
        let ty = self.inner.module.module().global_type(global_idx)?;
        let cell = self.runtime().owned_globals.get(global_idx as usize)?;
        Some(Global {
            ty,
            cell: Rc::clone(cell),
        })
    }

    /// The value of the exported global `name`.
    ///
    /// # Errors
    /// When there is no such exported global.
    pub fn global_get(&self, name: &str) -> Result<WasmVal, WasmError> {
        self.global(name)
            .map(|global| global.get())
            .ok_or_else(|| invalid_input(format!("no exported global `{name}`")))
    }

    /// Stores `val` into the exported global `name`.
    ///
    /// # Errors
    /// When there is no such exported global, it is immutable, or `val` has another type.
    pub fn global_set(&self, name: &str, val: WasmVal) -> Result<(), WasmError> {
        self.global(name)
            .ok_or_else(|| invalid_input(format!("no exported global `{name}`")))?
            .set(val)
    }

    /// The signature of the exported function `name`.
    pub fn func_signature(&self, name: &str) -> Option<&FuncType> {
        let idx = self.export_of(name, ExportKind::Func)?;
        self.inner.module.module().func_type(idx)
    }

    /// Function `func_idx` (imports included) as a linkable value.
    fn func_at(&self, func_idx: u32) -> Option<ExportedFunc> {
        if let Some(import) = self.inner.imported_funcs.get(func_idx as usize) {
            return Some(import.clone());
        }
        let module = &self.inner.module;
        let defined = module.module().defined_func_idx(func_idx)?;
        let type_idx = module.module().funcs[defined] as usize;
        Some(ExportedFunc::Wasm(WasmFunc {
            code_ptr: module.func_ptr(defined),
            vmctx: self.inner.vmctx,
            type_id: module.type_id(type_idx),
            func_type: module.module().types[type_idx].clone(),
            trampoline: module.trampoline_ptr(type_idx),
            owner: Rc::clone(&self.inner),
        }))
    }

    /// The export `name` as a value another instance can import.
    pub fn export(&self, name: &str) -> Option<ExternVal> {
        let export = self.inner.module.module().export(name)?;
        let idx = export.index;
        match export.kind {
            ExportKind::Func => self.func_at(idx).map(ExternVal::Func),
            ExportKind::Memory => self.runtime().memories.get(idx as usize).cloned().map(ExternVal::Memory),
            ExportKind::Table => self.runtime().tables.get(idx as usize).cloned().map(ExternVal::Table),
            ExportKind::Global => self.global_at(idx).map(ExternVal::Global),
        }
    }

    /// The exported function `name` as a value another instance can import.
    pub fn exported_func(&self, name: &str) -> Option<ExternVal> {
        let idx = self.export_of(name, ExportKind::Func)?;
        self.func_at(idx).map(ExternVal::Func)
    }

    /// Calls the exported function `name` with no host state.
    ///
    /// # Errors
    /// As [`Self::call_func_idx`], or when `name` is not an exported function.
    pub fn call(&self, name: &str, args: &[WasmVal]) -> Result<Vec<WasmVal>, WasmError> {
        self.call_with_host(name, args, ptr::null_mut())
    }

    /// Calls the exported function `name`; host functions it reaches see `host_state`
    /// ([`HostCaller::host_state`]).
    ///
    /// # Errors
    /// As [`Self::call_func_idx`], or when `name` is not an exported function.
    pub fn call_with_host(
        &self,
        name: &str,
        args: &[WasmVal],
        host_state: *mut c_void,
    ) -> Result<Vec<WasmVal>, WasmError> {
        let idx = self
            .export_of(name, ExportKind::Func)
            .ok_or_else(|| invalid_input(format!("no exported function `{name}`")))?;
        self.call_func_idx(idx, args, host_state)
    }

    /// Calls function `func_idx` (imports included). Re-entrant: a host function called
    /// from here may call into this instance again.
    ///
    /// # Errors
    /// When `args` do not match the signature, or [`WasmError::Trap`] when the call traps.
    pub fn call_func_idx(
        &self,
        func_idx: u32,
        args: &[WasmVal],
        host_state: *mut c_void,
    ) -> Result<Vec<WasmVal>, WasmError> {
        if let Some(import) = self.inner.imported_funcs.get(func_idx as usize) {
            return match import {
                ExportedFunc::Host(entry) => self.invoke_host(entry, args, host_state),
                ExportedFunc::Wasm(func) => {
                    // The import holds its owner alive for as long as `self` lives.
                    invoke_wasm(&func.owner, func.code_ptr, func.trampoline, &func.func_type, args, host_state)
                }
            };
        }
        let module = &self.inner.module;
        let defined = module
            .module()
            .defined_func_idx(func_idx)
            .ok_or_else(|| invalid_input(format!("no function {func_idx}")))?;
        let type_idx = module.module().funcs[defined] as usize;
        invoke_wasm(
            &self.inner,
            module.func_ptr(defined),
            module.trampoline_ptr(type_idx),
            &module.module().types[type_idx],
            args,
            host_state,
        )
    }

    /// Calls an imported host function directly, with this instance as the caller.
    fn invoke_host(
        &self,
        entry: &HostFuncEntry,
        args: &[WasmVal],
        host_state: *mut c_void,
    ) -> Result<Vec<WasmVal>, WasmError> {
        check_args(&entry.ty, args)?;
        let mut results: Vec<WasmVal> = entry.ty.results.iter().map(|&ty| WasmVal::default_for(ty)).collect();
        let memory = self.runtime().memories.first().cloned();
        let outcome = {
            let memory_ref = match &memory {
                Some(cell) if cell.try_borrow_mut().is_ok() => {
                    // SAFETY: no `Ref`/`RefMut` is outstanding (checked just before) and the
                    // reference lives only for this call; as with calls from compiled code,
                    // the host must drop it before re-entering `WebAssembly`.
                    Some(unsafe { &mut *cell.as_ptr() })
                }
                _ => None,
            };
            let mut caller = HostCaller::new(memory_ref, host_state);
            (entry.callback)(&mut caller, args, results.as_mut_slice())
        };
        drop(memory);
        self.refresh_memory();
        self.refresh_tables();
        outcome.map_err(|failure| WasmError::Trap(failure.into_trap()))?;
        if results
            .iter()
            .zip(entry.ty.results.iter())
            .any(|(value, &ty)| value.val_type() != ty)
        {
            return Err(Trap::with_message(
                TrapCode::HostError,
                0,
                "host function returned a value of the wrong type",
            )
            .into());
        }
        Ok(results)
    }
}

/// Calls the compiled function at `code_ptr` of instance `owner` through the export
/// trampoline for its signature `ty`; `WebAssembly` reached from it sees `host_state`.
///
/// The caller keeps `owner` alive for the call. Nothing borrowed is held across
/// [`trap::enter_wasm`], so the call may re-enter any instance.
fn invoke_wasm(
    owner: &InstanceInner,
    code_ptr: *const u8,
    trampoline: WasmTrampolineFn,
    ty: &FuncType,
    args: &[WasmVal],
    host_state: *mut c_void,
) -> Result<Vec<WasmVal>, WasmError> {
    check_args(ty, args)?;
    let word_count = raw_words(&ty.params).max(raw_words(&ty.results));
    let mut buf = vec![0u64; word_count + 1];
    WasmVal::write_words(args, &mut buf);
    // Export trampoline contract: the callee's entry follows the argument/result words.
    buf[word_count] = code_ptr.addr() as u64;
    let mut saved = Vec::new();
    enter_host_state(owner, host_state, &mut saved);
    // SAFETY: `owner.vmctx` is the synced context of a live instance (the caller keeps it
    // alive) and no reference to its runtime is held here. `trampoline` is that instance's
    // module's trampoline for `ty`, `code_ptr` one of its functions of type `ty` (or an
    // import's of the same type), and `buf` holds `max(raw_words(params),
    // raw_words(results)) + 1` words as the trampoline contract requires.
    let outcome = unsafe { trap::enter_wasm(owner.vmctx, trampoline, buf.as_mut_ptr()) };
    for (vmctx, prev_state) in saved.into_iter().rev() {
        // SAFETY: every saved context belongs to an instance kept alive by `owner`.
        unsafe {
            (*vmctx).host_state = prev_state;
        }
    }
    outcome?;
    Ok(WasmVal::read_words(&ty.results, &buf))
}

/// Prepares `inner` and every instance it imports `WebAssembly` functions from (transitively)
/// for a call: refreshes their memory and table views (the embedder or another instance may
/// have grown shared ones) and hands them `host_state`, recording the previous state in
/// `saved` so nested calls restore it.
fn enter_host_state(inner: &InstanceInner, host_state: *mut c_void, saved: &mut Vec<(*mut VmCtx, *mut c_void)>) {
    if saved.iter().any(|&(vmctx, _)| ptr::eq(vmctx, inner.vmctx)) {
        return;
    }
    // SAFETY: `inner` is alive, so are its runtime and context; no other reference to the
    // runtime is in use while embedder code runs.
    unsafe {
        let rt = inner.runtime.as_ptr();
        (*rt).refresh_memory();
        (*rt).refresh_tables();
        saved.push((inner.vmctx, (*inner.vmctx).host_state));
        (*inner.vmctx).host_state = host_state;
    }
    for func in &inner.imported_funcs {
        if let ExportedFunc::Wasm(func) = func {
            enter_host_state(&func.owner, host_state, saved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_builder::ModuleBuilder;
    use crate::types::ValType;

    const V128_TYPE: GlobalType = GlobalType {
        val_type: ValType::V128,
        mutable: false,
    };

    fn instantiate(builder: &ModuleBuilder, imports: &Imports) -> Instance {
        let module = Engine::new().compile(&builder.build()).expect("compile");
        Instance::new(&module, imports).expect("instantiate")
    }

    /// The bytes of a global's cell, as compiled code sees them.
    fn cell_bytes(global: &Global) -> [u8; 16] {
        // SAFETY: the cell is alive (held by `global`) and nothing writes it meanwhile.
        unsafe { *global.as_ptr() }.to_le_bytes()
    }

    #[test]
    fn global_cells_hold_v128_and_keep_scalars_in_their_low_bytes() {
        let bytes: [u8; 16] = core::array::from_fn(|i| u8::try_from(i * 17).expect("byte"));
        let mut b = ModuleBuilder::new();
        let constant = b.global(ValType::V128, false, InitExpr::V128Const(bytes));
        let mutable = b.global(ValType::V128, true, InitExpr::V128Const([0; 16]));
        let int = b.global(ValType::I32, true, InitExpr::I32Const(-2));
        let float = b.global(ValType::F64, false, InitExpr::F64Const(1.5f64.to_bits()));
        b.export_global("constant", constant)
            .export_global("mutable", mutable)
            .export_global("int", int)
            .export_global("float", float);
        let inst = instantiate(&b, &Imports::new());

        let constant = inst.global("constant").expect("constant");
        assert_eq!(constant.get(), WasmVal::V128(u128::from_le_bytes(bytes)));
        assert_eq!(cell_bytes(&constant), bytes);

        let mutable = inst.global("mutable").expect("mutable");
        assert_eq!(mutable.get(), WasmVal::V128(0));
        mutable.set(WasmVal::V128(u128::MAX - 7)).expect("set v128");
        assert_eq!(inst.global_get("mutable").expect("mutable"), WasmVal::V128(u128::MAX - 7));
        assert!(mutable.set(WasmVal::I64(1)).is_err(), "wrong type");

        let int = inst.global("int").expect("int");
        assert_eq!(int.get(), WasmVal::I32(-2));
        assert_eq!(cell_bytes(&int)[..4], (-2i32).to_le_bytes());
        assert_eq!(cell_bytes(&int)[4..], [0; 12]);
        let float = inst.global("float").expect("float");
        assert_eq!(float.get(), WasmVal::F64(1.5));
        assert_eq!(cell_bytes(&float)[..8], 1.5f64.to_le_bytes());
        assert_eq!(int.as_ptr().addr() % 16, 0, "cells are 16-byte aligned");
    }

    #[test]
    fn imported_v128_global_initialises_a_defined_one() {
        let value = 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210;
        let mut b = ModuleBuilder::new();
        let imported = b.import_global("env", "v", ValType::V128, false);
        let copy = b.global(ValType::V128, false, InitExpr::GlobalGet(imported));
        b.export_global("copy", copy).export_global("imported", imported);
        let host = Global::new(V128_TYPE, WasmVal::V128(value)).expect("v128 global");
        let mut imports = Imports::new();
        imports.define("env", "v", ExternVal::Global(host.clone()));
        let inst = instantiate(&b, &imports);

        assert_eq!(inst.global_get("copy").expect("copy"), WasmVal::V128(value));
        let reexported = inst.global("imported").expect("imported");
        assert_eq!(reexported.as_ptr(), host.as_ptr(), "imports share the host's cell");
        assert!(Global::new(V128_TYPE, WasmVal::F64(0.0)).is_err(), "wrong type");
    }
}
