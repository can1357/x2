//! The native `_pickle` accelerator, byte-identical to `CPython`'s C pickler.
//!
//! `Pickler`, `Unpickler`, `PickleBuffer`, the three exception classes and
//! `dump`/`dumps`/`load`/`loads` are ported operation for operation from `CPython` 3.14's
//! `Modules/_pickle.c` (framing, memo indices, batching and opcode choice included).
//!
//! Module state (the `copyreg` registries, `_compat_pickle` mappings, `codecs.encode`,
//! `builtins.getattr` and `functools.partial`) is captured once per module creation, as
//! `CPython`'s `_Pickle_InitState` does.

use core::cell::Cell;

use abi::Value;
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, attribute,
    buffer, call, dict, intern, repr, string, tuple,
};
use vm::{StateKey, TypeKey, VmThread};

mod pickler;
mod unpickler;

/// Registry identity of `_pickle.Pickler`.
pub static PICKLER_TYPE: TypeKey = TypeKey::new("_pickle.Pickler");
/// Registry identity of `_pickle.Unpickler`.
pub static UNPICKLER_TYPE: TypeKey = TypeKey::new("_pickle.Unpickler");
/// Registry identity of `_pickle.PicklerMemoProxy`.
pub static PICKLER_MEMO_PROXY_TYPE: TypeKey = TypeKey::new("_pickle.PicklerMemoProxy");
/// Registry identity of `_pickle.UnpicklerMemoProxy`.
pub static UNPICKLER_MEMO_PROXY_TYPE: TypeKey = TypeKey::new("_pickle.UnpicklerMemoProxy");
/// Registry identity of `pickle.PickleBuffer`.
pub static PICKLE_BUFFER_TYPE: TypeKey = TypeKey::new("pickle.PickleBuffer");

static PICKLE_ERROR: StateKey = StateKey::new("_pickle.PickleError");
static PICKLING_ERROR: StateKey = StateKey::new("_pickle.PicklingError");
static UNPICKLING_ERROR: StateKey = StateKey::new("_pickle.UnpicklingError");
static DISPATCH_TABLE: StateKey = StateKey::new("_pickle.dispatch_table");
static EXTENSION_REGISTRY: StateKey = StateKey::new("_pickle.extension_registry");
static INVERTED_REGISTRY: StateKey = StateKey::new("_pickle.inverted_registry");
static EXTENSION_CACHE: StateKey = StateKey::new("_pickle.extension_cache");
static NAME_MAPPING_2TO3: StateKey = StateKey::new("_pickle.name_mapping_2to3");
static IMPORT_MAPPING_2TO3: StateKey = StateKey::new("_pickle.import_mapping_2to3");
static NAME_MAPPING_3TO2: StateKey = StateKey::new("_pickle.name_mapping_3to2");
static IMPORT_MAPPING_3TO2: StateKey = StateKey::new("_pickle.import_mapping_3to2");
static CODECS_ENCODE: StateKey = StateKey::new("_pickle.codecs_encode");
static GETATTR: StateKey = StateKey::new("_pickle.getattr");
static PARTIAL: StateKey = StateKey::new("_pickle.partial");

/// `HIGHEST_PROTOCOL` and `DEFAULT_PROTOCOL`.
const HIGHEST_PROTOCOL: i64 = 5;

pub(super) const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
}

/// A module-state value captured at module creation.
pub(super) fn state(rt: &mut Rt, key: &'static StateKey) -> Value {
    vm(rt).state(key)
}

/// The dict held by a state key (`copyreg`/`_compat_pickle` tables, checked exact).
pub(super) fn state_dict(rt: &mut Rt, key: &'static StateKey) -> Gc<dict::Dict> {
    Gc::<dict::Dict>::downcast(state(rt, key)).expect("checked pickle state dict")
}

pub(super) fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt).registered_type(key).expect("_pickle initialized")
}

/// Raises an instance of `class` built from `message`.
pub(super) fn raise_class(rt: &mut Rt, class: Value, message: &str) -> Raised {
    let instance = string::from_str(rt, message).and_then(|text| rt.call(class, &[text]));
    match instance {
        Ok(instance) => rt.raise_value(instance),
        Err(raised) => raised,
    }
}

/// Raises `_pickle.PicklingError(message)`.
pub(super) fn pickling_error(rt: &mut Rt, message: &str) -> Raised {
    let class = state(rt, &PICKLING_ERROR);
    raise_class(rt, class, message)
}

