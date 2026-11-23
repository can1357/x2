//! `dlopen`, `linkSymbols`, `CFunction`, `viewSource` and the library handle behind
//! `close()`.
//!
//! Every symbol becomes a native function over a leaked [`MethodDef`] whose [`NativeSig`]
//! lets compiled code call it directly (ADR 0184):
//!
//! - **ABI-direct.** When every argument and the result are integers, floats, booleans or
//!   pointers taken as numbers, and the result is `void`, a 32-bit-or-narrower integer, a
//!   boolean or a float, and the arguments fit the platform's argument registers, the entry
//!   is the C symbol itself: for exactly the values compiled
//!   code passes (numbers in the type's range, booleans), the boxed body converts them the
//!   same way, and the C result boxes the same way. Pointer arguments are declared `I64`, the
//!   range where the boxed body's CPU truncation and the typed path agree.
//! - **Otherwise** the entry is the symbol's generated wrapper over boxed values
//!   (`codegen.rs`), which throws.
//!
//! The effects are `READS | WRITES | ALLOCATES | CALLBACKS` (`| THROWS` for wrappers): C code
//! reads and writes memory JavaScript can see (typed arrays, `toArrayBuffer` views) and may
//! call any `JSCallback`, whose JavaScript allocates and can throw. Whether a library calls
//! back cannot be known from its signature (a callback may be stored and called later), so
//! every symbol declares `CALLBACKS`; compiled code then checks for a pending exception after
//! the call, which is how a callback's exception leaves the native call.
//!
//! The boxed body calls the wrapper's argv entry. Wrapper code is never freed: compiled code
//! that still holds the entry address cannot reach it once the definition is replaced, but a
//! call running while `close()` happens returns into it. `close()` replaces each function's
//! definition with [`CLOSED`], whose body throws, and unloads the library.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Component, Path, PathBuf};

use abi::{Thread, Value};
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list;
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::typeobj::Type;
use objects::{
    Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, TypeFlags, descr, int,
    to_abi, typeops,
};

use super::super::ops_helpers::js_to_string;
use super::super::properties::{self, Property};
use super::super::{
    int_value, is_js_object, name, native_props, new_str, rust_text, type_error, vm_of,
};
use super::codegen::{self, Flavor, Target};
use super::convert::{self, Arena, pointer_value};
use super::signature::{self, Declaration};
use super::types::{FfiType, Signature};
use super::{ErrorKind, argument, invalid_arguments, new_error, raise, set_own};
use crate::registry::TypeKey;

/// The native type of library handles.
static JS_FFI_LIBRARY_TYPE: TypeKey = TypeKey::new("js.FFI");

/// A wrapper's argv entry: `(thread, argv, argc) -> Value`.
type ArgvFn = unsafe extern "C" fn(*mut Thread, *const Value, u64) -> u64;

/// What the boxed body of one symbol needs; leaked, like its definition.
struct SymbolRecord {
    name: &'static str,
    argv: ArgvFn,
}

/// One compiled wrapper: its typed entry and its argv entry.
pub(super) struct Wrapper {
    entry: usize,
    argv: ArgvFn,
}

/// A library handle: the loaded library, its functions (for `close()`), and the image of a
/// `cc()` compilation.
pub(super) struct Library {
    dylib: Cell<*mut c_void>,
    functions: RefCell<Vec<Value>>,
    image: RefCell<Option<tcc::Image>>,
    closed: Cell<bool>,
}

// SAFETY: `functions` is reported to the tracer and only ever emptied after allocation; the
// raw library handle and the image are Rust-owned.
unsafe impl NativeObject for Library {
    fn trace(&self, tracer: &mut Tracer) {
        for &function in self.functions.borrow().iter() {
            tracer.value(function);
        }
    }
}

/// How a function exposes its address (Bun has two kinds of FFI functions).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Style {
    /// `dlopen`, `linkSymbols`, `CFunction`: `ptr` (a pointer value) and `native` (the
    /// function), both read-only, hidden and permanent.
    Engine,
    /// `cc()`: `ptr` as a number, read-only but enumerable and configurable.
    Compiled,
}

