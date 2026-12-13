//! PEP 810 explicit lazy imports, as CPython 3.15.2 implements them
//! (`Objects/lazyimportobject.c` and the lazy parts of `Python/import.c` and `Python/ceval.c`).
//!
//! `lazy import a.b` and `lazy from a import b` bind a `lazy_import` placeholder instead of
//! importing. A root placeholder records the absolute module name and the fromlist; `IMPORT_FROM`
//! on a root makes a projection (the root plus one attribute name). Loading a placeholder from
//! a namespace (`LOAD_NAME`, `LOAD_GLOBAL`, `LOAD_FROM_DICT_OR_*`, a module attribute) reifies
//! it: the import runs through the root's `builtins.__import__` and the binding is replaced by
//! the value. Plain dictionary reads (`globals()['x']`, `dict.get`, `items()`) return the
//! placeholder itself. Every name a placeholder stands for is in `sys.lazy_modules` until a
//! module of that name finishes loading; parents remember their pending children so that
//! `pkg.child` attribute access on a reified `pkg` imports the child.
use super::{
    absolute_name, find_and_load_lazy_submodule, get_attr, import_error, import_name,
    is_default_import, original_modules,
};
use crate::frame::PythonFrame;
use crate::function::Function;
use crate::modules::text;
use crate::{StateKey, TypeKey, VmThread, module, traceback};
use abi::Value;
use objects::dict::{self, Dict};
use objects::native::{self, NativeObject};
use objects::set::Set;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, TypeFlags, attrs,
    call as object_call, container, intern, number, repr, string, tuple, typeops,
};
use std::cell::Cell;

/// Registry identity of the `lazy_import` type (`types.LazyImportType`).
pub static LAZY_IMPORT_TYPE: TypeKey = TypeKey::new("lazy_import");

/// `sys.lazy_modules`: the names lazy imports stand for that have not finished loading.
static LAZY_MODULES: StateKey = StateKey::new("import.lazy_modules");
/// Parent name -> {child name -> declaring placeholder, or `None`}.
static PENDING_SUBMODULES: StateKey = StateKey::new("import.lazy_pending_submodules");
/// `sys.set_lazy_imports` mode: `True` for `'all'`; unset means the `-X lazy_imports` flag.
static MODE_ALL: StateKey = StateKey::new("import.lazy_imports_all");
/// `sys.set_lazy_imports_filter` callable; unset or `None` means no filter.
static FILTER: StateKey = StateKey::new("import.lazy_imports_filter");
/// The placeholders being resolved (a dict used as an identity set): re-entry is a cycle.
static RESOLVING: StateKey = StateKey::new("import.lazy_resolving");
/// Set once a plain dotted lazy import bound only its top-level package.
static HAS_LAZY_SUBMODULES: StateKey = StateKey::new("import.has_lazy_submodules");

/// `IMPORT_NAME` mode bits (`C & 3`; 0 is a plain import): the `lazy` keyword.
const MODE_LAZY: usize = 1;
/// `IMPORT_NAME` mode bits: an import that is never lazy (`try`, function, class, `*`).
const MODE_EAGER: usize = 2;

const TYPE_DOC: &str = "lazy_import(builtins, name, fromlist=None, /)\n--\n\nRepresents a lazy import that will be resolved on first use.\n\nInstances of this object accessed from the global scope will be\nautomatically imported based upon their name and then replaced with\nthe imported value.";

/// One placeholder: a root (`builtins` set, `from` a name) or a projection (`from` a
/// placeholder, `attr` the attribute it takes from that placeholder's result).
struct LazyImport {
    /// Root: the builtins mapping whose `__import__` resolves it. Projection: `None`.
    builtins: Value,
    /// Root: the absolute module name. Projection: the source placeholder.
    from: Value,
    /// Root: the fromlist (`None` or a tuple). Projection: the attribute name.
    attr: Value,
    /// The function whose instruction declared it, or `None`.
    function: Value,
    /// That instruction's word offset in the function's code.
    offset: u32,
    /// A plain dotted root that resolved through its top-level package (`lz_active`).
    active: Cell<bool>,
}

// SAFETY: `trace` reports the four Value edges; dropping frees nothing.
unsafe impl NativeObject for LazyImport {
    /// Values, a number and a flag: heap images take it as it is.
    const IMAGE: objects::native::NativeImage = objects::native::NativeImage::Plain;
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.builtins);
        tracer.value(self.from);
        tracer.value(self.attr);
        tracer.value(self.function);
    }
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("__getattribute__", NativeFn::OneArg(lazy_getattribute)),
    MethodDef::method("__repr__", NativeFn::NoArgs(lazy_repr)),
    MethodDef::method("resolve", NativeFn::NoArgs(lazy_resolve)).with_doc(
        "resolve($self, /)\n--\n\nResolve the lazy import and return the imported object.",
    ),
];

/// Creates and registers the `lazy_import` type (once per interpreter).
pub(super) fn install_type(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&LAZY_IMPORT_TYPE).is_some() {
        return Ok(());
    }
    let spec = typeops::StaticTypeSpec {
        name: "lazy_import",
        module: "builtins",
        doc: Some(TYPE_DOC),
        layout: native::layout(0),
        flags: TypeFlags::DISALLOW_INSTANTIATION,
        methods: METHODS,
    };
    let ty = typeops::new_static_type(&mut vm.rt, &spec, &[])?;
    vm.rt.set_lazy_import_type(ty);
    vm.register_type(&LAZY_IMPORT_TYPE, ty);
    Ok(())
}

/// True when `value` is a `lazy_import` placeholder.
#[inline]
pub fn is_lazy(value: Value) -> bool {
    objects::runtime::is_lazy_import(value)
}

fn payload(value: &Value) -> &LazyImport {
    native::get::<LazyImport>(value).expect("a lazy_import payload")
}

