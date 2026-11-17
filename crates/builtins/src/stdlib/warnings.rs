//! CPython's native warning accelerator; Python's `warnings` owns formatting and contexts.

mod context;
mod display;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, call, instance,
    intern, list, mro, number, repr,
};
use vm::{StateKey, TypeKey, VmThread};

/// Root of the per-interpreter warning filters, registry, version, lock and context variable.
pub static WARNINGS_STATE: StateKey = StateKey::new("_warnings.state");
/// Registry identity of the private warning-state object's storage type.
pub static WARNINGS_STATE_TYPE: TypeKey = TypeKey::new("_warnings._State");

const FILTERS: usize = 0;
const DEFAULT_ACTION: usize = 1;
const ONCE_REGISTRY: usize = 2;
const VERSION: usize = 3;
const LOCK_DEPTH: usize = 4;
const CONTEXT_VAR: usize = 5;
/// The registry of warnings collector finalizers issue on behalf of interrupted code.
const FINALIZER_REGISTRY: usize = 6;

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("warn", NativeFn::Keywords(context::warn_python)),
    MethodDef::method(
        "warn_explicit",
        NativeFn::Keywords(context::warn_explicit_python),
    ),
    MethodDef::method("_acquire_lock", NativeFn::NoArgs(acquire_lock)),
    MethodDef::method("_release_lock", NativeFn::NoArgs(release_lock)),
    MethodDef::method(
        "_filters_mutated_lock_held",
        NativeFn::NoArgs(filters_mutated),
    ),
];

/// Creates `_warnings` with native filters, registries, locking and its shared `ContextVar`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let existing = vm.state(&WARNINGS_STATE);
    if !existing.is_unbound() {
        return make_module(vm, existing);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "_State",
            module: "_warnings",
            doc: None,
            layout: instance::layout(7),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&WARNINGS_STATE_TYPE, ty);
    let state = instance::new(&mut vm.rt, ty)?;
    let filters = list::from_slice(&mut vm.rt, &[])?;
    set(&vm.rt, state, FILTERS, filters);
    let default_action = intern::intern_static(&mut vm.rt, "default")?;
    set(&vm.rt, state, DEFAULT_ACTION, default_action);
    let once = dict::new(&mut vm.rt)?;
    set(&vm.rt, state, ONCE_REGISTRY, once);
    let finalizer_registry = dict::new(&mut vm.rt)?;
    set(&vm.rt, state, FINALIZER_REGISTRY, finalizer_registry);
    set(&vm.rt, state, VERSION, Value::int(0).expect("zero"));
    set(&vm.rt, state, LOCK_DEPTH, Value::int(0).expect("zero"));
    let ignored = intern::intern_static(&mut vm.rt, "ignore")?;
    let main = intern::intern_static(&mut vm.rt, "__main__")?;
    let filters_list = Gc::<list::List>::exact(filters).expect("filters list");
    if vm.rt.bytes_warning() != 0 {
        let action = if vm.rt.bytes_warning() >= 2 {
            intern::intern_static(&mut vm.rt, "error")?
        } else {
            default_action
        };
        append_default_filter(
            &mut vm.rt,
            filters_list,
            BuiltinType::BytesWarning,
            action,
            Value::NONE,
        )?;
    }
    for (category, action, module) in [
        (BuiltinType::DeprecationWarning, default_action, main),
        (BuiltinType::DeprecationWarning, ignored, Value::NONE),
        (BuiltinType::PendingDeprecationWarning, ignored, Value::NONE),
        (BuiltinType::ImportWarning, ignored, Value::NONE),
        (BuiltinType::ResourceWarning, ignored, Value::NONE),
    ] {
        append_default_filter(&mut vm.rt, filters_list, category, action, module)?;
    }
    let contextvars = import_module(vm, "_contextvars")?;
    let key = intern::intern_static(&mut vm.rt, "ContextVar")?;
    let constructor = attribute::getattr(&mut vm.rt, contextvars, key)?;
    let name = intern::intern_static(&mut vm.rt, "_warnings_context")?;
    let context = call::call(&mut vm.rt, constructor, &[name], Value::NONE)?;
    set(&vm.rt, state, CONTEXT_VAR, context);
    vm.set_state(&WARNINGS_STATE, state);
    make_module(vm, state)
}