/// The definition a function of a closed library runs.
static CLOSED: MethodDef = MethodDef::method(
    "closed",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: call_closed },
);

fn record_of(bound: Value) -> &'static SymbolRecord {
    let address = int::to_i64(bound).expect("a symbol record address") as usize;
    // SAFETY: the bound receiver of a symbol function is the address of its leaked record.
    unsafe { &*(address as *const SymbolRecord) }
}

/// The boxed body of every symbol: the wrapper's argv entry.
fn call_symbol(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let record = record_of(bound);
    let th: *mut Thread = &raw mut rt.th;
    // SAFETY: `argv` is compiled for this symbol and takes the running thread; `args` is a
    // live window of `args.len()` values.
    let bits = unsafe { (record.argv)(th, args.as_ptr(), args.len() as u64) };
    rt.from_abi(bits)
}

fn call_closed(rt: &mut Rt, bound: Value, _: &[Value]) -> PyResult<Value> {
    let record = record_of(bound);
    Err(type_error(rt, format_args!("bun:ffi: cannot call '{}' because its library was closed", record.name)))
}

// ---------------------------------------------------------------------------------------
// Runtime entry points of generated code.
// ---------------------------------------------------------------------------------------

/// `x2_ffi_to_slot`: [`convert::write_slot`] for generated code; sets `*threw` on an
/// exception (left pending).
unsafe extern "C" fn x2_ffi_to_slot(th: *mut Thread, tag: u32, value: u64, arena: *mut *mut c_void, threw: *mut bool) -> u64 {
    // SAFETY: generated code passes the running thread and its own locals.
    let (rt, arena, threw) = unsafe { (Rt::from_thread(th), &mut *arena, &mut *threw) };
    let ty = FfiType::from_tag(tag as u8);
    let strings = if ty == FfiType::CString {
        if arena.is_null() {
            *arena = Box::into_raw(Box::<Arena>::default()).cast();
        }
        // SAFETY: the arena was made just above or by an earlier conversion of this call.
        Some(unsafe { &mut *arena.cast::<Arena>() })
    } else {
        None
    };
    match convert::write_slot(rt, ty, Value::from_bits(value), strings) {
        Ok(slot) => slot,
        Err(_) => {
            *threw = true;
            0
        }
    }
}

/// `x2_ffi_cc_to_slot`: a `cc()` wrapper's slow conversion (Bun's
/// `Bun__FFI__jsValueToSlotSlow`): a view gives its data (its length for `u64`), an
/// object other than an `ArrayBuffer` gives its own data property `ptr` (no getter runs),
/// everything else converts as the engine does, JavaScript strings refused. Sets `*threw`
/// on an exception (left pending).
unsafe extern "C" fn x2_ffi_cc_to_slot(th: *mut Thread, tag: u32, value: u64, threw: *mut bool) -> u64 {
    // SAFETY: generated code passes the running thread and its own local.
    let (rt, threw) = unsafe { (Rt::from_thread(th), &mut *threw) };
    let ty = FfiType::from_tag(tag as u8);
    let value = Value::from_bits(value);
    match convert::write_compiled_slot(rt, ty, value) {
        Ok(slot) => slot,
        Err(_) => {
            *threw = true;
            0
        }
    }
}

/// `x2_ffi_box`: [`convert::slot_value`] for generated code; `Value::ERR` on failure.
unsafe extern "C" fn x2_ffi_box(th: *mut Thread, tag: u32, slot: u64) -> u64 {
    // SAFETY: generated code passes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(convert::slot_value(rt, FfiType::from_tag(tag as u8), slot))
}

/// `x2_ffi_arena_free`: frees a call's `cstring` arena.
unsafe extern "C" fn x2_ffi_arena_free(arena: *mut c_void) {
    // SAFETY: `arena` came from `Box::into_raw` in `x2_ffi_to_slot`, freed once per call.
    drop(unsafe { Box::from_raw(arena.cast::<Arena>()) });
}

