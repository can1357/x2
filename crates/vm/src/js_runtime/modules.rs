//! ES module records: module namespace objects, `import.meta`, and the linking of a module's
//! imports and re-exports.
//!
//! A JS module's code runs with a dict of its own as its globals (the Python module's
//! `__dict__`): exported declarations, `export { a as b }` mirrors and `default` are stored
//! there, everything private lives in frame slots. The module's code starts with its prologue
//! ([`prologue`], `JsImport("internal:module", meta)`), which creates the module's record
//! from the export table the compiler wrote (`crates/ts` `module_prologue`) and stores it in
//! the globals under [`RECORD_KEY`]. Then each import or `export … from` runs in source order
//! and is linked ([`link`], `JsImport("internal:link", module, index)`): the names imported
//! from it must exist, and the record keeps the module for the re-exports through it.
//!
//! The record *is* the module namespace object (ES2024 §10.4.6): a native exotic object
//! whose internal methods (dispatched with the proxies', [`super::proxy`]) see only the
//! exports, sorted, plus `Symbol.toStringTag` (`"Module"`), not extensible, read-only; its
//! immutable prototype is, as in Bun, one shared empty object whose own prototype is `null`. Every read resolves the export to its binding and reads the
//! binding's current value, so imports, re-exports and `export *` are live; a binding read
//! before its declaration ran throws Bun's `ReferenceError`. `import x from`/`import { x }`
//! in the importing module read the exporting module's globals once the binding there is
//! initialized ([`binding`]), else through the namespace too. A builtin module can leave an
//! export unset and name the function that makes it ([`lazy_export`]): the first read through
//! the namespace computes and stores it, so importing the module does not pay for it.
//!
//! Modules that are not ES module code get a synthetic record whose exports are every
//! string key of a dict ([`synthetic`]): a CommonJS module imported by an ES module
//! (`default` is `module.exports`, plus its own enumerable properties, or `exports.default`
//! when `__esModule` is set), and the JSON, TOML, text and file loaders' modules.
//!
//! `import.meta` ([`import_meta`]) is a second exotic object per module, as Bun's: its
//! builtin properties (`url`, `path`, `dir`, `dirname`, `filename`, `file`, `main`,
//! `resolve`, `resolveSync`, `require`, `env`) answer reads and `in` but are not own keys,
//! and assignments create ordinary own properties that shadow them.

use core::cell::Cell;

use abi::{FUNC_SLOT, Value, rooted};
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, TypeFlags,
    attribute, descr, typeops,
};

use super::properties::{self, Descriptor, Outcome, Property};
use super::{
    JS_REFERENCE_ERROR_TYPE, arg, call_this, int_value, name, new_str, registered, rust_text, str_is, symbols,
    syntax_error, throw, type_error, vm_of,
};
use crate::registry::TypeKey;
use crate::state::VmThread;
use crate::{frame, module};

/// The type of module namespace objects (`[object Module]`).
static NAMESPACE_TYPE: TypeKey = TypeKey::new("js.Module");
/// The type of `import.meta` objects.
static IMPORT_META_TYPE: TypeKey = TypeKey::new("js.ImportMeta");

/// The globals key under which a module's code finds its record. Not a valid JS identifier
/// a module could declare by accident, and never an export.
const RECORD_KEY: &str = "__jsmodule__";

/// The record was linked by a `require()`: `__esModule` reads `true`, as Bun's does.
const REQUIRED: u32 = 1;
/// The module is the program's entry point (`import.meta.main`).
const MAIN: u32 = 2;

/// A module record and namespace object.
struct NamespaceData {
    /// The dict holding the module's local exports by name (its globals).
    env: Cell<Value>,
    /// Export name → binding: a str (the key in `env`), or `(request, imported)` for an
    /// indirect export (`imported` is `None` for a namespace re-export).
    exports: Cell<Value>,
    /// The request indexes of `export * from`, a tuple of ints.
    stars: Cell<Value>,
    /// The compiler's request table (`(specifier, type, imported names, re-exported names)`).
    requests: Cell<Value>,
    /// The linked module of each request (`undefined` until linked), a list.
    linked: Cell<Value>,
    /// The sorted export names once every request is linked (`None` before).
    names: Cell<Value>,
    /// The module's file (an absolute path) or builtin specifier.
    file: Cell<Value>,
    /// The `import.meta` object, created on first use (`None` before).
    meta: Cell<Value>,
    /// The module's `require` function, created on first use (`None` before).
    require: Cell<Value>,
    /// The local exports still waiting for their first read ([`lazy_export`]): a dict of
    /// binding name → the function computing the value (`None` before the first one).
    lazy: Cell<Value>,
    /// [`REQUIRED`], [`MAIN`].
    flags: Cell<u32>,
}

// SAFETY: every `Value` edge is traced; stores go through `set`, which runs the barrier.
unsafe impl NativeObject for NamespaceData {
    fn trace(&self, tracer: &mut Tracer) {
        for cell in [
            &self.env,
            &self.exports,
            &self.stars,
            &self.requests,
            &self.linked,
            &self.names,
            &self.file,
            &self.meta,
            &self.require,
            &self.lazy,
        ] {
            tracer.value(cell.get());
        }
    }
}

/// An `import.meta` object.
struct ImportMetaData {
    /// The module's namespace.
    namespace: Cell<Value>,
    /// The properties assigned by the program, a dict.
    own: Cell<Value>,
    /// The `resolve` and `resolveSync` functions, created on first read (`None` before).
    resolve: Cell<Value>,
    resolve_sync: Cell<Value>,
}

// SAFETY: every `Value` edge is traced; stores go through `set`, which runs the barrier.
unsafe impl NativeObject for ImportMetaData {
    fn trace(&self, tracer: &mut Tracer) {
        for cell in [&self.namespace, &self.own, &self.resolve, &self.resolve_sync] {
            tracer.value(cell.get());
        }
    }
}

/// Stores `value` into a field of the native object `owner`, with the write barrier.
fn set(rt: &Rt, owner: Value, cell: &Cell<Value>, value: Value) {
    cell.set(value);
    if let Some(object) = objects::object_of(owner) {
        rt.barrier_object(object);
    }
}

fn namespace_data(value: &Value) -> Option<&NamespaceData> {
    if value.is_obj() { native::get::<NamespaceData>(value) } else { None }
}

fn meta_data(value: &Value) -> Option<&ImportMetaData> {
    if value.is_obj() { native::get::<ImportMetaData>(value) } else { None }
}

/// Whether `value` is a module namespace object.
pub(crate) fn is_namespace(value: Value) -> bool {
    namespace_data(&value).is_some()
}

/// Whether `value` is a module namespace or `import.meta` object, whose internal methods are
/// this module's.
pub(crate) fn is_exotic(value: Value) -> bool {
    value.is_obj() && (native::get::<NamespaceData>(&value).is_some() || native::get::<ImportMetaData>(&value).is_some())
}