/// The `(builtins, from, attr)` triple of a placeholder.
fn fields(value: Value) -> (Value, Value, Value) {
    let lazy = payload(&value);
    (lazy.builtins, lazy.from, lazy.attr)
}

fn new_placeholder(
    vm: &mut VmThread,
    declared: Option<(Value, u32)>,
    builtins: Value,
    from: Value,
    attr: Value,
) -> PyResult<Value> {
    let ty = vm
        .registered_type(&LAZY_IMPORT_TYPE)
        .expect("the import system installed lazy_import");
    let (function, offset) = declared.unwrap_or((Value::NONE, 0));
    native::alloc(
        &mut vm.rt,
        ty,
        LazyImport {
            builtins,
            from,
            attr,
            function,
            offset,
            active: Cell::new(false),
        },
    )
}

/// The declaring location a Python frame is at: its function and instruction offset.
fn declaration(rt: &Rt, frame: PythonFrame) -> (Value, u32) {
    (frame.function.value(rt), frame.offset())
}

/// Initializes the per-interpreter state and returns the set `sys.lazy_modules` binds.
pub fn init_lazy_imports(vm: &mut VmThread) -> PyResult<Value> {
    install_type(vm)?;
    let modules = objects::set::new(&mut vm.rt)?;
    vm.set_state(&LAZY_MODULES, modules);
    let pending = dict::new(&mut vm.rt)?;
    vm.set_state(&PENDING_SUBMODULES, pending);
    Ok(modules)
}

/// True in mode `'all'`: every eligible module-level import is lazy.
pub fn lazy_imports_all(vm: &VmThread) -> bool {
    let mode = vm.state(&MODE_ALL);
    if mode.is_unbound() {
        crate::program::flags(vm).lazy_imports
    } else {
        mode == Value::TRUE
    }
}

/// Sets the mode: `true` for `'all'`, `false` for `'normal'`.
pub fn set_lazy_imports_all(vm: &mut VmThread, all: bool) {
    vm.set_state(&MODE_ALL, Value::from_bool(all));
}

/// The lazy-imports filter, or `None`.
pub fn lazy_imports_filter(vm: &VmThread) -> Value {
    let filter = vm.state(&FILTER);
    if filter.is_unbound() {
        Value::NONE
    } else {
        filter
    }
}

/// Installs the lazy-imports filter (`None` clears it).
pub fn set_lazy_imports_filter(vm: &mut VmThread, filter: Value) {
    vm.set_state(&FILTER, filter);
}

fn str_value(rt: &mut Rt, text: &str) -> PyResult<Value> {
    string::from_str(rt, text)
}

/// `mapping[key]` or `None` for a missing key (`PyMapping_GetOptionalItem`).
fn mapping_get(rt: &mut Rt, mapping: Value, key: Value) -> PyResult<Option<Value>> {
    if let Some(mapping) = Gc::<Dict>::exact(mapping) {
        return dict::lookup(rt, mapping, key);
    }
    match container::getitem(rt, mapping, key) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `sys.modules[name]` in the interpreter's own module table, `None` entries included.
fn loaded_module(vm: &mut VmThread, name: Value) -> PyResult<Option<Value>> {
    let modules = original_modules(vm)?;
    dict::lookup(&mut vm.rt, modules, name)
}

/// `_PyModuleSpec_IsInitializing`: `spec._initializing` is true.
fn spec_initializing(rt: &mut Rt, spec: Option<Value>) -> PyResult<bool> {
    let Some(spec) = spec else {
        return Ok(false);
    };
    let key = intern::intern_static(rt, "_initializing")?;
    match objects::attribute::getattr_opt(rt, spec, key)? {
        Some(value) => number::truthy(rt, value),
        None => Ok(false),
    }
}

/// Whether `module.__spec__` reports an import in progress.
fn module_initializing(rt: &mut Rt, module: Value) -> PyResult<bool> {
    let key = rt.name(Name::Spec);
    let spec = objects::attribute::getattr_opt(rt, module, key)?;
    spec_initializing(rt, spec)
}

/// `result`, with a raised `Exception` (not a bare `BaseException`) turned into `fallback`.
fn swallow<T>(rt: &mut Rt, result: PyResult<T>, fallback: T) -> PyResult<T> {
    match result {
        Err(_) if rt.catch(Exc::Exception) => Ok(fallback),
        other => other,
    }
}

// ---------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------

fn nonempty_fromlist(attr: Value) -> bool {
    !attr.is_none() && Gc::<tuple::Tuple>::downcast(attr).is_none_or(|t| tuple::len(t) > 0)
}

/// The dotted name of the object resolving the placeholder returns (`lazy_import_path`).
///
/// Attribute placeholders chain without bound (`lazy import a.b.c...`), so the chain is
/// walked to its root in a loop and the attribute names appended afterwards.
fn path(value: Value) -> String {
    let mut attrs = Vec::new();
    let (mut from, mut attr) = (fields(value).1, fields(value).2);
    while is_lazy(from) {
        attrs.push(attr);
        (from, attr) = (fields(from).1, fields(from).2);
    }
    let from = text(from).unwrap_or_default();
    let mut result = if nonempty_fromlist(attr) {
        from
    } else {
        // __import__("a.b") returns the top-level package `a`.
        from.split('.').next().unwrap_or_default().to_owned()
    };
    for &attr in attrs.iter().rev() {
        result.push('.');
        result.push_str(&text(attr).unwrap_or_default());
    }
    result
}

/// The name repr and errors show (`lazy_import_name`).
fn display_name(value: Value) -> String {
    let (_, from, attr) = fields(value);
    if is_lazy(from) {
        return path(value);
    }
    let from = text(from).unwrap_or_default();
    if nonempty_fromlist(attr) {
        format!("{from}...")
    } else {
        from
    }
}

fn quoted(rt: &mut Rt, name: &str) -> PyResult<String> {
    let value = str_value(rt, name)?;
    let shown = repr::repr(rt, value)?;
    Ok(text(shown).unwrap_or_default())
}

fn lazy_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = display_name(this);
    str_value(rt, &format!("<lazy_import '{name}'>"))
}