/// Compiles `source` into executable memory with the runtime's entry points available.
///
/// # Errors
/// TinyCC's diagnostics.
pub(super) fn compile(source: &str) -> Result<tcc::Image, tcc::Error> {
    let mut compiler = tcc::Compiler::new()?;
    compiler.set_options("-std=c11 -nostdlib");
    add_runtime_symbols(&mut compiler);
    compiler.compile_string(source)?;
    compiler.relocate()
}

/// Makes the runtime's entry points resolvable by generated code.
pub(super) fn add_runtime_symbols(compiler: &mut tcc::Compiler) {
    let entries: [(&str, *const c_void); 5] = [
        ("x2_ffi_to_slot", x2_ffi_to_slot as *const c_void),
        ("x2_ffi_cc_to_slot", x2_ffi_cc_to_slot as *const c_void),
        ("x2_ffi_box", x2_ffi_box as *const c_void),
        ("x2_ffi_arena_free", x2_ffi_arena_free as *const c_void),
        ("x2_ffi_callback_dispatch", super::callback::dispatch_address()),
    ];
    for (symbol, address) in entries.into_iter().chain(super::cc::napi_entries()) {
        // SAFETY: each address is an `extern "C"` function with the signature the header
        // declares, valid for the process's life.
        unsafe { compiler.add_symbol(symbol, address) };
    }
}

/// Compiles the wrappers of `units` (signature, target address) in one image, which is
/// never freed.
///
/// # Errors
/// TinyCC's diagnostics.
pub(super) fn compile_wrappers(units: &[(&Signature, usize)], flavor: Flavor) -> Result<Vec<Wrapper>, tcc::Error> {
    let mut source = codegen::header();
    for (index, &(signature, address)) in units.iter().enumerate() {
        codegen::function_wrapper(&mut source, index, signature, Target::Address(address), flavor);
    }
    let image = Box::leak(Box::new(compile(&source)?));
    Ok((0..units.len())
        .map(|index| {
            let entry = image.symbol(&format!("x2_ffi_entry_{index}")).expect("generated entry") as usize;
            let argv = image.symbol(&format!("x2_ffi_argv_{index}")).expect("generated argv entry");
            // SAFETY: `x2_ffi_argv_N` is defined with exactly `ArgvFn`'s C signature.
            let argv = unsafe { core::mem::transmute::<*const c_void, ArgvFn>(argv) };
            Wrapper { entry, argv }
        })
        .collect())
}

/// The sig kind of an ABI-direct argument, `None` when the type needs the wrapper.
const fn direct_argument(ty: FfiType) -> Option<SigArg> {
    Some(match ty {
        FfiType::Char | FfiType::I8 => SigArg::I8,
        FfiType::U8 => SigArg::U8,
        FfiType::I16 => SigArg::I16,
        FfiType::U16 => SigArg::U16,
        FfiType::I32 => SigArg::I32,
        FfiType::U32 => SigArg::U32,
        FfiType::I64 | FfiType::I64Fast | FfiType::Ptr | FfiType::CString | FfiType::Function => SigArg::I64,
        FfiType::U64 | FfiType::U64Fast => SigArg::U64,
        FfiType::F32 => SigArg::F32,
        FfiType::F64 => SigArg::F64,
        FfiType::Bool => SigArg::Bool,
        _ => return None,
    })
}

/// The sig kind of an ABI-direct result, `None` when the type needs the wrapper.
const fn direct_result(ty: FfiType) -> Option<SigRet> {
    Some(match ty {
        FfiType::Void => SigRet::Void,
        FfiType::Char | FfiType::I8 => SigRet::I8,
        FfiType::U8 => SigRet::U8,
        FfiType::I16 => SigRet::I16,
        FfiType::U16 => SigRet::U16,
        FfiType::I32 => SigRet::I32,
        FfiType::U32 => SigRet::U32,
        FfiType::F32 => SigRet::F32,
        FfiType::F64 => SigRet::F64,
        FfiType::Bool => SigRet::Bool,
        _ => return None,
    })
}