/// Creates the two native types. Runs once, with the other JS types.
///
/// # Errors
/// Type-creation failures.
pub(super) fn install(rt: &mut Rt) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    for (key, type_name) in [(&NAMESPACE_TYPE, "Module"), (&IMPORT_META_TYPE, "ImportMeta")] {
        let ty = typeops::new_static_type(
            rt,
            &typeops::StaticTypeSpec {
                name: type_name,
                module: "js",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: &[],
            },
            &[base],
        )?;
        vm_of(rt).register_type(key, ty);
    }
    Ok(())
}

/// A new record over `env`, with an empty export table.
fn new_record(rt: &mut Rt, env: Value, file: Value) -> PyResult<Value> {
    let ty = registered(rt, &NAMESPACE_TYPE)?;
    rooted(rt, 3, |rt, roots| {
        roots.set(0, env);
        roots.set(1, file);
        let exports = dict::new(rt)?;
        roots.set(2, exports);
        let empty = tuple::from_slice(rt, &[])?;
        let linked = list::with_capacity(rt, 0)?.value(rt);
        native::alloc(
            rt,
            ty,
            NamespaceData {
                env: Cell::new(roots[0]),
                exports: Cell::new(roots[2]),
                stars: Cell::new(empty),
                requests: Cell::new(empty),
                linked: Cell::new(linked),
                names: Cell::new(Value::NONE),
                file: Cell::new(roots[1]),
                meta: Cell::new(Value::NONE),
                require: Cell::new(Value::NONE),
                lazy: Cell::new(Value::NONE),
                flags: Cell::new(0),
            },
        )
    })
}

/// Finish a previously published plugin namespace. Keep the namespace's internal record
/// outside its public bindings: even an object export called `__jsmodule__` is legal.
pub(super) fn finish_synthetic(rt: &mut Rt, record: Value, keys: &[Value]) -> PyResult<()> {
    add_synthetic_keys(rt, namespace_data(&record).expect("synthetic namespace"), keys)
}

fn add_synthetic_keys(rt: &mut Rt, data: &NamespaceData, keys: &[Value]) -> PyResult<()> {
    let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
    for &key in keys {
        dict::setitem(rt, exports, key, key)?;
    }
    // A cycle could already have enumerated the partial record.
    data.names.set(Value::NONE);
    Ok(())
}

/// The record of the module whose globals are `globals`, if it has one.
fn record_of_globals(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<Option<Value>> {
    let key = name(rt, RECORD_KEY)?;
    Ok(dict::lookup(rt, globals, key)?.filter(|value| is_namespace(*value)))
}

/// The namespace object of `module` (a Python module running JS code, or a module whose
/// record [`synthetic`] made), else `None` (a Python module).
pub(crate) fn namespace_of(rt: &mut Rt, module: Value) -> PyResult<Option<Value>> {
    if is_namespace(module) {
        return Ok(Some(module));
    }
    let Some(module) = Gc::<module::Module>::downcast(module) else { return Ok(None) };
    record_of_globals(rt, module::namespace(module))
}

/// What an import of `module` binds: its namespace object, or the Python module itself.
///
/// # Errors
/// Allocation failures.
pub(crate) fn exported(rt: &mut Rt, module: Value) -> PyResult<Value> {
    Ok(namespace_of(rt, module)?.unwrap_or(module))
}

/// The export `export` of `module` (a namespace, a module with one, or a Python module's
/// attribute), as the library's consumers in Rust read it.
///
/// # Errors
/// A missing export (`AttributeError` for a Python module, `undefined` is returned for a
/// namespace), and what reading the binding raises.
pub(crate) fn export_of(rt: &mut Rt, module: Value, export: &'static str) -> PyResult<Value> {
    let key = name(rt, export)?;
    match namespace_of(rt, module)? {
        Some(namespace) => get(rt, namespace, key),
        None => attribute::getattr(rt, module, key),
    }
}

/// The globals of the frame that called the running intrinsic.
fn caller_globals(rt: &mut Rt, what: &str) -> PyResult<Gc<Dict>> {
    // SAFETY: an intrinsic runs with its caller's complete frame published; the bottom
    // sentinel has a zero function word.
    let function = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    if function.to_bits() == 0 {
        return Err(rt.raise(Exc::SystemError, format_args!("{what} is only available to a module's code")));
    }
    // SAFETY: a non-sentinel frame holds its exact function.
    let globals = unsafe { crate::function::frame_function(function) }.globals();
    Gc::<Dict>::downcast(globals).ok_or_else(|| type_error(rt, "a module needs dict globals"))
}

/// The record of the module whose code called the running intrinsic, created on demand (code
/// compiled without a prologue, such as a script, gets one with no exports).
fn caller_record(rt: &mut Rt, what: &str) -> PyResult<Value> {
    let globals = caller_globals(rt, what)?;
    if let Some(record) = record_of_globals(rt, globals)? {
        return Ok(record);
    }
    create_record(rt, globals)
}

/// Creates and stores the record of the module whose globals are `globals`, from its
/// `__file__` (made absolute and canonical) and `__name__` (`"__main__"`: the entry point,
/// which is also registered in `sys.modules` under its path, so importing the entry file
/// again finds this module, as Bun's single module registry does).
fn create_record(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<Value> {
    let file_key = rt.name(Name::File);
    let file = dict::lookup(rt, globals, file_key)?.and_then(Gc::<Str>::exact).map(rust_text).unwrap_or_default();
    let name_key = rt.name(Name::DunderName);
    let is_main = dict::lookup(rt, globals, name_key)?.and_then(Gc::<Str>::exact).is_some_and(|text| str_is(text, "__main__"));
    let file = if file.starts_with('/') || is_main { super::dirs::canonical(&super::resolve::absolute(&file)) } else { file };
    let file_value = new_str(rt, &file)?;
    let record = new_record(rt, globals.value(rt), file_value)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, record);
        let key = name(rt, RECORD_KEY)?;
        dict::setitem(rt, globals, key, record)?;
        if is_main {
            let data = namespace_data(&record).expect("a record");
            data.flags.set(data.flags.get() | MAIN);
            let vm = vm_of(rt);
            if let Some(modules) = Gc::<Dict>::downcast(vm.modules()) {
                let main_key = new_str(&mut vm.rt, "__main__")?;
                if let Some(main) = dict::lookup(&mut vm.rt, modules, main_key)? {
                    let path = new_str(&mut vm.rt, &file)?;
                    if dict::lookup(&mut vm.rt, modules, path)?.is_none() {
                        dict::setitem(&mut vm.rt, modules, path, main)?;
                    }
                }
            }
        }
        Ok(roots[0])
    })
}