/// Raises `_pickle.UnpicklingError(message)`.
pub(super) fn unpickling_error(rt: &mut Rt, message: &str) -> Raised {
    let class = state(rt, &UNPICKLING_ERROR);
    raise_class(rt, class, message)
}

/// Raises `class(message)` with `context` as its `__context__` (`_PyErr_ChainExceptions1`).
pub(super) fn raise_with_context(
    rt: &mut Rt,
    class: Value,
    message: &str,
    context: Value,
) -> Raised {
    let built = string::from_str(rt, message)
        .and_then(|text| rt.call(class, &[text]))
        .and_then(|exception| {
            let key = intern::intern_static(rt, "__context__")?;
            attribute::setattr(rt, exception, key, context)?;
            Ok(exception)
        });
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// `%R`.
pub(super) fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = repr::repr(rt, value)?;
    Ok(Gc::<string::Str>::downcast(text)
        .expect("repr is a str")
        .to_string())
}

/// `%S`.
pub(super) fn str_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = repr::to_str(rt, value)?;
    Ok(Gc::<string::Str>::downcast(text)
        .expect("str is a str")
        .to_string())
}

/// `PyImport_Import(name)` for a dynamic module name: imports it and returns
/// `sys.modules[name]`.
pub(super) fn import_module(rt: &mut Rt, name: Value) -> PyResult<Value> {
    let globals = dict::new(rt)?;
    let fromlist = tuple::from_slice(rt, &[])?;
    let level = Value::int(0).expect("zero");
    let thread = vm(rt);
    vm::import::import_name(thread, name, globals, Value::NONE, fromlist, level)?;
    let modules = Gc::<dict::Dict>::downcast(vm(rt).modules());
    let found = match modules {
        Some(modules) => dict::lookup(rt, modules, name)?,
        None => None,
    };
    found.ok_or_else(|| rt.raise(Exc::KeyError, name))
}

/// Argument Clinic's `_PyArg_UnpackKeywords` for a fixed signature: the first `positional_only`
/// parameters are positional-only, at most `max_positional` may be passed positionally,
/// parameters after `max_positional` are keyword-only and the first `required` are
/// required. Absent parameters are `MISSING`.
#[expect(
    clippy::too_many_arguments,
    reason = "a declarative signature: name, parameter names and three counts"
)]
pub(super) fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    names: [&str; N],
    positional_only: usize,
    max_positional: usize,
    required: usize,
    args: &[Value],
    kwnames: Value,
) -> PyResult<[Value; N]> {
    let keys = Gc::<tuple::Tuple>::downcast(kwnames);
    let keywords = keys.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    if args.len() > N {
        let kind = if positional == 0 { "keyword " } else { "" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} {kind}argument{} ({} given)",
                plural(N),
                args.len()
            ),
        ));
    }
    let min_positional = required.min(max_positional);
    if positional > max_positional {
        let message = if max_positional == 0 {
            format!("{name}() takes no positional arguments")
        } else {
            let bound = if min_positional < max_positional {
                "at most"
            } else {
                "exactly"
            };
            format!(
                "{name}() takes {bound} {max_positional} positional argument{} ({positional} given)",
                plural(max_positional)
            )
        };
        return Err(rt.raise(Exc::TypeError, message));
    }
    let required_positional_only = required.min(positional_only);
    if positional < required_positional_only {
        let bound = if required_positional_only < max_positional {
            "at least"
        } else {
            "exactly"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes {bound} {required_positional_only} positional argument{} ({positional} given)",
                plural(required_positional_only)
            ),
        ));
    }
    let mut values = [Value::MISSING; N];
    values[..positional].copy_from_slice(&args[..positional]);
    let mut duplicate = None;
    let mut unexpected = None;
    for index in 0..keywords {
        let key = tuple::item(keys.expect("keyword names"), index);
        let text = Gc::<string::Str>::downcast(key).map_or_else(String::new, |key| key.to_string());
        match names.iter().position(|parameter| *parameter == text) {
            Some(slot) if slot >= positional_only && slot >= positional => {
                values[slot] = args[positional + index];
            }
            Some(slot) if slot >= positional_only => {
                duplicate.get_or_insert((text, slot));
            }
            _ => {
                unexpected.get_or_insert(text);
            }
        }
    }
    for (slot, parameter) in names.iter().enumerate().take(required).skip(positional) {
        if values[slot].is_missing() {
            let message = if slot >= max_positional {
                format!("{name}() missing required keyword-only argument '{parameter}'")
            } else {
                format!(
                    "{name}() missing required argument '{parameter}' (pos {})",
                    slot + 1
                )
            };
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    if let Some((text, slot)) = duplicate {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument for {name}() given by name ('{text}') and position ({})",
                slot + 1
            ),
        ));
    }
    if let Some(text) = unexpected {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() got an unexpected keyword argument '{text}'"),
        ));
    }
    Ok(values)
}

