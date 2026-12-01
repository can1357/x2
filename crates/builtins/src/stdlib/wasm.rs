//! Native `wasm`: compile, instantiate and call `WebAssembly` modules from Python and
//! `TypeScript` (both import it through the same module system).
//!
//! - `wasm.compile(data)`, `wasm.load(path)` and `wasm.Module(data)` produce a `wasm.Module`
//!   (ahead-of-time compiled machine code); `wasm.instantiate(source, imports=None, *,
//!   wasi=False)` and `Module.instantiate` link it into a `wasm.Instance`.
//! - `Instance.exports` reaches exports by attribute or subscript: functions as `wasm.Func`,
//!   memories as `wasm.Memory` (a writable buffer exporter: `memoryview`, `struct`, slicing),
//!   tables as `wasm.Table` and globals as `wasm.Global`. All four can also be created from
//!   Python and passed as imports, as can any Python callable for a function import.
//! - Failures raise `wasm.CompileError`, `wasm.LinkError` or `wasm.TrapError` (whose `code`
//!   names the trap; also a `RuntimeError`), all subclasses of `wasm.WasmError`. A Python
//!   exception raised by a host function propagates unchanged instead.
//! - `Memory.buffer` is a JS `ArrayBuffer` over the pages with no copy, detached by growth
//!   as the `WebAssembly` JS API requires; Python buffer exports keep their span.
//!
//! Calls into `WebAssembly` pass the running `Rt` as the instance's host state, so a host
//! function recovers it and calls Python; `Instance::call_with_host` borrows nothing
//! across the call, so Python → `WebAssembly` → Python → the same instance re-enters cleanly. A
//! Python exception raised in a host function stays pending while the trap unwinds the
//! `WebAssembly` frames, and the call wrapper propagates that exact exception.
//!
//! GC: the host closures and import tables live in Rust memory the collector cannot see, so
//! each `wasm.Instance` traces every Python value its imports reference (callables and the
//! `wasm.*` wrappers, which in turn trace the instances they came from). An `externref` may be
//! copied into any table or global of any instance without the host hearing of it, so every
//! heap value passed into `WebAssembly` as an `externref` is rooted in one per-interpreter set
//! for the interpreter's lifetime (deduplicated by identity); its handle is the value's bits
//! plus one, keeping `0` for the null reference (Python `None`).

use core::any::Any;
use core::cell::{Cell, Ref, RefCell, RefMut};
use core::ffi::c_void;
use core::ptr;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use ::wasm::runtime::TableEntry;
use ::wasm::runtime::memory::GrowthListener;
use ::wasm::types::{ExportKind, GlobalType, ImportKind, Limits, TableType};
use ::wasm::{
    CompiledModule, Engine, ExternVal, FuncType, Global, HostCallback, HostCaller, HostTrap,
    Imports, Instance, LinearMemory, Table, Trap, TrapCode, ValType, WasiCtx, WasmError, WasmVal,
};
use abi::Value;
use gc::Tracer;
use num_bigint::BigInt;
use objects::buffer::{
    self, BufferAccess, BufferExport, BufferFlags, BufferLease, BufferProcs, ExportCounter,
};
use objects::layout::object_of;
use objects::list::List;
use objects::slice::{self, Slice};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, TypeFlags,
    attribute, bytes, call, container, int, intern, list, native, number, string, typeops,
};
use vm::js_runtime::buffers::{self as js_buffers, BackingCell};
use vm::{StateKey, TypeKey, VmThread};

use super::binascii::{new_exception, new_exception_with_bases};
use super::clinic::{self, Signature};
use super::posix::fd;

/// Registry identity of `wasm.WasmError`.
static WASM_ERROR: TypeKey = TypeKey::new("wasm.WasmError");
/// Registry identity of `wasm.CompileError`.
static COMPILE_ERROR: TypeKey = TypeKey::new("wasm.CompileError");
/// Registry identity of `wasm.LinkError`.
static LINK_ERROR: TypeKey = TypeKey::new("wasm.LinkError");
/// Registry identity of `wasm.TrapError`.
static TRAP_ERROR: TypeKey = TypeKey::new("wasm.TrapError");
/// Registry identity of `wasm.Module`.
static MODULE_TYPE: TypeKey = TypeKey::new("wasm.Module");
/// Registry identity of `wasm.Instance`.
static INSTANCE_TYPE: TypeKey = TypeKey::new("wasm.Instance");
/// Registry identity of `wasm.Exports`.
static EXPORTS_TYPE: TypeKey = TypeKey::new("wasm.Exports");
/// Registry identity of `wasm.Func`.
static FUNC_TYPE: TypeKey = TypeKey::new("wasm.Func");
/// Registry identity of `wasm.Memory`.
static MEMORY_TYPE: TypeKey = TypeKey::new("wasm.Memory");
/// Registry identity of `wasm.Table`.
static TABLE_TYPE: TypeKey = TypeKey::new("wasm.Table");
/// Registry identity of `wasm.Global`.
static GLOBAL_TYPE: TypeKey = TypeKey::new("wasm.Global");
/// Registry identity of `wasm.FuncRef`.
static FUNCREF_TYPE: TypeKey = TypeKey::new("wasm.FuncRef");
/// Registry identity of the private type of the `externref` root set.
static EXTERNREFS_TYPE: TypeKey = TypeKey::new("wasm._ExternRefs");
/// The interpreter's `externref` root set (an [`ExternRefRoots`] object).
static EXTERNREFS: StateKey = StateKey::new("wasm.externrefs");

thread_local! {
    /// The runtime of the instantiation in progress: `Instance::new` runs the start function
    /// without host state, so host functions it reaches find the runtime here.
    static INSTANTIATING: Cell<*mut Rt> = const { Cell::new(ptr::null_mut()) };
}

// ---------------------------------------------------------------------------------------
// Payloads.

/// `wasm.Module`: compiled code shared by every instance made from it.
struct PyWasmModule {
    module: CompiledModule,
}

// SAFETY: no GC references; destruction frees only the module's own code and metadata.
unsafe impl native::NativeObject for PyWasmModule {
    fn external_bytes(&self) -> usize {
        self.module.code_size()
    }
}

/// `wasm.Instance`.
struct PyWasmInstance {
    instance: Instance,
    /// Every Python value the instance's imports reference: host callables (captured by
    /// closures in Rust memory) and the `wasm.*` wrappers provided as imports. Fixed at
    /// instantiation.
    traced: Box<[Value]>,
    /// The `exports` namespace, created on first use (`None` until then).
    exports_view: Cell<Value>,
    /// The wrapper of each export, by export index, created on first use (`None` until then).
    wrappers: RefCell<Box<[Value]>>,
}

// SAFETY: `trace` reports the imported values and every cached wrapper; destruction drops
// Rust handles only (the closures hold plain `Value` copies and never dereference them).
unsafe impl native::NativeObject for PyWasmInstance {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&self.traced);
        tracer.value(self.exports_view.get());
        tracer.values(&self.wrappers.borrow());
    }
}

/// `wasm.Exports`: the namespace of an instance's exports.
struct PyWasmExports {
    owner: Value,
}

// SAFETY: the one GC edge is reported; destruction touches nothing.
unsafe impl native::NativeObject for PyWasmExports {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}

/// `wasm.Func`: an exported function, called through its instance.
struct PyWasmFunc {
    instance: Instance,
    name: Box<str>,
    ty: FuncType,
    /// The `wasm.Instance`, so its host functions outlive every handle on its exports.
    owner: Value,
}

// SAFETY: the one GC edge is reported; destruction drops Rust handles only.
unsafe impl native::NativeObject for PyWasmFunc {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}

/// `wasm.Memory`: a linear memory, created from Python or exported by an instance.
struct PyWasmMemory {
    memory: Rc<RefCell<LinearMemory>>,
    exports: Rc<ExportCounter>,
    /// The exporting `wasm.Instance`, or `None`.
    owner: Value,
    /// The JS `ArrayBuffer` `buffer` last returned (`None` until first use); replaced once
    /// growth detaches it.
    buffer: Cell<Value>,
}

impl PyWasmMemory {
    fn new(memory: Rc<RefCell<LinearMemory>>, owner: Value) -> Self {
        Self { memory, exports: Rc::new(ExportCounter::new()), owner, buffer: Cell::new(Value::NONE) }
    }
}