/// `JsImport("internal:module", meta)`: the prologue of an ES module's code. Creates the
/// module's record with the export table `meta` (`(local, indirect, stars, requests, flags)`,
/// see `crates/ts` `module_prologue`), and binds `__filename`, `__dirname` and, when the
/// module's code may name it (flag bit 0), `require` in the module's globals, as Bun gives
/// them to ES modules.
///
/// # Errors
/// A call from outside a module's code; allocation failures.
pub(super) fn prologue(vm: &mut VmThread, meta: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    let globals = caller_globals(rt, "internal:module")?;
    let record = match record_of_globals(rt, globals)? {
        Some(record) => record,
        None => create_record(rt, globals)?,
    };
    let Some(meta) = Gc::<Tuple>::downcast(meta) else {
        return Err(type_error(rt, "internal:module needs the module's export table"));
    };
    let [local, indirect, stars, requests, flags] = *tuple::as_slice(&meta) else {
        return Err(type_error(rt, "malformed module export table"));
    };
    rooted(rt, 2, |rt, roots| {
        roots.set(0, record);
        let data = namespace_data(&record).expect("a record");
        let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
        for key in tuple_items(local) {
            dict::setitem(rt, exports, key, key)?;
        }
        for entry in tuple_items(indirect) {
            let [exported, request, imported] = tuple_items(entry)[..] else { continue };
            let binding = tuple::from_slice(rt, &[request, imported])?;
            dict::setitem(rt, exports, exported, binding)?;
        }
        set(rt, record, &data.stars, stars);
        set(rt, record, &data.requests, requests);
        let count = Gc::<Tuple>::downcast(requests).map_or(0, tuple::len);
        let linked = list::with_capacity(rt, count)?;
        roots.set(1, linked.value(rt));
        for _ in 0..count {
            list::append(rt, linked, Value::UNDEFINED)?;
        }
        set(rt, record, &data.linked, linked.value(rt));
        let file = data.file.get();
        let file_text = Gc::<Str>::exact(file).map(rust_text).unwrap_or_default();
        if file_text.starts_with('/') || super::plugins::is_virtual(vm_of(rt), file) {
            let dirname = new_str(rt, super::resolve::dirname(&file_text))?;
            for (key, value) in [("__filename", file), ("__dirname", dirname)] {
                let key = name(rt, key)?;
                dict::setitem(rt, globals, key, value)?;
            }
            if flags.is_int() && flags.as_int() & 1 != 0 {
                let require = module_require(rt, record)?;
                let key = name(rt, "require")?;
                dict::setitem(rt, globals, key, require)?;
            }
        }
        Ok(Value::UNDEFINED)
    })
}

/// The items of a tuple value, copied (empty for anything else).
fn tuple_items(value: Value) -> Vec<Value> {
    Gc::<Tuple>::downcast(value).map_or_else(Vec::new, |items| tuple::as_slice(&items).to_vec())
}

/// `JsImport("internal:link", module, index)`: records `module` as the calling module's
/// request `index` and checks that the names imported and re-exported from it exist, with
/// Bun's link errors (a `SyntaxError`). Checks that need a module still loading further up
/// an import cycle are skipped.
///
/// # Errors
/// The `SyntaxError` of a missing export.
pub(super) fn link(vm: &mut VmThread, module: Value, index: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    let record = caller_record(rt, "internal:link")?;
    let data = namespace_data(&record).expect("a record");
    let index = if index.is_int() { usize::try_from(index.as_int()).unwrap_or(usize::MAX) } else { usize::MAX };
    let linked = Gc::<List>::exact(data.linked.get()).expect("linked list");
    if index >= list::len(linked) {
        return Err(type_error(rt, "module request out of range"));
    }
    list::setitem(rt, linked, int_value(index as i64), module)?;
    // A module with N requests runs this intrinsic N times. Index its immutable
    // compiler table in place rather than copying all N entries on every link.
    let request = Gc::<Tuple>::downcast(data.requests.get())
        .and_then(|requests| tuple::item_at(requests, index))
        .and_then(Gc::<Tuple>::downcast);
    let Some(request) = request else { return Ok(Value::UNDEFINED) };
    let [specifier, _, imports, reexports] = *tuple::as_slice(&request) else { return Ok(Value::UNDEFINED) };
    if !is_namespace(module) {
        return Ok(Value::UNDEFINED);
    }
    for export in tuple_items(imports) {
        let resolution = resolve_export(rt, module, export, &mut Vec::new())?;
        if matches!(resolution, Resolution::Missing | Resolution::Ambiguous) {
            let file = file_text(module);
            let export = Gc::<Str>::exact(export).map(rust_text).unwrap_or_default();
            return Err(match resolution {
                Resolution::Ambiguous => syntax_error(
                    rt,
                    format_args!(
                        "Export named '{export}' cannot be resolved due to ambiguous multiple bindings in module '{file}'."
                    ),
                ),
                _ if export == "default" => syntax_error(rt, format_args!("Missing 'default' export in module '{file}'.")),
                _ => syntax_error(rt, format_args!("Export named '{export}' not found in module '{file}'.")),
            });
        }
    }
    for export in tuple_items(reexports) {
        let resolution = resolve_export(rt, module, export, &mut Vec::new())?;
        if matches!(resolution, Resolution::Missing | Resolution::Ambiguous) {
            let export = Gc::<Str>::exact(export).map(rust_text).unwrap_or_default();
            let specifier = Gc::<Str>::exact(specifier).map(rust_text).unwrap_or_default();
            return Err(if matches!(resolution, Resolution::Ambiguous) {
                syntax_error(rt, format_args!("Cannot export '{export}' multiple times in '{specifier}'"))
            } else {
                syntax_error(rt, format_args!("export '{export}' not found in '{specifier}'"))
            });
        }
    }
    Ok(Value::UNDEFINED)
}

fn file_text(namespace: Value) -> String {
    namespace_data(&namespace).and_then(|data| Gc::<Str>::exact(data.file.get())).map(rust_text).unwrap_or_default()
}

/// `JsImport("internal:binding", module, name)`: what a local `import { name }` (or default
/// import, `name` = `default`) stores to read the export through: the dict holding the
/// export under its own name when it resolves to one that is initialized (a module's
/// globals, so each read is an ordinary property read the inline caches and the JIT keep
/// fast, and still live), or the original holder of a same-name explicit attribute
/// re-export. Otherwise keep the namespace (renamed, still unlinked or, in an
/// import cycle, uninitialized exports, whose reads throw `ReferenceError`), or what a
/// Python module's binding reads through ([`python_binding`]).
///
/// # Errors
/// Allocation failures.
pub(super) fn binding(vm: &mut VmThread, module: Value, export: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    if !export.is_str() {
        return Ok(module);
    }
    if !is_namespace(module) {
        return python_binding(rt, module, export);
    }
    let mut path = Vec::new();
    match resolve_export(rt, module, export, &mut path)? {
        Resolution::Local(env, key) if same_str(key, export) && Gc::<Dict>::exact(env.value(rt)).is_some()
            && dict::lookup(rt, env, key)?.is_some() => Ok(env.value(rt)),
        // `read(Attribute)` is exactly holder[key]. Bind the holder, not today's value:
        // replacement, accessors and missing attributes still use ordinary JS lookup.
        // Do not bypass `export *`, whose visibility can depend on Python's live __all__.
        Resolution::Attribute(holder, key) if same_str(key, export) && path.iter().all(|(ns, name)| {
            let data = namespace_data(ns).expect("visited module namespace");
            let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
            dict::lookup_fast(rt, exports, *name).is_some_and(|entry| entry.is_some())
        }) => Ok(holder),
        _ => Ok(module),
    }
}