fn append_default_filter(
    rt: &mut Rt,
    target: Gc<list::List>,
    category: BuiltinType,
    action: Value,
    module: Value,
) -> PyResult<()> {
    let category = rt.ty(category).value(rt);
    let filter = tuple::from_slice(
        rt,
        &[
            action,
            Value::NONE,
            category,
            module,
            Value::int(0).expect("zero"),
        ],
    )?;
    list::append(rt, target, filter)
}

/// Loads Python's warning option processor when startup supplied `-W`, `-b` or `-bb`.
pub fn initialize_options(vm: &mut VmThread) -> PyResult<()> {
    let sys = vm.sys_module();
    let options =
        crate::module::get(&mut vm.rt, sys, "warnoptions")?.expect("sys installed warning options");
    if objects::container::len(&mut vm.rt, options)? != 0 {
        import_module(vm, "warnings")?;
    }
    Ok(())
}

fn make_module(vm: &mut VmThread, state: Value) -> PyResult<Value> {
    let filters = field(&vm.rt, state, FILTERS);
    let default_action = field(&vm.rt, state, DEFAULT_ACTION);
    let once = field(&vm.rt, state, ONCE_REGISTRY);
    let context = field(&vm.rt, state, CONTEXT_VAR);
    let name = intern::intern_static(&mut vm.rt, "_warnings")?;
    let module = vm::module::new(&mut vm.rt, name)?;
    let module = module.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "_warnings provides basic warning filtering support.\nIt is a helper module to speed up interpreter start-up.",
    )?;
    for (name, value) in [
        ("__doc__", doc),
        ("filters", filters),
        ("_defaultaction", default_action),
        ("_onceregistry", once),
        ("_warnings_context", context),
    ] {
        crate::module::add(vm, module, name, value)?;
    }
    for definition in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}

/// Emits a runtime warning using the same filters, registry and stack attribution as Python.
pub fn warn(vm: &mut VmThread, category: Value, message: &str, stacklevel: usize) -> PyResult<()> {
    warn_with_source(vm, category, message, stacklevel, Value::NONE)
}

/// Emits a warning retaining `source` in `WarningMessage.source`; error filters propagate.
pub fn warn_with_source(
    vm: &mut VmThread,
    category: Value,
    message: &str,
    stacklevel: usize,
    source: Value,
) -> PyResult<()> {
    if vm.state(&WARNINGS_STATE).is_unbound() {
        import_module(vm, "_warnings")?;
    }
    let message = string::from_str(&mut vm.rt, message)?;
    let category = context::category(&mut vm.rt, message, category)?;
    let prefixes = vm.rt.consts.empty_tuple;
    context::warn_at(
        vm,
        message,
        category,
        stacklevel.min(isize::MAX as usize) as isize,
        source,
        prefixes,
    )
}

/// The `__warningregistry__` of warnings a collector finalizer issues while the frame they
/// are attributed to was interrupted by the collection (see `context::warn_at`).
fn finalizer_registry(vm: &mut VmThread) -> PyResult<Value> {
    let state = state(vm)?;
    Ok(field(&vm.rt, state, FINALIZER_REGISTRY))
}

fn state(vm: &mut VmThread) -> PyResult<Value> {
    let state = vm.state(&WARNINGS_STATE);
    if state.is_unbound() {
        Err(vm
            .rt
            .raise(Exc::RuntimeError, "_warnings is not initialized"))
    } else {
        Ok(state)
    }
}

fn field(rt: &Rt, state: Value, index: usize) -> Value {
    rt.fields(state).expect("warning state fields").get(index)
}

fn set(rt: &Rt, state: Value, index: usize, value: Value) {
    rt.fields(state)
        .expect("warning state fields")
        .set(rt, index, value);
}

fn method(rt: &mut Rt, object: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    let method = attribute::getattr(rt, object, key)?;
    call::call(rt, method, args, Value::NONE)
}

fn import_module(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, name)?;
    let member = vm.rt.name(objects::Name::DunderName);
    let fromlist = tuple::from_slice(&mut vm.rt, &[member])?;
    vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        fromlist,
        Value::int(0).expect("zero"),
    )
}