/// The leaked typed entry of a symbol.
fn native_sig(signature: &Signature, target: usize, wrapper: &Wrapper) -> &'static NativeSig {
    let effects = SigEffects::READS
        .union(SigEffects::WRITES)
        .union(SigEffects::ALLOCATES)
        .union(SigEffects::CALLBACKS);
    // Compiled code passes typed arguments in registers only: a signature that would spill
    // some to the stack (whose packing differs between platforms) calls the wrapper.
    let general_registers = if cfg!(target_arch = "x86_64") { 6 } else { 8 };
    let floats = signature.args.iter().filter(|&&ty| matches!(ty, FfiType::F32 | FfiType::F64)).count();
    let in_registers = floats <= 8 && signature.args.len() - floats <= general_registers;
    let direct: Option<Vec<SigArg>> = if in_registers {
        signature.args.iter().map(|&ty| direct_argument(ty)).collect()
    } else {
        None
    };
    let sig = match (direct, direct_result(signature.returns)) {
        (Some(args), Some(ret)) => NativeSig {
            entry: target as *const (),
            thread: false,
            args: Box::leak(args.into_boxed_slice()),
            ret,
            effects,
        },
        _ => NativeSig {
            entry: wrapper.entry as *const (),
            thread: true,
            args: Box::leak(vec![SigArg::Value; signature.args.len()].into_boxed_slice()),
            ret: SigRet::Value,
            effects: effects.union(SigEffects::THROWS),
        },
    };
    Box::leak(Box::new(sig))
}

/// A native function calling `target` through `wrapper`, named `function_name`, with its
/// `length`, `name`, `ptr` and (for [`Style::Engine`]) `native` properties.
///
/// # Errors
/// Allocation failures.
pub(super) fn make_function(
    rt: &mut Rt,
    function_name: &str,
    signature: &Signature,
    target: usize,
    wrapper: &Wrapper,
    style: Style,
) -> PyResult<Value> {
    let leaked_name: &'static str = Box::leak(function_name.to_owned().into_boxed_str());
    let record: &'static SymbolRecord = Box::leak(Box::new(SymbolRecord { name: leaked_name, argv: wrapper.argv }));
    let length = u16::try_from(signature.args.len()).expect("at most 32 arguments");
    let def: &'static MethodDef = Box::leak(Box::new(
        MethodDef::method(leaked_name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: call_symbol })
            .with_sig(native_sig(signature, target, wrapper))
            .with_js_length(length),
    ));
    let bound = int::from_i64(rt, core::ptr::from_ref(record) as i64)?;
    let function = descr::new_native_function(rt, def, bound)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, function);
        let text = new_str(rt, function_name)?;
        let storage = native_props::install(rt, function, text, int_value(i64::from(length)))?;
        let key = name(rt, "ptr")?;
        match style {
            Style::Engine => {
                let address = pointer_value(rt, target as u64)?;
                roots.set(1, address);
                properties::save(rt, storage, key, Property::data(address, false, false, false))?;
                let key = name(rt, "native")?;
                properties::save(rt, storage, key, Property::data(function, false, false, false))?;
            }
            Style::Compiled => {
                let address = super::super::number_value(target as f64);
                properties::save(rt, storage, key, Property::data(address, false, true, true))?;
            }
        }
        Ok(function)
    })
}