/// A clinic `bool` parameter (`PyObject_IsTrue`), `default` when absent.
pub(super) fn bool_argument(rt: &mut Rt, value: Value, default: bool) -> PyResult<bool> {
    if value.is_missing() {
        Ok(default)
    } else {
        objects::number::truthy(rt, value)
    }
}

/// A clinic `str` parameter, `default` when absent.
pub(super) fn str_argument(
    rt: &mut Rt,
    function: &str,
    parameter: &str,
    value: Value,
    default: &str,
) -> PyResult<String> {
    if value.is_missing() {
        return Ok(default.to_owned());
    }
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        let type_name = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}() argument '{parameter}' must be str, not {type_name}"),
        ));
    };
    let text = text.to_string();
    if text.contains('\0') {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(text)
}

/// The payload of a `pickle.PickleBuffer`: a full read-only view, or `MISSING` once released.
struct PickleBuffer {
    view: Cell<Value>,
}

// SAFETY: the one Python edge is reported to the tracer; it is only ever replaced by the
// non-heap MISSING marker, which needs no write barrier, and dropping runs no Python.
unsafe impl NativeObject for PickleBuffer {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.view.get());
    }
}

/// The live view of a `PickleBuffer`, or the released-buffer `ValueError`.
pub(super) fn pickle_buffer_view(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = native::get::<PickleBuffer>(&this)
        .expect("PickleBuffer payload")
        .view
        .get();
    if view.is_missing() {
        return Err(rt.raise(
            Exc::ValueError,
            "operation forbidden on released PickleBuffer object",
        ));
    }
    Ok(view)
}

fn pickle_buffer_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [base] = bind(rt, "PickleBuffer", ["buffer"], 1, 1, 1, args, kwnames)?;
    let view = buffer::memoryview_with_flags(rt, base, buffer::BufferFlags::FULL_RO)?;
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    native::alloc(
        rt,
        class,
        PickleBuffer {
            view: Cell::new(view),
        },
    )
}

pub(super) fn call_method_named(
    rt: &mut Rt,
    object: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    let method = attribute::getattr(rt, object, key)?;
    rt.call(method, args)
}

fn pickle_buffer_raw(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = pickle_buffer_view(rt, this)?;
    let key = intern::intern_static(rt, "contiguous")?;
    let contiguous = attribute::getattr(rt, view, key)?;
    if !objects::number::truthy(rt, contiguous)? {
        return Err(rt.raise(
            Exc::BufferError,
            "cannot extract raw buffer from non-contiguous buffer",
        ));
    }
    let format = intern::intern_static(rt, "B")?;
    call_method_named(rt, view, "cast", &[format])
}

fn pickle_buffer_release(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let payload = native::get::<PickleBuffer>(&this).expect("PickleBuffer payload");
    let view = payload.view.get();
    if !view.is_missing() {
        // Released first so the view stays traced if an export still pins it.
        call_method_named(rt, view, "release", &[])?;
        payload.view.set(Value::MISSING);
    }
    Ok(Value::NONE)
}

/// `picklebuf_getbuf`: the wrapped view's export, so `bytes(pb)`, `bytearray(pb)` and
/// `memoryview(pb)` see the original buffer.
///
/// # Safety
/// Upholds [`buffer::BufferProcs::get`]: the export comes from the wrapped memoryview's
/// own provider, and the `PickleBuffer` (rooted by the caller's guard) traces that view.
unsafe fn pickle_buffer_export(
    rt: &mut Rt,
    this: Value,
    flags: buffer::BufferFlags,
) -> PyResult<buffer::BufferExport> {
    let view = pickle_buffer_view(rt, this)?;
    let procs = rt
        .type_of(view)
        .buffer_ops()
        .and_then(|ops| (ops as &dyn core::any::Any).downcast_ref::<buffer::BufferProcs>())
        .expect("memoryview buffer provider");
    // SAFETY: memoryview's registered provider guarantees its export contract; `this`
    // keeps `view` alive for as long as the export's guard roots `this`.
    unsafe { (procs.get)(rt, view, flags) }
}

static PICKLE_BUFFER_PROCS: buffer::BufferProcs = buffer::BufferProcs {
    get: pickle_buffer_export,
};