/// What an import of `export` from the Python module `module` reads through: the module
/// itself, except for a default import of a module without a `default` attribute, which
/// reads the module (x2's interop: `import os from "py:os"`) from a holder of its own.
fn python_binding(rt: &mut Rt, module: Value, export: Value) -> PyResult<Value> {
    if !Gc::<Str>::exact(export).is_some_and(|text| str_is(text, "default"))
        || attribute::getattr_opt(rt, module, export)?.is_some()
    {
        return Ok(module);
    }
    // `module` and `export` stay reachable from the importing frame's registers.
    let holder = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(holder).expect("fresh dict");
    dict::setitem(rt, storage, export, module)?;
    Ok(holder)
}

/// A record over `env` whose exports are `keys` (each stored in `env` under its own name), for
/// a module that is not ES module code; `file` names it. The record is stored in `env` too, so
/// a Python module whose dict `env` is maps to it ([`namespace_of`]).
///
/// # Errors
/// Allocation failures.
pub(crate) fn synthetic(rt: &mut Rt, env: Gc<Dict>, file: &str, keys: &[Value]) -> PyResult<Value> {
    let file = new_str(rt, file)?;
    let record = new_record(rt, env.value(rt), file)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, record);
        let data = namespace_data(&record).expect("a record");
        add_synthetic_keys(rt, data, keys)?;
        let record_key = name(rt, RECORD_KEY)?;
        dict::setitem(rt, env, record_key, record)?;
        Ok(roots[0])
    })
}

/// `defineLazyExports(import.meta, holder, names)` (`internal:py`): makes each of `names` an
/// export of the module `meta` belongs to whose binding is `holder[name]`, so a builtin module
/// can export what an accessor of its CommonJS object makes on first use (`node:fs`'s
/// `ReadStream`, as Node's `lazyLoadStreams` defines it). Every read of the export — through
/// the namespace, an `import { name }` binding or a re-export — reads the property, running
/// the accessor and staying live if the property is replaced.
///
/// # Errors
/// `TypeError` for invalid arguments; allocation failures.
pub(super) fn define_lazy_exports(rt: &mut Rt, meta: Value, holder: Value, names: Value) -> PyResult<()> {
    let Some(meta) = native::get::<ImportMetaData>(&meta) else {
        return Err(type_error(rt, "defineLazyExports needs import.meta"));
    };
    let namespace = meta.namespace.get();
    let data = namespace_data(&namespace).expect("import.meta belongs to a namespace");
    let Some(names) = Gc::<List>::exact(names) else {
        return Err(type_error(rt, "defineLazyExports needs an array of export names"));
    };
    let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
    rooted(rt, 2, |rt, roots| {
        roots.set(0, holder);
        for index in 0..list::len(names) {
            let export = list::item_at(names, index).expect("in range");
            if !export.is_str() {
                return Err(type_error(rt, "export names must be strings"));
            }
            let binding = list::from_slice(rt, &[roots[0], export])?;
            roots.set(1, binding);
            dict::setitem(rt, exports, export, roots[1])?;
        }
        // Names enumerated before (an import cycle) must include these.
        set(rt, namespace, &data.names, Value::NONE);
        Ok(())
    })
}

/// Marks a namespace as reached through `require()`.
pub(crate) fn mark_required(namespace: Value) {
    if let Some(data) = namespace_data(&namespace) {
        data.flags.set(data.flags.get() | REQUIRED);
    }
}

// ---------------------------------------------------------------------------------------------
// Export resolution
// ---------------------------------------------------------------------------------------------

/// Where an export's value comes from.
enum Resolution {
    /// A key of a module's local exports dict.
    Local(Gc<Dict>, Value),
    /// A whole namespace (`export * as ns from`).
    Namespace(Value),
    /// An attribute of a Python module re-exported by name.
    Attribute(Value, Value),
    /// A module the export goes through is not linked yet (an import cycle).
    Unlinked,
    /// Two `export *` give the name different bindings.
    Ambiguous,
    /// No such export.
    Missing,
}

/// `ResolveExport(name)` of the namespace `namespace` (ES2024 §16.2.1.6.3).
fn resolve_export(rt: &mut Rt, namespace: Value, export: Value, seen: &mut Vec<(Value, Value)>) -> PyResult<Resolution> {
    let Some(data) = namespace_data(&namespace) else { return Ok(Resolution::Missing) };
    if seen.iter().any(|&(module, name)| module == namespace && same_str(name, export)) {
        return Ok(Resolution::Missing);
    }
    seen.push((namespace, export));
    let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
    if let Some(binding) = dict::lookup(rt, exports, export)? {
        if let Some(lazy) = Gc::<List>::exact(binding) {
            // An accessor-backed export ([`define_lazy_exports`]).
            let holder = list::item_at(lazy, 0).unwrap_or(Value::UNDEFINED);
            let key = list::item_at(lazy, 1).unwrap_or(export);
            return Ok(Resolution::Attribute(holder, key));
        }
        if binding.is_str() {
            let env = Gc::<Dict>::downcast(data.env.get()).expect("module env");
            return Ok(Resolution::Local(env, binding));
        }
        let [request, imported] = tuple_items(binding)[..] else { return Ok(Resolution::Missing) };
        let module = linked_module(data, request);
        if module.is_undefined() {
            return Ok(Resolution::Unlinked);
        }
        if imported.is_none() {
            return Ok(Resolution::Namespace(module));
        }
        if !is_namespace(module) {
            return Ok(Resolution::Attribute(module, imported));
        }
        return resolve_export(rt, module, imported, seen);
    }
    if Gc::<Str>::exact(export).is_some_and(|text| str_is(text, "default")) {
        return Ok(Resolution::Missing);
    }
    let mut found: Option<Resolution> = None;
    for request in tuple_items(data.stars.get()) {
        let module = linked_module(data, request);
        if module.is_undefined() {
            return Ok(Resolution::Unlinked);
        }
        let resolution = if is_namespace(module) {
            resolve_export(rt, module, export, seen)?
        } else if python_exports(rt, module)?.iter().any(|&name| same_str(name, export)) {
            Resolution::Attribute(module, export)
        } else {
            Resolution::Missing
        };
        match resolution {
            Resolution::Missing => {}
            Resolution::Ambiguous => return Ok(Resolution::Ambiguous),
            Resolution::Unlinked => return Ok(Resolution::Unlinked),
            resolution => match &found {
                None => found = Some(resolution),
                Some(previous) if same_binding(previous, &resolution) => {}
                Some(_) => return Ok(Resolution::Ambiguous),
            },
        }
    }
    Ok(found.unwrap_or(Resolution::Missing))
}