#[derive(Clone, Copy)]
enum Access {
    Loaded,
    Import,
}

fn warnings_attr(vm: &mut VmThread, name: &'static str, access: Access) -> PyResult<Option<Value>> {
    let module = match access {
        Access::Import => match import_module(vm, "warnings") {
            Ok(module) => Some(module),
            Err(_) if vm.rt.catch(Exc::ImportError) => None,
            Err(error) => return Err(error),
        },
        Access::Loaded => {
            let modules = Gc::<Dict>::exact(vm.modules()).expect("module registry");
            let key = intern::intern_static(&mut vm.rt, "warnings")?;
            dict::lookup(&mut vm.rt, modules, key)?
        }
    };
    let Some(module) = module else {
        return Ok(None);
    };
    let key = intern::intern_static(&mut vm.rt, name)?;
    attribute::getattr_opt(&mut vm.rt, module, key)
}

fn acquire(vm: &mut VmThread) -> PyResult<()> {
    let state = state(vm)?;
    let depth = field(&vm.rt, state, LOCK_DEPTH);
    let next = number::binary_op(
        &mut vm.rt,
        objects::BinOp::Add,
        depth,
        Value::int(1).expect("one"),
    )?;
    set(&vm.rt, state, LOCK_DEPTH, next);
    Ok(())
}

fn release(vm: &mut VmThread) -> PyResult<()> {
    let state = state(vm)?;
    let depth = field(&vm.rt, state, LOCK_DEPTH);
    if depth == Value::int(0).expect("zero") {
        return Err(vm
            .rt
            .raise(Exc::RuntimeError, "cannot release un-acquired lock"));
    }
    let next = number::binary_op(
        &mut vm.rt,
        objects::BinOp::Sub,
        depth,
        Value::int(1).expect("one"),
    )?;
    set(&vm.rt, state, LOCK_DEPTH, next);
    Ok(())
}

fn locked<T>(vm: &mut VmThread, body: impl FnOnce(&mut VmThread) -> PyResult<T>) -> PyResult<T> {
    acquire(vm)?;
    let result = body(vm);
    let unlocked = release(vm);
    result.and_then(|value| unlocked.map(|()| value))
}

fn acquire_lock(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions are entered with their enclosing VmThread's runtime.
    acquire(unsafe { VmThread::from_rt(rt) })?;
    Ok(Value::NONE)
}

fn release_lock(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions are entered with their enclosing VmThread's runtime.
    release(unsafe { VmThread::from_rt(rt) })?;
    Ok(Value::NONE)
}

fn filters_mutated(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions are entered with their enclosing VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let state = state(vm)?;
    if field(&vm.rt, state, LOCK_DEPTH) == Value::int(0).expect("zero") {
        return Err(vm.rt.raise(Exc::RuntimeError, "warnings lock is not held"));
    }
    let version = field(&vm.rt, state, VERSION);
    let version = number::binary_op(
        &mut vm.rt,
        objects::BinOp::Add,
        version,
        Value::int(1).expect("one"),
    )?;
    set(&vm.rt, state, VERSION, version);
    Ok(Value::NONE)
}

fn cached_attr(vm: &mut VmThread, name: &'static str, slot: usize) -> PyResult<Value> {
    let state = state(vm)?;
    if let Some(value) = warnings_attr(vm, name, Access::Loaded)? {
        if slot == DEFAULT_ACTION && !vm.rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format!(
                    "_warnings.defaultaction must be a string, not '{}'",
                    vm.rt.type_name(value)
                ),
            ));
        }
        if slot == ONCE_REGISTRY && Gc::<Dict>::downcast(value).is_none() {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format!(
                    "_warnings.onceregistry must be a dict, not '{}'",
                    vm.rt.type_name(value)
                ),
            ));
        }
        set(&vm.rt, state, slot, value);
    }
    Ok(field(&vm.rt, state, slot))
}