static PICKLE_BUFFER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(pickle_buffer_new)),
    MethodDef::method("raw", NativeFn::NoArgs(pickle_buffer_raw)).with_doc(
        "raw($self, /)\n--\n\nReturn a memoryview of the raw memory underlying this buffer.\nWill raise BufferError is the buffer isn't contiguous.",
    ),
    MethodDef::method("release", NativeFn::NoArgs(pickle_buffer_release)).with_doc(
        "release($self, /)\n--\n\nRelease the underlying buffer exposed by the PickleBuffer object.",
    ),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)).with_doc(
        "__buffer__($self, flags, /)\n--\n\nReturn a buffer object that exposes the underlying memory of the object.",
    ),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer))
        .with_doc(
            "__release_buffer__($self, buffer, /)\n--\n\nRelease the buffer object that exposes the underlying memory of the object.",
        ),
];

fn dump(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "dump";
    let [obj, file, protocol, fix_imports, buffer_callback] = bind(
        rt,
        NAME,
        ["obj", "file", "protocol", "fix_imports", "buffer_callback"],
        0,
        3,
        2,
        args,
        kwnames,
    )?;
    let fix_imports = bool_argument(rt, fix_imports, true)?;
    pickler::dump_function(rt, obj, Some(file), protocol, fix_imports, buffer_callback)?;
    Ok(Value::NONE)
}

fn dumps(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "dumps";
    let [obj, protocol, fix_imports, buffer_callback] = bind(
        rt,
        NAME,
        ["obj", "protocol", "fix_imports", "buffer_callback"],
        0,
        2,
        1,
        args,
        kwnames,
    )?;
    let fix_imports = bool_argument(rt, fix_imports, true)?;
    pickler::dump_function(rt, obj, None, protocol, fix_imports, buffer_callback)
}

/// The keyword-only options shared by `load`, `loads` and `Unpickler()`.
pub(super) struct LoadOptions {
    /// `fix_imports`.
    pub(super) fix_imports: bool,
    /// `encoding`.
    pub(super) encoding: String,
    /// `errors`.
    pub(super) errors: String,
    /// `buffers`, `MISSING` or `None` for none.
    pub(super) buffers: Value,
}

pub(super) fn load_options(
    rt: &mut Rt,
    function: &str,
    [fix_imports, encoding, errors, buffers]: [Value; 4],
) -> PyResult<LoadOptions> {
    Ok(LoadOptions {
        fix_imports: bool_argument(rt, fix_imports, true)?,
        encoding: str_argument(rt, function, "encoding", encoding, "ASCII")?,
        errors: str_argument(rt, function, "errors", errors, "strict")?,
        buffers,
    })
}

fn load(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "load";
    let [file, fix_imports, encoding, errors, buffers] = bind(
        rt,
        NAME,
        ["file", "fix_imports", "encoding", "errors", "buffers"],
        0,
        1,
        1,
        args,
        kwnames,
    )?;
    let options = load_options(rt, NAME, [fix_imports, encoding, errors, buffers])?;
    unpickler::load_function(rt, unpickler::Source::File(file), options)
}