/// The names `export * from` takes from a Python module: its `__all__`, else its public
/// (not `_`-prefixed) string keys, as `from module import *` does.
fn python_exports(rt: &mut Rt, module: Value) -> PyResult<Vec<Value>> {
    let Some(module) = Gc::<module::Module>::downcast(module) else { return Ok(Vec::new()) };
    let env = module::namespace(module);
    let all_key = name(rt, "__all__")?;
    if let Some(all) = dict::lookup(rt, env, all_key)? {
        if let Some(items) = Gc::<List>::exact(all) {
            return Ok((0..list::len(items)).filter_map(|index| list::item_at(items, index)).filter(|item| item.is_str()).collect());
        }
        return Ok(tuple_items(all).into_iter().filter(|item| item.is_str()).collect());
    }
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(env, &mut cursor) {
        if Gc::<Str>::exact(key).is_some_and(|text| !rust_text(text).starts_with('_')) {
            out.push(key);
        }
    }
    Ok(out)
}

fn same_binding(a: &Resolution, b: &Resolution) -> bool {
    match (a, b) {
        (Resolution::Local(a_env, a_key), Resolution::Local(b_env, b_key)) => {
            a_env.as_ptr() == b_env.as_ptr() && same_str(*a_key, *b_key)
        }
        (Resolution::Namespace(a), Resolution::Namespace(b)) => a == b,
        (Resolution::Attribute(a, a_key), Resolution::Attribute(b, b_key)) => a == b && same_str(*a_key, *b_key),
        _ => false,
    }
}

fn same_str(a: Value, b: Value) -> bool {
    a == b
        || matches!((Gc::<Str>::exact(a), Gc::<Str>::exact(b)), (Some(a), Some(b)) if string::len(a) == string::len(b) && string::code_points(a).eq(string::code_points(b)))
}

fn linked_module(data: &NamespaceData, request: Value) -> Value {
    let Some(linked) = Gc::<List>::exact(data.linked.get()) else { return Value::UNDEFINED };
    if !request.is_int() {
        return Value::UNDEFINED;
    }
    usize::try_from(request.as_int()).ok().and_then(|index| list::item_at(linked, index)).unwrap_or(Value::UNDEFINED)
}

/// The value of a resolved export; an uninitialized binding throws Bun's `ReferenceError`.
/// A pending lazy export ([`lazy_export`]) is computed by this first read.
fn read(rt: &mut Rt, resolution: Resolution, export: Value) -> PyResult<Value> {
    let uninitialized = |rt: &mut Rt| {
        let shown = Gc::<Str>::exact(export).map(rust_text).unwrap_or_default();
        throw(rt, &JS_REFERENCE_ERROR_TYPE, Exc::NameError, format_args!("Cannot access '{shown}' before initialization."))
    };
    match resolution {
        Resolution::Local(env, key) => match dict::lookup(rt, env, key)? {
            Some(value) => Ok(value),
            None => match compute_lazy(rt, env, key)? {
                Some(value) => Ok(value),
                None => Err(uninitialized(rt)),
            },
        },
        Resolution::Namespace(module) => Ok(module),
        Resolution::Attribute(module, key) => super::ops_helpers::get_prop(rt, module, key),
        Resolution::Unlinked => Err(uninitialized(rt)),
        Resolution::Ambiguous | Resolution::Missing => Ok(Value::UNDEFINED),
    }
}

/// Where the export `name` of the module namespace `namespace` lives when it is a local
/// binding of the namespace's own module (`ns.f` of `import * as ns`), for caches: the keys
/// versions of the namespace's export table (which pins the namespace and its name →
/// binding map) and of the module's environment (which pins the binding's entry), and the
/// entry's index there. `None` for any other export (a re-export, a Python module's
/// attribute, an uninitialized binding) or a table without a keys version.
pub fn local_export_slot(rt: &mut Rt, namespace: Value, name: Value) -> Option<(u32, u32, u32)> {
    let data = namespace_data(&namespace)?;
    let exports = Gc::<Dict>::exact(data.exports.get())?;
    let env = Gc::<Dict>::downcast(data.env.get())?;
    let binding = dict::lookup_fast(rt, exports, name)??;
    let key = Gc::<Str>::exact(binding)?;
    let (index, _, _) = dict::str_entry_slot(rt, env, key)?;
    let exports_keys = dict::keys_version(rt, exports);
    let env_keys = dict::keys_version(rt, env);
    (exports_keys != 0 && env_keys != 0).then_some((exports_keys, env_keys, index))
}

/// The value of a local export [`local_export_slot`] located, while both keys versions
/// still hold for `namespace`; `None` otherwise. Calls nothing.
pub fn local_export(namespace: Value, exports_keys: u32, env_keys: u32, index: u32) -> Option<Value> {
    let data = namespace_data(&namespace)?;
    let exports = Gc::<Dict>::exact(data.exports.get())?;
    let env = Gc::<Dict>::downcast(data.env.get())?;
    if exports.keys_version.get() != exports_keys || env.keys_version.get() != env_keys {
        return None;
    }
    // SAFETY: the env's unique keys version pins the binding's live entry at `index`.
    let value = unsafe { dict::value_at(env, index) };
    (!objects::runtime::is_lazy_import(value)).then_some(value)
}

/// `lazyExport(meta, name, compute)` (`internal:modules`): the local export `name` of the
/// module whose `import.meta` is `meta` gets its value from `compute()` on its first read
/// (through the namespace, an import binding or a re-export), the way JSC reifies a builtin's
/// lazy property. For a builtin module's export that is costly to make and seldom read
/// (`tls.rootCertificates`), so importing the module does not pay for it. The module's own
/// binding is unset until then: importers bind through the namespace ([`binding`]), and the
/// module's code must not read it.
///
/// # Errors
/// `TypeError` for a `meta` that is no `import.meta`, a `name` that is no local export or a
/// `compute` that is not callable; allocation failures.
pub(super) fn lazy_export(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (meta, export, compute) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let Some(meta) = meta_data(&meta) else {
        return Err(type_error(rt, "lazyExport() needs the module's import.meta"));
    };
    let record = meta.namespace.get();
    let data = namespace_data(&record).expect("import.meta of a record");
    let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
    let key = match dict::lookup(rt, exports, export)? {
        Some(key) if key.is_str() => key,
        _ => return Err(type_error(rt, "lazyExport() needs a local export of the module")),
    };
    if !super::is_callable(rt, compute) {
        return Err(type_error(rt, "lazyExport() needs a function computing the export"));
    }
    let env = Gc::<Dict>::downcast(data.env.get()).expect("module env");
    rooted(rt, 3, |rt, roots| {
        roots.set(0, record);
        roots.set(1, key);
        roots.set(2, compute);
        let table = match Gc::<Dict>::exact(data.lazy.get()) {
            Some(table) => table,
            None => {
                let table = dict::new(rt)?;
                set(rt, roots[0], &data.lazy, table);
                Gc::<Dict>::exact(table).expect("fresh dict")
            }
        };
        dict::setitem(rt, table, roots[1], roots[2])?;
        dict::delitem_if(rt, env, roots[1], |_, _| true)?;
        Ok(Value::UNDEFINED)
    })
}

