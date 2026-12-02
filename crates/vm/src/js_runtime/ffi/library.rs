//! `dlopen`, `linkSymbols`, `CFunction`, `viewSource` and library lifetimes.
//!
//! Boxed calls convert arguments in Rust before the shared ABI trampoline. Compiled callers
//! use the C symbol directly when their guarded values match its ABI, or a boxed entry stub.
//! `close()` replaces the native definitions before unloading a library. When a callback is
//! active, unloading waits until the C frames below it have returned.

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
    Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, TypeFlags, descr, to_abi,
    typeops,
};

use super::super::ops_helpers::js_to_string;
use super::super::properties::{self, Property};
use super::super::{
    int_value, is_js_object, name, native_props, new_str, rust_text, type_error, vm_of,
};
use super::callback;
use super::convert::{self, Arena, pointer_value};
use super::signature::{self, Declaration};
use super::trampoline::{self, Frame, Handler};
use super::types::{FfiType, Signature};
use super::{ErrorKind, argument, invalid_arguments, new_error, raise, set_own};
use crate::registry::TypeKey;

/// The native type of library handles.
static JS_FFI_LIBRARY_TYPE: TypeKey = TypeKey::new("js.FFI");
/// The native type of the bound receivers of symbol functions.
static JS_FFI_SYMBOL_TYPE: TypeKey = TypeKey::new("js.FFISymbol");

/// Immutable symbol context retained by its boxed receiver and any compiled entry.
struct SymbolTarget {
    name: &'static str,
    address: usize,
    signature: Signature,
}

// SAFETY: the receiver holds only a reference to process-lifetime Rust data, with no GC edges.
unsafe impl NativeObject for &'static SymbolTarget {}

thread_local! {
    /// Libraries [`close`] unloaded while a `JSCallback` ran on this thread, waiting for
    /// [`retire_closed`].
    static RETIRING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// A library handle: the loaded library and its functions (for `close()`).
pub(super) struct Library {
    dylib: Cell<*mut c_void>,
    functions: RefCell<Vec<Value>>,
    closed: Cell<bool>,
}

// SAFETY: `functions` is reported to the tracer and only ever emptied after allocation; the
// raw library handle is Rust-owned.
unsafe impl NativeObject for Library {
    fn trace(&self, tracer: &mut Tracer) {
        for &function in self.functions.borrow().iter() {
            tracer.value(function);
        }
    }
}

/// The definition a function of a closed library runs.
static CLOSED: MethodDef = MethodDef::method(
    "closed",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: call_closed },
);

fn target_of(bound: &Value) -> &'static SymbolTarget {
    *native::get::<&'static SymbolTarget>(bound).expect("the bound receiver of a symbol function")
}

fn call_symbol(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    invoke(rt, target_of(&bound), args)
}

fn call_closed(rt: &mut Rt, bound: Value, _: &[Value]) -> PyResult<Value> {
    let name = target_of(&bound).name;
    Err(type_error(rt, format_args!("bun:ffi: cannot call '{name}' because its library was closed")))
}

/// Marshals a boxed call, keeping temporary strings alive through result conversion.
fn invoke(rt: &mut Rt, target: &SymbolTarget, args: &[Value]) -> PyResult<Value> {
    let mut arena = Arena::default();
    let mut slots = [0; Signature::MAX_ARGUMENTS];
    let signature = &target.signature;
    let slots = &mut slots[..signature.args.len()];
    for (index, &ty) in signature.args.iter().enumerate() {
        let value = argument(args, index);
        slots[index] = if let Some(slot) = convert::span_slot(rt, ty, value)? {
            arena.track(index, ty, value);
            slot
        } else {
            convert::write_slot(rt, ty, value, Some(&mut arena))?
        };
    }
    arena.settle(slots);
    // SAFETY: the supplied FFI declaration is the caller's contract for this symbol.
    let result = unsafe { trampoline::call(target.address, signature, slots) };
    if rt.is_pending() {
        return Err(rt.raised());
    }
    convert::slot_value(rt, signature.returns, result)
}