fn lazy_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    if let Some(value) = attrs::generic_getattr(rt, this, name)? {
        return Ok(value);
    }
    let attribute = repr::repr(rt, name)?;
    let attribute = text(attribute).unwrap_or_default();
    let target = quoted(rt, &display_name(this))?;
    Err(rt.raise(
        Exc::AttributeError,
        format!("cannot access attribute {attribute} on unresolved lazy import {target}"),
    ))
}

fn lazy_resolve(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // SAFETY: native methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    resolve(vm, this)
}

// ---------------------------------------------------------------------------------------
// Creation: IMPORT_NAME, __lazy_import__, IMPORT_FROM
// ---------------------------------------------------------------------------------------

/// `frame.f_globals is frame.f_locals`: module-level code (or `exec` with one namespace).
fn module_level(frame: &PythonFrame) -> bool {
    let function = frame.function;
    function.code().locals_slot().is_some_and(|slot| {
        // SAFETY: the frame is live and its code reserves this locals slot.
        unsafe { *frame.base.add(slot) == function.globals() }
    })
}

/// `IMPORT_NAME` with its PEP 810 mode (`_PyEval_LazyImportName` / `_PyEval_ImportName`).
pub fn import_name_mode(
    vm: &mut VmThread,
    name: Value,
    fromlist: Value,
    level: Value,
    mode: usize,
) -> PyResult<Value> {
    let frame = vm
        .python_frames()
        .next()
        .expect("IMPORT_NAME runs in a Python frame");
    let function: &Function = &frame.function;
    let (globals, builtins) = (function.globals(), function.builtins());
    let locals = function.code().locals_slot().map_or(Value::NONE, |slot| {
        // SAFETY: the frame is live and its code reserves this locals slot.
        unsafe { *frame.base.add(slot) }
    });
    if mode == MODE_EAGER {
        return import_eager(vm, builtins, globals, locals, name, fromlist, level);
    }
    let at_module_level = module_level(&frame);
    let mut lazy = mode == MODE_LAZY;
    if !lazy && lazy_imports_all(vm) {
        lazy = at_module_level;
    }
    if !lazy && at_module_level {
        lazy = in_lazy_modules(vm, globals, name, level)?;
    }
    if !lazy {
        return import_eager(vm, builtins, globals, locals, name, fromlist, level);
    }
    let key = intern::intern_static(&mut vm.rt, "__lazy_import__")?;
    let Some(importer) = mapping_get(&mut vm.rt, builtins, key)? else {
        return Err(vm.rt.raise(Exc::ImportError, "__lazy_import__ not found"));
    };
    if is_default_lazy_import(importer) {
        let level = level_int(&mut vm.rt, level)?;
        return lazy_import_module_level(vm, name, builtins, globals, locals, fromlist, level);
    }
    object_call::call(
        &mut vm.rt,
        importer,
        &[name, globals, locals, fromlist, level],
        Value::NONE,
    )
}

fn level_int(rt: &mut Rt, level: Value) -> PyResult<i32> {
    let level = number::index(rt, level)?;
    objects::int::to_i64(level)
        .and_then(|level| i32::try_from(level).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// A non-lazy `IMPORT_NAME`: `builtins.__import__`, the native importer when unreplaced.
pub fn import_eager(
    vm: &mut VmThread,
    builtins: Value,
    globals: Value,
    locals: Value,
    name: Value,
    fromlist: Value,
    level: Value,
) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, "__import__")?;
    let Some(importer) = mapping_get(&mut vm.rt, builtins, key)? else {
        return Err(vm.rt.raise(Exc::ImportError, "__import__ not found"));
    };
    import_with(vm, importer, globals, locals, name, fromlist, level)
}

/// `_PyEval_ImportNameWithImport`.
fn import_with(
    vm: &mut VmThread,
    importer: Value,
    globals: Value,
    locals: Value,
    name: Value,
    fromlist: Value,
    level: Value,
) -> PyResult<Value> {
    if is_default_import(importer) {
        import_name(vm, name, globals, locals, fromlist, level)
    } else {
        object_call::call(
            &mut vm.rt,
            importer,
            &[name, globals, locals, fromlist, level],
            Value::NONE,
        )
    }
}

/// `__lazy_modules__` in `globals` names the absolute module (`check_lazy_import_compatibility`).
fn in_lazy_modules(vm: &mut VmThread, globals: Value, name: Value, level: Value) -> PyResult<bool> {
    let key = intern::intern_static(&mut vm.rt, "__lazy_modules__")?;
    let Some(listed) = mapping_get(&mut vm.rt, globals, key)? else {
        return Ok(false);
    };
    let level = level_int(&mut vm.rt, level)?;
    let absolute = absolute_name(vm, name, globals, level)?;
    container::contains(&mut vm.rt, listed, absolute)
}

/// Recognizes the original native `__lazy_import__` by its entry point.
fn is_default_lazy_import(value: Value) -> bool {
    let Some(def) = objects::descr::native_def(value) else {
        return false;
    };
    let objects::MethodKind::Method(NativeFn::Keywords(f)) = def.kind else {
        return false;
    };
    std::ptr::fn_addr_eq(
        f,
        lazy_import_builtin as fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>,
    )
}