/// Builds the functions of `symbols` (name, signature, target) into a fresh symbols object
/// and returns it with the functions, compiling their wrappers together. `library` names
/// the library in Bun's failure message.
///
/// # Errors
/// Allocation failures; a wrapper that does not compile.
pub(super) fn build_symbols(
    rt: &mut Rt,
    symbols: &[(String, Signature, usize)],
    style: Style,
    library: Option<&str>,
) -> PyResult<(Value, Vec<Value>)> {
    let units: Vec<(&Signature, usize)> = symbols.iter().map(|(_, signature, target)| (signature, *target)).collect();
    let flavor = match style {
        Style::Engine => Flavor::Engine,
        Style::Compiled => Flavor::Compiled,
    };
    let wrappers = match compile_wrappers(&units, flavor) {
        Ok(wrappers) => wrappers,
        Err(error) => {
            let first = symbols.first().map_or("", |(symbol, _, _)| symbol.as_str());
            let message = match library {
                Some(library) => format!("Failed to create FFI function for symbol \"{first}\" in \"{library}\": {error}"),
                None => format!("Failed to create FFI function for symbol \"{first}\": {error}"),
            };
            return Err(invalid_arguments(rt, &message));
        }
    };
    let object = dict::new(rt)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let storage = Gc::<Dict>::exact(object).expect("fresh dict");
        let mut functions = Vec::with_capacity(symbols.len());
        for ((symbol, signature, target), wrapper) in symbols.iter().zip(&wrappers) {
            let function = make_function(rt, symbol, signature, *target, wrapper, style)?;
            let key = new_str(rt, symbol)?;
            dict::setitem(rt, storage, key, function)?;
            functions.push(function);
        }
        Ok((object, functions))
    })
}

/// A library handle over `functions` (and `dylib`, `image` when given).
///
/// # Errors
/// Allocation failures.
pub(super) fn new_library(rt: &mut Rt, dylib: *mut c_void, functions: Vec<Value>, image: Option<tcc::Image>) -> PyResult<Value> {
    let ty = library_type(rt)?;
    native::alloc(
        rt,
        ty,
        Library { dylib: Cell::new(dylib), functions: RefCell::new(functions), image: RefCell::new(image), closed: Cell::new(false) },
    )
}

fn library_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    let vm = vm_of(rt);
    if let Some(ty) = vm.registered_type(&JS_FFI_LIBRARY_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "FFI",
            module: "js",
            doc: Some("A bun:ffi library: its symbol functions, loaded library and compiled code."),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&JS_FFI_LIBRARY_TYPE, ty);
    Ok(ty)
}

/// `[handle, symbols]`, what `dlopen`, `linkSymbols` and `cc` return to `ffi.ts`.
pub(super) fn pair(rt: &mut Rt, handle: Value, symbols: Value) -> PyResult<Value> {
    list::from_slice(rt, &[handle, symbols])
}

// ---------------------------------------------------------------------------------------
// dlopen.
// ---------------------------------------------------------------------------------------

/// `dlerror()`'s message.
fn dl_error() -> String {
    // SAFETY: `dlerror` returns null or a NUL-terminated message owned by the C library.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        return String::new();
    }
    // SAFETY: as above; copied at once.
    unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned()
}

fn dl_open(path: &str) -> Option<*mut c_void> {
    let path = CString::new(path).ok()?;
    // SAFETY: `path` is NUL-terminated.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
    (!handle.is_null()).then_some(handle)
}

fn dl_close(handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: `handle` came from `dlopen` and is closed once.
        unsafe { libc::dlclose(handle) };
    }
}

fn dl_symbol(handle: *mut c_void, symbol: &str) -> Option<usize> {
    let symbol = CString::new(symbol).ok()?;
    // SAFETY: `handle` is a live `dlopen` handle; `symbol` is NUL-terminated.
    let address = unsafe { libc::dlsym(handle, symbol.as_ptr().cast::<c_char>()) };
    (!address.is_null()).then_some(address as usize)
}

/// `name` made absolute against the working directory, with `.` and `..` resolved
/// lexically (Bun's `FileSystem.abs`).
fn absolute(path: &str) -> String {
    let base = if Path::new(path).is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    let mut resolved = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    resolved.to_string_lossy().into_owned()
}

pub(super) const NAPI_REJECTED: &str = "napi_env / napi_value are only supported in bun:ffi cc() (compiled C source), not in dlopen/linkSymbols/CFunction/JSCallback";
const MISSING_PTR: &str = "is missing a \"ptr\" field. When using linkSymbols() or CFunction(), you must provide a \"ptr\" field with the memory address of the native function.";