// SAFETY: both GC edges are reported; `buffer` is stored only under a write barrier.
// Destruction drops Rust handles only (the mapping is unmapped by the last of the memory's
// owners, which include buffer export leases).
unsafe impl native::NativeObject for PyWasmMemory {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
        tracer.value(self.buffer.get());
    }
}

/// The storage cell of the current JS `buffer` of one linear memory, shared by every
/// `wasm.Memory` wrapping it and registered as the memory's growth listener: growth (from
/// guest code or the host) detaches the cell at once, so every `ArrayBuffer`, typed array
/// and `DataView` over the old span reads as detached, as the JS API requires. Python
/// buffer exports are separate leases and keep their span (the pages never move).
#[derive(Default)]
struct BufferSlot {
    /// Weak: the buffers and views over the cell own it.
    cell: RefCell<Weak<BackingCell>>,
}

impl GrowthListener for BufferSlot {
    fn grown(&self) {
        if let Some(cell) = self.cell.replace(Weak::new()).upgrade() {
            cell.detach();
        }
    }
}

/// `wasm.Table`: a table, created from Python or exported by an instance.
struct PyWasmTable {
    table: Rc<RefCell<Table>>,
    /// The exporting `wasm.Instance`, or `None`.
    owner: Value,
}

// SAFETY: the one GC edge is reported; destruction drops Rust handles only.
unsafe impl native::NativeObject for PyWasmTable {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}

/// `wasm.Global`: a global, created from Python or exported by an instance.
struct PyWasmGlobal {
    global: Global,
    /// The exporting `wasm.Instance`, or `None`.
    owner: Value,
}

// SAFETY: the one GC edge is reported; destruction drops Rust handles only.
unsafe impl native::NativeObject for PyWasmGlobal {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}

/// `wasm.FuncRef`: an opaque non-null `funcref` that reached Python.
struct PyWasmFuncRef {
    /// The runtime's handle: the address of the function's canonical record.
    handle: u64,
    /// The object it was read from (an instance or a table), keeping the record alive.
    owner: Value,
}

// SAFETY: the one GC edge is reported; destruction touches nothing.
unsafe impl native::NativeObject for PyWasmFuncRef {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}

/// The interpreter's `externref` roots, by `Value` bits.
#[derive(Default)]
struct ExternRefRoots {
    values: RefCell<HashSet<u64>>,
}

// SAFETY: every rooted value is reported; destruction frees only the set.
unsafe impl native::NativeObject for ExternRefRoots {
    fn trace(&self, tracer: &mut Tracer) {
        for &bits in &*self.values.borrow() {
            tracer.value(Value::from_bits(bits));
        }
    }
}

/// A buffer export's pin: the memory's pages and the wrapper's export count.
struct MemoryLease {
    _memory: Rc<RefCell<LinearMemory>>,
    _counter: Rc<dyn BufferLease>,
}

// SAFETY: both fields own native resources only, with no GC references.
unsafe impl BufferLease for MemoryLease {}

// ---------------------------------------------------------------------------------------
// Helpers.

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native code runs on the runtime embedded in a `VmThread`.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("wasm types registered by `wasm` init")
}

fn payload<'a, T: native::NativeObject>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a T> {
    native::get::<T>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("invalid native payload for '{}'", rt.type_name(*this)),
        )
    })
}

fn raise_registered(rt: &mut Rt, key: &'static TypeKey, message: String) -> Raised {
    let class = registered(rt, key);
    rt.raise_class(class, message)
}

const fn small_int(value: i64) -> Value {
    Value::int(value).expect("wasm sizes and i32 values are immediate ints")
}

fn str_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<String> {
    match Gc::<Str>::downcast(value) {
        Some(text) => Ok(text.to_string()),
        None => Err(rt.raise(
            Exc::TypeError,
            format!("{what} must be str, not '{}'", rt.type_name(value)),
        )),
    }
}

fn u32_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<u32> {
    let index = number::index(rt, value)?;
    int::to_i64(index)
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| rt.raise(Exc::ValueError, format!("{what} must be in range(0, 2**32)")))
}

/// An optional `u32` argument: `None` when absent or `None`.
fn optional_u32(rt: &mut Rt, value: Value, what: &str) -> PyResult<Option<u32>> {
    if value.is_missing() || value.is_none() {
        Ok(None)
    } else {
        u32_arg(rt, value, what).map(Some)
    }
}

fn offset_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<usize> {
    let index = number::index(rt, value)?;
    int::to_i64(index)
        .and_then(|number| usize::try_from(number).ok())
        .ok_or_else(|| rt.raise(Exc::ValueError, format!("{what} must be a non-negative int")))
}

fn val_type_arg(rt: &mut Rt, value: Value) -> PyResult<ValType> {
    let name = str_arg(rt, value, "value type")?;
    Ok(match name.as_str() {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "funcref" | "anyfunc" => ValType::FuncRef,
        "externref" => ValType::ExternRef,
        "v128" => ValType::V128,
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                format!("unknown wasm value type '{name}'"),
            ));
        }
    })
}

const fn import_kind_name(kind: ImportKind) -> &'static str {
    match kind {
        ImportKind::Func(_) => "func",
        ImportKind::Table(_) => "table",
        ImportKind::Memory(_) => "memory",
        ImportKind::Global(_) => "global",
    }
}

/// A new tuple whose item `index` is `item(rt, index)`.
fn tuple_from_fn(
    rt: &mut Rt,
    len: usize,
    mut item: impl FnMut(&mut Rt, usize) -> PyResult<Value>,
) -> PyResult<Value> {
    let tuple = tuple::new_uninitialized(rt, len)?;
    for index in 0..len {
        let value = item(rt, index)?;
        // SAFETY: the tuple is fresh and private to this function until it is returned.
        unsafe { tuple::set_initial_item(rt, tuple, index, value) };
    }
    Ok(tuple.value(rt))
}

fn is_callable(rt: &Rt, value: Value) -> bool {
    rt.type_of(value).slot(Slot::Call).is_some()
}

// ---------------------------------------------------------------------------------------
// Errors.

/// Raises the Python exception for `error`.
fn raise_error(rt: &mut Rt, error: WasmError) -> Raised {
    match &error {
        WasmError::Trap(trap) => raise_trap(rt, trap),
        WasmError::Decode(_) | WasmError::Validate(_) | WasmError::Compile(_) => {
            raise_registered(rt, &COMPILE_ERROR, error.to_string())
        }
        WasmError::Link(_) => raise_registered(rt, &LINK_ERROR, error.to_string()),
        WasmError::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput => {
            rt.raise(Exc::TypeError, io.to_string())
        }
        WasmError::Io(io) => rt.raise(Exc::OSError, io.to_string()),
    }
}