fn loads(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "loads";
    let [data, fix_imports, encoding, errors, buffers] = bind(
        rt,
        NAME,
        ["data", "fix_imports", "encoding", "errors", "buffers"],
        1,
        1,
        1,
        args,
        kwnames,
    )?;
    let options = load_options(rt, NAME, [fix_imports, encoding, errors, buffers])?;
    unpickler::load_function(rt, unpickler::Source::Data(data), options)
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("dump", NativeFn::Keywords(dump)).with_doc(
        "dump($module, /, obj, file, protocol=None, *, fix_imports=True,\n     buffer_callback=None)\n--\n\nWrite a pickled representation of obj to the open file object file.\n\nThis is equivalent to ``Pickler(file, protocol).dump(obj)``, but may\nbe more efficient.\n\nThe optional *protocol* argument tells the pickler to use the given\nprotocol; supported protocols are 0, 1, 2, 3, 4 and 5.  The default\nprotocol is 5. It was introduced in Python 3.8, and is incompatible\nwith previous versions.\n\nSpecifying a negative protocol version selects the highest protocol\nversion supported.  The higher the protocol used, the more recent the\nversion of Python needed to read the pickle produced.\n\nThe *file* argument must have a write() method that accepts a single\nbytes argument.  It can thus be a file object opened for binary\nwriting, an io.BytesIO instance, or any other custom object that meets\nthis interface.\n\nIf *fix_imports* is True and protocol is less than 3, pickle will try\nto map the new Python 3 names to the old module names used in Python\n2, so that the pickle data stream is readable with Python 2.\n\nIf *buffer_callback* is None (the default), buffer views are serialized\ninto *file* as part of the pickle stream.  It is an error if\n*buffer_callback* is not None and *protocol* is None or smaller than 5.",
    ),
    MethodDef::method("dumps", NativeFn::Keywords(dumps)).with_doc(
        "dumps($module, /, obj, protocol=None, *, fix_imports=True,\n      buffer_callback=None)\n--\n\nReturn the pickled representation of the object as a bytes object.\n\nThe optional *protocol* argument tells the pickler to use the given\nprotocol; supported protocols are 0, 1, 2, 3, 4 and 5.  The default\nprotocol is 5. It was introduced in Python 3.8, and is incompatible\nwith previous versions.\n\nSpecifying a negative protocol version selects the highest protocol\nversion supported.  The higher the protocol used, the more recent the\nversion of Python needed to read the pickle produced.\n\nIf *fix_imports* is True and *protocol* is less than 3, pickle will\ntry to map the new Python 3 names to the old module names used in\nPython 2, so that the pickle data stream is readable with Python 2.\n\nIf *buffer_callback* is None (the default), buffer views are serialized\ninto *file* as part of the pickle stream.  It is an error if\n*buffer_callback* is not None and *protocol* is None or smaller than 5.",
    ),
    MethodDef::method("load", NativeFn::Keywords(load)).with_doc(
        "load($module, /, file, *, fix_imports=True, encoding='ASCII',\n     errors='strict', buffers=())\n--\n\nRead and return an object from the pickle data stored in a file.\n\nThis is equivalent to ``Unpickler(file).load()``, but may be more\nefficient.\n\nThe protocol version of the pickle is detected automatically, so no\nprotocol argument is needed.  Bytes past the pickled object's\nrepresentation are ignored.\n\nThe argument *file* must have two methods, a read() method that takes\nan integer argument, and a readline() method that requires no\narguments.  Both methods should return bytes.  Thus *file* can be a\nbinary file object opened for reading, an io.BytesIO object, or any\nother custom object that meets this interface.\n\nOptional keyword arguments are *fix_imports*, *encoding* and *errors*,\nwhich are used to control compatibility support for pickle stream\ngenerated by Python 2.  If *fix_imports* is True, pickle will try to\nmap the old Python 2 names to the new names used in Python 3.  The\n*encoding* and *errors* tell pickle how to decode 8-bit string\ninstances pickled by Python 2; these default to 'ASCII' and 'strict',\nrespectively.  The *encoding* can be 'bytes' to read these 8-bit\nstring instances as bytes objects.",
    ),
    MethodDef::method("loads", NativeFn::Keywords(loads)).with_doc(
        "loads($module, data, /, *, fix_imports=True, encoding='ASCII',\n      errors='strict', buffers=())\n--\n\nRead and return an object from the given pickle data.\n\nThe protocol version of the pickle is detected automatically, so no\nprotocol argument is needed.  Bytes past the pickled object's\nrepresentation are ignored.\n\nOptional keyword arguments are *fix_imports*, *encoding* and *errors*,\nwhich are used to control compatibility support for pickle stream\ngenerated by Python 2.  If *fix_imports* is True, pickle will try to\nmap the old Python 2 names to the new names used in Python 3.  The\n*encoding* and *errors* tell pickle how to decode 8-bit string\ninstances pickled by Python 2; these default to 'ASCII' and 'strict',\nrespectively.  The *encoding* can be 'bytes' to read these 8-bit\nstring instances as bytes objects.",
    ),
];

/// `PyErr_NewException(name, base, NULL)`: a mutable heap exception class.
fn new_exception(vm: &mut VmThread, name: &'static str, base: Value) -> PyResult<Value> {
    let bases = tuple::from_slice(&mut vm.rt, &[base])?;
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::downcast(namespace).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module_name = intern::intern_static(&mut vm.rt, "_pickle")?;
    dict::setitem(&mut vm.rt, entries, key, module_name)?;
    let name = intern::intern_static(&mut vm.rt, name)?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    call::call(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )
}