/// Throws Bun's engine refusal of a signature (more than 32 arguments, a `void` argument).
fn unsupported_signature(rt: &mut Rt) -> objects::Raised {
    type_error(rt, "bun:ffi: unsupported signature")
}

/// `dlopen(path, symbols)` → `[handle, symbols]`.
pub(super) fn dlopen(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (path, table) = (argument(args, 0), argument(args, 1));
    if path.is_undefined() || path.is_none() {
        return Err(invalid_arguments(rt, "Expected string"));
    }
    let path = js_to_string(rt, path)?;
    let path = Gc::<Str>::exact(path).map(rust_text).unwrap_or_default();
    if !is_js_object(table) {
        return Err(invalid_arguments(rt, "Expected an options object with symbol names"));
    }
    if path.is_empty() {
        return Err(invalid_arguments(rt, "Invalid library name"));
    }
    let symbols = signature::symbols(rt, table)?;
    if symbols.is_empty() {
        return Err(invalid_arguments(rt, "Expected at least one symbol"));
    }
    let Some(handle) = dl_open(&path).or_else(|| dl_open(&absolute(&path))) else {
        let message = format!("Failed to open library \"{path}\": {}", dl_error());
        let error = new_error(rt, ErrorKind::Error, None, &message).and_then(|error| {
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, error);
                let code = new_str(rt, "ERR_DLOPEN_FAILED")?;
                set_own(rt, error, "code", code, true)?;
                let syscall = new_str(rt, "dlopen")?;
                set_own(rt, error, "syscall", syscall, true)?;
                set_own(rt, error, "errno", int_value(0), true)?;
                Ok(error)
            })
        });
        return Err(raise(rt, error));
    };
    let mut resolved = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        let Declaration { signature, address } = symbol.declaration;
        let target = match address.or_else(|| dl_symbol(handle, &symbol.name)) {
            Some(target) => target,
            None => {
                dl_close(handle);
                return Err(invalid_arguments(rt, &format!("Symbol \"{}\" not found in \"{path}\"", symbol.name)));
            }
        };
        if signature.uses_napi() {
            dl_close(handle);
            return Err(invalid_arguments(rt, NAPI_REJECTED));
        }
        if !signature.engine_valid() {
            dl_close(handle);
            return Err(unsupported_signature(rt));
        }
        resolved.push((symbol.name, signature, target));
    }
    let (object, functions) = match build_symbols(rt, &resolved, Style::Engine, Some(&path)) {
        Ok(built) => built,
        Err(raised) => {
            dl_close(handle);
            return Err(raised);
        }
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let library = new_library(rt, handle, functions, None)?;
        pair(rt, library, object)
    })
}

/// The declarations of a `linkSymbols`/`CFunction` table, each with its `ptr`.
fn linked(rt: &mut Rt, symbols: Vec<signature::Symbol>) -> PyResult<Vec<(String, Signature, usize)>> {
    let mut resolved = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        let Declaration { signature, address } = symbol.declaration;
        let Some(target) = address else {
            return Err(invalid_arguments(rt, &format!("Symbol \"{}\" {MISSING_PTR}", symbol.name)));
        };
        if signature.uses_napi() {
            return Err(invalid_arguments(rt, NAPI_REJECTED));
        }
        if !signature.engine_valid() {
            return Err(unsupported_signature(rt));
        }
        resolved.push((symbol.name, signature, target));
    }
    Ok(resolved)
}

/// `linkSymbols(symbols)` → `[handle, symbols]`.
pub(super) fn link_symbols(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let table = argument(args, 0);
    if !is_js_object(table) {
        return Err(invalid_arguments(rt, "Expected an options object with symbol names"));
    }
    let symbols = signature::symbols(rt, table)?;
    if symbols.is_empty() {
        return Err(invalid_arguments(rt, "Expected at least one symbol"));
    }
    let resolved = linked(rt, symbols)?;
    let (object, functions) = build_symbols(rt, &resolved, Style::Engine, None)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let library = new_library(rt, core::ptr::null_mut(), functions, None)?;
        pair(rt, library, object)
    })
}