fn get_filters(vm: &mut VmThread) -> PyResult<(Gc<list::List>, &'static str)> {
    let state = state(vm)?;
    let context_var = field(&vm.rt, state, CONTEXT_VAR);
    let context = method(&mut vm.rt, context_var, "get", &[Value::NONE])?;
    let (filters, label) = if context.is_none() {
        (cached_attr(vm, "filters", FILTERS)?, "filters")
    } else {
        let key = intern::intern_static(&mut vm.rt, "_filters")?;
        (
            attribute::getattr(&mut vm.rt, context, key)?,
            "_warnings_context _filters",
        )
    };
    match Gc::<list::List>::downcast(filters) {
        Some(filters) => Ok((filters, label)),
        None => Err(vm.rt.raise(
            Exc::ValueError,
            if context.is_none() {
                "_warnings.filters must be a list"
            } else {
                "_filters of warnings._warnings_context must be a list"
            },
        )),
    }
}

/// CPython's `check_matched`: a `None` pattern matches; an exact str compares equal; a
/// regex is matched against `value`, or, when no module was given (`value` missing),
/// against `filename` by `_py_warnings._match_filename`.
fn matched(rt: &mut Rt, pattern: Value, value: Value, filename: Value) -> PyResult<bool> {
    if pattern.is_none() {
        return Ok(true);
    }
    if value == Value::MISSING {
        if rt.is_exact(pattern, BuiltinType::Str) {
            return Ok(false);
        }
        // SAFETY: native warning functions run on the runtime of their VmThread.
        let vm = unsafe { VmThread::from_rt(rt) };
        let module = import_module(vm, "_py_warnings")?;
        let key = intern::intern_static(&mut vm.rt, "_match_filename")?;
        let function = attribute::getattr(&mut vm.rt, module, key)?;
        let result = call::call(&mut vm.rt, function, &[pattern, filename], Value::NONE)?;
        return number::truthy(&mut vm.rt, result);
    }
    if rt.is_exact(pattern, BuiltinType::Str) {
        let Some(value) = Gc::<Str>::downcast(value) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("Can't compare str and {}", rt.type_name(value)),
            ));
        };
        return Ok(string::eq(
            Gc::<Str>::exact(pattern).expect("exact str"),
            value,
        ));
    }
    let result = method(rt, pattern, "match", &[value])?;
    number::truthy(rt, result)
}

fn select_filter(
    vm: &mut VmThread,
    category: Value,
    text: Value,
    lineno: i32,
    module: Value,
    filename: Value,
) -> PyResult<(Value, Value)> {
    let (filters, label) = get_filters(vm)?;
    let mut index = 0;
    while let Some(item) = list::item_at(filters, index) {
        let tuple = Gc::<Tuple>::downcast(item)
            .filter(|item| tuple::len(*item) == 5)
            .ok_or_else(|| {
                vm.rt.raise(
                    Exc::ValueError,
                    format!("warnings.{label} item {index} isn't a 5-tuple"),
                )
            })?;
        let action = tuple::item(tuple, 0);
        if !vm.rt.has_type_flags(action, TypeFlags::STR_SUBCLASS) {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format!("action must be a string, not '{}'", vm.rt.type_name(action)),
            ));
        }
        let good_message = matched(&mut vm.rt, tuple::item(tuple, 1), text, Value::NONE)?;
        let good_module = matched(&mut vm.rt, tuple::item(tuple, 3), module, filename)?;
        let good_category = typeops::issubclass(&mut vm.rt, category, tuple::item(tuple, 2))?;
        let filter_line = context::ssize(&mut vm.rt, tuple::item(tuple, 4))?;
        if good_message
            && good_module
            && good_category
            && (filter_line == 0 || filter_line == lineno as isize)
        {
            return Ok((action, item));
        }
        index += 1;
    }
    let action = cached_attr(vm, "defaultaction", DEFAULT_ACTION)?;
    Ok((action, Value::NONE))
}

#[derive(Clone, Copy)]
enum Remember {
    Read,
    Write,
}

fn already_warned(
    vm: &mut VmThread,
    registry: Gc<Dict>,
    key: Value,
    remember: Remember,
) -> PyResult<bool> {
    let state = state(vm)?;
    let version = field(&vm.rt, state, VERSION);
    let version_key = intern::intern_static(&mut vm.rt, "version")?;
    let current = dict::lookup(&mut vm.rt, registry, version_key)?;
    if !current.is_some_and(|value| vm.rt.is_exact(value, BuiltinType::Int) && value == version) {
        dict::clear(&mut vm.rt, registry);
        dict::setitem(&mut vm.rt, registry, version_key, version)?;
    } else if let Some(value) = dict::lookup(&mut vm.rt, registry, key)?
        && number::truthy(&mut vm.rt, value)?
    {
        return Ok(true);
    }
    if matches!(remember, Remember::Write) {
        dict::setitem(&mut vm.rt, registry, key, Value::TRUE)?;
    }
    Ok(false)
}