/// `_Pickle_InitState`: captures one attribute of an imported module, checked to be an
/// exact dict when `dict_name` names it in the error message.
fn capture(
    vm: &mut VmThread,
    module: Value,
    attribute_name: &'static str,
    key: &'static StateKey,
    dict_name: Option<&str>,
) -> PyResult<()> {
    let name = intern::intern_static(&mut vm.rt, attribute_name)?;
    let value = attribute::getattr(&mut vm.rt, module, name)?;
    if let Some(dict_name) = dict_name
        && Gc::<dict::Dict>::exact(value).is_none()
    {
        return Err(vm.rt.raise(
            Exc::RuntimeError,
            format!(
                "{dict_name} should be a dict, not {}",
                vm.rt.type_name(value)
            ),
        ));
    }
    vm.set_state(key, value);
    Ok(())
}

fn init_state(vm: &mut VmThread) -> PyResult<()> {
    let builtins = vm.rt.import_module("builtins")?;
    capture(vm, builtins, "getattr", &GETATTR, None)?;
    let copyreg = vm.rt.import_module("copyreg")?;
    capture(
        vm,
        copyreg,
        "dispatch_table",
        &DISPATCH_TABLE,
        Some("copyreg.dispatch_table"),
    )?;
    capture(
        vm,
        copyreg,
        "_extension_registry",
        &EXTENSION_REGISTRY,
        Some("copyreg._extension_registry"),
    )?;
    capture(
        vm,
        copyreg,
        "_inverted_registry",
        &INVERTED_REGISTRY,
        Some("copyreg._inverted_registry"),
    )?;
    capture(
        vm,
        copyreg,
        "_extension_cache",
        &EXTENSION_CACHE,
        Some("copyreg._extension_cache"),
    )?;
    let compat = vm.rt.import_module("_compat_pickle")?;
    capture(
        vm,
        compat,
        "NAME_MAPPING",
        &NAME_MAPPING_2TO3,
        Some("_compat_pickle.NAME_MAPPING"),
    )?;
    capture(
        vm,
        compat,
        "IMPORT_MAPPING",
        &IMPORT_MAPPING_2TO3,
        Some("_compat_pickle.IMPORT_MAPPING"),
    )?;
    capture(
        vm,
        compat,
        "REVERSE_NAME_MAPPING",
        &NAME_MAPPING_3TO2,
        Some("_compat_pickle.REVERSE_NAME_MAPPING"),
    )?;
    capture(
        vm,
        compat,
        "REVERSE_IMPORT_MAPPING",
        &IMPORT_MAPPING_3TO2,
        Some("_compat_pickle.REVERSE_IMPORT_MAPPING"),
    )?;
    let codecs = vm.rt.import_module("codecs")?;
    capture(vm, codecs, "encode", &CODECS_ENCODE, None)?;
    let functools = vm.rt.import_module("functools")?;
    capture(vm, functools, "partial", &PARTIAL, None)
}

fn install_types(vm: &mut VmThread) -> PyResult<()> {
    let buffer_type = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "PickleBuffer",
            module: "pickle",
            doc: Some("Wrapper for potentially out-of-band buffers"),
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: PICKLE_BUFFER_METHODS,
        },
        &[],
    )?;
    buffer_type.buffer.set(Some(&PICKLE_BUFFER_PROCS));
    vm.register_type(&PICKLE_BUFFER_TYPE, buffer_type);
    pickler::install(vm)?;
    unpickler::install(vm)
}

/// Creates `_pickle`, the accelerator `pickle` re-exports.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&PICKLER_TYPE).is_none() {
        install_types(vm)?;
    }
    let module = crate::module::new(vm, "_pickle")?;
    let doc = string::from_str(
        &mut vm.rt,
        "Optimized C implementation for the Python pickle module.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, key) in [
        ("PickleBuffer", &PICKLE_BUFFER_TYPE),
        ("Pickler", &PICKLER_TYPE),
        ("Unpickler", &UNPICKLER_TYPE),
    ] {
        let ty = vm.registered_type(key).expect("_pickle type").value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    let exception = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let pickle_error = new_exception(vm, "PickleError", exception)?;
    vm.set_state(&PICKLE_ERROR, pickle_error);
    let pickling_error = new_exception(vm, "PicklingError", pickle_error)?;
    vm.set_state(&PICKLING_ERROR, pickling_error);
    let unpickling_error = new_exception(vm, "UnpicklingError", pickle_error)?;
    vm.set_state(&UNPICKLING_ERROR, unpickling_error);
    crate::module::add(vm, module, "PickleError", pickle_error)?;
    crate::module::add(vm, module, "PicklingError", pickling_error)?;
    crate::module::add(vm, module, "UnpicklingError", unpickling_error)?;
    init_state(vm)?;
    for definition in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}