/// `builtins.__lazy_import__(name, globals=None, locals=None, fromlist=(), level=0)`.
pub fn lazy_import_builtin(
    rt: &mut Rt,
    _this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    const NAMES: [&str; 5] = ["name", "globals", "locals", "fromlist", "level"];
    let keys = Gc::<tuple::Tuple>::downcast(kwnames);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > NAMES.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__lazy_import__() takes at most 5 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut values = [Value::UNBOUND; 5];
    values[..npos].copy_from_slice(&args[..npos]);
    if let Some(keys) = keys {
        for i in 0..nkw {
            let key = text(tuple::item(keys, i)).unwrap_or_default();
            let Some(index) = NAMES.iter().position(|name| *name == key) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("__lazy_import__() got an unexpected keyword argument '{key}'"),
                ));
            };
            if !values[index].is_unbound() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument for __lazy_import__() given by name ('{key}') and position ({})",
                        index + 1
                    ),
                ));
            }
            values[index] = args[npos + i];
        }
    }
    let [name, globals, locals, fromlist, level] = values;
    if name.is_unbound() {
        return Err(rt.raise(
            Exc::TypeError,
            "__lazy_import__() missing required argument 'name' (pos 1)",
        ));
    }
    let level = if level.is_unbound() {
        0
    } else {
        level_int(rt, level)?
    };
    // SAFETY: native builtins receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    let globals = if globals.is_unbound() {
        let Some(frame) = vm.python_frames().next() else {
            return Err(vm.rt.raise(
                Exc::TypeError,
                "__lazy_import__() missing globals when called without a frame",
            ));
        };
        frame.function.globals()
    } else {
        globals
    };
    let locals = if locals.is_unbound() { globals } else { locals };
    let Some(namespace) = Gc::<Dict>::downcast(globals) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format!("expect dict for globals, got {}", vm.rt.type_name(globals)),
        ));
    };
    let key = vm.rt.name(Name::Builtins);
    let Some(mut builtins) = dict::lookup(&mut vm.rt, namespace, key)? else {
        return Err(vm
            .rt
            .raise(Exc::ValueError, "unable to get builtins for lazy import"));
    };
    if let Some(module) = Gc::<module::Module>::downcast(builtins) {
        builtins = module::namespace(module).value(&vm.rt);
    }
    let fromlist = if fromlist.is_unbound() {
        Value::NONE
    } else {
        fromlist
    };
    lazy_import_module_level(vm, name, builtins, globals, locals, fromlist, level)
}

/// `_PyImport_LazyImportModuleLevelObject`: the placeholder for a module-level lazy import.
fn lazy_import_module_level(
    vm: &mut VmThread,
    name: Value,
    builtins: Value,
    globals: Value,
    locals: Value,
    fromlist: Value,
    level: i32,
) -> PyResult<Value> {
    if Gc::<Str>::downcast(name).is_none() {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format!(
                "module name must be a string, got {}",
                vm.rt.type_name(name)
            ),
        ));
    }
    if level < 0 {
        return Err(vm.rt.raise(Exc::ValueError, "level must be >= 0"));
    }
    let absolute = absolute_name(vm, name, globals, level)?;
    let frame = vm.python_frames().next();
    if !frame.as_ref().is_some_and(module_level) {
        return Err(vm.rt.raise(
            Exc::SyntaxError,
            "'lazy import' is only allowed at module level",
        ));
    }
    let fromlist = if Gc::<Str>::downcast(fromlist).is_some() {
        tuple::from_slice(&mut vm.rt, &[fromlist])?
    } else {
        fromlist
    };
    let filter = lazy_imports_filter(vm);
    if !filter.is_none() {
        let key = vm.rt.name(Name::DunderName);
        let importing = match Gc::<Dict>::downcast(globals) {
            Some(globals) => dict::lookup(&mut vm.rt, globals, key)?,
            None => None,
        }
        .unwrap_or(Value::NONE);
        let decision = object_call::call(
            &mut vm.rt,
            filter,
            &[importing, absolute, fromlist],
            Value::NONE,
        )?;
        if !number::truthy(&mut vm.rt, decision)? {
            let level = Value::int(i64::from(level)).expect("a C int fits an immediate");
            return import_name(vm, name, globals, locals, fromlist, level);
        }
    }
    let items = Gc::<tuple::Tuple>::downcast(fromlist);
    if let Some(items) = items {
        for index in 0..tuple::len(items) {
            let item = tuple::item(items, index);
            if Gc::<Str>::downcast(item).is_none() {
                return Err(vm.rt.raise(
                    Exc::TypeError,
                    format!(
                        "Item in ``from list'' must be str, not {}",
                        vm.rt.type_name(item)
                    ),
                ));
            }
        }
    } else if !fromlist.is_none() {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "lazy_import: fromlist must be None, a string, or a tuple",
        ));
    }
    let declared = frame.map(|frame| declaration(&vm.rt, frame));
    let placeholder = new_placeholder(vm, declared, builtins, absolute, fromlist)?;
    let existing = lazy_modules_add(vm, absolute)?;
    match items.filter(|items| tuple::len(*items) > 0) {
        Some(items) => {
            for index in 0..tuple::len(items) {
                let item = tuple::item(items, index);
                register_from_on_parent(vm, existing, absolute, item)?;
            }
        }
        None => register_on_parent(vm, absolute, placeholder)?,
    }
    Ok(placeholder)
}

/// `IMPORT_FROM` on a placeholder (`_PyEval_LazyImportFrom`).
pub fn import_from(vm: &mut VmThread, staged: Value, name: Value) -> PyResult<Value> {
    let (_, from, attr) = fields(staged);
    // Only `from a import b` can take b off an already imported a; `import a.b as c` has to
    // import a.b first.
    if !is_lazy(from)
        && Gc::<tuple::Tuple>::downcast(attr).is_some_and(|items| tuple::len(items) > 0)
        && let Some(value) = loaded_attr(vm, from, name)?
    {
        return Ok(value);
    }
    let frame = vm.python_frames().next();
    let declared = frame.map(|frame| declaration(&vm.rt, frame));
    new_placeholder(vm, declared, Value::NONE, staged, name)
}