/// Boxed typed entry: the thread and all `Value` arguments fit in general registers.
unsafe extern "C" fn enter_symbol(context: *const c_void, frame: *const Frame) -> u64 {
    // SAFETY: the stub supplies the process-lifetime symbol and its own frame.
    let (target, frame) = unsafe { (&*context.cast::<SymbolTarget>(), &*frame) };
    let (thread, words) = frame.general().split_first().expect("thread register");
    let mut args = [Value::UNDEFINED; trampoline::BOXED_ARGUMENTS];
    let args = &mut args[..target.signature.args.len()];
    for (arg, &word) in args.iter_mut().zip(words) {
        *arg = Value::from_bits(word);
    }
    // SAFETY: the typed entry receives the running thread as its first argument.
    let rt = unsafe { Rt::from_thread(*thread as *mut Thread) };
    to_abi(invoke(rt, target, args))
}

/// The type of an argument that compiled code can pass directly.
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

/// A guarded direct call into C when the JIT can pass the whole signature in registers.
fn direct_sig(signature: &Signature, target: usize) -> Option<NativeSig> {
    let ret = direct_result(signature.returns)?;
    if !trampoline::register_only(&signature.args) {
        return None;
    }
    let args: Vec<_> = signature.args.iter().copied().map(direct_argument).collect::<Option<_>>()?;
    Some(NativeSig {
        entry: target as *const (),
        thread: false,
        args: Box::leak(args.into_boxed_slice()),
        ret,
        effects: CALL_EFFECTS,
    })
}

// Even a scalar native can call a JSCallback, which can allocate and leave an exception.
const CALL_EFFECTS: SigEffects = SigEffects::READS
    .union(SigEffects::WRITES)
    .union(SigEffects::ALLOCATES)
    .union(SigEffects::CALLBACKS);

type Resolved = (String, Signature, usize);
type Binding = (&'static SymbolTarget, Option<NativeSig>);

/// Creates the binding records and batches boxed entry stubs in one sealed mapping.
fn bind(symbols: Vec<Resolved>) -> std::io::Result<Vec<Binding>> {
    let mut entries = Vec::new();
    let bindings: Vec<_> = symbols.into_iter().map(|(name, signature, address)| {
        let direct = direct_sig(&signature, address);
        let target: &'static SymbolTarget = Box::leak(Box::new(SymbolTarget {
            name: Box::leak(name.into_boxed_str()), address, signature,
        }));
        if direct.is_none() && target.signature.args.len() <= trampoline::BOXED_ARGUMENTS {
            entries.push((enter_symbol as Handler, core::ptr::from_ref(target).cast()));
        }
        (target, direct)
    }).collect();
    let mut stubs = trampoline::stubs(&entries)?.into_iter();
    Ok(bindings.into_iter().map(|(target, direct)| {
        let sig = direct.or_else(|| {
            let len = target.signature.args.len();
            if len > trampoline::BOXED_ARGUMENTS {
                return None;
            }
            Some(NativeSig {
                entry: stubs.next().expect("boxed entry stub") as *const (),
                thread: true,
                args: Box::leak(vec![SigArg::Value; len].into_boxed_slice()),
                ret: SigRet::Value,
                effects: CALL_EFFECTS.union(SigEffects::THROWS),
            })
        });
        (target, sig)
    }).collect())
}

/// Exposes a bound symbol as a JS function with `ptr` and `native` properties.
fn make_function(rt: &mut Rt, (target, sig): Binding) -> PyResult<Value> {
    let length = target.signature.args.len() as u16;
    let mut def = MethodDef::method(target.name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: call_symbol })
        .with_js_length(length);
    if let Some(sig) = sig {
        def = def.with_sig(Box::leak(Box::new(sig)));
    }
    let def = Box::leak(Box::new(def));
    let ty = native_type(rt, &JS_FFI_SYMBOL_TYPE, "FFISymbol", "The bound receiver of a bun:ffi symbol function.")?;
    let bound = native::alloc(rt, ty, target)?;
    let function = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, bound);
        descr::new_native_function(rt, def, bound)
    })?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, function);
        let text = new_str(rt, target.name)?;
        let storage = native_props::install(rt, function, text, int_value(i64::from(length)))?;
        let key = name(rt, "ptr")?;
        let address = pointer_value(rt, target.address as u64)?;
        roots.set(1, address);
        properties::save(rt, storage, key, Property::data(address, false, false, false))?;
        let key = name(rt, "native")?;
        properties::save(rt, storage, key, Property::data(function, false, false, false))?;
        Ok(function)
    })
}