/// `cfunction(options, name)` → the function (`new CFunction(options)`).
pub(super) fn cfunction(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (options, function_name) = (argument(args, 0), argument(args, 1));
    if !is_js_object(options) {
        return Err(invalid_arguments(rt, "Expected an options object with a \"ptr\""));
    }
    let declaration = signature::declaration(rt, options)?;
    let function_name = Gc::<Str>::exact(function_name).map_or_else(|| "CFunction".to_owned(), rust_text);
    let resolved = linked(rt, vec![signature::Symbol { name: "CFunction".to_owned(), declaration }])?;
    let (_, signature, target) = resolved.into_iter().next().expect("one declaration");
    let wrappers = compile_wrappers(&[(&signature, target)], Flavor::Engine)
        .map_err(|error| invalid_arguments(rt, &format!("Failed to create FFI function: {error}")))?;
    make_function(rt, &function_name, &signature, target, &wrappers[0], Style::Engine)
}

/// `close(handle)`: unloads the library; its functions throw from now on.
pub(super) fn close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = argument(args, 0);
    let Some(library) = native::get::<Library>(&handle) else {
        return Err(type_error(rt, "Expected this to be instanceof FFI"));
    };
    if library.closed.replace(true) {
        return Ok(Value::UNDEFINED);
    }
    let functions = core::mem::take(&mut *library.functions.borrow_mut());
    for function in functions {
        descr::set_native_def(function, &CLOSED);
    }
    dl_close(library.dylib.replace(core::ptr::null_mut()));
    // A call into this code may still be running (close() from a callback); the code stays.
    if let Some(image) = library.image.borrow_mut().take() {
        core::mem::forget(image);
    }
    Ok(Value::UNDEFINED)
}

// ---------------------------------------------------------------------------------------
// viewSource.
// ---------------------------------------------------------------------------------------

const BUFFER_LENGTH_REJECTED: &str = "buffer_length is only supported for bun:ffi dlopen/linkSymbols/CFunction arguments (the engine reads the view's byteLength at call time), not in cc(), viewSource, or JSCallback";

/// Throws `cc`/`viewSource`/`JSCallback`'s refusal of `buffer_length`.
pub(super) fn reject_buffer_length(rt: &mut Rt, signature: &Signature) -> PyResult<()> {
    if signature.uses_buffer_length() {
        return Err(invalid_arguments(rt, BUFFER_LENGTH_REJECTED));
    }
    Ok(())
}

/// `viewSource(symbols, isCallback)`: the C x2 compiles for each symbol (an array of
/// strings), or for a callback of the declared signature (a string).
pub(super) fn view_source(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, is_callback) = (argument(args, 0), argument(args, 1));
    if super::super::ops_helpers::js_truthy(is_callback) {
        if !is_js_object(object) {
            return Err(invalid_arguments(rt, "Expected an object"));
        }
        // Bun answers with this text (its callbacks are JIT code, not C); x2 keeps Bun's
        // answer so programs and tests that read it see the same string.
        signature::declaration(rt, object)?;
        return new_str(rt, "// bun:ffi callbacks are compiled by JavaScriptCore (no C source is generated)\n");
    }
    if !is_js_object(object) {
        return Err(invalid_arguments(rt, "Expected an options object with symbol names"));
    }
    let symbols = signature::symbols(rt, object)?;
    for symbol in &symbols {
        reject_buffer_length(rt, &symbol.declaration.signature)?;
    }
    let out = list::with_capacity(rt, symbols.len())?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for symbol in &symbols {
            let mut source = codegen::header();
            codegen::function_wrapper(&mut source, 0, &symbol.declaration.signature, Target::Named(&symbol.name), Flavor::Engine);
            let text = new_str(rt, &source)?;
            list::append(rt, out, text)?;
        }
        Ok(out.value(rt))
    })
}