/// Propagates the Python exception a host function left pending, or raises `TrapError`.
fn raise_trap(rt: &mut Rt, trap: &Trap) -> Raised {
    if trap.code == TrapCode::HostError && rt.is_pending() {
        return rt.raised();
    }
    match trap_exception(rt, trap) {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// A `TrapError(message)` with `code` (and `exit_code` for `WASI` `proc_exit`) set.
fn trap_exception(rt: &mut Rt, trap: &Trap) -> PyResult<Value> {
    let class = registered(rt, &TRAP_ERROR).value(rt);
    let message = string::from_str(rt, &trap.message)?;
    let exception = call::call(rt, class, &[message], Value::NONE)?;
    let key = intern::intern_static(rt, "code")?;
    let code = intern::intern_static(rt, trap.code.message())?;
    attribute::setattr(rt, exception, key, code)?;
    if let Some(exit) = trap.exit_code() {
        let key = intern::intern_static(rt, "exit_code")?;
        attribute::setattr(rt, exception, key, small_int(i64::from(exit)))?;
    }
    Ok(exception)
}

// ---------------------------------------------------------------------------------------
// Value conversion.

/// The `externref` handle of `value` (`None` for Python `None`), rooting a heap value in
/// the interpreter's `externref` set.
fn extern_handle(rt: &mut Rt, value: Value) -> PyResult<Option<u64>> {
    if value.is_none() {
        return Ok(None);
    }
    if value.is_heap() {
        // SAFETY: native code runs on the runtime embedded in a `VmThread`.
        let holder = unsafe { VmThread::from_rt(rt) }.state(&EXTERNREFS);
        let Some(roots) = native::get::<ExternRefRoots>(&holder) else {
            return Err(rt.raise(Exc::RuntimeError, "wasm module is not initialized"));
        };
        let bits = value.to_bits();
        let fresh = !roots.values.borrow().contains(&bits);
        if fresh {
            rt.barrier_object(object_of(holder).expect("externref roots are a heap object"));
            roots.values.borrow_mut().insert(bits);
        }
    }
    Ok(Some(value.to_bits() + 1))
}

/// The `funcref` handle of `value`: `None` for Python `None`, or a `wasm.FuncRef`'s.
fn funcref_handle(rt: &mut Rt, value: Value) -> PyResult<Option<u64>> {
    if value.is_none() {
        return Ok(None);
    }
    match native::get::<PyWasmFuncRef>(&value) {
        Some(reference) => Ok(Some(reference.handle)),
        None => Err(rt.raise(
            Exc::TypeError,
            format!(
                "funcref value must be wasm.FuncRef or None, not '{}'",
                rt.type_name(value)
            ),
        )),
    }
}

/// Converts a Python value to a `WebAssembly` value of type `ty`: `i32` takes ints in
/// `-2**31 .. 2**32` (wrapping the unsigned half), `i64` ints in `-2**63 .. 2**64`, `v128`
/// ints in `-2**127 .. 2**128` (its 16 bytes little-endian, negatives in two's complement),
/// floats take floats and ints, references `None`, an object (`externref`) or a
/// `wasm.FuncRef`.
fn to_wasm(rt: &mut Rt, value: Value, ty: ValType) -> PyResult<WasmVal> {
    Ok(match ty {
        ValType::I32 => {
            let index = number::index(rt, value)?;
            match int::to_i64(index) {
                Some(number) if (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&number) => {
                    WasmVal::I32(number as u32 as i32)
                }
                _ => return Err(rt.raise(Exc::OverflowError, "int out of range for wasm i32")),
            }
        }
        ValType::I64 => {
            let index = number::index(rt, value)?;
            let number = int::to_i64(index).or_else(|| {
                int::with_big(index, |big| u64::try_from(big).ok()).map(|number| number as i64)
            });
            match number {
                Some(number) => WasmVal::I64(number),
                None => return Err(rt.raise(Exc::OverflowError, "int out of range for wasm i64")),
            }
        }
        ValType::F32 => WasmVal::F32(number::as_f64(rt, value)? as f32),
        ValType::F64 => WasmVal::F64(number::as_f64(rt, value)?),
        ValType::ExternRef => WasmVal::ExternRef(extern_handle(rt, value)?),
        ValType::FuncRef => WasmVal::FuncRef(funcref_handle(rt, value)?),
        ValType::V128 => {
            let index = number::index(rt, value)?;
            let bits = int::with_big(index, |big| {
                u128::try_from(big)
                    .ok()
                    .or_else(|| i128::try_from(big).ok().map(i128::cast_unsigned))
            });
            match bits {
                Some(bits) => WasmVal::V128(bits),
                None => return Err(rt.raise(Exc::OverflowError, "int out of range for wasm v128")),
            }
        }
    })
}

/// Converts a `WebAssembly` value to Python; a `v128` becomes the unsigned int of its 16
/// bytes read little-endian, a non-null `funcref` a `wasm.FuncRef` that keeps `owner` alive.
fn to_python(rt: &mut Rt, value: WasmVal, owner: Value) -> PyResult<Value> {
    Ok(match value {
        WasmVal::I32(number) => small_int(i64::from(number)),
        WasmVal::I64(number) => return int::from_i64(rt, number),
        WasmVal::F32(number) => Value::from_f64(f64::from(number)),
        WasmVal::F64(number) => Value::from_f64(number),
        WasmVal::ExternRef(None) | WasmVal::FuncRef(None) => Value::NONE,
        // Handles are `bits + 1` of a value rooted in the interpreter's `externref` set.
        WasmVal::ExternRef(Some(handle)) => Value::from_bits(handle - 1),
        WasmVal::FuncRef(Some(handle)) => {
            let class = registered(rt, &FUNCREF_TYPE);
            return native::alloc(rt, class, PyWasmFuncRef { handle, owner });
        }
        WasmVal::V128(bits) => {
            return match i128::try_from(bits) {
                Ok(number) => int::from_i128(rt, number),
                Err(_) => int::from_big(rt, BigInt::from(bits)),
            };
        }
    })
}

/// A call's results: `None`, one value, or a tuple of two or more.
fn results_to_python(rt: &mut Rt, results: &[WasmVal], owner: Value) -> PyResult<Value> {
    match results {
        [] => Ok(Value::NONE),
        [single] => to_python(rt, *single, owner),
        _ => abi::rooted(rt, results.len(), |rt, roots| {
            for (index, &result) in results.iter().enumerate() {
                let value = to_python(rt, result, owner)?;
                roots.set(index, value);
            }
            tuple::from_slice(rt, &roots[..])
        }),
    }
}

/// Stores a host function's Python return value into `results` (whose entries hold their
/// types): ignored for none, converted for one, unpacked from a sequence for more.
fn store_results(rt: &mut Rt, returned: Value, results: &mut [WasmVal]) -> PyResult<()> {
    match results {
        [] => Ok(()),
        [single] => {
            *single = to_wasm(rt, returned, single.val_type())?;
            Ok(())
        }
        _ => {
            let items = typeops::sequence_tuple(rt, returned)?;
            let items = Gc::<Tuple>::downcast(items).expect("tuple() returns a tuple");
            let count = tuple::len(items);
            if count != results.len() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "wasm host function must return {} values, got {count}",
                        results.len()
                    ),
                ));
            }
            for (index, slot) in results.iter_mut().enumerate() {
                *slot = to_wasm(rt, tuple::item(items, index), slot.val_type())?;
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------
// Host functions.

/// Restores the previous [`INSTANTIATING`] runtime when an instantiation ends.
struct Instantiating(*mut Rt);

impl Instantiating {
    fn enter(rt: *mut Rt) -> Self {
        Self(INSTANTIATING.with(|cell| cell.replace(rt)))
    }
}

impl Drop for Instantiating {
    fn drop(&mut self) {
        INSTANTIATING.with(|cell| cell.set(self.0));
    }
}

/// Calls `callable` with `args` converted to Python and stores its converted return value.
fn call_python(
    rt: &mut Rt,
    callable: Value,
    owner: Value,
    args: &[WasmVal],
    results: &mut [WasmVal],
) -> PyResult<()> {
    let returned = abi::rooted(rt, args.len(), |rt, roots| {
        for (index, &arg) in args.iter().enumerate() {
            let value = to_python(rt, arg, owner)?;
            roots.set(index, value);
        }
        call::call(rt, callable, &roots[..], Value::NONE)
    })?;
    store_results(rt, returned, results)
}

/// The host function calling the Python `callable`, which the importing instance traces.
/// `this` is filled with the instance's object once it exists (the owner of `funcref`
/// arguments).
fn host_function(callable: Value, this: Rc<Cell<Value>>) -> HostCallback {
    Box::new(
        move |caller: &mut HostCaller<'_>, args: &[WasmVal], results: &mut [WasmVal]| {
            let state = caller.host_state();
            let rt = if state.is_null() {
                INSTANTIATING.with(Cell::get)
            } else {
                state.cast::<Rt>()
            };
            if rt.is_null() {
                return Err(HostTrap::Trap(Trap::with_message(
                    TrapCode::HostError,
                    0,
                    "Python host function called without a running interpreter",
                )));
            }
            // SAFETY: a non-null host state is the `Rt` a call wrapper of this module passed
            // to `call_with_host` (and `INSTANTIATING` the one instantiating), whose `&mut`
            // borrow is unused until the call returns; the runtime outlives the call.
            let rt = unsafe { &mut *rt };
            call_python(rt, callable, this.get(), args, results).map_err(|_| HostTrap::HostError)
        },
    )
}

/// Calls export `name` of signature `ty` with Python `args`, converting the results.
fn call_export(
    rt: &mut Rt,
    instance: &Instance,
    name: &str,
    ty: &FuncType,
    owner: Value,
    args: &[Value],
) -> PyResult<Value> {
    if args.len() != ty.params.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes {} argument{} ({} given)",
                ty.params.len(),
                if ty.params.len() == 1 { "" } else { "s" },
                args.len()
            ),
        ));
    }
    let mut values = Vec::with_capacity(args.len());
    for (&arg, &param) in args.iter().zip(ty.params.iter()) {
        values.push(to_wasm(rt, arg, param)?);
    }
    let host_state = ptr::from_mut(rt).cast::<c_void>();
    let outcome = instance.call_with_host(name, &values, host_state);
    let results = outcome.map_err(|error| raise_error(rt, error))?;
    results_to_python(rt, &results, owner)
}