/// The concrete attribute `attr` of the fully initialized module `sys.modules[name]`, never
/// a placeholder (`lazy_import_get_loaded_attr`); errors that are `Exception`s read as a miss.
fn loaded_attr(vm: &mut VmThread, name: Value, attr: Value) -> PyResult<Option<Value>> {
    let result = (|| {
        let Some(found) = loaded_module(vm, name)? else {
            return Ok(None);
        };
        let Some(module) = Gc::<module::Module>::downcast(found) else {
            return Ok(None);
        };
        if module_initializing(&mut vm.rt, found)? {
            return Ok(None);
        }
        // An initialization check can replace the module in sys.modules.
        if loaded_module(vm, name)? != Some(found) {
            return Ok(None);
        }
        let value = dict::lookup(&mut vm.rt, module::namespace(module), attr)?;
        Ok(value.filter(|value| !is_lazy(*value)))
    })();
    swallow(&mut vm.rt, result, None)
}

// ---------------------------------------------------------------------------------------
// sys.lazy_modules and pending submodules
// ---------------------------------------------------------------------------------------

/// Adds `name` to `sys.lazy_modules` unless a fully initialized module of that name is
/// loaded; returns the `sys.modules` entry (`lazy_modules_add`).
fn lazy_modules_add(vm: &mut VmThread, name: Value) -> PyResult<Option<Value>> {
    let found = loaded_module(vm, name)?;
    let mut loaded = found.is_some_and(|value| !value.is_none());
    if loaded && let Some(module) = found.and_then(Gc::<module::Module>::downcast) {
        let key = vm.rt.name(Name::Spec);
        let spec = dict::lookup(&mut vm.rt, module::namespace(module), key)?;
        loaded = spec.is_none_or(Value::is_none);
        if let Some(spec) = spec.filter(|spec| !spec.is_none()) {
            // The flag is read from the spec's own namespace, without running Python.
            let key = intern::intern_static(&mut vm.rt, "_initializing")?;
            let flag = attrs::instance_attribute(&mut vm.rt, spec, key)?;
            loaded = flag.is_none_or(|flag| flag == Value::FALSE);
        }
    }
    let modules = vm.state(&LAZY_MODULES);
    if !loaded && let Some(set) = Gc::<Set>::downcast(modules) {
        objects::set::add(&mut vm.rt, set, name)?;
    }
    Ok(found)
}

/// Removes `name` from `sys.lazy_modules` (`_PyImport_DiscardLazyModule`).
fn discard_lazy_module(vm: &mut VmThread, name: Value) -> PyResult<()> {
    let modules = vm.state(&LAZY_MODULES);
    if modules.is_unbound() || !container::contains(&mut vm.rt, modules, name)? {
        return Ok(());
    }
    let discard = get_attr(&mut vm.rt, modules, "discard")?;
    object_call::call(&mut vm.rt, discard, &[name], Value::NONE).map(drop)
}

fn pending_table(vm: &VmThread) -> Option<Gc<Dict>> {
    Gc::<Dict>::exact(vm.state(&PENDING_SUBMODULES))
}

/// The pending-children dict of `parent`, created on demand.
fn pending_children(vm: &mut VmThread, table: Gc<Dict>, parent: Value) -> PyResult<Gc<Dict>> {
    if let Some(children) = dict::lookup(&mut vm.rt, table, parent)?.and_then(Gc::<Dict>::exact) {
        return Ok(children);
    }
    let children = dict::new(&mut vm.rt)?;
    dict::setitem(&mut vm.rt, table, parent, children)?;
    Ok(Gc::<Dict>::exact(children).expect("new dict"))
}

/// Records every parent/child link of the dotted `name`, with `source` (a placeholder, or
/// `None` for a from-import name) as the value (`register_lazy_on_parent`).
fn register_on_parent(vm: &mut VmThread, name: Value, source: Value) -> PyResult<()> {
    let Some(table) = pending_table(vm) else {
        return Ok(());
    };
    let full = text(name).unwrap_or_default();
    let mut end = full.len();
    while let Some(dot) = full[..end].rfind('.') {
        let parent = str_value(&mut vm.rt, &full[..dot])?;
        let child = str_value(&mut vm.rt, &full[dot + 1..end])?;
        let children = pending_children(vm, table, parent)?;
        let prefix = str_value(&mut vm.rt, &full[..end])?;
        let cached = loaded_module(vm, prefix)?.is_some_and(|value| !value.is_none());
        let value = if cached { Value::NONE } else { source };
        if source.is_none() {
            if dict::lookup(&mut vm.rt, children, child)?.is_none() {
                dict::setitem(&mut vm.rt, children, child, value)?;
            }
        } else {
            dict::setitem(&mut vm.rt, children, child, value)?;
        }
        end = dot;
    }
    Ok(())
}

/// `register_from_lazy_on_parent`: `abs.item` is pending unless the loaded module already
/// has `item`.
fn register_from_on_parent(
    vm: &mut VmThread,
    existing: Option<Value>,
    absolute: Value,
    item: Value,
) -> PyResult<()> {
    if let Some(module) = existing.and_then(Gc::<module::Module>::downcast)
        && dict::contains(&mut vm.rt, module::namespace(module), item)?
    {
        return Ok(());
    }
    let full = format!(
        "{}.{}",
        text(absolute).unwrap_or_default(),
        text(item).unwrap_or_default()
    );
    let full = str_value(&mut vm.rt, &full)?;
    lazy_modules_add(vm, full)?;
    register_on_parent(vm, full, Value::NONE)
}