/// `lazyProperty(object, key, compute, writable, enumerable, configurable)`
/// (`internal:modules`): defines `key` of the plain object `object` as a data property with
/// those attributes whose value is `compute()`, made when the property is first read,
/// reflected or stored to ([`properties::define_lazy`]): a builtin object's member (`Bun.Glob`)
/// whose module need not load with the object. `compute` must return the same value on
/// every call.
///
/// # Errors
/// `TypeError` for an `object` that is no plain object or a `compute` that is not callable;
/// allocation failures.
pub(super) fn lazy_property(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, key, compute) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let Some(target) = Gc::<Dict>::exact(object) else {
        return Err(type_error(rt, "lazyProperty() needs a plain object"));
    };
    if !super::is_callable(rt, compute) {
        return Err(type_error(rt, "lazyProperty() needs a function computing the value"));
    }
    let flag = |index: usize, bit: u32| if arg(args, index) == Value::TRUE { bit } else { 0 };
    let flags = flag(3, properties::WRITABLE) | flag(4, properties::ENUMERABLE) | flag(5, properties::CONFIGURABLE);
    rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        roots.set(1, compute);
        let key = properties::key(rt, key)?;
        properties::define_lazy(rt, target, key, roots[1], flags)?;
        Ok(Value::UNDEFINED)
    })
}

/// Computes the pending lazy export `key` of the module whose globals are `env` and stores it
/// as the module's binding; `None` when `key` is not pending (an uninitialized binding). The
/// function is taken out of the table while it runs, so reading the export from its own
/// computation is a read before initialization; one that throws stays pending.
fn compute_lazy(rt: &mut Rt, env: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    let Some(record) = record_of_globals(rt, env)? else { return Ok(None) };
    let data = namespace_data(&record).expect("a record");
    let Some(table) = Gc::<Dict>::exact(data.lazy.get()) else { return Ok(None) };
    let Some(compute) = dict::lookup(rt, table, key)? else { return Ok(None) };
    rooted(rt, 4, |rt, roots| {
        roots.set(0, record);
        roots.set(1, env.value(rt));
        roots.set(2, key);
        roots.set(3, compute);
        dict::delitem_if(rt, table, key, |_, _| true)?;
        let value = match call_this(rt, roots[3], Value::UNDEFINED, &[]) {
            Ok(value) => value,
            Err(raised) => {
                dict::setitem(rt, table, roots[2], roots[3])?;
                return Err(raised);
            }
        };
        let env = Gc::<Dict>::downcast(roots[1]).expect("module env");
        dict::setitem(rt, env, roots[2], value)?;
        Ok(Some(value))
    })
}

/// JSC's `JSModuleNamespaceObject::overrideExportValue` (`mock.module`, `spyOn` on a
/// namespace): stores `value` in the binding export `export` of `namespace` resolves to, the
/// declaring module's local or a Python module's attribute, so every import and re-export of
/// it reads the new value. `false` when the export resolves to no writable binding (a missing,
/// ambiguous, unlinked or `export * as` name, or `namespace` is no namespace).
///
/// # Errors
/// What storing the value raises.
pub(super) fn override_export(rt: &mut Rt, namespace: Value, export: Value, value: Value) -> PyResult<bool> {
    match resolve_export(rt, namespace, export, &mut Vec::new())? {
        Resolution::Local(env, key) => dict::setitem(rt, env, key, value).map(|()| true),
        Resolution::Attribute(module, key) => super::ops_helpers::set_prop(rt, module, key, value).map(|()| true),
        Resolution::Namespace(_) | Resolution::Unlinked | Resolution::Ambiguous | Resolution::Missing => Ok(false),
    }
}

/// The sorted export names of `namespace` (`[[OwnPropertyKeys]]` without the symbol),
/// cached once every module they depend on is linked.
fn export_names(rt: &mut Rt, namespace: Value) -> PyResult<Gc<List>> {
    let data = namespace_data(&namespace).expect("a namespace");
    if let Some(names) = Gc::<List>::exact(data.names.get()) {
        return Ok(names);
    }
    let mut names: Vec<Value> = Vec::new();
    let mut complete = true;
    collect_names(rt, namespace, &mut names, &mut complete, &mut Vec::new())?;
    let mut keyed: Vec<(Vec<u16>, Value)> = Vec::with_capacity(names.len());
    for candidate in names {
        let Some(text) = Gc::<Str>::exact(candidate) else { continue };
        let units = super::utf16_units(text);
        if keyed.iter().any(|(existing, _)| *existing == units) {
            continue;
        }
        // A name `export *` brings from two different bindings is not an export.
        if matches!(resolve_export(rt, namespace, candidate, &mut Vec::new())?, Resolution::Ambiguous | Resolution::Missing) {
            continue;
        }
        keyed.push((units, candidate));
    }
    keyed.sort_by(|(a, _), (b, _)| a.cmp(b));
    let out = list::with_capacity(rt, keyed.len())?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for (_, key) in keyed {
            list::append(rt, out, key)?;
        }
        if complete {
            set(rt, namespace, &data.names, out.value(rt));
        }
        Ok(out)
    })
}