// ---------------------------------------------------------------------------------------
// Compilation and instantiation.

fn module_object(rt: &mut Rt, module: CompiledModule) -> PyResult<Value> {
    let class = registered(rt, &MODULE_TYPE);
    native::alloc(rt, class, PyWasmModule { module })
}

/// Reads and compiles the `.wasm` file at the path-like `path`.
fn load_path(rt: &mut Rt, path: Value) -> PyResult<CompiledModule> {
    let resolved = fd::path_value(rt, path)?;
    let os_path = if let Some(text) = Gc::<Str>::downcast(resolved) {
        PathBuf::from(text.to_string())
    } else if let Some(raw) = Gc::<bytes::Bytes>::downcast(resolved) {
        PathBuf::from(OsStr::from_bytes(bytes::as_bytes(&raw)))
    } else {
        return Err(rt.raise(Exc::TypeError, "wasm.load() expects a path"));
    };
    let data = std::fs::read(&os_path).map_err(|error| {
        fd::raise_errno(rt, error.raw_os_error().unwrap_or(libc::EIO), path)
    })?;
    Engine::new()
        .compile(&data)
        .map_err(|error| raise_error(rt, error))
}

/// Compiles a bytes-like object, or loads a path (`str` or `os.PathLike`).
fn compile_value(rt: &mut Rt, data: Value) -> PyResult<CompiledModule> {
    if !buffer::supports(rt, data)? {
        return load_path(rt, data);
    }
    let outcome = {
        let view = buffer::get(rt, data, BufferFlags::SIMPLE)?;
        view.as_slice().map(|binary| Engine::new().compile(binary))
    };
    match outcome {
        Some(Ok(module)) => Ok(module),
        Some(Err(error)) => Err(raise_error(rt, error)),
        None => Err(rt.raise(Exc::BufferError, "wasm binary buffer is not contiguous")),
    }
}

/// `mapping[key]`, or `None` when the key is missing.
fn lookup(rt: &mut Rt, mapping: Value, key: &str) -> PyResult<Option<Value>> {
    let key = string::from_str(rt, key)?;
    match container::getitem(rt, mapping, key) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// Defines every import of `module` that `mapping` (`{module: {name: value}}`) provides,
/// appending each provided value to `keep`.
fn link(
    rt: &mut Rt,
    module: &CompiledModule,
    mapping: Value,
    keep: Gc<List>,
    this: &Rc<Cell<Value>>,
    imports: &mut Imports,
) -> PyResult<()> {
    for import in module.imports() {
        let Some(namespace) = lookup(rt, mapping, &import.module)? else {
            continue;
        };
        let Some(value) = lookup(rt, namespace, &import.name)? else {
            continue;
        };
        list::append(rt, keep, value)?;
        let provided = if let Some(func) = native::get::<PyWasmFunc>(&value) {
            func.instance.export(&func.name)
        } else if let Some(memory) = native::get::<PyWasmMemory>(&value) {
            Some(ExternVal::Memory(Rc::clone(&memory.memory)))
        } else if let Some(table) = native::get::<PyWasmTable>(&value) {
            Some(ExternVal::Table(Rc::clone(&table.table)))
        } else if let Some(global) = native::get::<PyWasmGlobal>(&value) {
            Some(ExternVal::Global(global.global.clone()))
        } else if let ImportKind::Func(type_idx) = import.kind
            && is_callable(rt, value)
        {
            let ty = module.module().types[type_idx as usize].clone();
            imports.define_func(
                &import.module,
                &import.name,
                ty,
                host_function(value, Rc::clone(this)),
            );
            continue;
        } else {
            None
        };
        let Some(provided) = provided else {
            let message = format!(
                "incompatible import type for {}.{}: expected a {}, got '{}'",
                import.module,
                import.name,
                import_kind_name(import.kind),
                rt.type_name(value)
            );
            return Err(raise_registered(rt, &LINK_ERROR, message));
        };
        imports.define(&import.module, &import.name, provided);
    }
    Ok(())
}

/// Instantiates `module` against the Python `mapping` (or `None`) and, if `wasi`, `WASI`
/// preview1 (the mapping may override single `WASI` functions).
fn instantiate(
    rt: &mut Rt,
    module: &CompiledModule,
    mapping: Value,
    wasi: bool,
) -> PyResult<Value> {
    let keep = list::with_capacity(rt, 0)?;
    let keep_value = keep.value(rt);
    abi::rooted(rt, 1, |rt, roots| {
        // Every provided value stays rooted here until the instance object traces it: the
        // start function may call Python before that object exists.
        roots.set(0, keep_value);
        let this = Rc::new(Cell::new(Value::NONE));
        let mut imports = Imports::new();
        if wasi {
            imports.define_wasi(&WasiCtx::inherit());
        }
        if !mapping.is_none() && !mapping.is_missing() {
            link(rt, module, mapping, keep, &this, &mut imports)?;
        }
        let created = {
            let _instantiating = Instantiating::enter(ptr::from_mut(rt));
            Instance::new(module, &imports)
        };
        drop(imports);
        let instance = created.map_err(|error| raise_error(rt, error))?;
        let traced: Box<[Value]> = (0..list::len(keep))
            .filter_map(|index| list::item_at(keep, index))
            .collect();
        let wrappers = vec![Value::NONE; instance.exports().len()].into_boxed_slice();
        let class = registered(rt, &INSTANCE_TYPE);
        let value = native::alloc(
            rt,
            class,
            PyWasmInstance {
                instance,
                traced,
                exports_view: Cell::new(Value::NONE),
                wrappers: RefCell::new(wrappers),
            },
        )?;
        this.set(value);
        Ok(value)
    })
}

// ---------------------------------------------------------------------------------------
// Module-level functions.

fn wasm_compile(rt: &mut Rt, _module: Value, data: Value) -> PyResult<Value> {
    let module = compile_value(rt, data)?;
    module_object(rt, module)
}

fn wasm_load(rt: &mut Rt, _module: Value, path: Value) -> PyResult<Value> {
    let module = load_path(rt, path)?;
    module_object(rt, module)
}

static INSTANTIATE: Signature = Signature {
    name: "instantiate",
    qualified: "wasm.instantiate",
    params: &["source", "imports", "wasi"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

fn wasm_instantiate(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, imports, wasi] = clinic::bind(rt, &INSTANTIATE, args, names)?;
    let wasi = clinic::flag(rt, wasi, false)?;
    let module = match native::get::<PyWasmModule>(&source) {
        Some(object) => object.module.clone(),
        None => compile_value(rt, source)?,
    };
    instantiate(rt, &module, imports, wasi)
}

// ---------------------------------------------------------------------------------------
// `wasm.Module`.

fn module_new(rt: &mut Rt, _class: Value, args: &[Value]) -> PyResult<Value> {
    let module = compile_value(rt, args[0])?;
    module_object(rt, module)
}

static MODULE_INSTANTIATE: Signature = Signature {
    name: "instantiate",
    qualified: "wasm.Module.instantiate",
    params: &["imports", "wasi"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

fn module_instantiate(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [imports, wasi] = clinic::bind(rt, &MODULE_INSTANTIATE, args, names)?;
    let wasi = clinic::flag(rt, wasi, false)?;
    let module = payload::<PyWasmModule>(rt, &this)?.module.clone();
    instantiate(rt, &module, imports, wasi)
}

fn module_disasm(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let listing = payload::<PyWasmModule>(rt, &this)?.module.dump_asm();
    string::from_str(rt, &listing)
}

fn module_exports(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = &payload::<PyWasmModule>(rt, &this)?.module;
    let exports = module.exports();
    tuple_from_fn(rt, exports.len(), |rt, index| {
        let export = &exports[index];
        let name = string::from_str(rt, &export.name)?;
        let kind = intern::intern_static(rt, export.kind.name())?;
        tuple::from_slice(rt, &[name, kind])
    })
}

fn module_imports(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = &payload::<PyWasmModule>(rt, &this)?.module;
    let imports = module.imports();
    tuple_from_fn(rt, imports.len(), |rt, index| {
        let import = &imports[index];
        let module = string::from_str(rt, &import.module)?;
        let name = string::from_str(rt, &import.name)?;
        let kind = intern::intern_static(rt, import_kind_name(import.kind))?;
        tuple::from_slice(rt, &[module, name, kind])
    })
}

/// `import_types`: for each import (in `imports` order), `(params, results)` of a function
/// import, the value type name of a global import, else `None`.
fn module_import_types(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = &payload::<PyWasmModule>(rt, &this)?.module;
    let imports = module.imports();
    tuple_from_fn(rt, imports.len(), |rt, index| {
        let type_idx = match &imports[index].kind {
            &ImportKind::Func(type_idx) => type_idx,
            ImportKind::Global(global) => return intern::intern_static(rt, global.val_type.name()),
            ImportKind::Table(_) | ImportKind::Memory(_) => return Ok(Value::NONE),
        };
        let ty = &module.module().types[type_idx as usize];
        let params = type_names(rt, &ty.params)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, params);
            let results = type_names(rt, &ty.results)?;
            tuple::from_slice(rt, &[roots[0], results])
        })
    })
}

fn module_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = &payload::<PyWasmModule>(rt, &this)?.module;
    let text = format!(
        "<wasm.Module imports={} exports={} code_size={}>",
        module.imports().len(),
        module.exports().len(),
        module.code_size()
    );
    string::from_str(rt, &text)
}