/// `_PyImport_ClearLazySubmodule`: drops the pending entry of a completed `name` (binding the
/// child on its parent when `bind`), or marks it `None` while the parent is initializing.
fn clear_lazy_submodule(vm: &mut VmThread, name: Value, bind: bool) -> PyResult<()> {
    let Some(table) = pending_table(vm) else {
        return Ok(());
    };
    if dict::len(table) == 0 {
        return Ok(());
    }
    let full = text(name).unwrap_or_default();
    let Some((parent_text, child_text)) = full.rsplit_once('.') else {
        return Ok(());
    };
    let parent = str_value(&mut vm.rt, parent_text)?;
    let child = str_value(&mut vm.rt, child_text)?;
    let Some(children) = dict::lookup(&mut vm.rt, table, parent)?.and_then(Gc::<Dict>::exact)
    else {
        return Ok(());
    };
    if !dict::contains(&mut vm.rt, children, child)? {
        return Ok(());
    }
    let loading = match loaded_module(vm, name)? {
        None => Ok(false),
        Some(loaded) => module_initializing(&mut vm.rt, loaded),
    };
    let loading = match loading {
        Err(_) if vm.rt.catch(Exc::Exception) => true,
        other => other?,
    };
    if loading {
        return Ok(());
    }
    let module = loaded_module(vm, parent)?;
    let initializing = match module {
        Some(module) => module_initializing(&mut vm.rt, module)?,
        None => false,
    };
    if bind
        && !initializing
        && let Some(module) = module.filter(|module| vm.rt.is_exact(*module, BuiltinType::Module))
        && dict::contains(&mut vm.rt, children, child)?
        && let Some(value) = loaded_module(vm, name)?.filter(|value| !value.is_none())
    {
        let namespace = module::namespace(Gc::<module::Module>::downcast(module).expect("module"));
        if dict::lookup(&mut vm.rt, namespace, child)?.is_none() {
            dict::setitem(&mut vm.rt, namespace, child, value)?;
        }
    }
    if initializing {
        dict::setitem(&mut vm.rt, children, child, Value::NONE)
    } else {
        dict::delitem_if(&mut vm.rt, children, child, |_, _| true).map(drop)
    }
}

/// Whether an import that bound only a top-level package happened.
fn has_lazy_submodules(vm: &VmThread) -> bool {
    vm.state(&HAS_LAZY_SUBMODULES) == Value::TRUE
}

/// The default importer found `name` already loaded: finish its pending child binding.
pub(super) fn cached_import(vm: &mut VmThread, name: Value, module: Value) -> PyResult<()> {
    if !has_lazy_submodules(vm) || module_initializing(&mut vm.rt, module)? {
        return Ok(());
    }
    clear_lazy_submodule(vm, name, true)
}

/// `_imp._set_lazy_attributes(module, name)`: `name` finished loading.
pub fn set_lazy_attributes(vm: &mut VmThread, name: Value) -> PyResult<()> {
    discard_lazy_module(vm, name)?;
    clear_lazy_submodule(vm, name, false)
}

/// `module.attr` missed: import a pending lazy child (`_PyImport_TryLoadLazySubmodule`).
///
/// Returns the child (bound on `module` unless it is still initializing) and whether the
/// module had a pending table, in which case a concurrent binding may now be in its dict.
/// `suppress` is CPython's optional-lookup mode (`hasattr`, from-list checks): a declared
/// child is then imported plainly rather than through its declaration.
pub fn load_lazy_submodule(
    vm: &mut VmThread,
    module: Gc<module::Module>,
    attr: Value,
    suppress: bool,
) -> PyResult<(Option<Value>, bool)> {
    let namespace = module::namespace(module);
    let key = vm.rt.name(Name::DunderName);
    let Some(module_name) = dict::lookup(&mut vm.rt, namespace, key)? else {
        return Ok((None, false));
    };
    let (Some(module_text), Some(attr_text)) = (text(module_name), text(attr)) else {
        return Ok((None, false));
    };
    let Some(table) = pending_table(vm) else {
        return Ok((None, false));
    };
    let Some(children) = dict::lookup(&mut vm.rt, table, module_name)?.and_then(Gc::<Dict>::exact)
    else {
        return Ok((None, false));
    };
    let Some(source) = dict::lookup(&mut vm.rt, children, attr)? else {
        return Ok((None, true));
    };
    let full = str_value(&mut vm.rt, &format!("{module_text}.{attr_text}"))?;
    let getattr_key = vm.rt.name(Name::GetAttr);
    // Match eager from-imports: accept a partial module in an import cycle.
    let direct = !source.is_none()
        && !suppress
        && (payload(&source).active.get() || !dict::contains(&mut vm.rt, namespace, getattr_key)?);
    let result = if direct {
        load_child(vm, source, full).map(Some)
    } else {
        match loaded_module(vm, full)?.filter(|value| !value.is_none()) {
            Some(found) => Ok(Some(found)),
            None => find_and_load_lazy_submodule(vm, full),
        }
    };
    let found = match result {
        Ok(found) => found,
        Err(raised) => {
            let exception = vm.rt.take_exception();
            if let Some(loaded) = loaded_module(vm, full)?.filter(|value| !value.is_none()) {
                dict::delitem_if(&mut vm.rt, namespace, attr, |_, value| value == loaded)?;
                if dict::lookup(&mut vm.rt, children, attr)?.is_none() {
                    dict::setitem(&mut vm.rt, children, attr, source)?;
                }
            }
            let _ = raised;
            return Err(vm.rt.raise_value(exception));
        }
    };
    // Keep missing children pending: a finder may provide them later.
    let Some(child) = found else {
        return Ok((None, true));
    };
    let initializing = module_initializing(&mut vm.rt, child);
    let initializing = swallow(&mut vm.rt, initializing, false)?;
    if !initializing {
        dict::setitem(&mut vm.rt, namespace, attr, child)?;
        dict::delitem_if(&mut vm.rt, children, attr, |_, _| true)?;
    }
    Ok((Some(child), true))
}