/// The candidate export names of `namespace`: its own, then (but `default`) every star
/// module's.
fn collect_names(
    rt: &mut Rt,
    namespace: Value,
    names: &mut Vec<Value>,
    complete: &mut bool,
    visited: &mut Vec<Value>,
) -> PyResult<()> {
    if visited.contains(&namespace) {
        return Ok(());
    }
    visited.push(namespace);
    let Some(data) = namespace_data(&namespace) else { return Ok(()) };
    let exports = Gc::<Dict>::exact(data.exports.get()).expect("export table");
    let mut cursor = 0;
    let top = visited.len() == 1;
    while let Some((key, _)) = dict::next_item(exports, &mut cursor) {
        if top || !Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "default")) {
            names.push(key);
        }
    }
    for request in tuple_items(data.stars.get()) {
        let module = linked_module(data, request);
        if module.is_undefined() {
            *complete = false;
            continue;
        }
        if !is_namespace(module) {
            names.extend(python_exports(rt, module)?);
            continue;
        }
        let before = names.len();
        collect_names(rt, module, names, complete, visited)?;
        // `default` never comes through `export *`.
        let mut index = before;
        while index < names.len() {
            if Gc::<Str>::exact(names[index]).is_some_and(|text| str_is(text, "default")) {
                names.remove(index);
            } else {
                index += 1;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Internal methods (dispatched from `proxy.rs` for every exotic object)
// ---------------------------------------------------------------------------------------------

fn is_to_string_tag(rt: &Rt, key: Value) -> bool {
    key == symbols::to_string_tag(rt)
}

fn is_es_module_key(key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "__esModule"))
}

/// The value of a builtin `import.meta` property, or `None` for any other key.
fn meta_builtin(rt: &mut Rt, meta: Value, key: Value) -> PyResult<Option<Value>> {
    let data = meta_data(&meta).expect("import.meta");
    let Some(text) = Gc::<Str>::exact(key) else {
        if is_to_string_tag(rt, key) {
            return new_str(rt, "ImportMeta").map(Some);
        }
        return Ok(None);
    };
    let namespace = data.namespace.get();
    let file = file_text(namespace);
    let dir = super::resolve::dirname(&file).to_owned();
    let text = rust_text(text);
    let value = match text.as_str() {
        "url" => new_str(rt, &file_url(&file))?,
        "path" | "filename" => new_str(rt, &file)?,
        "dir" | "dirname" => new_str(rt, &dir)?,
        "file" => new_str(rt, file.rsplit('/').next().unwrap_or(&file))?,
        "main" => Value::from_bool(namespace_data(&namespace).is_some_and(|data| data.flags.get() & MAIN != 0)),
        "env" => {
            let globals = vm_of(rt).state(&super::JS_BUILTINS_KEY);
            let process = name(rt, "process")?;
            let process = super::ops_helpers::get_prop(rt, globals, process)?;
            let env = name(rt, "env")?;
            super::ops_helpers::get_prop(rt, process, env)?
        }
        "require" => module_require(rt, namespace)?,
        "resolve" | "resolveSync" => {
            let (cell, def) = if text == "resolve" { (&data.resolve, &META_RESOLVE) } else { (&data.resolve_sync, &META_RESOLVE_SYNC) };
            let cached = cell.get();
            if !cached.is_none() {
                return Ok(Some(cached));
            }
            let function = descr::new_native_function(rt, def, namespace)?;
            set(rt, meta, cell, function);
            function
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// The `file://` URL of an absolute path, percent-encoding as `pathToFileURL` does.
pub(crate) fn file_url(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 7);
    out.push_str("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b'!' | b'$' | b'&' | b'\''
            | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'@' => out.push(char::from(byte)),
            _ => {
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
            }
        }
    }
    out
}

/// The module's `require` (`createRequire(path)`), created once.
fn module_require(rt: &mut Rt, namespace: Value) -> PyResult<Value> {
    let data = namespace_data(&namespace).expect("a namespace");
    let cached = data.require.get();
    if !cached.is_none() {
        return Ok(cached);
    }
    let vm = vm_of(rt);
    let cjs = super::library::load(vm, "internal:cjs")?;
    let create = export_of(&mut vm.rt, cjs, "requireFromModule")?;
    let file = data.file.get();
    let require = call_this(&mut vm.rt, create, Value::UNDEFINED, &[file])?;
    set(&vm.rt, namespace, &data.require, require);
    Ok(require)
}

/// The `[[Prototype]]` Bun's namespace objects report: one empty object with a `null`
/// prototype, shared by every namespace (JSC's immutable namespace prototype).
static NAMESPACE_PROTO: crate::registry::StateKey = crate::registry::StateKey::new("js.Module.prototype");

fn namespace_proto(rt: &mut Rt) -> PyResult<Value> {
    let cached = super::state_rt(rt, &NAMESPACE_PROTO);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let proto = super::new_proto_dict_rt(rt, Value::NONE)?;
    vm_of(rt).set_state(&NAMESPACE_PROTO, proto);
    Ok(proto)
}

/// `[[GetPrototypeOf]]`: the shared namespace prototype, or `null` for `import.meta`.
pub(super) fn get_prototype_of(rt: &mut Rt, object: Value) -> PyResult<Value> {
    if is_namespace(object) { namespace_proto(rt) } else { Ok(Value::NONE) }
}

/// `[[SetPrototypeOf]]`: only the current (immutable) prototype succeeds.
pub(super) fn set_prototype_of(rt: &mut Rt, object: Value, proto: Value) -> PyResult<bool> {
    Ok(get_prototype_of(rt, object)? == proto)
}

/// `[[IsExtensible]]`: a namespace is not; `import.meta` is.
pub(super) fn is_extensible(object: Value) -> bool {
    !is_namespace(object)
}

/// `[[PreventExtensions]]`: a namespace already is; `import.meta` refuses, as its builtin
/// properties could not be fixed.
pub(super) fn prevent_extensions(object: Value) -> bool {
    is_namespace(object)
}

/// `[[GetOwnProperty]]`.
///
/// # Errors
/// Reading an uninitialized export throws `ReferenceError`.
pub(super) fn own_property(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Property>> {
    if let Some(data) = meta_data(&object) {
        let own = Gc::<Dict>::exact(data.own.get()).expect("own properties");
        return properties::own(rt, own, key);
    }
    if is_to_string_tag(rt, key) {
        let tag = new_str(rt, "Module")?;
        return Ok(Some(Property::data(tag, false, false, false)));
    }
    if !key.is_str() {
        return Ok(None);
    }
    match resolve_export(rt, object, key, &mut Vec::new())? {
        Resolution::Missing | Resolution::Ambiguous => Ok(None),
        resolution => {
            let value = read(rt, resolution, key)?;
            Ok(Some(Property::data(value, true, true, false)))
        }
    }
}

/// `[[DefineOwnProperty]]`.
///
/// # Errors
/// Reading an uninitialized export throws `ReferenceError`.
pub(super) fn define(rt: &mut Rt, object: Value, key: Value, requested: &Descriptor) -> PyResult<Outcome> {
    if let Some(data) = meta_data(&object) {
        let own = data.own.get();
        return properties::define_own(rt, own, key, requested);
    }
    let Some(current) = own_property(rt, object, key)? else {
        return Ok(Err("Attempting to define property on object that is not extensible."));
    };
    let request = requested.request();
    if request.configurable == Some(true) || request.enumerable == Some(!current.enumerable()) {
        return Ok(Err("Attempting to change configurable attribute of unconfigurable property."));
    }
    if request.getter.is_some() || request.setter.is_some() || request.writable == Some(!current.writable()) {
        return Ok(Err("Cannot replace module namespace object's binding's value"));
    }
    if let Some(value) = request.value
        && !properties::same_value(value, current.value())
    {
        return Ok(Err("Cannot replace module namespace object's binding's value"));
    }
    Ok(Ok(()))
}

/// `[[HasProperty]]`.
pub(super) fn has(rt: &mut Rt, object: Value, key: Value) -> PyResult<bool> {
    if let Some(data) = meta_data(&object) {
        let own = Gc::<Dict>::exact(data.own.get()).expect("own properties");
        if dict::lookup(rt, own, key)?.is_some() {
            return Ok(true);
        }
        return Ok(is_to_string_tag(rt, key)
            || Gc::<Str>::exact(key).is_some_and(|text| {
                META_NAMES.iter().any(|name| str_is(text, name))
            }));
    }
    if is_to_string_tag(rt, key) || is_es_module_key(key) {
        return Ok(true);
    }
    if !key.is_str() {
        return Ok(false);
    }
    Ok(!matches!(resolve_export(rt, object, key, &mut Vec::new())?, Resolution::Missing | Resolution::Ambiguous))
}

/// The builtin `import.meta` properties.
const META_NAMES: [&str; 11] =
    ["url", "path", "dir", "dirname", "filename", "file", "main", "resolve", "resolveSync", "require", "env"];

/// `[[Get]]`.
///
/// # Errors
/// Reading an uninitialized export throws `ReferenceError`; what a getter of `import.meta`
/// throws.
pub(super) fn get(rt: &mut Rt, object: Value, key: Value) -> PyResult<Value> {
    if let Some(data) = meta_data(&object) {
        let own = Gc::<Dict>::exact(data.own.get()).expect("own properties");
        if let Some(property) = properties::own(rt, own, key)? {
            return property.read(rt, object);
        }
        return Ok(meta_builtin(rt, object, key)?.unwrap_or(Value::UNDEFINED));
    }
    if !key.is_str() {
        if is_to_string_tag(rt, key) {
            return new_str(rt, "Module");
        }
        return Ok(Value::UNDEFINED);
    }
    match resolve_export(rt, object, key, &mut Vec::new())? {
        Resolution::Missing if is_es_module_key(key) => {
            let required = namespace_data(&object).is_some_and(|data| data.flags.get() & REQUIRED != 0);
            Ok(if required { Value::TRUE } else { Value::UNDEFINED })
        }
        resolution => read(rt, resolution, key),
    }
}

/// `[[Set]]`: a namespace refuses every assignment; `import.meta` stores an own property.
pub(super) fn set_property(rt: &mut Rt, object: Value, key: Value, value: Value) -> PyResult<bool> {
    if let Some(data) = meta_data(&object) {
        let own = Gc::<Dict>::exact(data.own.get()).expect("own properties");
        return Ok(properties::assign(rt, own, key, value)?.is_ok());
    }
    Ok(false)
}

/// `[[Delete]]`: a namespace's exports and tag cannot be deleted; `import.meta` deletes its
/// own properties.
pub(super) fn delete(rt: &mut Rt, object: Value, key: Value) -> PyResult<bool> {
    if let Some(data) = meta_data(&object) {
        let own = Gc::<Dict>::exact(data.own.get()).expect("own properties");
        return Ok(properties::remove(rt, own, key)?.is_ok());
    }
    if is_to_string_tag(rt, key) {
        return Ok(false);
    }
    if !key.is_str() {
        return Ok(true);
    }
    Ok(matches!(resolve_export(rt, object, key, &mut Vec::new())?, Resolution::Missing | Resolution::Ambiguous))
}

/// `[[OwnPropertyKeys]]`: a namespace's sorted exports and `Symbol.toStringTag`;
/// `import.meta`'s assigned properties.
pub(super) fn own_keys(rt: &mut Rt, object: Value) -> PyResult<Gc<List>> {
    if let Some(data) = meta_data(&object) {
        let own = Gc::<Dict>::exact(data.own.get()).expect("own properties");
        let out = list::with_capacity(rt, dict::len(own))?;
        return rooted(rt, 1, |rt, roots| {
            roots.set(0, out.value(rt));
            super::object_literal::visit_dict_keys(rt, own, true, |rt, _, key| list::append(rt, out, key))?;
            Ok(out)
        });
    }
    let names = export_names(rt, object)?;
    let out = list::with_capacity(rt, list::len(names) + 1)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for index in 0..list::len(names) {
            list::append(rt, out, list::item_at(names, index).expect("export name"))?;
        }
        let tag = symbols::to_string_tag(rt);
        list::append(rt, out, tag)?;
        Ok(out)
    })
}

// ---------------------------------------------------------------------------------------------
// import.meta
// ---------------------------------------------------------------------------------------------

/// `JsImport("internal:meta")`: the calling module's `import.meta`, created once.
///
/// # Errors
/// A call from outside a module's code; allocation failures.
pub(super) fn import_meta(vm: &mut VmThread) -> PyResult<Value> {
    let rt = &mut vm.rt;
    let record = caller_record(rt, "import.meta")?;
    let data = namespace_data(&record).expect("a record");
    let cached = data.meta.get();
    if !cached.is_none() {
        return Ok(cached);
    }
    let ty = registered(rt, &IMPORT_META_TYPE)?;
    rooted(rt, 2, |rt, roots| {
        roots.set(0, record);
        let own = dict::new(rt)?;
        roots.set(1, own);
        let meta = native::alloc(
            rt,
            ty,
            ImportMetaData {
                namespace: Cell::new(roots[0]),
                own: Cell::new(roots[1]),
                resolve: Cell::new(Value::NONE),
                resolve_sync: Cell::new(Value::NONE),
            },
        )?;
        set(rt, record, &data.meta, meta);
        Ok(meta)
    })
}

// No `NativeSig`: resolution reads the file system and may raise a `ResolveMessage` built by
// running JavaScript (`internal:resolve-message`).
static META_RESOLVE: MethodDef =
    MethodDef::method("resolve", NativeFn::Positional { min: 0, max: 2, f: meta_resolve });
// No `NativeSig`: as `resolve`.
static META_RESOLVE_SYNC: MethodDef =
    MethodDef::method("resolveSync", NativeFn::Positional { min: 0, max: 2, f: meta_resolve_sync });

/// `import.meta.resolve(specifier, parent?)`: a URL (`file:` for a file, the builtin's name
/// otherwise). A relative or absolute path that names no file still becomes its URL, as
/// Bun's does; a package that does not resolve throws.
fn meta_resolve(rt: &mut Rt, namespace: Value, args: &[Value]) -> PyResult<Value> {
    meta_resolution(rt, namespace, args, true)
}

/// `import.meta.resolveSync(specifier, parent?)`: the resolved path or builtin name.
fn meta_resolve_sync(rt: &mut Rt, namespace: Value, args: &[Value]) -> PyResult<Value> {
    meta_resolution(rt, namespace, args, false)
}

fn meta_resolution(rt: &mut Rt, namespace: Value, args: &[Value], url: bool) -> PyResult<Value> {
    let specifier = super::js_to_string(rt, arg(args, 0))?;
    let specifier = Gc::<Str>::exact(specifier).map(rust_text).unwrap_or_default();
    let referrer = match Gc::<Str>::exact(arg(args, 1)) {
        Some(parent) => rust_text(parent),
        None => file_text(namespace),
    };
    let referrer = referrer.strip_prefix("file://").map_or_else(|| referrer.clone(), str::to_owned);
    let dir = || super::resolve::dirname(&super::resolve::absolute(&referrer)).to_owned();
    let resolved = super::resolve::resolve(&specifier, dir, super::resolve::Kind::Import);
    let text = match resolved {
        Ok(super::resolve::Resolved::File(path)) if url => file_url(&path),
        Ok(super::resolve::Resolved::File(path)) => path,
        Ok(super::resolve::Resolved::Builtin(name)) => name.to_owned(),
        Ok(super::resolve::Resolved::Internal(name)) => name,
        Ok(super::resolve::Resolved::Python(name)) => format!("py:{name}"),
        Err(super::resolve::Failure::ModuleNotFound)
            if url && (super::resolve::is_relative(&specifier) || specifier.starts_with('/')) =>
        {
            file_url(&super::resolve::normalize(&format!("{}/{specifier}", dir())))
        }
        Err(failure) => {
            return Err(super::loader::resolve_error(
                vm_of(rt),
                &specifier,
                &referrer,
                super::loader::ErrorKind::Import,
                &failure,
            ));
        }
    };
    new_str(rt, &text)
}