static MODULE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 1,
        max: 1,
        f: module_new,
    }),
    MethodDef::method("instantiate", NativeFn::Keywords(module_instantiate))
        .with_doc("instantiate(imports=None, *, wasi=False)\n--\n\nInstantiates the module."),
    MethodDef::method("disasm", NativeFn::NoArgs(module_disasm))
        .with_doc("disasm()\n--\n\nReturns the assembly listing of the compiled code."),
    MethodDef::getter("exports", module_exports),
    MethodDef::getter("imports", module_imports),
    MethodDef::getter("import_types", module_import_types),
    MethodDef::method("__repr__", NativeFn::NoArgs(module_repr)),
];

// ---------------------------------------------------------------------------------------
// `wasm.Instance` and `wasm.Exports`.

/// The Python wrapper of export `index` of `instance` (whose object is `owner`).
fn export_wrapper(rt: &mut Rt, instance: &Instance, owner: Value, index: usize) -> PyResult<Value> {
    let name: &str = &instance.exports()[index].name;
    match instance.export(name) {
        Some(ExternVal::Func(_)) => {
            let ty = instance
                .func_signature(name)
                .cloned()
                .expect("exported function has a signature");
            let class = registered(rt, &FUNC_TYPE);
            native::alloc(
                rt,
                class,
                PyWasmFunc {
                    instance: instance.clone(),
                    name: name.into(),
                    ty,
                    owner,
                },
            )
        }
        Some(ExternVal::Memory(memory)) => {
            let class = registered(rt, &MEMORY_TYPE);
            native::alloc(rt, class, PyWasmMemory::new(memory, owner))
        }
        Some(ExternVal::Table(table)) => {
            let class = registered(rt, &TABLE_TYPE);
            native::alloc(rt, class, PyWasmTable { table, owner })
        }
        Some(ExternVal::Global(global)) => {
            let class = registered(rt, &GLOBAL_TYPE);
            native::alloc(rt, class, PyWasmGlobal { global, owner })
        }
        None => Err(rt.raise(
            Exc::RuntimeError,
            format!("wasm export '{name}' is unavailable"),
        )),
    }
}

/// The cached wrapper of export `name` of the instance object `owner`, or `None` when the
/// instance has no such export.
fn export_value(rt: &mut Rt, owner: Value, name: &str) -> PyResult<Option<Value>> {
    let object = payload::<PyWasmInstance>(rt, &owner)?;
    let Some(index) = object
        .instance
        .exports()
        .iter()
        .position(|export| &*export.name == name)
    else {
        return Ok(None);
    };
    let cached = object.wrappers.borrow()[index];
    if !cached.is_none() {
        return Ok(Some(cached));
    }
    let wrapper = export_wrapper(rt, &object.instance, owner, index)?;
    rt.barrier_object(object_of(owner).expect("instance is a heap object"));
    object.wrappers.borrow_mut()[index] = wrapper;
    Ok(Some(wrapper))
}

fn instance_new(rt: &mut Rt, _class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    static NEW: Signature = Signature {
        name: "Instance",
        qualified: "wasm.Instance",
        params: &["module", "imports", "wasi"],
        positional_only: 0,
        positional: 2,
        required: 1,
    };
    let [source, imports, wasi] = clinic::bind(rt, &NEW, args, names)?;
    let wasi = clinic::flag(rt, wasi, false)?;
    let module = match native::get::<PyWasmModule>(&source) {
        Some(object) => object.module.clone(),
        None => compile_value(rt, source)?,
    };
    instantiate(rt, &module, imports, wasi)
}

fn instance_exports(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmInstance>(rt, &this)?;
    let cached = object.exports_view.get();
    if !cached.is_none() {
        return Ok(cached);
    }
    let class = registered(rt, &EXPORTS_TYPE);
    let view = native::alloc(rt, class, PyWasmExports { owner: this })?;
    rt.barrier_object(object_of(this).expect("instance is a heap object"));
    object.exports_view.set(view);
    Ok(view)
}

fn instance_memory(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmInstance>(rt, &this)?;
    let exports = object.instance.exports();
    let memory = exports
        .iter()
        .find(|export| export.kind == ExportKind::Memory && &*export.name == "memory")
        .or_else(|| exports.iter().find(|export| export.kind == ExportKind::Memory));
    match memory {
        Some(export) => Ok(export_value(rt, this, &export.name)?.unwrap_or(Value::NONE)),
        None => Ok(Value::NONE),
    }
}

fn instance_module(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = payload::<PyWasmInstance>(rt, &this)?
        .instance
        .module()
        .clone();
    module_object(rt, module)
}

fn instance_call(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let name = str_arg(rt, args[0], "export name")?;
    let object = payload::<PyWasmInstance>(rt, &this)?;
    let Some(ty) = object.instance.func_signature(&name) else {
        return Err(rt.raise(
            Exc::AttributeError,
            format!("wasm instance has no exported function '{name}'"),
        ));
    };
    call_export(rt, &object.instance, &name, ty, this, &args[1..])
}

fn instance_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmInstance>(rt, &this)?;
    let text = format!(
        "<wasm.Instance exports=[{}]>",
        object.instance.export_names().join(", ")
    );
    string::from_str(rt, &text)
}

static INSTANCE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(instance_new)),
    MethodDef::getter("exports", instance_exports),
    MethodDef::getter("memory", instance_memory),
    MethodDef::getter("module", instance_module),
    MethodDef::method(
        "call",
        NativeFn::Positional {
            min: 1,
            max: NativeFn::VARARGS,
            f: instance_call,
        },
    )
    .with_doc("call(name, *args)\n--\n\nCalls the exported function `name`."),
    MethodDef::method("__repr__", NativeFn::NoArgs(instance_repr)),
];

fn exports_owner(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(payload::<PyWasmExports>(rt, &this)?.owner)
}

fn exports_names(rt: &mut Rt, owner: Value) -> PyResult<Value> {
    let exports = payload::<PyWasmInstance>(rt, &owner)?.instance.exports();
    tuple_from_fn(rt, exports.len(), |rt, index| {
        string::from_str(rt, &exports[index].name)
    })
}

fn exports_getattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let text = str_arg(rt, name, "attribute name")?;
    match export_value(rt, owner, &text)? {
        Some(value) => Ok(value),
        None => Err(rt.raise(
            Exc::AttributeError,
            format!("'wasm.Exports' object has no attribute '{text}'"),
        )),
    }
}

fn exports_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let text = str_arg(rt, key, "export name")?;
    match export_value(rt, owner, &text)? {
        Some(value) => Ok(value),
        None => Err(rt.raise(Exc::KeyError, key)),
    }
}

fn exports_contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let Some(text) = Gc::<Str>::downcast(key) else {
        return Ok(Value::FALSE);
    };
    let text = text.to_string();
    let object = payload::<PyWasmInstance>(rt, &owner)?;
    let found = object
        .instance
        .exports()
        .iter()
        .any(|export| *export.name == *text);
    Ok(Value::from_bool(found))
}

fn exports_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let count = payload::<PyWasmInstance>(rt, &owner)?.instance.exports().len();
    Ok(small_int(count as i64))
}

fn exports_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let names = exports_names(rt, owner)?;
    tuple::iter(rt, Gc::<Tuple>::downcast(names).expect("names tuple"))
}