/// Builds a library's symbol object and the functions invalidated when it closes.
fn build_symbols(rt: &mut Rt, symbols: Vec<Resolved>) -> PyResult<(Value, Vec<Value>)> {
    let bindings = bind(symbols).map_err(|error| invalid_arguments(rt, &format!("Failed to create FFI entry stubs: {error}")))?;
    let object = dict::new(rt)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        let storage = Gc::<Dict>::exact(object).expect("fresh dict");
        let mut functions = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let key = new_str(rt, binding.0.name)?;
            roots.set(1, key);
            let function = make_function(rt, binding)?;
            dict::setitem(rt, storage, key, function)?;
            functions.push(function);
        }
        Ok((object, functions))
    })
}

/// A library handle over `functions` (and `dylib` when not null).
///
/// # Errors
/// Allocation failures.
fn new_library(rt: &mut Rt, dylib: *mut c_void, functions: Vec<Value>) -> PyResult<Value> {
    let ty = native_type(rt, &JS_FFI_LIBRARY_TYPE, "FFI", "A bun:ffi library: its symbol functions and loaded library.")?;
    native::alloc(
        rt,
        ty,
        Library { dylib: Cell::new(dylib), functions: RefCell::new(functions), closed: Cell::new(false) },
    )
}

/// The native type `key` registers, named `js.<type_name>`, made on first use.
fn native_type(rt: &mut Rt, key: &'static TypeKey, type_name: &'static str, doc: &'static str) -> PyResult<Gc<Type>> {
    let vm = vm_of(rt);
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    // The library handle is returned to JS. The function's bound symbol target never is.
    let create = if core::ptr::eq(key, &JS_FFI_LIBRARY_TYPE) {
        super::super::native_expando::new_type
    } else {
        typeops::new_static_type
    };
    let ty = create(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: type_name,
            module: "js",
            doc: Some(doc),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

/// `[handle, symbols]`, what `dlopen` and `linkSymbols` return to `ffi.ts`.
fn pair(rt: &mut Rt, handle: Value, symbols: Value) -> PyResult<Value> {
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
    let (object, functions) = match build_symbols(rt, resolved) {
        Ok(built) => built,
        Err(raised) => {
            dl_close(handle);
            return Err(raised);
        }
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let library = new_library(rt, handle, functions)?;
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
    let (object, functions) = build_symbols(rt, resolved)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let library = new_library(rt, core::ptr::null_mut(), functions)?;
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
    let mut resolved = linked(rt, vec![signature::Symbol { name: "CFunction".to_owned(), declaration }])?;
    resolved[0].0 = function_name;
    let mut bindings = bind(resolved)
        .map_err(|error| invalid_arguments(rt, &format!("Failed to create FFI function: {error}")))?;
    make_function(rt, bindings.pop().expect("one declaration"))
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
    let dylib = library.dylib.replace(core::ptr::null_mut());
    if !dylib.is_null() && callback::in_callback() {
        // The C code that called the running callback may be this library's.
        RETIRING.with_borrow_mut(|retiring| retiring.push(dylib as usize));
    } else {
        dl_close(dylib);
    }
    Ok(Value::UNDEFINED)
}

/// Whether libraries closed during a callback wait for [`retire_closed`].
pub(super) fn retiring() -> bool {
    RETIRING.with_borrow(|retiring| !retiring.is_empty())
}

/// Unloads the libraries closed during callbacks once no callback runs on this thread. The
/// last `JSCallback` call to return posts it as a host task while [`retiring`]: when a
/// nested event loop inside another callback runs that task too early, that callback's
/// return posts it again.
pub(super) fn retire_closed() {
    if !callback::in_callback() {
        for handle in RETIRING.take() {
            dl_close(handle as *mut c_void);
        }
    }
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

/// `viewSource(symbols, isCallback)`: declarations for symbols, or a callback note.
pub(super) fn view_source(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, is_callback) = (argument(args, 0), argument(args, 1));
    if super::super::ops_helpers::js_truthy(is_callback) {
        if !is_js_object(object) {
            return Err(invalid_arguments(rt, "Expected an object"));
        }
        signature::declaration(rt, object)?;
        return new_str(rt, "// x2 uses a machine-code callback trampoline; no C source is generated\n");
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
            let signature = &symbol.declaration.signature;
            let params = signature.args.iter().map(|ty| ty.c_type()).collect::<Vec<_>>();
            let params = if params.is_empty() { "void".to_owned() } else { params.join(", ") };
            let source = format!("// x2 uses a native call trampoline\n{} {}({params});\n", signature.returns.c_type(), symbol.name);
            let text = new_str(rt, &source)?;
            list::append(rt, out, text)?;
        }
        Ok(out.value(rt))
    })
}