struct Explicit {
    message: Value,
    category: Value,
    filename: Value,
    lineno: i32,
    module: Value,
    registry: Value,
    source_line: Value,
    source: Value,
}

fn emit(vm: &mut VmThread, warning: Explicit) -> PyResult<()> {
    if warning.module.is_none() {
        return Ok(());
    }
    let registry = if warning.registry.is_none() {
        None
    } else {
        Some(Gc::<Dict>::downcast(warning.registry).ok_or_else(|| {
            vm.rt
                .raise(Exc::TypeError, "'registry' must be a dict or None")
        })?)
    };
    // CPython 3.15 no longer derives a module from the filename: an absent module stays
    // absent and module filters match the filename instead.
    let module = warning.module;
    let warning_type = vm.rt.ty(BuiltinType::Warning);
    let (message, category, text) =
        if mro::is_subtype(vm.rt.type_of(warning.message), warning_type) {
            let text = repr::to_str(&mut vm.rt, warning.message)?;
            let category = vm.rt.type_of(warning.message).value(&vm.rt);
            (warning.message, category, text)
        } else {
            let message = call::call(
                &mut vm.rt,
                warning.category,
                &[warning.message],
                Value::NONE,
            )?;
            (message, warning.category, warning.message)
        };
    let line = Value::int(warning.lineno as i64).expect("C int fits immediate");
    let key = tuple::from_slice(&mut vm.rt, &[text, category, line])?;
    if let Some(registry) = registry
        && already_warned(vm, registry, key, Remember::Read)?
    {
        return Ok(());
    }
    let (action, item) =
        select_filter(vm, category, text, warning.lineno, module, warning.filename)?;
    if crate::module::name_is(action, "error") {
        if !Gc::<objects::Type>::downcast(category)
            .is_some_and(|class| mro::is_subtype(class, vm.rt.ty(BuiltinType::BaseException)))
        {
            let text = repr::repr(&mut vm.rt, category)?;
            return Err(vm.rt.raise(
                Exc::SystemError,
                format!(
                    "_PyErr_SetObject: exception {} is not a BaseException subclass",
                    *Gc::<Str>::downcast(text).expect("repr")
                ),
            ));
        }
        return Err(vm.rt.raise_value(message));
    }
    if crate::module::name_is(action, "ignore") {
        return Ok(());
    }
    if !crate::module::name_is(action, "always") && !crate::module::name_is(action, "all") {
        if let Some(registry) = registry {
            dict::setitem(&mut vm.rt, registry, key, Value::TRUE)?;
        }
        let once = crate::module::name_is(action, "once");
        let module_action = crate::module::name_is(action, "module");
        if once || module_action {
            let target = if let Some(registry) = registry {
                Some(registry)
            } else if once {
                let value = cached_attr(vm, "onceregistry", ONCE_REGISTRY)?;
                Some(Gc::<Dict>::downcast(value).expect("validated once registry"))
            } else {
                None
            };
            if let Some(registry) = target {
                // CPython uses the two-item key for both "once" and "module".
                let alternate = tuple::from_slice(&mut vm.rt, &[text, category])?;
                if already_warned(vm, registry, alternate, Remember::Write)? {
                    return Ok(());
                }
            }
        } else if !crate::module::name_is(action, "default") {
            let action = repr::repr(&mut vm.rt, action)?;
            let item = repr::repr(&mut vm.rt, item)?;
            return Err(vm.rt.raise(
                Exc::RuntimeError,
                format!(
                    "Unrecognized action ({}) in warnings.filters:\n {}",
                    *Gc::<Str>::downcast(action).expect("repr"),
                    *Gc::<Str>::downcast(item).expect("repr")
                ),
            ));
        }
    }
    display::show(
        vm,
        message,
        category,
        text,
        warning.filename,
        warning.lineno,
        warning.source_line,
        warning.source,
        module,
    )
}