/// Resolves a pending child `name` of the declaration as an aliased import, keeping the
/// declaration's location (`_PyLazyImport_LoadChild`).
fn load_child(vm: &mut VmThread, declaration: Value, name: Value) -> PyResult<Value> {
    let (builtins, from, _) = fields(declaration);
    let declared = {
        let source = payload(&declaration);
        (!source.function.is_none()).then_some((source.function, source.offset))
    };
    let full = text(name).unwrap_or_default();
    let mut parts = full.split('.');
    parts.next();
    let mut placeholder = new_placeholder(vm, None, builtins, name, Value::NONE)?;
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        let attr = str_value(&mut vm.rt, part)?;
        let last = parts.peek().is_none();
        placeholder = new_placeholder(
            vm,
            if last { declared } else { None },
            Value::NONE,
            placeholder,
            attr,
        )?;
    }
    let result = resolve(vm, placeholder)?;
    let from_text = text(from).unwrap_or_default();
    if let Some(module) = Gc::<module::Module>::downcast(result)
        && from_text != full
    {
        let path_key = vm.rt.name(Name::Path);
        if !dict::contains(&mut vm.rt, module::namespace(module), path_key)? {
            // Reaching a non-package must still reject an invalid dotted import.
            return load_child(vm, declaration, from);
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------------------

fn resolving(vm: &mut VmThread) -> PyResult<Gc<Dict>> {
    if let Some(set) = Gc::<Dict>::exact(vm.state(&RESOLVING)) {
        return Ok(set);
    }
    let set = dict::new(&mut vm.rt)?;
    vm.set_state(&RESOLVING, set);
    Ok(Gc::<Dict>::exact(set).expect("new dict"))
}

/// True while `placeholder` is being resolved (`_PyLazyImport_IsResolving`).
pub fn is_resolving(vm: &mut VmThread, placeholder: Value) -> PyResult<bool> {
    match Gc::<Dict>::exact(vm.state(&RESOLVING)) {
        Some(set) => dict::contains(&mut vm.rt, set, placeholder),
        None => Ok(false),
    }
}

/// Resolves a placeholder returned by an import hook or attribute lookup under the same
/// cycle and recursion checks (`lazy_import_resolve_result`).
fn resolve_result(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    if is_lazy(value) {
        resolve(vm, value)
    } else {
        Ok(value)
    }
}

/// Looks up, in order, the attributes recorded from the root to `placeholder` on the root's
/// import result (`lazy_import_replay_from`).
fn replay_from(vm: &mut VmThread, module: Value, placeholder: Value) -> PyResult<Value> {
    let (_, from, attr) = fields(placeholder);
    if !is_lazy(from) {
        return Ok(module);
    }
    vm.rt.check_native_stack(" while resolving a lazy import")?;
    let source = replay_from(vm, module, from)?;
    let value = super::import_from(vm, source, attr)?;
    resolve_result(vm, value)
}

/// Imports what `placeholder` stands for (`lazy_import_resolve_impl`).
fn resolve(vm: &mut VmThread, placeholder: Value) -> PyResult<Value> {
    // Walk back to the placeholder IMPORT_NAME left, and the first lookup on it.
    let mut root = placeholder;
    let mut first = None;
    while is_lazy(fields(root).1) {
        first = Some(root);
        root = fields(root).1;
    }
    if is_resolving(vm, placeholder)? {
        let name = quoted(&mut vm.rt, &display_name(placeholder))?;
        let module = text(fields(root).1).unwrap_or_default();
        return Err(import_error(
            vm,
            Exc::ImportCycleError,
            format!("cannot import name {name} (most likely due to a circular import)"),
            &module,
            None,
        ));
    }
    vm.rt.check_native_stack(" while resolving a lazy import")?;
    let set = resolving(vm)?;
    dict::setitem(&mut vm.rt, set, placeholder, Value::TRUE)?;
    let result = match resolve_root(vm, root, first, placeholder) {
        Ok(found) => str_value(&mut vm.rt, &path(placeholder))
            .and_then(|name| discard_lazy_module(vm, name))
            .map(|()| found),
        Err(raised) => {
            add_exception_cause(vm, placeholder);
            Err(raised)
        }
    };
    let failure = result.is_err().then(|| vm.rt.take_exception());
    let removed = resolving(vm)
        .and_then(|set| dict::delitem_if(&mut vm.rt, set, placeholder, |_, _| true).map(drop));
    if let Some(exception) = failure {
        vm.rt.clear_exception();
        return Err(vm.rt.raise_value(exception));
    }
    removed?;
    result
}

fn resolve_root(
    vm: &mut VmThread,
    root: Value,
    first: Option<Value>,
    placeholder: Value,
) -> PyResult<Value> {
    let (builtins, root_name, root_attr) = fields(root);
    // `from a import b, c`: import only the name being resolved. Keep an empty tuple intact
    // for custom __import__ hooks.
    let fromlist = match first {
        Some(first)
            if Gc::<tuple::Tuple>::downcast(root_attr).is_some_and(|t| tuple::len(t) > 0) =>
        {
            tuple::from_slice(&mut vm.rt, &[fields(first).2])?
        }
        _ => root_attr,
    };
    let globals = vm
        .python_frames()
        .next()
        .map_or(Value::NONE, |frame| frame.function.globals());
    let key = intern::intern_static(&mut vm.rt, "__import__")?;
    let Some(importer) = mapping_get(&mut vm.rt, builtins, key)? else {
        return Err(vm.rt.raise(Exc::ImportError, "__import__ not found"));
    };
    let default_importer = is_default_import(importer);
    let zero = Value::int(0).expect("zero");
    let mut name = root_name;
    let plain = fromlist.is_none()
        || Gc::<tuple::Tuple>::downcast(fromlist).is_some_and(|t| tuple::len(t) == 0);
    if first.is_none() && plain && default_importer && builtins == vm.builtins() {
        // A plain import binds the root package. Its pending children are imported
        // separately when their attributes are accessed.
        let full = text(root_name).unwrap_or_default();
        if let Some(dot) = full.find('.') {
            // Preserve eager traversal through aliased or non-package parents.
            let mut regular = true;
            let mut complete = true;
            let name_key = vm.rt.name(Name::DunderName);
            let path_key = vm.rt.name(Name::Path);
            for (index, _) in full.match_indices('.') {
                if !regular {
                    break;
                }
                let prefix = str_value(&mut vm.rt, &full[..index])?;
                let Some(cached) = loaded_attr(vm, prefix, name_key)? else {
                    complete = false;
                    break;
                };
                let package = loaded_attr(vm, prefix, path_key)?.is_some();
                regular = package && text(cached).as_deref() == Some(&full[..index]);
            }
            let loaded = loaded_attr(vm, root_name, name_key)?;
            if regular && (!complete || loaded.is_none()) {
                name = str_value(&mut vm.rt, &full[..dot])?;
            }
        }
    }
    let shortened = name != root_name;
    let mut value = import_with(vm, importer, globals, globals, name, fromlist, zero)?;
    if shortened {
        payload(&root).active.set(true);
        vm.set_state(&HAS_LAZY_SUBMODULES, Value::TRUE);
        let path_key = vm.rt.name(Name::Path);
        let package = match Gc::<module::Module>::downcast(value)
            .filter(|_| vm.rt.is_exact(value, BuiltinType::Module))
        {
            Some(module) => dict::contains(&mut vm.rt, module::namespace(module), path_key)?,
            None => false,
        };
        if !package {
            value = import_with(vm, importer, globals, globals, root_name, fromlist, zero)?;
        }
    } else if default_importer {
        clear_lazy_submodule(vm, name, false)?;
    }
    let value = resolve_result(vm, value)?;
    if first.is_some() {
        replay_from(vm, value, placeholder)
    } else {
        Ok(value)
    }
}

/// Keeps the resolution error and attaches the declaration (`lazy_import_add_exception_cause`):
/// a new `ImportError` cause with a traceback entry at the `lazy` statement, or a note when the
/// error already has a cause or context.
fn add_exception_cause(vm: &mut VmThread, placeholder: Value) {
    if !vm.rt.is_pending() {
        return;
    }
    let (function, offset) = {
        let lazy = payload(&placeholder);
        (lazy.function, lazy.offset)
    };
    let Some(function) = Gc::<Function>::exact(function) else {
        return;
    };
    let exception = vm.rt.take_exception();
    let name = display_name(placeholder);
    let _ = attach_declaration(vm, exception, function, offset, &name);
    // Whatever went wrong while decorating, the original error stays the one raised.
    vm.rt.clear_exception();
    let _ = vm.rt.raise_value(exception);
}

fn attach_declaration(
    vm: &mut VmThread,
    exception: Value,
    function: Gc<Function>,
    offset: u32,
    name: &str,
) -> PyResult<()> {
    let code = function.code();
    let line = code.location(offset).line;
    let filename = text(code.filename()).unwrap_or_default();
    let funcname = text(code.name()).unwrap_or_default();
    let cause = traceback::exception_field(&mut vm.rt, exception, Name::Cause)?;
    let mut context = traceback::exception_field(&mut vm.rt, exception, Name::Context)?;
    // x2 chains `__context__` when the error first leaves a frame; CPython already did.
    let handled = vm.handled_exception();
    if context.is_none() && !handled.is_none() && handled != exception {
        context = handled;
    }
    let suppress = traceback::exception_field(&mut vm.rt, exception, Name::SuppressContext)?;
    if !cause.is_none() || !context.is_none() || suppress == Value::TRUE {
        // Preserve the original chain, including `raise ... from None`.
        let note = str_value(
            &mut vm.rt,
            &format!("lazy import of '{name}' declared in {funcname} at {filename}:{line}"),
        )?;
        let key = vm.rt.name(Name::Notes);
        if let Some(notes) = objects::attribute::getattr_opt(&mut vm.rt, exception, key)?
            && container::contains(&mut vm.rt, notes, note)?
        {
            return Ok(());
        }
        let add_note = get_attr(&mut vm.rt, exception, "add_note")?;
        return object_call::call(&mut vm.rt, add_note, &[note], Value::NONE).map(drop);
    }
    let message = str_value(
        &mut vm.rt,
        &format!("lazy import of '{name}' raised an exception during resolution"),
    )?;
    let class = vm.rt.ty(BuiltinType::ImportError);
    let cause =
        objects::exceptions::materialize(&mut vm.rt, class, objects::ErrArg::Value(message))?;
    let entry = traceback::new_entry(vm, Value::NONE, function.value(&vm.rt), offset)?;
    traceback::set_exception_field(&mut vm.rt, cause, Name::Traceback, entry)?;
    traceback::set_exception_field(&mut vm.rt, exception, Name::Cause, cause)?;
    traceback::set_exception_field(&mut vm.rt, exception, Name::SuppressContext, Value::TRUE)
}

/// Resolves `placeholder`, found under `name` in `namespace`, and caches the value there if
/// the binding still holds the placeholder (`_PyLazyImport_Reify`).
pub fn reify(
    vm: &mut VmThread,
    placeholder: Value,
    name: Value,
    namespace: Value,
) -> PyResult<Value> {
    let value = resolve(vm, placeholder)?;
    if let Some(mapping) = Gc::<Dict>::exact(namespace) {
        if dict::lookup(&mut vm.rt, mapping, name)? == Some(placeholder) {
            dict::setitem(&mut vm.rt, mapping, name, value)?;
        }
        return Ok(value);
    }
    if vm.rt.type_of(namespace).slot(Slot::SetItem).is_none() {
        // Read-only namespaces can resolve a value without caching it.
        return Ok(value);
    }
    // Custom namespaces retain their mapping protocol.
    if mapping_get(&mut vm.rt, namespace, name)? == Some(placeholder) {
        container::setitem(&mut vm.rt, namespace, name, value)?;
    }
    Ok(value)
}