fn exports_dir(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let names = exports_names(rt, owner)?;
    let names = Gc::<Tuple>::downcast(names).expect("names tuple");
    list::from_slice(rt, tuple::as_slice(&names))
}

fn exports_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let owner = exports_owner(rt, this)?;
    let object = payload::<PyWasmInstance>(rt, &owner)?;
    let text = format!(
        "<wasm.Exports [{}]>",
        object.instance.export_names().join(", ")
    );
    string::from_str(rt, &text)
}

static EXPORTS_METHODS: &[MethodDef] = &[
    MethodDef::method("__getattr__", NativeFn::OneArg(exports_getattr)),
    MethodDef::method("__getitem__", NativeFn::OneArg(exports_getitem)),
    MethodDef::method("__contains__", NativeFn::OneArg(exports_contains)),
    MethodDef::method("__len__", NativeFn::NoArgs(exports_len)),
    MethodDef::method("__iter__", NativeFn::NoArgs(exports_iter)),
    MethodDef::method("__dir__", NativeFn::NoArgs(exports_dir)),
    MethodDef::method("__repr__", NativeFn::NoArgs(exports_repr)),
];

// ---------------------------------------------------------------------------------------
// `wasm.Func`.

fn func_call(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let func = payload::<PyWasmFunc>(rt, &this)?;
    call_export(rt, &func.instance, &func.name, &func.ty, func.owner, args)
}

fn type_names(rt: &mut Rt, types: &[ValType]) -> PyResult<Value> {
    tuple_from_fn(rt, types.len(), |rt, index| {
        intern::intern_static(rt, types[index].name())
    })
}

fn func_params(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let func = payload::<PyWasmFunc>(rt, &this)?;
    type_names(rt, &func.ty.params)
}

fn func_results(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let func = payload::<PyWasmFunc>(rt, &this)?;
    type_names(rt, &func.ty.results)
}

fn func_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let func = payload::<PyWasmFunc>(rt, &this)?;
    let text = format!("<wasm.Func {} {}>", func.name, func.ty);
    string::from_str(rt, &text)
}

static FUNC_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "__call__",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: func_call,
        },
    ),
    MethodDef::getter("params", func_params),
    MethodDef::getter("results", func_results),
    MethodDef::method("__repr__", NativeFn::NoArgs(func_repr)),
];

// ---------------------------------------------------------------------------------------
// `wasm.Memory`.

fn read_memory<'a>(rt: &mut Rt, memory: &'a RefCell<LinearMemory>) -> PyResult<Ref<'a, LinearMemory>> {
    memory
        .try_borrow()
        .map_err(|_| rt.raise(Exc::BufferError, "wasm memory is in use"))
}

fn write_memory<'a>(
    rt: &mut Rt,
    memory: &'a RefCell<LinearMemory>,
) -> PyResult<RefMut<'a, LinearMemory>> {
    memory
        .try_borrow_mut()
        .map_err(|_| rt.raise(Exc::BufferError, "wasm memory is in use"))
}

static MEMORY_NEW: Signature = Signature {
    name: "Memory",
    qualified: "wasm.Memory",
    params: &["initial", "maximum"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

fn memory_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("memory class");
    let [initial, maximum] = clinic::bind(rt, &MEMORY_NEW, args, names)?;
    let initial = u32_arg(rt, initial, "initial")?;
    let maximum = optional_u32(rt, maximum, "maximum")?;
    let memory = LinearMemory::new(initial, maximum)
        .map_err(|error| rt.raise(Exc::ValueError, error.to_string()))?;
    native::alloc(rt, class, PyWasmMemory::new(Rc::new(RefCell::new(memory)), Value::NONE))
}

fn memory_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let size = read_memory(rt, &object.memory)?.size_bytes();
    int::from_i64(rt, size as i64)
}

fn memory_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let pages = read_memory(rt, &object.memory)?.size_pages();
    Ok(small_int(i64::from(pages)))
}

fn memory_maximum(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let maximum = read_memory(rt, &object.memory)?.max_pages();
    Ok(maximum.map_or(Value::NONE, |pages| small_int(i64::from(pages))))
}

/// `grow(delta)`: also detaches the current JS `buffer` (even for `delta` 0, as the JS
/// API's `Memory.prototype.grow` does); growth that adds pages already told the listener.
fn memory_grow(rt: &mut Rt, this: Value, delta: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let delta = u32_arg(rt, delta, "delta")?;
    let mut memory = write_memory(rt, &object.memory)?;
    let previous = memory.grow(delta);
    if previous >= 0
        && delta == 0
        && let Some(listener) = memory.listener()
    {
        listener.grown();
    }
    drop(memory);
    if previous < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("wasm memory cannot grow by {delta} pages"),
        ));
    }
    Ok(small_int(i64::from(previous)))
}

/// The buffer slot of `memory`, registering it as the growth listener on first use.
fn buffer_slot(rt: &mut Rt, memory: &RefCell<LinearMemory>) -> PyResult<Rc<BufferSlot>> {
    let mut memory = write_memory(rt, memory)?;
    if let Some(listener) = memory.listener() {
        let listener = Rc::clone(listener);
        let listener: Rc<dyn Any> = listener;
        return listener
            .downcast::<BufferSlot>()
            .map_err(|_| rt.raise(Exc::RuntimeError, "wasm memory growth is observed by another embedder"));
    }
    let slot = Rc::new(BufferSlot::default());
    memory.set_listener(Rc::clone(&slot) as Rc<dyn GrowthListener>);
    Ok(slot)
}

/// `buffer`: a JS `ArrayBuffer` over the memory's current pages, with no copy; the same
/// object until growth detaches it (then a new one over the grown span). Installs the JS
/// runtime on first use from Python.
fn memory_buffer(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let cached = object.buffer.get();
    if let Some(buffer) = js_buffers::array_buffer(&cached)
        && !buffer.cell().is_detached()
    {
        return Ok(cached);
    }
    // SAFETY: native code runs on the runtime embedded in a `VmThread`.
    vm::js_runtime::ensure_installed(unsafe { VmThread::from_rt(rt) })?;
    let slot = buffer_slot(rt, &object.memory)?;
    let live = slot.cell.borrow().upgrade().filter(|cell| !cell.is_detached());
    let cell = match live {
        Some(cell) => cell,
        None => {
            let (data, size) = {
                let memory = read_memory(rt, &object.memory)?;
                (memory.data_ptr(), memory.size_bytes())
            };
            // SAFETY: the pages stay mapped readable and writable at a fixed base address for
            // the memory's lifetime, and only grow. Every buffer over the cell traces a
            // `wasm.Memory` wrapping this memory as its owner, which keeps the memory alive
            // for the buffer, its views and their Python exports (which root the buffer).
            let cell = Rc::new(unsafe { BackingCell::external(data, size, None) });
            *slot.cell.borrow_mut() = Rc::downgrade(&cell);
            cell
        }
    };
    let buffer = js_buffers::array_buffer_from_cell(rt, cell, this)?;
    let object = payload::<PyWasmMemory>(rt, &this)?;
    rt.barrier_object(object_of(this).expect("wasm.Memory is a heap object"));
    object.buffer.set(buffer);
    Ok(buffer)
}

fn memory_read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let offset = offset_arg(rt, args[0], "offset")?;
    let length = offset_arg(rt, args[1], "length")?;
    let memory = read_memory(rt, &object.memory)?;
    match memory.read(offset, length) {
        Ok(data) => bytes::from_bytes(rt, data),
        Err(trap) => Err(rt.raise(Exc::ValueError, trap.message.to_string())),
    }
}

fn memory_write(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let offset = offset_arg(rt, args[0], "offset")?;
    let data = buffer::to_vec(rt, args[1])?;
    let outcome = write_memory(rt, &object.memory)?.write(offset, &data);
    outcome.map_err(|trap| rt.raise(Exc::ValueError, trap.message.to_string()))?;
    Ok(Value::NONE)
}

/// `memory[index]` / `memory[slice]`: an int or a `bytes` copy.
fn memory_getitem(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    if let Some(range) = Gc::<Slice>::downcast(item) {
        let (start, stop, step) = slice::unpack(rt, range)?;
        let memory = read_memory(rt, &object.memory)?;
        let data = memory.as_slice();
        let (start, _, step, count) = slice::normalize(start, stop, step, data.len());
        if step == 1 {
            let start = start as usize;
            return bytes::from_bytes(rt, &data[start..start + count]);
        }
        return bytes::from_fn(rt, count, |out| {
            for (index, slot) in out.iter_mut().enumerate() {
                *slot = data[(start + index as isize * step) as usize];
            }
        });
    }
    let index = number::index_isize(rt, item, Some(Exc::IndexError))?;
    let memory = read_memory(rt, &object.memory)?;
    let data = memory.as_slice();
    let index = if index < 0 {
        index + data.len() as isize
    } else {
        index
    };
    match usize::try_from(index).ok().and_then(|index| data.get(index)) {
        Some(&byte) => Ok(small_int(i64::from(byte))),
        None => Err(rt.raise(Exc::IndexError, "wasm memory index out of range")),
    }
}

/// `memory[index] = byte` / `memory[slice] = bytes-like` (same length).
fn memory_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let (item, value) = (args[0], args[1]);
    if let Some(range) = Gc::<Slice>::downcast(item) {
        let (start, stop, step) = slice::unpack(rt, range)?;
        let source = buffer::to_vec(rt, value)?;
        let mut memory = write_memory(rt, &object.memory)?;
        let data = memory.as_mut_slice();
        let (start, _, step, count) = slice::normalize(start, stop, step, data.len());
        if source.len() != count {
            return Err(rt.raise(
                Exc::IndexError,
                "wasm memory slice assignment is wrong size",
            ));
        }
        for (index, &byte) in source.iter().enumerate() {
            data[(start + index as isize * step) as usize] = byte;
        }
        return Ok(Value::NONE);
    }
    let index = number::index_isize(rt, item, Some(Exc::IndexError))?;
    let byte = number::index_isize(rt, value, Some(Exc::ValueError))?;
    let Ok(byte) = u8::try_from(byte) else {
        return Err(rt.raise(Exc::ValueError, "byte must be in range(0, 256)"));
    };
    let mut memory = write_memory(rt, &object.memory)?;
    let data = memory.as_mut_slice();
    let index = if index < 0 {
        index + data.len() as isize
    } else {
        index
    };
    match usize::try_from(index).ok().and_then(|index| data.get_mut(index)) {
        Some(slot) => {
            *slot = byte;
            Ok(Value::NONE)
        }
        None => Err(rt.raise(Exc::IndexError, "wasm memory index out of range")),
    }
}

fn memory_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let memory = read_memory(rt, &object.memory)?;
    let text = match memory.max_pages() {
        Some(maximum) => format!("<wasm.Memory pages={} maximum={maximum}>", memory.size_pages()),
        None => format!("<wasm.Memory pages={}>", memory.size_pages()),
    };
    drop(memory);
    string::from_str(rt, &text)
}

/// The buffer export: every accessible byte, writable. The base address never moves and
/// pages are never released while the memory lives, so the span stays valid for the lease.
///
/// # Safety
/// Called only by the buffer protocol, as [`BufferProcs::get`] of `wasm.Memory`.
unsafe fn memory_export(rt: &mut Rt, this: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let object = payload::<PyWasmMemory>(rt, &this)?;
    let (data, size) = {
        let memory = read_memory(rt, &object.memory)?;
        (memory.data_ptr(), memory.size_bytes())
    };
    let lease: Rc<dyn BufferLease> = Rc::new(MemoryLease {
        _memory: Rc::clone(&object.memory),
        _counter: ExportCounter::acquire(&object.exports),
    });
    // SAFETY: the lease owns the memory, whose first `size` bytes stay mapped readable and
    // writable at a fixed base address for its whole lifetime (growth only adds pages).
    Ok(unsafe { BufferExport::bytes(data, size, BufferAccess::Writable, Some(lease)) })
}

static MEMORY_BUFFER: BufferProcs = BufferProcs::new(memory_export);

static MEMORY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(memory_new)),
    MethodDef::getter("size", memory_size),
    MethodDef::getter("byte_length", memory_len),
    MethodDef::getter("buffer", memory_buffer),
    MethodDef::getter("maximum", memory_maximum),
    MethodDef::method("grow", NativeFn::OneArg(memory_grow))
        .with_doc("grow(delta)\n--\n\nAdds `delta` pages; returns the previous page count."),
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: memory_read,
        },
    )
    .with_doc("read(offset, length)\n--\n\nReturns a copy of `length` bytes at `offset`."),
    MethodDef::method(
        "write",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: memory_write,
        },
    )
    .with_doc("write(offset, data)\n--\n\nCopies the bytes-like `data` to `offset`."),
    MethodDef::method("__len__", NativeFn::NoArgs(memory_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(memory_getitem)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: memory_setitem,
        },
    ),
    MethodDef::method("__repr__", NativeFn::NoArgs(memory_repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer))
        .with_doc("Return a buffer object that exposes the underlying memory of the object."),
    MethodDef::method(
        "__release_buffer__",
        NativeFn::OneArg(buffer::dunder_release_buffer),
    )
    .with_doc("Release the buffer object that exposes the underlying memory of the object."),
];

// ---------------------------------------------------------------------------------------
// `wasm.Table`.

static TABLE_NEW: Signature = Signature {
    name: "Table",
    qualified: "wasm.Table",
    params: &["element", "initial", "maximum"],
    positional_only: 0,
    positional: 3,
    required: 2,
};

fn table_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("table class");
    let [element, initial, maximum] = clinic::bind(rt, &TABLE_NEW, args, names)?;
    let elem = val_type_arg(rt, element)?;
    if !matches!(elem, ValType::FuncRef | ValType::ExternRef) {
        return Err(rt.raise(
            Exc::ValueError,
            "table element type must be 'funcref' or 'externref'",
        ));
    }
    let min = u32_arg(rt, initial, "initial")?;
    let max = optional_u32(rt, maximum, "maximum")?;
    let table = Table::new(TableType {
        elem,
        limits: Limits { min, max },
    })
    .map_err(|error| rt.raise(Exc::ValueError, error.to_string()))?;
    native::alloc(
        rt,
        class,
        PyWasmTable {
            table: Rc::new(RefCell::new(table)),
            owner: Value::NONE,
        },
    )
}

fn borrow_table<'a>(rt: &mut Rt, table: &'a RefCell<Table>) -> PyResult<RefMut<'a, Table>> {
    table
        .try_borrow_mut()
        .map_err(|_| rt.raise(Exc::BufferError, "wasm table is in use"))
}

/// The table slot holding the Python `value` in a table of `elem`.
fn table_entry(rt: &mut Rt, elem: ValType, value: Value) -> PyResult<TableEntry> {
    if elem == ValType::ExternRef {
        return Ok(TableEntry::externref(
            extern_handle(rt, value)?.unwrap_or(0),
        ));
    }
    Ok(match funcref_handle(rt, value)? {
        None => TableEntry::NULL,
        // SAFETY: the handle comes from a `wasm.FuncRef`, which holds a record the runtime
        // produced and keeps its owner (and so the record) alive.
        Some(handle) => unsafe { TableEntry::funcref(handle) },
    })
}

fn table_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmTable>(rt, &this)?;
    let size = borrow_table(rt, &object.table)?.len();
    Ok(small_int(i64::from(size)))
}

fn table_get(rt: &mut Rt, this: Value, index: Value) -> PyResult<Value> {
    let object = payload::<PyWasmTable>(rt, &this)?;
    let index = u32_arg(rt, index, "index")?;
    let (elem, entry) = {
        let table = borrow_table(rt, &object.table)?;
        (table.elem_type(), table.get(index))
    };
    let Ok(entry) = entry else {
        return Err(rt.raise(Exc::IndexError, "wasm table index out of range"));
    };
    to_python(rt, WasmVal::from_bits(elem, u128::from(entry.to_raw())), this)
}

fn table_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload::<PyWasmTable>(rt, &this)?;
    let index = u32_arg(rt, args[0], "index")?;
    let elem = borrow_table(rt, &object.table)?.elem_type();
    let entry = table_entry(rt, elem, args[1])?;
    let outcome = borrow_table(rt, &object.table)?.set(index, entry);
    outcome.map_err(|_| rt.raise(Exc::IndexError, "wasm table index out of range"))?;
    Ok(Value::NONE)
}

fn table_grow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload::<PyWasmTable>(rt, &this)?;
    let delta = u32_arg(rt, args[0], "delta")?;
    let elem = borrow_table(rt, &object.table)?.elem_type();
    let init = args.get(1).copied().unwrap_or(Value::NONE);
    let entry = table_entry(rt, elem, init)?;
    let previous = borrow_table(rt, &object.table)?.grow(delta, entry);
    if previous < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("wasm table cannot grow by {delta} elements"),
        ));
    }
    Ok(small_int(i64::from(previous)))
}

fn table_element(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmTable>(rt, &this)?;
    let elem = borrow_table(rt, &object.table)?.elem_type();
    intern::intern_static(rt, elem.name())
}

fn table_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmTable>(rt, &this)?;
    let table = borrow_table(rt, &object.table)?;
    let text = format!("<wasm.Table {} size={}>", table.elem_type(), table.len());
    drop(table);
    string::from_str(rt, &text)
}

static TABLE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(table_new)),
    MethodDef::getter("size", table_size),
    MethodDef::getter("element", table_element),
    MethodDef::method("__len__", NativeFn::NoArgs(table_size)),
    MethodDef::method("get", NativeFn::OneArg(table_get))
        .with_doc("get(index)\n--\n\nReturns the reference at `index`."),
    MethodDef::method(
        "set",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: table_set,
        },
    )
    .with_doc("set(index, value)\n--\n\nStores a reference at `index`."),
    MethodDef::method(
        "grow",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: table_grow,
        },
    )
    .with_doc("grow(delta, init=None)\n--\n\nAppends `delta` slots; returns the previous size."),
    MethodDef::method("__repr__", NativeFn::NoArgs(table_repr)),
];

// ---------------------------------------------------------------------------------------
// `wasm.Global`.

static GLOBAL_NEW: Signature = Signature {
    name: "Global",
    qualified: "wasm.Global",
    params: &["type", "value", "mutable"],
    positional_only: 0,
    positional: 3,
    required: 2,
};

fn global_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("global class");
    let [val_type, value, mutable] = clinic::bind(rt, &GLOBAL_NEW, args, names)?;
    let val_type = val_type_arg(rt, val_type)?;
    let mutable = clinic::flag(rt, mutable, false)?;
    let value = to_wasm(rt, value, val_type)?;
    let global = Global::new(GlobalType { val_type, mutable }, value)
        .map_err(|error| raise_error(rt, error))?;
    native::alloc(
        rt,
        class,
        PyWasmGlobal {
            global,
            owner: Value::NONE,
        },
    )
}

fn global_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmGlobal>(rt, &this)?;
    to_python(rt, object.global.get(), this)
}

fn global_set_value(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let object = payload::<PyWasmGlobal>(rt, &this)?;
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "cannot delete a wasm global's value"));
    };
    let ty = object.global.ty();
    if !ty.mutable {
        return Err(rt.raise(Exc::TypeError, "cannot set an immutable wasm global"));
    }
    let value = to_wasm(rt, value, ty.val_type)?;
    object
        .global
        .set(value)
        .map_err(|error| raise_error(rt, error))
}

fn global_mutable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmGlobal>(rt, &this)?;
    Ok(Value::from_bool(object.global.ty().mutable))
}

fn global_type(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmGlobal>(rt, &this)?;
    intern::intern_static(rt, object.global.ty().val_type.name())
}

fn global_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload::<PyWasmGlobal>(rt, &this)?;
    let ty = object.global.ty();
    let text = format!(
        "<wasm.Global {}{}>",
        if ty.mutable { "mut " } else { "" },
        ty.val_type
    );
    string::from_str(rt, &text)
}

static GLOBAL_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(global_new)),
    MethodDef::getset("value", global_value, global_set_value),
    MethodDef::getter("mutable", global_mutable),
    MethodDef::getter("type", global_type),
    MethodDef::method("__repr__", NativeFn::NoArgs(global_repr)),
];

// ---------------------------------------------------------------------------------------
// `wasm.FuncRef` and the `externref` roots.

fn funcref_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let handle = payload::<PyWasmFuncRef>(rt, &this)?.handle;
    string::from_str(rt, &format!("<wasm.FuncRef {handle:#x}>"))
}

static FUNCREF_METHODS: &[MethodDef] = &[MethodDef::method("__repr__", NativeFn::NoArgs(funcref_repr))];

static EXTERNREFS_METHODS: &[MethodDef] = &[];

// ---------------------------------------------------------------------------------------
// Module.

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("compile", NativeFn::OneArg(wasm_compile)).with_doc(
        "compile(data)\n--\n\nCompiles a bytes-like `WebAssembly` binary (or the file at a path).",
    ),
    MethodDef::method("load", NativeFn::OneArg(wasm_load))
        .with_doc("load(path)\n--\n\nReads and compiles a `.wasm` file."),
    MethodDef::method("instantiate", NativeFn::Keywords(wasm_instantiate)).with_doc(
        "instantiate(source, imports=None, *, wasi=False)\n--\n\nInstantiates a module or binary.",
    ),
];

const DOC: &str = "Compile, instantiate and call WebAssembly modules.";

fn install_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    doc: &'static str,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name,
            module: "wasm",
            doc: Some(doc),
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods,
        },
        &[],
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

fn install_exceptions(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&WASM_ERROR).is_some() {
        return Ok(());
    }
    let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let root = new_exception(vm, "wasm", "WasmError", base)?;
    vm.register_type(&WASM_ERROR, root);
    let base = root.value(&vm.rt);
    for (key, name) in [(&COMPILE_ERROR, "CompileError"), (&LINK_ERROR, "LinkError")] {
        let class = new_exception(vm, "wasm", name, base)?;
        vm.register_type(key, class);
    }
    // A trap is a run-time failure: `except RuntimeError` catches it, as JS code sees a
    // `WebAssembly.RuntimeError`.
    let runtime_error = vm.rt.ty(BuiltinType::RuntimeError).value(&vm.rt);
    let class = new_exception_with_bases(vm, "wasm", "TrapError", &[base, runtime_error])?;
    vm.register_type(&TRAP_ERROR, class);
    Ok(())
}

/// Creates the native `wasm` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    install_exceptions(vm)?;
    let types: [(&'static TypeKey, &'static str, &'static str, &'static [MethodDef]); 9] = [
        (&MODULE_TYPE, "Module", "A compiled WebAssembly module.", MODULE_METHODS),
        (&INSTANCE_TYPE, "Instance", "An instantiated WebAssembly module.", INSTANCE_METHODS),
        (&EXPORTS_TYPE, "Exports", "The exports of a WebAssembly instance.", EXPORTS_METHODS),
        (&FUNC_TYPE, "Func", "An exported WebAssembly function.", FUNC_METHODS),
        (&MEMORY_TYPE, "Memory", "A WebAssembly linear memory.", MEMORY_METHODS),
        (&TABLE_TYPE, "Table", "A WebAssembly table.", TABLE_METHODS),
        (&GLOBAL_TYPE, "Global", "A WebAssembly global.", GLOBAL_METHODS),
        (&FUNCREF_TYPE, "FuncRef", "An opaque WebAssembly function reference.", FUNCREF_METHODS),
        (&EXTERNREFS_TYPE, "_ExternRefs", "Objects passed to WebAssembly as externref.", EXTERNREFS_METHODS),
    ];
    for (key, name, doc, methods) in types {
        install_type(vm, key, name, doc, methods)?;
    }
    registered(&mut vm.rt, &MEMORY_TYPE)
        .buffer
        .set(Some(&MEMORY_BUFFER));
    if vm.state(&EXTERNREFS).is_unbound() {
        let class = registered(&mut vm.rt, &EXTERNREFS_TYPE);
        let roots = native::alloc(&mut vm.rt, class, ExternRefRoots::default())?;
        vm.set_state(&EXTERNREFS, roots);
    }
    let module = crate::module::new(vm, "wasm")?;
    let doc = string::from_str(&mut vm.rt, DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    for (name, key) in [
        ("WasmError", &WASM_ERROR),
        ("CompileError", &COMPILE_ERROR),
        ("LinkError", &LINK_ERROR),
        ("TrapError", &TRAP_ERROR),
        ("Module", &MODULE_TYPE),
        ("Instance", &INSTANCE_TYPE),
        ("Exports", &EXPORTS_TYPE),
        ("Func", &FUNC_TYPE),
        ("Memory", &MEMORY_TYPE),
        ("Table", &TABLE_TYPE),
        ("Global", &GLOBAL_TYPE),
        ("FuncRef", &FUNCREF_TYPE),
    ] {
        let class = registered(&mut vm.rt, key).value(&vm.rt);
        crate::module::add(vm, module, name, class)?;
    }
    Ok(module)
}
