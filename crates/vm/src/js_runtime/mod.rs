//! The isolated `JavaScript` runtime used by `TypeScript`/`JavaScript` modules.
//!
//! Everything here lives beside Python, never inside it: the JS globals form their own dict
//! (passed as `Function::builtins` of TS/JS modules), the prototypes of arrays, strings,
//! objects, numbers and functions are per-interpreter dicts stored under [`StateKey`]s, and
//! the JS-only types (`JsProtoDict`, `JsThrownValue`, the `Error` family, `Map`, `Set`,
//! `RegExp`) are registered under [`TypeKey`]s. No Python builtin type or the Python
//! `builtins` module gains a single attribute.
//!
//! [`ensure_installed`] builds all of it lazily, on the first TS/JS script or import. Node's
//! `process` and `Buffer` are host globals that load their modules on first use
//! (`lazy_globals`), listed where Node's bootstrap used to define them. CommonJS files bind
//! `require` and the other wrapper names themselves (`commonjs`).

mod class_prototype;
/// Packed apply sources shared by call dispatch and trace recording.
pub mod apply;
mod arguments;
mod array_props;
pub(crate) mod asyncfn;
mod bigint;
mod brotli;
mod bun_test_native;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod bun_secrets;
mod standalone;
mod transpiler;
pub(crate) mod call_errors;
pub mod buffers;
mod callback;
mod collections;
pub use collections::{empty_collection_plan, trace_empty_collection, trace_table_append, trace_table_delete, trace_table_delete_front};
pub use collections::{Cursor as CollectionCursor, is_map, next_entry as next_collection_entry, quick_size as collection_size};
pub use collections::{TableStep, table_iterator_left, table_iterator_steps};
pub(crate) mod commonjs;
mod control;
mod date;
mod decimal;
mod deep_equals;
mod dirs;
mod dynamic_source;
#[cfg(not(target_os = "emscripten"))]
mod ffi;
pub(crate) mod function_base;
mod fs_native;
pub use fs_native::enqueue_blocking;
mod function_props;
mod globals;
pub(crate) use globals::{new_plain_error, string_conversion};
pub use globals::{
    builtin_string_conversion, error_store_candidate, exact_error_constructor, is_error_init, trace_add_error_property,
    trace_error_constructor, trace_error_droppable, trace_error_message, trace_init_error, trace_new_error,
};
mod host;
mod host_asyncio;
mod method_leaf;
pub(crate) use method_leaf::{MathLeaf, MethodLeaf};
pub use method_leaf::CompiledLeaf;
pub(crate) mod intl;
pub(crate) mod iterators;
mod json;
mod layouts;
mod jsc;
mod object_literal;
mod open_class;
pub(crate) mod node;
pub(crate) mod lazy_globals;
mod named_read;
mod library;
mod math_number;
mod markdown;
mod loader;
mod plugins;
mod mock_module;
pub(crate) mod modules;
pub mod napi_api;
pub mod napi_hooks;
pub(crate) mod native_expando;
mod native_props;
mod new_target;
mod openssl;
mod pyglue;
mod array_intrinsics;
mod ops_helpers;
mod private;
mod promise;
pub use promise::{JS_PROMISE_PROTO_KEY, bare_promise_version};
pub(crate) use promise::PromiseRealm;
mod properties;
pub(crate) mod proxy;
mod type_checks;
mod regexp;
pub use regexp::{
    FreshOp as RegExpFreshOp, fresh_delete as regexp_fresh_delete, fresh_match as regexp_fresh_match,
    fresh_op_plan as regexp_fresh_op_plan, fresh_replace as regexp_fresh_replace, regexp_literal_plan,
};
pub mod event_loop;
mod remote;
mod protos;
mod pure_call;
mod reactor;
mod net_native;
mod spawn_native;
mod color;
mod js_error;
mod native_entry;
mod runtime_native;
mod html;
pub use html::escape_html_string;
mod wyhash;
mod path_normalize;
mod units;
mod yaml;
mod worker;
mod trace_leaf;
mod resolve;
pub(crate) mod tsconfig;
pub mod typed_array;
mod resource;
mod selfhosted;
mod serialize;
mod structured_clone;
mod symbols;
mod uri;
pub(crate) mod weak_collections;
pub(crate) mod weak_refs;
mod web;

use std::path::Path;
use std::sync::OnceLock;

use abi::{FUNC_SLOT, Value};
use compiler::{CodeFlags, Intrinsic};
use objects::descr::{self, BoundMethod, NativeFunction};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, TypeFlags, attribute, call,
    instance, intern, mro, typeops,
};

pub use arguments::original_arguments;
pub use bigint::{js_bigint_binary, js_bigint_binop, js_bigint_operator, js_bigint_square, js_heap_integers};
pub(crate) use collections::CollectionMethod;
pub(crate) use host::on_thread_exit;
pub(crate) use open_class::build as build_open_class;
pub use globals::{
    RANDOM_BITS, RANDOM_SHIFTS, hypot2, hypot3, hypot_step, parse_int_decimal_radix, parse_int_string,
};
pub use properties::same_value;
pub use protos::text_substring;
pub use ops_helpers::{
    canonical_index, has_instance_override, instance_of_function_fast, instance_of_type, set_index,
    js_abstract_eq, js_binop_slow, js_compare_lt, js_get_elem_slow, js_get_prop_slow,
    js_load_method_slow, js_pow, js_pow_libm, js_set_elem_slow, js_strict_eq, js_to_int32, JS_POW_INTEGER_LIMIT,
    js_to_int32_f64, js_to_number, js_to_string, js_to_uint32, js_truthy, js_typeof, typeof_spelling,
    js_unary_slow, resize_list, uses_python_methods,
};
pub use ops_helpers::{js_concat_number, js_concat_primitive, number_text};
pub use intl::{has_ansi, literal_string_columns, literal_width_options, string_columns, strip_ansi_text};
pub use wyhash::{hash_buffer_span, hash_string};

pub use bigint::js_bigint_compare;
pub use class_prototype::{
    ClassStatic, accessor_getter, cached_instance_target, class_static, class_static_accessor, data_prototype, ordinary_instance, reflected_instance_storage, super_method,
};
pub use class_prototype::{uses_class_prototype_protocol, uses_instance_descriptors, view_chain_member};
pub(crate) use class_prototype::instance_lookup_misses;
pub use class_prototype::{constructor_reparented, reparented, reparented_super_constructor};
pub use function_props::ordinary_kind as ordinary_function_kind;
pub use iterators::{async_generator_customized, async_generator_default_start, generator_default_start};
pub use asyncfn::{RAW_GENERATOR_FIELD as ASYNC_GENERATOR_RAW_FIELD, is_async_generator, raw_async_generator};
pub(crate) use iterators::adopt_generator_prototype;
pub use properties::{DataProof, GetterProof, data_increment, data_increment_accepts, data_proof, getter_proof, frame_getter, getter_args, is_accessor, named_write_exception, own_getter, read_js_getter, proto_holder, shared_slot, SharedSlot, SharedWord, own_string_storage, plain_writable, raw_readable, small_string_keys};

/// `obj.name = val` ([`ops_helpers::js_set_prop_slow`]).
///
/// A store adding a plain own property to an error (`this.name = …` in a class extending
/// `Error`) skips the general store's dispatch ([`globals::add_error_property`], which that
/// dispatch reaches too).
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates store errors.
pub fn js_set_prop_slow(vm: &mut VmThread, obj: Value, name: Value, val: Value) -> PyResult<()> {
    if globals::add_error_property(&mut vm.rt, obj, name, val)? {
        return Ok(());
    }
    ops_helpers::js_set_prop_slow(vm, obj, name, val)
}

/// `obj.name = val` as a class field definition (`CreateDataPropertyOrThrow`): the slow path
/// of a `JS_SET_PROP` on a field site (`compiler::Sites::fields`).
///
/// # Errors
/// `TypeError` when `obj` refuses the property; whatever a proxy trap throws.
pub fn js_define_field_slow(vm: &mut VmThread, obj: Value, name: Value, val: Value) -> PyResult<()> {
    object_literal::define_field(&mut vm.rt, obj, name, val)
}

/// Whether the receiver keeps ordinary JS properties beside a native payload.
#[inline]
pub fn native_expando_receiver(rt: &Rt, object: Value) -> bool {
    native_expando::accepts(rt, object)
}

/// The native receiver's live own-property table. Never materializes a dictionary.
#[inline]
pub fn native_expando_storage(rt: &Rt, object: Value) -> Option<Gc<Dict>> {
    native_expando::storage(rt, object)
}

/// The list of a JS `arguments` object, `None` for any other value. While the object has no
/// own-property table ([`native_expando_storage`]), its `length` is the list's and its
/// indices below it are the list's items.
#[inline]
pub fn arguments_items(rt: &Rt, value: Value) -> Option<Gc<List>> {
    arguments::items(rt, value)
}

/// Training-time eligibility. A per-type cache must not infer absence of a
/// virtual property from one particular instance's current state.
pub fn native_expando_cacheable_key(rt: &Rt, object: Value, key: Value) -> bool {
    if !native_expando::accepts(rt, object) { return false; }
    if symbols::is_symbol(rt, key) {
        return !control::is_iterator_key(rt, key);
    }
    let Some(text) = Gc::<Str>::exact(key) else { return false };
    if str_is(text, "listener") && node::events::once_listener(object).is_some() { return false; }
    if (arguments::items(rt, object).is_some() || globals::string_object_data(rt, object).is_some())
        && (ops_helpers::canonical_index(key).is_some() || str_is(text, "length") || str_is(text, "callee"))
    {
        return false;
    }
    if rt.type_of(object).has_flags(TypeFlags::BASE_EXC_SUBCLASS) {
        return !globals::is_stack_key(key)
            && !matches!(string::narrow_units(&text), Some(b"error" | b"suppressed" | b"message"));
    }
    true
}

/// Whether a read cache proving `key`'s own entry present at every hit may serve it.
///
/// That is [`native_expando_cacheable_key`], or an error's `message`, whose virtual value
/// ([`ops_helpers`]' `get_ordinary_prop`) only shows when no own property shadows it.
pub fn native_expando_own_key(rt: &Rt, object: Value, key: Value) -> bool {
    native_expando_cacheable_key(rt, object, key)
        || (native_expando::accepts(rt, object)
            && rt.type_of(object).has_flags(TypeFlags::BASE_EXC_SUBCLASS)
            && Gc::<Str>::exact(key).is_some_and(|text| string::narrow_units(&text) == Some(b"message")))
}

pub use objects::dict::learn_plain_table;
pub use lazy_globals::{own_data, probe_own_data};
pub use function_props::{function_metadata_keys, function_own_data, function_own_slot};
pub use modules::{local_export, local_export_slot};
pub(crate) use function_props::function_storage;
pub use named_read::{named_own_data, named_property};
pub use symbols::{
    inline_symbol_add, inline_symbol_miss, inline_symbol_slot, instance_symbol_dict, instance_symbol_store,
    instance_symbol_store_plan, plain_symbol_own,
};

/// Whether an exact JS dictionary's symbol entries can be read as raw data: a
/// projected string/symbol layout or a materialized table certified by the VM.
pub fn symbol_data_table(rt: &Rt, map: Gc<Dict>) -> bool {
    map.shape.strings() != 0 && map.shape.get() == 0 || dict::learn_plain_table(rt, map)
}

/// Ordinary symbol keys exclude `@@iterator`, which built-in prototypes may store virtually.
pub fn ordinary_symbol_key(rt: &Rt, key: Value) -> bool {
    symbols::is_symbol(rt, key) && !control::is_iterator_key(rt, key)
}
pub use napi_hooks::{NapiHooks, addons_disabled, napi_hooks, set_addons_disabled, set_napi_hooks};
pub(crate) use resolve::enable_stream_iter;
pub(crate) use dirs::real_path;
pub(crate) use class_prototype::{getter_function, mark_class, ordinary_getter, super_get};

pub(crate) use ops_helpers::is_primitive;

pub use trace_leaf::{IteratorPick, JsLeaf, plain as js_leaf_primitive};
pub use regexp::{
    RangePredicate, RegExpTestPlan, split_miss as regexp_split_miss, split_miss_plan as regexp_split_miss_plan,
    last_index_slot as regexp_last_index_slot, test_plan as regexp_test_plan,
    RegExpDirectPlan, direct_exec as regexp_direct_exec, direct_match_end as regexp_direct_match_end,
    direct_plan as regexp_direct_plan, MATCH_POSITIONS as REGEXP_MATCH_POSITIONS, direct_find as regexp_direct_find,
    match_array_at as regexp_match_array_at, match_shape as regexp_match_shape,
    StartReject as RegExpStartReject, start_reject as regexp_start_reject,
};
pub use protos::string_split_prototypes;
pub use protos::{bind_intrinsic, bound_parts, intrinsic_name_length, is_function_bind};
pub use deep_equals::try_deep_equals;
pub use iterators::{collection_next_def, collection_next_slot, has_native_iterator_prototype};
pub use private::{
    call as private_call, is_helper as is_private_helper, quick as private_quick, quick_getter as private_getter,
    quick_write as private_quick_write, trace_read as private_read,
    trace_hashed as private_hashed, trace_record as private_record, trace_slot as private_slot,
    trace_fields as private_fields, trace_table as private_table, BrandLayout as PrivateBrandLayout,
    brand_layout as private_brand_layout,
};
pub use web::{btoa_string, try_atob_string};
pub(crate) use control::{ArrayBindingGuard, next_binding_pair, spread_into};
pub use control::{
    BINDING_DONE, BINDING_INDEX, BINDING_KIND, BINDING_NATIVE, BINDING_NEXT, BINDING_SOURCE, BINDING_TEXT,
    TableLoopPlan, TextStep, array_iterator_close_keys, array_iterator_next_plan, binds_directly, string_iterator_plan,
    TableSelfPlan, table_loop_plan, table_self_plan, text_binding,
    control_quick, default_array_iteration, finish_for_in, for_in_end, for_in_iterator,
    for_in_key_available, native_binding, next_for_in_key, plain_for_in_source, switch_lookup,
};
pub(crate) use protos::ArraySpeciesGuard;
pub use protos::{
    WINDOW_MAX, WindowObservers, array_species_proof, can_trace_window, window_body, window_observers,
};
pub use pure_call::{PureCall, PureOn, PureOp, pure_call, run_pure_call};
pub use selfhosted::arrays::{is_flat_map_writer, is_new_result};
pub use protos::{
    has_affix as js_has_affix, ARRAY_ITER_INDEX, ARRAY_ITER_KIND, ARRAY_ITER_SOURCE, ARRAY_ITER_VALUES, array_iterator_type, repeat_text,
};

use crate::frame;
use crate::function::{Function, FunctionField};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// The JS globals dict (`console`, `Math`, `undefined`, …) given to TS/JS modules as builtins.
pub static JS_BUILTINS_KEY: StateKey = StateKey::new("js.builtins");
/// Frozen keys shared by all native `{ value, done }` results in this interpreter.
static ITERATOR_RESULT_TEMPLATE: StateKey = StateKey::new("js.IteratorResult.template");

pub(super) fn iterator_result(rt: &mut Rt, value: Value, done: bool) -> PyResult<Value> {
    // The common result: the template exists and the heap grants the object without
    // collecting, so nothing needs rooting.
    if let Some(template) = Gc::<dict::FrozenDict>::downcast(state_rt(rt, &ITERATOR_RESULT_TEMPLATE))
        && let Some(result) = dict::try_literal_pair(rt, template, [value, Value::from_bool(done)])
    {
        return Ok(result);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        let mut template = state_rt(rt, &ITERATOR_RESULT_TEMPLATE);
        if template.is_unbound() {
            let keys = [name(rt, "value")?, name(rt, "done")?];
            template = dict::literal_template(rt, keys.into_iter())?;
            vm_of(rt).set_state(&ITERATOR_RESULT_TEMPLATE, template);
        }
        let template = Gc::<dict::FrozenDict>::downcast(template).expect("iterator result template");
        dict::from_literal_template(rt, template, &[roots[0], Value::from_bool(done)])
    })
}

/// Whether this is the native unmodified Generator.prototype.next function.
pub fn is_generator_next(value: Value) -> bool {
    protos::is_generator_next(value)
}

/// Whether `def` is the JS async generator's `next` method (`AUX_ASYNC_NEXT` plans).
pub(crate) fn is_async_generator_next(def: &MethodDef) -> bool {
    asyncfn::is_next_def(def)
}

pub(crate) use asyncfn::method_next_call;

/// `Array.prototype`: methods dispatched for exact lists.
pub static JS_ARRAY_PROTO_KEY: StateKey = StateKey::new("js.Array.prototype");
/// `String.prototype`: methods dispatched for exact strings.
pub static JS_STRING_PROTO_KEY: StateKey = StateKey::new("js.String.prototype");
/// `Object.prototype`: the fallback of every dict.
pub static JS_OBJECT_PROTO_KEY: StateKey = StateKey::new("js.Object.prototype");
/// `Number.prototype`: methods dispatched for ints and floats.
pub static JS_NUMBER_PROTO_KEY: StateKey = StateKey::new("js.Number.prototype");
/// `Function.prototype`: `call`, `apply`, `bind`.
pub static JS_FUNCTION_PROTO_KEY: StateKey = StateKey::new("js.Function.prototype");
/// `Generator.prototype`: `next`, `return`, `throw` returning `{ value, done }`.
pub static JS_GENERATOR_PROTO_KEY: StateKey = StateKey::new("js.Generator.prototype");
/// `%GeneratorFunction.prototype%`: the `[[Prototype]]` of generator functions.
pub static JS_GENERATOR_FUNCTION_PROTO_KEY: StateKey = StateKey::new("js.GeneratorFunction.prototype");
/// `%AsyncFunction.prototype%`: the `[[Prototype]]` of async functions.
pub static JS_ASYNC_FUNCTION_PROTO_KEY: StateKey = StateKey::new("js.AsyncFunction.prototype");
/// `%AsyncGeneratorFunction.prototype%`: the `[[Prototype]]` of async generator functions.
pub static JS_ASYNC_GENERATOR_FUNCTION_PROTO_KEY: StateKey = StateKey::new("js.AsyncGeneratorFunction.prototype");

/// `JsThrownValue`: an `Exception` carrying a thrown non-exception JS value in field 0.
pub static JS_THROWN_VALUE_TYPE: TypeKey = TypeKey::new("JsThrownValue");
/// JS `Error`.
pub static JS_ERROR_TYPE: TypeKey = TypeKey::new("Error");
/// JS `TypeError`.
pub static JS_TYPE_ERROR_TYPE: TypeKey = TypeKey::new("js.TypeError");
/// JS `RangeError`.
pub static JS_RANGE_ERROR_TYPE: TypeKey = TypeKey::new("RangeError");
/// JS `ReferenceError`.
pub static JS_REFERENCE_ERROR_TYPE: TypeKey = TypeKey::new("ReferenceError");
/// JS `SyntaxError`.
pub static JS_SYNTAX_ERROR_TYPE: TypeKey = TypeKey::new("js.SyntaxError");
/// Registry identity of the JavaScript `URIError`.
pub static JS_URI_ERROR_TYPE: TypeKey = TypeKey::new("js.URIError");
/// Registry identity of the JavaScript `EvalError`.
pub static JS_EVAL_ERROR_TYPE: TypeKey = TypeKey::new("js.EvalError");
/// Exact JavaScript `BigInt`, guarded separately from ordinary heap objects by the JIT.
pub static JS_BIGINT_TYPE: TypeKey = TypeKey::new("js.BigInt");
/// Exact JavaScript `Symbol`, guarded separately from ordinary heap objects by the JIT.
pub static JS_SYMBOL_VALUE_TYPE: TypeKey = TypeKey::new("js.Symbol.value");
/// JS `Map`.
pub static JS_MAP_TYPE: TypeKey = TypeKey::new("Map");
/// JS `Set`.
pub static JS_SET_TYPE: TypeKey = TypeKey::new("js.Set");
/// JS `RegExp`.
pub static JS_REGEXP_TYPE: TypeKey = TypeKey::new("RegExp");

/// Constructor receiver dictionaries with a mutable JavaScript prototype slot.
pub static JS_PROTO_DICT_TYPE: TypeKey = TypeKey::new("JsProtoDict");
/// The prototype field of a `JsProtoDict`.
pub const PROTO_FIELD: u32 = 0;
/// The thrown-value field of a `JsThrownValue`.
const THROWN_FIELD: u32 = 0;

/// Whether a filesystem or resolver syscall may still be blocked on libuv's pool after interpreter
/// shutdown (libuv joins its pool at process exit).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn pool_work_in_flight() -> bool {
    fs_native::has_in_flight() || net_native::lookup_in_flight()
}

/// Loads a `TypeScript`/`JavaScript` source file as a module: `(vm, path, module key)`. The
/// loader registers the module in `sys.modules` under the key before running its body.
pub type TsLoaderHook = fn(&mut VmThread, &Path, &str) -> PyResult<Value>;

/// The registered `TypeScript` module loader ([`register_ts_loader`]).
static TS_LOADER: OnceLock<TsLoaderHook> = OnceLock::new();

/// Connects the `TypeScript` compiler's module loader to `import` from TS/JS code. The first
/// registration wins.
pub fn register_ts_loader(hook: TsLoaderHook) {
    let _ = TS_LOADER.set(hook);
}

/// Loads a `.sui` Single-File Component for JS/TS `import` statements, returning a dict of
/// exports (`default`, `Component`, `path`).
pub type SuiLoaderHook = fn(&mut VmThread, &Path) -> PyResult<Value>;

/// The registered `.sui` JS module loader ([`register_sui_loader`]).
static SUI_LOADER: OnceLock<SuiLoaderHook> = OnceLock::new();

/// Connects the `sui` crate's `.sui` file loader to JS/TS `import`. The first registration wins.
pub fn register_sui_loader(hook: SuiLoaderHook) {
    let _ = SUI_LOADER.set(hook);
}

/// Returns the registered `.sui` JS module loader, if any.
pub(crate) fn sui_loader() -> Option<SuiLoaderHook> {
    SUI_LOADER.get().copied()
}

/// Loads a native module registered via [`register_internal`] and wraps its dict in a synthetic
/// ES module namespace (cached per interpreter). Returns `Ok(None)` if `specifier` is not registered.
pub(crate) fn load_registered_module(vm: &mut VmThread, specifier: &str) -> PyResult<Option<Value>> {
    let Some(init) = vm.interpreter().js_internal_modules.get(specifier).copied() else {
        return Ok(None);
    };
    let key = new_str(&mut vm.rt, specifier)?;
    let env_val = load_registered_internal(vm, key, init)?;
    let Some(env) = Gc::<Dict>::exact(env_val) else {
        return Ok(Some(env_val));
    };
    let mut keys = Vec::new();
    let mut cursor = 0;
    while let Some((k, _)) = dict::next_item(env, &mut cursor) {
        keys.push(k);
    }
    let ns = modules::synthetic(&mut vm.rt, env, specifier, &keys)?;
    Ok(Some(ns))
}

/// The namespaces built by registered `internal:` initializers in this interpreter.
static INTERNAL_NAMESPACES: StateKey = StateKey::new("js.internal_namespaces");

/// Registers `init` for a full `internal:` specifier. The first registration wins.
/// Imports try built-in native handlers first, then use this registry, keeping the
/// namespace alive and reusing it after the first successful initialization.
pub fn register_internal(vm: &mut VmThread, specifier: &'static str, init: fn(&mut VmThread) -> PyResult<Value>) {
    vm.shared_mut().js_internal_modules.entry(specifier).or_insert(init);
}

fn load_registered_internal(vm: &mut VmThread, key: Value, init: crate::native::NativeInit) -> PyResult<Value> {
    let cache = if let Some(cache) = Gc::<Dict>::exact(vm.state(&INTERNAL_NAMESPACES)) {
        cache
    } else {
        let cache = dict::new(&mut vm.rt)?;
        vm.set_state(&INTERNAL_NAMESPACES, cache);
        Gc::<Dict>::exact(cache).expect("fresh dict")
    };
    if let Some(namespace) = dict::lookup(&mut vm.rt, cache, key)? {
        return Ok(namespace);
    }
    let namespace = init(vm)?;
    abi::rooted(vm, 1, |vm, roots| {
        roots.set(0, namespace);
        dict::setitem(&mut vm.rt, cache, key, namespace)?;
        Ok(namespace)
    })
}

/// Installs the JS runtime into this interpreter once; later calls return at once.
///
/// # Errors
/// Propagates allocation and type-creation failures, and the errors of Node's self-hosted
/// globals.
pub fn ensure_installed(vm: &mut VmThread) -> PyResult<()> {
    if !vm.state(&JS_BUILTINS_KEY).is_unbound() {
        return Ok(());
    }
    // The language and Node's globals are about 3 MiB of objects that all stay alive, and a
    // small program's own start adds a few more: a first nursery of 8 MiB spares it the
    // collection the 2 MiB budget would run on them.
    vm.rt.heap_mut().set_startup_nursery(8 << 20);
    install_language(vm)?;
    // The intrinsics library modules use when they first load after program code, which may
    // have replaced the globals (Node's primordials), captured before any program code runs.
    library::load(vm, "internal:primordials")?;
    // Node's `process` and `Buffer` load their modules on first use, listed in the globals
    // after the language's own.
    lazy_globals::reserve_node_globals(vm)?;
    // A child that `child_process` gave an IPC channel sets it up at start-up, as `process`
    // does when it loads (`setupChannel`), whether the program reads `process` or not.
    if std::env::var_os("NODE_CHANNEL_FD").is_some() {
        let globals = vm.state(&JS_BUILTINS_KEY);
        let key = name(&mut vm.rt, "process")?;
        lazy_globals::resolve(&mut vm.rt, globals, key)?;
    }
    Ok(())
}

/// Installs the ECMAScript part of the runtime: the native types, prototypes, globals and
/// intrinsics, without Node's self-hosted globals, which import the native standard library
/// modules (`py:posix`, `py:_operator`) that only the `builtins` crate registers. Marks the
/// runtime installed, so [`ensure_installed`] afterwards does nothing; the VM's own unit
/// tests install this much.
///
/// # Errors
/// Propagates allocation and type-creation failures.
pub(crate) fn install_language(vm: &mut VmThread) -> PyResult<()> {
    install_core_types(vm)?;
    class_prototype::install(vm)?;
    protos::install(vm)?;
    collections::install(vm)?;
    regexp::install(vm)?;
    control::install(vm)?;
    let builtins = globals::install(vm)?;
    let globals = Gc::<Dict>::exact(builtins).expect("JS globals are an exact dict");
    bigint::install(&mut vm.rt, globals)?;
    buffers::install(&mut vm.rt, globals)?;
    symbols::install(&mut vm.rt, globals)?;
    weak_collections::install(&mut vm.rt, globals)?;
    weak_refs::install(&mut vm.rt, globals)?;
    proxy::install(&mut vm.rt, globals)?;
    modules::install(&mut vm.rt)?;
    control::install_iterator_methods(&mut vm.rt)?;
    collections::install_symbols(&mut vm.rt)?;
    buffers::install_typed_array_symbols(&mut vm.rt)?;
    date::install(&mut vm.rt, globals)?;
    web::install(&mut vm.rt, globals)?;
    structured_clone::install(&mut vm.rt, globals)?;
    promise::install(vm, globals)?;
    resource::install(vm, globals)?;
    host::install_globals(vm, globals)?;
    asyncfn::install(vm)?;
    iterators::install(vm, globals)?;
    dynamic_source::install(vm, globals)?;
    private::install(&mut vm.rt)?;
    uri::install(&mut vm.rt, globals)?;
    layouts::install(&mut vm.rt, globals)?;
    promise::record_then_entry(vm)?;
    for (id, def) in [
        (Intrinsic::JsNew, &JS_NEW),
        (Intrinsic::JsConstructorResult, &JS_CONSTRUCTOR_RESULT),
        (Intrinsic::JsReadonly, &JS_READONLY),
        (Intrinsic::JsDeleteProp, &JS_DELETE_PROP),
        (Intrinsic::JsEnumKeys, &JS_ENUM_KEYS),
        (Intrinsic::JsUnwrapExc, &JS_UNWRAP_EXC),
        (Intrinsic::JsObjectRest, &JS_OBJECT_REST),
        (Intrinsic::JsObjectSpread, &object_literal::SPREAD),
        (Intrinsic::JsObjectDefine, &object_literal::DEFINE),
        (Intrinsic::JsObjectWithProto, &object_literal::WITH_PROTO),
        (Intrinsic::JsObjectAccessors, &object_literal::ACCESSORS),
        (Intrinsic::JsImport, &JS_IMPORT),
        (Intrinsic::JsControl, &control::CONTROL),
        (Intrinsic::JsDirectEval, &dynamic_source::DIRECT_EVAL),
        (Intrinsic::JsPrivate, &private::PRIVATE),
        (Intrinsic::JsSetGlobal, &JS_SET_GLOBAL),
        (Intrinsic::JsRegExpLiteral, &regexp::LITERAL),
        (Intrinsic::JsReferenceCall, &JS_REFERENCE_CALL),
        (Intrinsic::JsReferenceApply, &JS_REFERENCE_APPLY),
    ] {
        let value = descr::new_native_function(&mut vm.rt, def, Value::NONE)?;
        vm.set_intrinsic(id, value);
    }
    commonjs::init_main_state(vm);
    vm.set_state(&JS_BUILTINS_KEY, builtins);
    Ok(())
}

/// Runs compiled `TypeScript`/`JavaScript` main `code` with `namespace` as its globals the
/// way `x2 FILE` does: TypeScript-hosted, the event loop run until idle after the body, and
/// a nonzero exit code (an uncaught error, an unhandled rejection) raised as `SystemExit`
/// ([`host::run_ts_main`]). `_x2.run_js_main` exposes it to Python (the benchmark worker).
///
/// # Errors
/// The body's exception, uncatchable exceptions and `SystemExit`.
pub fn run_main(vm: &mut VmThread, namespace: Gc<Dict>, code: Gc<crate::code::Code>) -> PyResult<()> {
    register_ts_loader(crate::import::load_ts_module);
    host::run_ts_main(vm, |vm| {
        let file_key = vm.rt.name(Name::File);
        let file = dict::lookup(&mut vm.rt, namespace, file_key)?.and_then(Gc::<Str>::exact);
        if let Some(file) = file {
            tsconfig::visit_file(Path::new(borrowed_rust_text(&file).as_ref()));
        }
        let is_commonjs = code.has_flags(CodeFlags::JS_COMMONJS);
        let main_file = file.filter(|_| is_commonjs).map_or(Value::UNBOUND, |file| file.value(&vm.rt));
        commonjs::start_main(vm, main_file);
        let result = crate::import::exec_ts_code(vm, namespace, code)?;
        if is_commonjs {
            commonjs::finish_main(vm, result)
        } else {
            Ok(result)
        }
    })
}

/// Runs the `node:worker_threads` worker of channel `id` in this (sub)interpreter, its file as
/// the main program; `_x2.run_js_worker` exposes it to the script the parent's worker thread
/// runs there (ADR 0194). The worker's exit code and unhandled error go to its parent.
///
/// # Errors
/// `RuntimeError` for an unknown channel.
pub fn run_worker(vm: &mut VmThread, id: u64) -> PyResult<()> {
    worker::run_worker(vm, id)
}

/// Drives an imported module's top-level await before returning its namespace to a sync caller.
pub(crate) fn finish_module_evaluation(vm: &mut VmThread, result: Value) -> PyResult<()> {
    host::block_on(vm, result)?;
    if !host::is_ts_hosted(vm) {
        host::checkpoint(vm)?;
    }
    Ok(())
}

/// Looks up an existing global name through JavaScript's own-property semantics.
pub(crate) fn global_property(rt: &mut Rt, map: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    properties::own(rt, map, key)?
        .map(|property| property.read(rt, map.value(rt)))
        .transpose()
}

/// Whether `value` is the JS globals dict, the builtins of every TS/JS frame. It has no
/// `__import__`: the C API's `PyImport_Import` uses the interpreter's builtins under a JS frame.
pub fn is_builtins_dict(vm: &VmThread, value: Value) -> bool {
    value == vm.state(&JS_BUILTINS_KEY)
}

/// The JS globals dict, installing the runtime first if needed.
///
/// # Errors
/// Propagates [`ensure_installed`]'s failures.
pub fn builtins_dict(vm: &mut VmThread) -> PyResult<Value> {
    ensure_installed(vm)?;
    Ok(vm.state(&JS_BUILTINS_KEY))
}

/// Whether `value` is a `JsProtoDict` (or an instance of a subclass of it).
pub fn is_proto_dict(rt: &Rt, value: Value) -> bool {
    if !value.is_obj() {
        return false;
    }
    // SAFETY: every runtime handed to the JS helpers is the `rt` of a live `VmThread`.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    vm.registered_type(&JS_PROTO_DICT_TYPE)
        .is_some_and(|ty| mro::is_subtype(rt.type_of(value), ty))
}

/// Plain storage suitable for raw JS property operations without descriptor checks.
pub fn exact_property_dict(rt: &Rt, value: Value) -> Option<Gc<Dict>> {
    exact_js_dict(rt, value).filter(|&storage| dict::metadata(storage).is_none())
}

/// The storage of `value` when it is an exact `JsProtoDict` with a `null` prototype and no
/// descriptor metadata (`Object.create(null)` holding only plain data): its own properties are
/// its entries and it inherits nothing. One type check, where [`exact_property_dict`] and
/// [`properties::prototype`] would each look the type up.
pub fn null_proto_table(rt: &Rt, value: Value) -> Option<Gc<Dict>> {
    let ty = type_rt(rt, &JS_PROTO_DICT_TYPE)?;
    if !value.is_obj() || rt.type_of(value).as_ptr() != ty.as_ptr() {
        return None;
    }
    let storage = Gc::<Dict>::downcast(value)?;
    let proto = instance::field(rt, value, PROTO_FIELD);
    (dict::metadata(storage).is_none() && (proto.is_unbound() || proto.is_none())).then_some(storage)
}

/// The storage of an exact dict or exact `JsProtoDict`, descriptor metadata or not.
#[inline(always)]
pub fn exact_js_dict(rt: &Rt, value: Value) -> Option<Gc<Dict>> {
    Gc::<Dict>::exact(value).or_else(|| exact_proto_dict(rt, value))
}

/// [`exact_js_dict`] for a value that is no exact dict: the storage of an exact `JsProtoDict`.
#[inline(never)]
pub(crate) fn exact_proto_dict(rt: &Rt, value: Value) -> Option<Gc<Dict>> {
    let ty = type_rt(rt, &JS_PROTO_DICT_TYPE)?;
    (value.is_obj() && rt.type_of(value).as_ptr() == ty.as_ptr())
        .then(|| Gc::<Dict>::downcast(value))
        .flatten()
}

/// The descriptor table of exact JS storage `storage` when it does not make `key` (if any)
/// an accessor or read-only, so a present `key` is writable data, with the storage's
/// `[[Prototype]]` override (`None` without one, `Some(Value::NONE)` for a null prototype).
/// The dict's keys version pins those facts and the override's identity (every metadata
/// change, setting the prototype included, changes it); an accessor a guest defined makes
/// `storage` itself uncacheable, an intrinsic one ([`is_accessor`]) only declines its own key.
/// `None` without metadata or when a probe needs Python.
pub fn descriptor_table(
    rt: &Rt,
    storage: Gc<Dict>,
    key: Option<Value>,
) -> Option<(Gc<Dict>, Option<Value>)> {
    properties::descriptor_table(rt, storage, key)
}

/// The `[[Prototype]]` of a `JsProtoDict` (`None` for a null prototype); `UNDEFINED` for any
/// other value.
pub fn proto_dict_proto(rt: &Rt, value: Value) -> Value {
    if !is_proto_dict(rt, value) {
        return Value::UNDEFINED;
    }
    match instance::field(rt, value, PROTO_FIELD) {
        v if v.is_unbound() => Value::NONE,
        v => v,
    }
}

/// A fresh, empty `JsProtoDict` whose prototype is `proto` (`None` for `Object.create(null)`).
///
/// # Errors
/// Propagates allocation failures; raises if the runtime is not installed.
pub fn new_proto_dict(vm: &mut VmThread, proto: Value) -> PyResult<Value> {
    new_proto_dict_rt(&mut vm.rt, proto)
}

/// [`new_proto_dict`] from a runtime.
pub(crate) fn new_proto_dict_rt(rt: &mut Rt, proto: Value) -> PyResult<Value> {
    let ty = registered(rt, &JS_PROTO_DICT_TYPE)?;
    let storage = dict::new_dynamic_with_type(rt, ty)?;
    let value = storage.value(rt);
    instance::set_field(rt, value, PROTO_FIELD, proto);
    Ok(value)
}

/// `Array.prototype` (`UNBOUND` before installation).
pub fn array_proto(vm: &VmThread) -> Value {
    vm.state(&JS_ARRAY_PROTO_KEY)
}

/// `String.prototype` (`UNBOUND` before installation).
pub fn string_proto(vm: &VmThread) -> Value {
    vm.state(&JS_STRING_PROTO_KEY)
}

/// `Object.prototype` (`UNBOUND` before installation).
pub fn object_proto(vm: &VmThread) -> Value {
    vm.state(&JS_OBJECT_PROTO_KEY)
}

/// `Number.prototype` (`UNBOUND` before installation).
pub fn number_proto(vm: &VmThread) -> Value {
    vm.state(&JS_NUMBER_PROTO_KEY)
}

/// `BigInt.prototype`, where a property lookup on a BigInt starts (`UNBOUND` before
/// installation).
pub fn bigint_proto(vm: &VmThread) -> Value {
    vm.state(&bigint::JS_BIGINT_PROTO_KEY)
}

/// `Boolean.prototype` (`UNBOUND` before installation).
pub fn boolean_proto(vm: &VmThread) -> Value {
    vm.state(&globals::JS_BOOLEAN_PROTO_KEY)
}

/// `Function.prototype` (`UNBOUND` before installation).
pub fn function_proto(vm: &VmThread) -> Value {
    vm.state(&JS_FUNCTION_PROTO_KEY)
}

/// `%GeneratorFunction.prototype%`, `%AsyncFunction.prototype%` and
/// `%AsyncGeneratorFunction.prototype%` (`UNBOUND` before the runtime installed them).
pub fn function_kind_protos(vm: &VmThread) -> [Value; 3] {
    [&JS_GENERATOR_FUNCTION_PROTO_KEY, &JS_ASYNC_FUNCTION_PROTO_KEY, &JS_ASYNC_GENERATOR_FUNCTION_PROTO_KEY]
        .map(|key| vm.state(key))
}

// ---------------------------------------------------------------------------------------
// Shared helpers for the runtime's submodules.
// ---------------------------------------------------------------------------------------

/// The `VmThread` around `rt`.
pub(crate) const fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: every runtime handed to the JS natives is the `rt` of a live `VmThread`, and
    // callers use the returned reference in place of `rt`.
    unsafe { VmThread::from_rt(rt) }
}

/// A per-interpreter state value, read from a runtime.
pub(crate) fn state_rt(rt: &Rt, key: &'static StateKey) -> Value {
    // SAFETY: every runtime handed to the JS helpers is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt_ref(rt) }.state(key)
}

/// A registered JS type, read from a runtime.
pub(crate) fn type_rt(rt: &Rt, key: &'static TypeKey) -> Option<Gc<Type>> {
    // SAFETY: every runtime handed to the JS helpers is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt_ref(rt) }.registered_type(key)
}

/// A registered JS type, or `SystemError` when the runtime is not installed.
pub(crate) fn registered(rt: &mut Rt, key: &'static TypeKey) -> PyResult<Gc<Type>> {
    type_rt(rt, key).ok_or_else(|| {
        rt.raise(
            Exc::SystemError,
            "the JavaScript runtime is not installed",
        )
    })
}

/// Whether `value` is an instance of the registered JS type `key`.
pub(crate) fn is_js_instance(rt: &Rt, value: Value, key: &'static TypeKey) -> bool {
    value.is_obj() && type_rt(rt, key).is_some_and(|ty| mro::is_subtype(rt.type_of(value), ty))
}

/// The storage of the JS array `value`: an exact list, or an instance of a class extending
/// `Array` (a list of that class).
pub(crate) fn js_array(rt: &Rt, value: Value) -> Option<Gc<List>> {
    if let Some(items) = Gc::<List>::exact(value) {
        return Some(items);
    }
    let items = Gc::<List>::downcast(value)?;
    globals::is_array_subclass_instance(rt, value).then_some(items)
}

/// The list of an instance of a JS class extending `Array` (not an exact array), for
/// compiled code that guards its class.
pub fn array_subclass_items(rt: &Rt, value: Value) -> Option<Gc<List>> {
    Gc::<List>::exact(value).is_none().then(|| js_array(rt, value)).flatten()
}

/// Positional argument `index`, or `undefined` when missing.
pub(crate) fn arg(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::UNDEFINED)
}

/// A new string from Rust text.
pub(crate) fn new_str(rt: &mut Rt, text: &str) -> PyResult<Value> {
    string::from_str(rt, text)
}

/// The interned string `text`.
pub(crate) fn name(rt: &mut Rt, text: &'static str) -> PyResult<Value> {
    intern::intern_static(rt, text)
}

/// The text of a string as Rust text (lone surrogates become U+FFFD).
pub(crate) fn rust_text(text: Gc<Str>) -> String {
    string::code_points(text)
        .map(|cp| char::from_u32(cp).unwrap_or('\u{fffd}'))
        .collect()
}

/// Whether `text` is exactly the ASCII literal `lit`.
#[inline]
pub(crate) fn str_is(text: Gc<Str>, lit: &str) -> bool {
    if let Some(units) = string::narrow_units(&text)
        && lit.is_ascii()
    {
        // One comparison of the one-byte units (an ASCII literal's bytes are its code points).
        return units == lit.as_bytes();
    }
    string::len(text) == lit.len() && string::code_points(text).zip(lit.bytes()).all(|(a, b)| a == u32::from(b))
}

/// The UTF-16 code units of a string.
pub(crate) fn utf16_units(text: Gc<Str>) -> Vec<u16> {
    let mut units = Vec::new();
    string::extend_utf16_units(&mut units, text);
    units
}

/// Appends a string's UTF-16 code units without allocating an intermediate string.
fn append_utf16_units(text: Gc<Str>, units: &mut Vec<u16>) {
    string::extend_utf16_units(units, text);
}

/// A string from UTF-16 code units: valid pairs combine, lone surrogates stay code points.
pub(crate) fn from_utf16(rt: &mut Rt, units: &[u16]) -> PyResult<Value> {
    string::from_utf16_slice(rt, units)
}

/// A JS number result: an immediate int when `f` is integral, not `-0` and in range,
/// else a float.
pub(crate) fn number_value(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 70_368_744_177_664.0 && !(f == 0.0 && f.is_sign_negative()) {
        let i = f as i64;
        if let Some(v) = Value::int(i) {
            return v;
        }
    }
    Value::from_f64(f)
}

/// A JS number from an `i64`: an immediate int when in range, else a float.
pub(crate) fn int_value(i: i64) -> Value {
    Value::int(i).unwrap_or_else(|| Value::from_f64(i as f64))
}

/// Whether a native function body takes the JS receiver as its first argument (the
/// prototype methods and receiver-taking statics, marked [`MethodDef::js_receiver`]).
#[inline]
pub(crate) fn native_takes_this(value: Value) -> bool {
    descr::native_def(value).is_some_and(|def| def.js_receiver)
}

/// `defs` marked as prototype methods taking `this` first ([`MethodDef::js_receiver`]),
/// for a method table: `static METHODS: &[MethodDef] = &js_receivers([...]);`.
pub(super) const fn js_receivers<const N: usize>(mut defs: [MethodDef; N]) -> [MethodDef; N] {
    let mut index = 0;
    while index < N {
        defs[index].js_receiver = true;
        index += 1;
    }
    defs
}

/// Whether a JS function value binds the receiver: a `Function` whose code uses `this` or is
/// a method, or a native prototype method.
pub fn binds_receiver(value: Value) -> bool {
    if let Some(function) = Gc::<Function>::exact(value) {
        let code = function.code();
        return code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD);
    }
    native_takes_this(value)
}

/// Calls `func` with `this` bound the way a JS method call would bind it: `JS_THIS` code
/// through a bound method, `METHOD` code and native prototype methods with `this` first,
/// anything else without `this`.
pub(crate) fn call_this(rt: &mut Rt, func: Value, this: Value, args: &[Value]) -> PyResult<Value> {
    if proxy::is_proxy(rt, func) {
        return proxy::call(rt, func, this, args);
    }
    if let Some(function) = Gc::<Function>::exact(func) {
        let code = function.code();
        if code.has_flags(CodeFlags::JS_THIS) {
            return crate::call::call_python_with_this(vm_of(rt), function, this, args);
        }
        if code.has_flags(CodeFlags::METHOD) {
            return call::call_with_self(rt, func, this, args, Value::NONE);
        }
        return call::call(rt, func, args, Value::NONE);
    }
    if let Some(descr::NativeEntry::Unbound { owner, def }) = descr::native_entry(func) {
        if !mro::is_subtype(rt.type_of(this), owner) {
            return Err(type_error(
                rt,
                format_args!("Method {}.prototype.{} called on incompatible receiver", owner.display_name(), def.name),
            ));
        }
        return call::call_with_self(rt, func, this, args, Value::NONE);
    }
    if native_takes_this(func) {
        return call::call_with_self(rt, func, this, args, Value::NONE);
    }
    if let Some(init) = es5_initializer(rt, func) {
        let result = call::call_with_self(rt, init, this, args, Value::NONE)?;
        return Ok(if result.is_none() { Value::UNDEFINED } else { result });
    }
    call::call(rt, func, args, Value::NONE)
}

/// The own native `__init__` of a class that a receiver-bound call runs as an ES5
/// constructor function ([`MethodDef::js_es5_init`], ADR 0200).
fn es5_initializer(rt: &Rt, func: Value) -> Option<Value> {
    let class = Gc::<Type>::downcast(func)?;
    let key = Gc::<Str>::exact(rt.name(Name::Init))?;
    let init = mro::own_attribute(class, key)?;
    descr::native_def(init).is_some_and(|def| def.js_es5_init).then_some(init)
}

/// Whether `value` is callable from JS.
pub fn is_callable(rt: &Rt, value: Value) -> bool {
    value.is_func()
        || Gc::<NativeFunction>::downcast(value).is_some()
        || Gc::<BoundMethod>::downcast(value).is_some()
        || (value.is_heap() && rt.type_of(value).slot(objects::Slot::Call).is_some())
}

/// Raises a JS error of the registered type `key` (or the Python fallback `exc`).
pub(crate) fn throw(rt: &mut Rt, key: &'static TypeKey, exc: Exc, message: impl core::fmt::Display) -> objects::Raised {
    let text = message.to_string();
    match type_rt(rt, key) {
        Some(ty) => rt.raise_class(ty, text),
        None => rt.raise(exc, text),
    }
}

/// Raises a JS `TypeError`.
pub(crate) fn type_error(rt: &mut Rt, message: impl core::fmt::Display) -> objects::Raised {
    throw(rt, &JS_TYPE_ERROR_TYPE, Exc::TypeError, message)
}

/// Raises a JS `RangeError`.
pub(crate) fn range_error(rt: &mut Rt, message: impl core::fmt::Display) -> objects::Raised {
    throw(rt, &JS_RANGE_ERROR_TYPE, Exc::ValueError, message)
}

pub(crate) use globals::{format_stack_overflow, raise_stack_overflow};

/// Checks the native-stack budget for an operation implemented in JS's native runtime.
#[inline]
pub(crate) fn check_native_stack(rt: &mut Rt) -> PyResult<()> {
    if rt.native_stack_overflow().is_some() {
        return Err(raise_stack_overflow(rt));
    }
    Ok(())
}

/// Raises a JS `SyntaxError`.
pub(crate) fn syntax_error(rt: &mut Rt, message: impl core::fmt::Display) -> objects::Raised {
    throw(rt, &JS_SYNTAX_ERROR_TYPE, Exc::SyntaxError, message)
}

/// Fills a rooted namespace dict with native functions created from `defs` (receiver `None`).
///
/// # Errors
/// Propagates allocation failures.
pub fn add_natives(rt: &mut Rt, target: Gc<Dict>, defs: &'static [MethodDef]) -> PyResult<()> {
    for def in defs {
        let key = name(rt, def.name)?;
        let function = descr::new_native_function(rt, def, Value::NONE)?;
        dict::setitem(rt, target, key, function)?;
    }
    Ok(())
}

/// Sets `target[key] = value` for a static key.
pub(crate) fn put(rt: &mut Rt, target: Gc<Dict>, key: &'static str, value: Value) -> PyResult<()> {
    let key = name(rt, key)?;
    dict::setitem(rt, target, key, value)
}

/// The namespace dict of a static type, for adding class attributes at install time.
pub(crate) fn type_namespace(ty: Gc<Type>) -> Gc<Dict> {
    Gc::<Dict>::exact(ty.dict.get()).expect("a static type has an exact namespace dict")
}

/// The own enumerable string keys of `obj`, as a fresh list.
pub(crate) fn own_keys(rt: &mut Rt, obj: Value) -> PyResult<Gc<List>> {
    string_keys(rt, obj, true)
}

/// Own string keys in standard JS order, optionally excluding non-enumerables.
fn string_keys(rt: &mut Rt, obj: Value, enumerable_only: bool) -> PyResult<Gc<List>> {
    if let Some(result) = properties::small_key_list(rt, obj)? {
        return Ok(result);
    }
    if proxy::is_proxy(rt, obj) {
        return proxy::string_keys(rt, obj, enumerable_only);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, obj);
        let out = list::with_capacity(rt, 0)?;
        roots.set(1, out.value(rt));
        if typed_array::append_own_keys(rt, obj, out, enumerable_only)? {
            return Ok(out);
        }
        let class_keys = match function_props::js_function(obj) {
            Some(function) => Some(function_props::own_keys(rt, function)?),
            None => class_prototype::own_keys(rt, obj)?,
        };
        if let Some(keys) = class_keys {
            roots.set(1, keys.value(rt));
            let out = list::with_capacity(rt, list::len(keys))?;
            for index in 0..list::len(keys) {
                let key = list::item_at(keys, index).expect("own key");
                if key.is_str()
                    && (!enumerable_only
                        || properties::reflect_own(rt, obj, key)?.is_some_and(properties::Property::enumerable))
                {
                    list::append(rt, out, key)?;
                }
            }
            return Ok(out);
        }
        if let Some(storage) = Gc::<Dict>::downcast(obj) {
            let filter = enumerable_only && dict::metadata(storage).is_some();
            object_literal::visit_dict_keys(rt, storage, false, |rt, original, key| {
                if !filter || properties::own_attributes(rt, storage, original)?.is_some_and(properties::Property::enumerable) {
                    list::append(rt, out, key)?;
                }
                Ok(())
            })?;
            lazy_globals::append_names(rt, obj, out, enumerable_only)?;
        } else if let Some(items) = js_array(rt, obj) {
            array_props::append_own_keys(rt, items, out, enumerable_only)?;
        } else if let Some(items) = arguments::items(rt, obj) {
            if native_expando::storage(rt, obj).is_some() {
                native_props::append_own_keys(rt, obj, out, enumerable_only)?;
            } else {
                for index in 0..list::len(items) {
                    let key = ops_helpers::integer_to_string(rt, index as i64)?;
                    list::append(rt, out, key)?;
                }
                if !enumerable_only {
                    for key in ["length", "callee"] {
                        let key = name(rt, key)?;
                        list::append(rt, out, key)?;
                    }
                }
            }
        } else if let Some(text) = Gc::<Str>::exact(obj) {
            for index in 0..string::utf16_len(text) {
                let key = ops_helpers::integer_to_string(rt, index as i64)?;
                list::append(rt, out, key)?;
            }
            if !enumerable_only {
                let key = name(rt, "length")?;
                list::append(rt, out, key)?;
            }
        } else if native_props::applies(rt, obj) {
            native_props::append_own_keys(rt, obj, out, enumerable_only)?;
        } else if obj.is_obj() && class_prototype::has_view(rt.type_of(obj)) {
            // An instance of a JS class (one extending `Map`, `Date`, `String` … included):
            // its instance dict, read without Python's `__dict__` (a builtin base has none),
            // its inline values moved there first.
            let storage = objects::attrs::state_dict(rt, obj)?;
            native_props::append_storage_keys(rt, obj, storage, out, enumerable_only)?;
        } else if is_js_object(obj) {
            let dunder = name(rt, "__dict__")?;
            if let Some(namespace) = attribute::getattr_opt(rt, obj, dunder)?
                && let Some(storage) = Gc::<Dict>::downcast(namespace)
            {
                let filter = enumerable_only && dict::metadata(storage).is_some();
                let mut cursor = 0;
                while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
                    // An error's stack slot stands for its own non-enumerable `originalLine`,
                    // …, `stack`, at the slot's place.
                    if globals::is_stack_slot(rt, key) {
                        if !enumerable_only
                            && let Some(keys) = globals::virtual_stack_keys(rt, storage)?
                            && globals::is_stack_slot_primary(rt, key)
                        {
                            for shown in keys {
                                list::append(rt, out, shown)?;
                            }
                        }
                        continue;
                    }
                    if key.is_str()
                        && (!filter || properties::own(rt, storage, key)?.is_some_and(properties::Property::enumerable))
                    {
                        list::append(rt, out, key)?;
                    }
                }
            }
        }
        Ok(out)
    })
}

// ---------------------------------------------------------------------------------------
// Core types.
// ---------------------------------------------------------------------------------------

/// Creates the exception wrapper for thrown JavaScript values.
fn install_core_types(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Dict);
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsProtoDict",
            module: "js",
            doc: Some("JavaScript constructor receiver with a custom prototype."),
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&JS_PROTO_DICT_TYPE, ty);
    let base = vm.rt.ty(BuiltinType::Exception);
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsThrownValue",
            module: "js",
            doc: Some("A JavaScript value thrown with `throw` that is not an exception."),
            layout,
            flags: TypeFlags::NONE,
            methods: THROWN_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&JS_THROWN_VALUE_TYPE, ty);
    Ok(())
}

static THROWN_METHODS: &[MethodDef] = &[
    MethodDef::method("__str__", NativeFn::NoArgs(thrown_str)),
    MethodDef::getter("value", thrown_value),
];

fn thrown_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match instance::field(rt, this, THROWN_FIELD) {
        v if v.is_unbound() => Ok(Value::UNDEFINED),
        v => Ok(v),
    }
}

fn thrown_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = thrown_value(rt, this)?;
    js_to_string(rt, value)
}

// ---------------------------------------------------------------------------------------
// Intrinsics.
// ---------------------------------------------------------------------------------------

static JS_READONLY: MethodDef = MethodDef::method("_js_readonly", NativeFn::NoArgs(js_readonly));
static JS_REFERENCE_CALL: MethodDef = MethodDef::method(
    "js_reference_call",
    NativeFn::Positional { min: 2, max: NativeFn::VARARGS, f: js_reference_call },
);

fn js_reference_call(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = args[0];
    if !is_callable(rt, target) {
        return Err(call_errors::not_a_function(vm_of(rt), target));
    }
    call_this(rt, target, args[1], &args[2..])
}

static JS_REFERENCE_APPLY: MethodDef = MethodDef::method(
    "js_reference_apply",
    NativeFn::Positional { min: 3, max: 3, f: js_reference_apply },
);

fn js_reference_apply(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [target, receiver, list] = *args else { unreachable!("native arity") };
    if !is_callable(rt, target) {
        return Err(call_errors::not_a_function(vm_of(rt), target));
    }
    let list = Gc::<List>::exact(list).ok_or_else(|| type_error(rt, "expected expanded argument list"))?;
    protos::with_list_arguments(rt, list, |rt, args| call_this(rt, target, receiver, args))
}

static JS_NEW: MethodDef = MethodDef::method(
    "_js_new",
    NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: js_new },
).with_trace(trace_js_new).with_probe(probe_js_new);

/// Whether `new ctor(...args)` runs no guest code: the `Proxy` constructor, or the builtin
/// `Map`/`Set` over items its initializer reads natively ([`collections::quiet_class`]).
fn probe_js_new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    args.split_first().is_some_and(|(&ctor, rest)| {
        names.is_none() && (proxy::is_proxy_constructor(rt, ctor) || collections::quiet_class(rt, ctor, rest).is_some())
    })
}

fn trace_js_new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let (&ctor, rest) = args.split_first()?;
    if !names.is_none() {
        return None;
    }
    if let Some((class, map)) = collections::quiet_class(rt, ctor, rest) {
        return Some(collections::construct_quiet(rt, class, map, rest));
    }
    proxy::is_proxy_constructor(rt, ctor).then(|| proxy::create(rt, arg(rest, 0), arg(rest, 1)))
}
static JS_CONSTRUCTOR_RESULT: MethodDef = MethodDef::method(
    "_js_constructor_result",
    NativeFn::Positional { min: 1, max: 3, f: js_constructor_result },
)
.as_intrinsic(objects::Intrinsic::JsConstructorResult);
static JS_DELETE_PROP: MethodDef = MethodDef::method(
    "_js_delete_prop",
    NativeFn::Positional { min: 2, max: 2, f: js_delete_prop },
);
static JS_ENUM_KEYS: MethodDef = MethodDef::method("_js_enum_keys", NativeFn::OneArg(js_enum_keys));
static JS_UNWRAP_EXC: MethodDef = MethodDef::method("_js_unwrap_exc", NativeFn::OneArg(js_unwrap_exc))
    .as_intrinsic(objects::Intrinsic::JsUnwrapExc);
static JS_OBJECT_REST: MethodDef = MethodDef::method(
    "_js_object_rest",
    NativeFn::Positional { min: 2, max: 2, f: js_object_rest },
).with_trace(object_literal::trace_rest);
static JS_IMPORT: MethodDef = MethodDef::method(
    "_js_import",
    NativeFn::Positional { min: 1, max: 4, f: js_import },
);
static JS_SET_GLOBAL: MethodDef = MethodDef::method(
    "_js_set_global",
    NativeFn::Positional { min: 3, max: 3, f: js_set_global },
);

/// Installs the default `prototype` of an ordinary JS function after an attribute miss.
/// Its own namespace holds the value so reads, assignments and `new` share one property.
pub(super) fn materialize_function_prototype(rt: &mut Rt, ctor: Value) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, ctor);
        let proto = dict::new(rt)?;
        roots.set(1, proto);
        let storage = Gc::<Dict>::exact(proto).expect("fresh dict");
        let constructor = name(rt, "constructor")?;
        properties::install_data(rt, storage, constructor, roots[0], properties::Attributes {
            writable: true,
            enumerable: false,
            configurable: true,
        })?;
        let key = rt.name(Name::Prototype);
        attribute::setattr(rt, ctor, key, proto)?;
        Ok(proto)
    })
}

/// Whether `value` is an ECMAScript object rather than a primitive.
#[inline]
pub fn is_js_object(value: Value) -> bool {
    value.is_heap()
        && !value.is_str()
        && !value.is_bigint()
        && bigint::integer(value).is_none()
        && !symbols::is_symbol_value(value)
}

/// Binds a non-strict function's receiver; `global` is the callee realm's global object.
///
/// # Errors
/// A primitive wrapper allocation may fail.
#[inline]
pub fn bind_sloppy_this(rt: &mut Rt, receiver: Value, global: Value) -> PyResult<Value> {
    if receiver.is_none() || receiver.is_undefined() {
        Ok(global)
    } else {
        globals::to_object(rt, receiver)
    }
}

fn js_readonly(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Err(type_error(rt, "Assignment to constant variable."))
}

/// `Intrinsic::JsSetGlobal(name, value, strict)`: the assignment to a name no scope declares
/// (ECMAScript `PutValue` on an unresolvable reference).
///
/// The property is written on the realm's global object — the running frame's builtins, the
/// JS globals dict or a `node:vm` context object — through the ordinary property protocol, so
/// setters run. Sloppy code creates a missing property and ignores a refused store (a
/// read-only or getter-only property, a proxy trap's `false`); strict code throws the
/// `ReferenceError` an assignment to an undeclared name raises when the global object has no
/// such property, and the `TypeError` a refused store raises.
///
/// A `node:vm` Script (or a script run in this realm by `runInThisContext`) runs with its
/// environment proxy as its globals; the proxy owns the realm's global declarative record —
/// the top-level `let`/`const`/`class` of every script of that realm or context — so the
/// store goes through it, exactly as `STORE_GLOBAL` does: a `let` updates the binding, a
/// `const` or `class` raises `TypeError`, and a name the record does not hold reaches the
/// context object.
fn js_set_global(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (name, value, strict) = (args[0], args[1], js_truthy(args[2]));
    // SAFETY: natives run with the caller's frame published, or above the bottom sentinel
    // whose function word is zero.
    let caller = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    let (environment, object) = match Gc::<Function>::exact(caller) {
        Some(caller) => (caller.globals(), caller.builtins()),
        None => {
            let globals = state_rt(rt, &JS_BUILTINS_KEY);
            (globals, globals)
        }
    };
    let key = properties::key(rt, name)?;
    if proxy::is_proxy(rt, environment) {
        if proxy::set(rt, environment, key, value, environment)? || !strict {
            return Ok(Value::UNDEFINED);
        }
        let shown = Gc::<Str>::downcast(key).map_or_else(String::new, rust_text);
        return Err(type_error(
            rt,
            format_args!("'set' on proxy: trap returned falsish for property '{shown}'"),
        ));
    }
    if strict {
        if !ops_helpers::has_property(rt, object, key)? {
            let shown = Gc::<Str>::downcast(key).map_or_else(String::new, rust_text);
            return Err(throw(
                rt,
                &JS_REFERENCE_ERROR_TYPE,
                Exc::NameError,
                format_args!("{shown} is not defined"),
            ));
        }
        ops_helpers::set_prop(rt, object, key, value)?;
        return Ok(Value::UNDEFINED);
    }
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        let _ = properties::assign(rt, storage, key, value)?;
        return Ok(Value::UNDEFINED);
    }
    ops_helpers::set_prop(rt, object, key, value)?;
    Ok(Value::UNDEFINED)
}

/// A linked, fixed positional JS constructor that can run in the caller's driver.
#[derive(Clone, Copy)]
pub enum JsNewPlan {
    /// An ordinary JS class using the default `object.__new__`.
    Class(Gc<Type>, Gc<Function>),
    /// An exact JS function (its prototype is read at each construction).
    Function(Gc<Function>),
}

impl JsNewPlan {
    /// The body and whether its first parameter is the allocated receiver.
    pub fn body(self) -> (Gc<Function>, bool) {
        match self {
            Self::Class(_, init) => (init, true),
            Self::Function(func) => {
                let code = func.code();
                (
                    func,
                    code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD),
                )
            }
        }
    }

    /// Positional arity after inserting `this`, dropping excess args and filling `undefined`.
    pub(crate) fn arity(self) -> Option<usize> {
        let (func, receiver) = self.body();
        let code = func.code();
        let class = matches!(self, Self::Class(..));
        let arity = code.argcount();
        (func.version() != 0
            && !func.entry().is_null()
            && code.has_flags(CodeFlags::JS)
            && (if class {
                !code.has_flags(CodeFlags::JS_THIS)
            } else {
                code.has_flags(CodeFlags::JS_CONSTRUCTABLE)
            })
            && !code.is_resumable()
            && code.param_base() == 0
            && arity >= usize::from(receiver)
            && code.kwonly() == 0
            // A class constructor's rest parameter or `arguments` object goes through the
            // binder in `call::js_new_from_frame`.
            && (class || !code.has_flags(CodeFlags::VARARGS))
            && !code.has_flags(CodeFlags::VARKEYWORDS)
            && (class || !code.has_flags(CodeFlags::JS_ARGUMENTS))
            // A function that reads `new.target` is entered through `js_new`, which offers it
            // (`new_target`); a class constructor finds it from its receiver.
            && (class || !code.has_flags(CodeFlags::JS_NEW_TARGET)))
        .then_some(arity)
    }
}

/// The default allocation and raw JS `__init__` of a class, without invoking descriptors.
///
/// Exact `type` rules out custom metaclass attribute/call behavior. The raw `__new__`
/// also has to be the builtin itself, not a descriptor that happens to wrap it.
fn js_class_new_plan(rt: &Rt, class: Gc<Type>) -> Option<JsNewPlan> {
    if !default_allocation(rt, class) {
        return None;
    }
    let init = if class.layout().kind == Some(abi::ObjKind::Exception) {
        // A class extending `Error`: `class_call_plan` refuses its exception allocator, which
        // `default_allocation` accepted; the rest of a `PythonInit` plan's conditions hold.
        if class.version.get() == 0
            || class.ty().version.get() == 0
            || !typeops::uses_default_type_call(rt, class)
            || class.has_flags(TypeFlags::ABSTRACT)
            || typeops::instantiation_disallowed(rt, class)
        {
            return None;
        }
        class.slot(Slot::Init)?
    } else {
        let typeops::ClassCallPlan::PythonInit { init, .. } = typeops::class_call_plan(rt, class) else {
            return None;
        };
        init
    };
    let init = Gc::<Function>::exact(init)?;
    init.code().has_flags(CodeFlags::JS).then_some(JsNewPlan::Class(class, init))
}

/// Whether `new class(...)` allocates with the builtin `object.__new__` (or, for a class
/// extending `Error`, an ordinary exception `__new__` that only allocates) under the exact
/// `type` metaclass, so only the class's initializer remains to run
/// (`typeops::allocate_instance` allocates either).
fn default_allocation(rt: &Rt, class: Gc<Type>) -> bool {
    class.ty() == rt.ty(BuiltinType::Type)
        && match class.layout().kind {
            Some(abi::ObjKind::Instance) => {
                mro::lookup_name_cached(rt, class, Name::New) == rt.ty(BuiltinType::Object).slot(Slot::New)
            }
            Some(abi::ObjKind::Exception) => objects::exceptions::new_allocates(rt, class),
            _ => false,
        }
        && !mro::lookup_name_cached(rt, class.ty(), Name::New)
            .is_some_and(|new| objects::slots::is_data_descriptor(rt, new))
}

/// The native initializer of a class whose `new` allocates by default and then runs a native
/// taking `this` first (an open class's constructor, ADR 0200), as [`js_initializer`]
/// resolves it. No Python runs during this probe.
pub fn js_native_new_plan(rt: &Rt, class: Gc<Type>) -> Option<Value> {
    if !default_allocation(rt, class) {
        return None;
    }
    let init = js_initializer(class)?;
    Gc::<Function>::exact(init).is_none().then_some(init)
}

/// The construction `new ctor(...args)` reduces to when `ctor` is the builtin class `class`
/// that [`js_new`] constructs natively, for a call site to run directly once the class's
/// identity and versions are guarded: an exact builtin typed array constructor (or Node's
/// `Buffer`), which only the typed array hook constructs; or a class that no other hook
/// claims, without a JavaScript class body or initializer, whose class call is the default
/// one with a native `__new__` (`typeops::direct_construct`), which `js_new` calls as Python
/// calls the class (`new Map()`, `new Set(items)`, `new RegExp(source)`). `None` for every
/// other constructor. Runs no Python, allocates nothing.
pub fn js_builtin_new_plan(rt: &Rt, ctor: Value) -> Option<typeops::DirectConstruct> {
    let class = Gc::<Type>::downcast(ctor)?;
    // The hooks `js_new` tries before the class paths, in its order.
    if proxy::constructs(rt, ctor)
        || symbols::is_constructor(rt, ctor)
        || bigint::is_constructor(rt, ctor)
        || resource::constructs(rt, class)
        || date::constructs(rt, class)
        || web::constructs(rt, class)
    {
        return None;
    }
    if buffers::native_constructor_kind(rt, class).is_some() {
        return Some(construct_typed_array);
    }
    if globals::constructs(rt, class)
        || weak_refs::constructs(rt, class)
        || class.has_flags(TypeFlags::BASE_EXC_SUBCLASS)
        || js_class_new_plan(rt, class).is_some()
        || js_native_new_plan(rt, class).is_some()
        || !typeops::uses_default_type_call(rt, class)
        || typeops::instantiation_disallowed(rt, class)
        || class_prototype::is_js_class(class)
        || js_initializer(class).is_some()
    {
        return None;
    }
    typeops::direct_construct(rt, class)
}

/// `new class(...args)` of a builtin typed array constructor ([`js_builtin_new_plan`]); a
/// class the typed array hook no longer claims takes [`js_new`] whole.
fn construct_typed_array(rt: &mut Rt, class: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    if let Some(value) = buffers::construct_builtin(rt, class, args)? {
        return Ok(value);
    }
    let window: Vec<Value> = core::iter::once(Value::heap(abi::Kind::Obj, class.as_ptr())).chain(args.iter().copied()).collect();
    js_new(rt, Value::NONE, &window)
}

/// `new class(...args)` of a [`js_native_new_plan`] class: the default allocation, then the
/// native `init` with the new object as `this`; an object it returns replaces the new one.
///
/// # Errors
/// What the allocation or the initializer raises.
pub(crate) fn js_new_native(rt: &mut Rt, class: Gc<Type>, init: Value, args: &[Value]) -> PyResult<Value> {
    crate::scratch::rooted(vm_of(rt), 2, |vm, roots| {
        let rt = &mut vm.rt;
        roots.set(0, init);
        let obj = typeops::allocate_instance(rt, class, args, Value::NONE)?;
        roots.set(1, obj);
        let result = call::call_with_self(rt, init, obj, args, Value::NONE)?;
        Ok(js_new_result(obj, result))
    })
}

/// A constructor eligible to enter a frame directly, with its bound positional arity.
/// No Python runs during this probe.
pub fn js_new_plan(rt: &Rt, ctor: Value) -> Option<(JsNewPlan, usize)> {
    let plan = if let Some(class) = Gc::<Type>::downcast(ctor) {
        js_class_new_plan(rt, class)?
    } else {
        JsNewPlan::Function(Gc::<Function>::exact(ctor)?)
    };
    Some((plan, plan.arity()?))
}

/// The receiver prototype of an exact function with an existing `prototype` attribute.
///
/// A decline must not create a prototype or invoke a descriptor: both belong to the
/// generic constructor and would otherwise be repeated on a trace exit.
pub fn js_new_function_proto(rt: &Rt, ctor: Value) -> Option<Value> {
    Gc::<Function>::exact(ctor)?;
    let ty = rt.type_of(ctor);
    let name = rt.name(Name::Prototype);
    let key = Gc::<Str>::exact(name)?;
    if ty.slot(Slot::GetAttribute) != rt.ty(BuiltinType::Object).slot(Slot::GetAttribute)
        || mro::lookup_cached(rt, ty, key)
            .is_some_and(|entry| objects::slots::is_data_descriptor(rt, entry))
    {
        return None;
    }
    let mapping = objects::attrs::existing_dict(rt, ctor)?;
    let value = dict::lookup_fast(rt, mapping, name)??;
    Some(if is_js_object(value) {
        value
    } else {
        state_rt(rt, &JS_OBJECT_PROTO_KEY)
    })
}

/// Chooses a JS constructor's return value without coercion or callbacks.
#[inline]
pub fn js_new_result(instance: Value, result: Value) -> Value {
    if is_js_object(result) { result } else { instance }
}

/// [`js_constructor_result`] of `args` when it cannot throw: the chosen result, else `None`.
/// The interpreter's `new` and `super(...)` epilogues answer with it without the call.
#[inline]
pub fn constructor_result_quick(args: &[Value]) -> Option<Value> {
    match *args {
        [receiver, result] | [receiver, result, Value::FALSE] => Some(js_new_result(receiver, result)),
        [result] if is_js_object(result) => Some(result),
        _ => None,
    }
}

/// Selects an object result over the given receiver, or checks an explicit derived return
/// (which must be an object when it is not `undefined`).
fn js_constructor_result(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    match *args {
        [receiver, result] | [receiver, result, Value::FALSE] => Ok(js_new_result(receiver, result)),
        [_, _, _] => Err(throw(
            rt,
            &JS_REFERENCE_ERROR_TYPE,
            Exc::NameError,
            "Super constructor may only be called once",
        )),
        [result] if is_js_object(result) => Ok(result),
        [_] => Err(type_error(rt, "Derived constructors may only return object or undefined")),
        _ => unreachable!("native arity"),
    }
}

/// The initializer `new` runs on its receiver, from the resolved class's slot table (no
/// descriptor can run): an exact JS function, or a native taking `this` first (the
/// `__init__` of an open class, ADR 0200).
fn js_initializer(class: Gc<Type>) -> Option<Value> {
    let init = class.slot(Slot::Init)?;
    match Gc::<Function>::exact(init) {
        Some(function) => function.code().has_flags(CodeFlags::JS).then_some(init),
        None => native_takes_this(init).then_some(init),
    }
}

/// `super(...args)` of a class extending the function `ctor`, with the instance `this`
/// already allocated: a JS function runs with `this` bound (an object result replaces
/// `this`) and the class of `this` as its `new.target`; any other constructor (a native,
/// the `Function` constructor, a bound function or proxy) constructs normally and its
/// result replaces `this`.
pub(crate) fn construct_with_receiver(rt: &mut Rt, ctor: Value, this: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(function) = Gc::<Function>::exact(ctor)
        && function.code().has_flags(CodeFlags::JS)
    {
        let target = new_target::of_receiver(rt, this);
        return new_target::constructing(rt, ctor, target, |rt| call_this(rt, ctor, this, args));
    }
    construct(rt, ctor, args)
}

/// `new ctor(...args)` from native code.
pub(crate) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push(ctor);
    all.extend_from_slice(args);
    js_new(rt, Value::NONE, &all)
}

fn js_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let ctor = args[0];
    let rest = &args[1..];
    // The builtin `Map`/`Set` over items read natively, as a trace constructs it.
    if let Some((class, map)) = collections::quiet_class(rt, ctor, rest) {
        return collections::construct_quiet(rt, class, map, rest);
    }
    if let Some(value) = proxy::new_hook(rt, ctor, rest)? {
        return Ok(value);
    }
    if symbols::is_constructor(rt, ctor) || bigint::is_constructor(rt, ctor) {
        return Err(call_errors::not_a_constructor(vm_of(rt)));
    }
    if let Some(value) = resource::construct(rt, ctor, rest)? {
        return Ok(value);
    }
    if let Some(value) = date::construct(rt, ctor, rest)? {
        return Ok(value);
    }
    if let Some(value) = web::construct(rt, ctor, rest)? {
        return Ok(value);
    }
    if let Some(value) = typed_array::construct(rt, ctor, rest)? {
        return Ok(value);
    }
    if let Some(value) = globals::construct(rt, ctor, rest)? {
        return Ok(value);
    }
    if let Some(value) = weak_refs::construct(rt, ctor, rest)? {
        return Ok(value);
    }
    if let Some(ty) = Gc::<Type>::downcast(ctor) {
        if let Some(error) = globals::new_plain_error(rt, ty, rest)? {
            return Ok(error);
        }
        if let Some(JsNewPlan::Class(_, init)) = js_class_new_plan(rt, ty) {
            return crate::scratch::rooted(vm_of(rt), 2, |vm, roots| {
                let rt = &mut vm.rt;
                let init = init.value(rt);
                roots.set(0, init);
                let obj = typeops::allocate_instance(rt, ty, rest, Value::NONE)?;
                roots.set(1, obj);
                let result = call::call_with_self(rt, init, obj, rest, Value::NONE)?;
                Ok(js_new_result(obj, result))
            });
        }
        if let Some(init) = js_native_new_plan(rt, ty) {
            return js_new_native(rt, ty, init, rest);
        }
        if !typeops::uses_default_type_call(rt, ty) || typeops::instantiation_disallowed(rt, ty) {
            return call::call(rt, ctor, rest, Value::NONE);
        }
        if !class_prototype::is_js_class(ty) && js_initializer(ty).is_none() {
            return call::call(rt, ctor, rest, Value::NONE);
        }
        // A custom __new__ or metaclass descriptor may return a different type,
        // replace __init__, or collect. Resolve the live initializer after its call.
        return crate::scratch::rooted(vm_of(rt), 2, |vm, roots| {
            let rt = &mut vm.rt;
            let new_name = rt.name(Name::New);
            let new = attribute::getattr(rt, ctor, new_name)?;
            roots.set(0, new);
            let obj = call::call_with_self(rt, new, ctor, rest, Value::NONE)?;
            roots.set(1, obj);
            let actual = rt.type_of(obj);
            if !mro::is_subtype(actual, ty) {
                return Ok(obj);
            }
            let Some(init) = js_initializer(actual) else {
                return typeops::initialize(rt, ty, new, obj, rest, Value::NONE);
            };
            let result = call::call_with_self(rt, init, obj, rest, Value::NONE)?;
            Ok(js_new_result(obj, result))
        });
    }
    if let Some(function) = Gc::<Function>::exact(ctor) {
        if let Some(value) = napi_api::construct_hook(rt, ctor, rest)? {
            return Ok(value);
        }
        let code = function.code();
        let js = code.has_flags(CodeFlags::JS);
        if js && !code.has_flags(CodeFlags::JS_CONSTRUCTABLE) {
            if let Some(text) = Gc::<Str>::exact(function.field(FunctionField::Name))
                && string::len(text) != 0
            {
                return Err(type_error(rt, format_args!("{} is not a constructor", *text)));
            }
            return Err(type_error(rt, "Function is not a constructor"));
        }
        let key = rt.name(Name::Prototype);
        return crate::scratch::rooted(vm_of(rt), 2, |vm, roots| {
            let rt = &mut vm.rt;
            let proto = match attribute::getattr_opt(rt, ctor, key)? {
                Some(proto) if is_js_object(proto) => proto,
                Some(_) if js => state_rt(rt, &JS_OBJECT_PROTO_KEY),
                None if js => materialize_function_prototype(rt, ctor)?,
                _ => {
                    let proto = dict::new(rt)?;
                    roots.set(0, proto);
                    attribute::setattr(rt, ctor, key, proto)?;
                    proto
                }
            };
            roots.set(0, proto);
            let obj = new_proto_dict_rt(rt, proto)?;
            roots.set(1, obj);
            let result = new_target::constructing(rt, ctor, ctor, |rt| call_this(rt, ctor, obj, rest))?;
            Ok(js_new_result(obj, result))
        });
    }
    if is_callable(rt, ctor) {
        return call::call(rt, ctor, rest, Value::NONE);
    }
    let shown = js_to_string(rt, ctor).ok().and_then(Gc::<Str>::exact).map_or_else(String::new, rust_text);
    Err(type_error(rt, format_args!("{shown} is not a constructor")))
}

/// `delete obj[key]`.
fn js_delete_prop(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (obj, key) = (args[0], args[1]);
    // A string key of a plain object: no exotic receiver below applies to an exact dict.
    if key.is_str() && let Some(storage) = Gc::<Dict>::exact(obj) {
        let outcome = lazy_globals::delete(rt, obj, key);
        properties::strict(rt, outcome)?;
        properties::delete(rt, storage, key)?;
        return Ok(Value::TRUE);
    }
    if let Some(deleted) = typed_array::delete_property(rt, obj, key)? {
        return Ok(Value::from_bool(deleted));
    }
    if obj.is_none() || obj.is_undefined() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    let key = properties::key(rt, key)?;
    if proxy::is_proxy(rt, obj) {
        if !proxy::delete(rt, obj, key)? {
            return Err(type_error(rt, "'deleteProperty' on proxy: trap returned falsish"));
        }
        return Ok(Value::TRUE);
    }
    if let Some(outcome) = class_prototype::delete_property(rt, obj, key)? {
        properties::strict(rt, outcome)?;
        return Ok(Value::TRUE);
    }
    if let Some(function) = function_props::js_function(obj) {
        let outcome = function_props::delete(rt, function, key)?;
        properties::strict(rt, outcome)?;
        return Ok(Value::TRUE);
    }
    if control::is_iterator_key(rt, key) && control::set_iterator_property(rt, obj, None)? {
        return Ok(Value::TRUE);
    }
    if let Some(outcome) = native_props::remove(rt, obj, key)? {
        properties::strict(rt, outcome)?;
        return Ok(Value::TRUE);
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let outcome = lazy_globals::delete(rt, obj, key);
        properties::strict(rt, outcome)?;
        properties::delete(rt, storage, key)?;
        return Ok(Value::TRUE);
    }
    if let Some(items) = js_array(rt, obj) {
        return Ok(Value::from_bool(array_props::delete(rt, items, key)?));
    }
    if symbols::is_symbol(rt, key) {
        symbols::delete(rt, obj, key)?;
        return Ok(Value::TRUE);
    }
    if obj.is_obj() {
        let key = js_to_string(rt, key)?;
        if globals::is_stack_key(key) {
            // An error's stack properties become ordinary own properties first.
            globals::materialize_stack(rt, obj)?;
            if let Some(storage) = objects::attrs::existing_dict(rt, obj)
                && dict::lookup(rt, storage, key)?.is_some()
            {
                dict::delitem(rt, storage, key)?;
                properties::forget(rt, storage, key)?;
                return Ok(Value::TRUE);
            }
        }
        if attribute::getattr_opt(rt, obj, key)?.is_some() {
            attribute::delattr(rt, obj, key)?;
        }
    }
    Ok(Value::TRUE)
}

/// `for (k in obj)`: own then inherited enumerable string keys, without duplicates.
fn js_enum_keys(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    let out = own_keys(rt, obj)?;
    if Gc::<Dict>::downcast(obj).is_none() && class_prototype::has_view(rt.type_of(obj)) {
        return abi::rooted(rt, 3, |rt, roots| {
            roots.set(0, obj);
            roots.set(1, out.value(rt));
            let seen = dict::new(rt)?;
            roots.set(2, seen);
            let seen = Gc::<Dict>::exact(seen).expect("fresh dict");
            let all = string_keys(rt, obj, false)?;
            for index in 0..list::len(all) {
                let key = list::item_at(all, index).unwrap_or(Value::UNDEFINED);
                dict::setitem(rt, seen, key, Value::TRUE)?;
            }
            class_prototype::append_inherited_keys(rt, obj, seen, out)?;
            Ok(out.value(rt))
        });
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let mut proto = properties::prototype_or_default(rt, storage);
        let seen = dict::new(rt)?;
        let seen = Gc::<Dict>::exact(seen).expect("fresh dict");
        let all = string_keys(rt, obj, false)?;
        for index in 0..list::len(all) {
            let key = list::item_at(all, index).unwrap_or(Value::UNDEFINED);
            dict::setitem(rt, seen, key, Value::TRUE)?;
        }
        let object = state_rt(rt, &JS_OBJECT_PROTO_KEY);
        let mut depth = 0;
        while is_js_object(proto) && proto != object && depth < 10_000 {
            let keys = string_keys(rt, proto, false)?;
            for index in 0..list::len(keys) {
                let key = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
                if dict::lookup(rt, seen, key)?.is_none() {
                    dict::setitem(rt, seen, key, Value::TRUE)?;
                    if properties::reflect_own(rt, proto, key)?.is_some_and(properties::Property::enumerable) {
                        list::append(rt, out, key)?;
                    }
                }
            }
            let Some(storage) = Gc::<Dict>::downcast(proto) else {
                break;
            };
            proto = properties::prototype_or_default(rt, storage);
            depth += 1;
        }
    }
    Ok(out.value(rt))
}

/// Wraps a thrown JS value in `JsThrownValue` unless it is already a `BaseException`.
pub(crate) fn wrap_thrown_value(rt: &mut Rt, val: Value) -> PyResult<Value> {
    if rt.has_type_flags(val, TypeFlags::BASE_EXC_SUBCLASS) {
        return Ok(val);
    }
    let ty = registered(rt, &JS_THROWN_VALUE_TYPE)?;
    let class = ty.value(rt);
    // Throwing a value must not invoke its user-defined string coercions. The wrapper's
    // __str__ reports the value on demand, if the exception escapes to a diagnostic.
    let exc = call::call(rt, class, &[], Value::NONE)?;
    instance::set_field(rt, exc, THROWN_FIELD, val);
    Ok(exc)
}

/// [`js_unwrap_exc`] of an exception whose type it has seen caught as it is, else `None`.
///
/// Such a type is neither a wrapped thrown value nor one JS code must let through, so the
/// answer is `exc` itself. The interpreter's `catch` entry answers with it without the
/// native call.
#[inline]
pub fn unwrap_quick(rt: &Rt, exc: Value) -> Option<Value> {
    // The exception's type alone decides both tests, and a version names one type as it is.
    let version = if exc.is_heap() { rt.type_of(exc).version.get() } else { 0 };
    // SAFETY: every runtime handed to the JS helpers is the `rt` of a live `VmThread`.
    let seen = &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_caught_types;
    (version != 0 && seen.iter().any(|seen| seen.get() == version)).then_some(exc)
}

/// `catch (e)`: the raw thrown value of a `JsThrownValue`, else the exception itself.
fn js_unwrap_exc(rt: &mut Rt, _: Value, exc: Value) -> PyResult<Value> {
    if let Some(exc) = unwrap_quick(rt, exc) {
        return Ok(exc);
    }
    let version = if exc.is_heap() { rt.type_of(exc).version.get() } else { 0 };
    if asyncfn::is_uncatchable(rt, exc) {
        return Err(vm_of(rt).raise_propagating(exc));
    }
    if is_js_instance(rt, exc, &JS_THROWN_VALUE_TYPE) {
        return thrown_value(rt, exc);
    }
    if version != 0 {
        let seen = &vm_of(rt).interpreter().js_caught_types;
        seen[version as usize % seen.len()].set(version);
    }
    Ok(exc)
}

/// `{ a, ...rest } = obj`: the own keys of `obj` not named in `excluded`, as a fresh dict.
fn js_object_rest(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = object_literal::trace_rest(rt, Value::NONE, args, Value::NONE) {
        return result;
    }
    let (source, excluded) = (args[0], args[1]);
    if source.is_none() || source.is_undefined() {
        return Err(type_error(rt, "Cannot destructure null or undefined"));
    }
    abi::rooted(rt, 1, |rt, roots| {
        let out = dict::new_dynamic_with_type(rt, rt.ty(objects::BuiltinType::Dict))?;
        roots.set(0, out.value(rt));
        let excluded = Gc::<Tuple>::downcast(excluded);
        copy_enumerable(rt, source, |rt, key, property| {
            if let Some(excluded) = excluded {
                for &excluded in tuple::as_slice(&excluded) {
                    let excluded = properties::key(rt, excluded)?;
                    if js_strict_eq(excluded, key) {
                        return Ok(());
                    }
                }
            }
            let value = property.read(rt, source)?;
            properties::define_data(rt, out, key, value)
        })?;
        Ok(out.value(rt))
    })
}

/// Copies the original own enumerable keys in JS order, rechecking presence before each read.
fn copy_enumerable(
    rt: &mut Rt,
    source: Value,
    mut store: impl FnMut(&mut Rt, Value, properties::Property) -> PyResult<()>,
) -> PyResult<()> {
    if source.is_none() || source.is_undefined() {
        return Ok(());
    }
    if proxy::is_proxy(rt, source) {
        return proxy::copy_enumerable(rt, source, store);
    }
    if let Some(storage) = Gc::<Dict>::downcast(source) {
        return object_literal::visit_dict_keys(rt, storage, true, |rt, original, key| {
            if let Some(property) = properties::own(rt, storage, original)?
                && property.enumerable()
            {
                store(rt, key, property)?;
            }
            Ok(())
        });
    }
    abi::rooted(rt, 1, |rt, roots| {
        let keys = proxy::own_keys(rt, source)?;
        roots.set(0, keys.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("snapshot key");
            if let Some(property) = properties::reflect_own(rt, source, key)?
                && property.enumerable()
            {
                store(rt, key, property)?;
            }
        }
        Ok(())
    })
}

/// `({...source})`, respecting the JS object's property metadata and not Python's map protocol.
pub(crate) fn spread_object(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()> {
    if let Some(storage) = exact_js_dict(rt, source) {
        return object_literal::spread_dict(rt, target, source, storage);
    }
    copy_enumerable(rt, source, |rt, key, property| {
        let value = property.read(rt, source)?;
        properties::define_data(rt, target, key, value)
    })
}

/// `JsImport(specifier, from_file, async_importer = false, type = undefined)`: `import … from
/// specifier [with { type }]` in the file `from_file`; the module record's own requests
/// (`internal:module`, `internal:link`, `internal:meta`, [`modules`]) come through here too.
///
/// A synchronous importer gets the module once its evaluation is complete: a fresh module's
/// top-level await is waited for by its loader (`finish_module_evaluation`), a cached one's
/// still pending (left so by an `import()` or an asynchronous importer) here, unless that
/// evaluation is running now (an import cycle, which gets the partial module as before). An
/// asynchronous importer (a module with a top-level await, `true`) gets a promise of the
/// module instead, settled once the module's evaluation is, which it awaits.
fn js_import(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    if arg(args, 2) == Value::TRUE {
        return asyncfn::import_awaitable(vm, [args[0], arg(args, 1), arg(args, 3)]);
    }
    let module = import_specifier(&mut vm.rt, args)?;
    host::finish_cached_import(vm, module)?;
    Ok(module)
}

/// Resolves and loads `specifier` (`args[0]`) imported from the file `args[1]` with the
/// `type` attribute `args[3]` ([`loader::import`]): a JS module's namespace object, or a
/// Python module.
fn import_specifier(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let Some(spec) = Gc::<Str>::exact(args[0]) else {
        return Err(type_error(rt, "module specifier must be a string"));
    };
    // The native call window (explicit roots for dynamic coercions) keeps the immutable
    // request strings alive throughout module evaluation.
    let spec = borrowed_rust_text(&spec);
    if let Some(mocked) = mock_module::intercept(rt, &spec, args)? {
        return Ok(mocked);
    }
    if spec == "internal:loop" {
        return host::loop_module(vm_of(rt));
    }
    if spec == "internal:buffer" {
        return library::buffer_codecs(vm_of(rt));
    }
    if spec == "internal:icu" {
        return intl::module(vm_of(rt));
    }
    if spec == "internal:fs" {
        return fs_native::module(vm_of(rt));
    }
    if let Some(name) = spec.strip_prefix("internal:node/")
        && let Some(module) = node::module(vm_of(rt), name)
    {
        return module;
    }
    if spec == "internal:standalone" {
        return standalone::module(vm_of(rt));
    }
    if spec == "internal:transpiler" {
        return transpiler::module(vm_of(rt));
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if spec == "internal:bun-secrets" {
        return bun_secrets::module(vm_of(rt));
    }
    if spec == "internal:bun-test-native" {
        return bun_test_native::module(vm_of(rt));
    }
    if spec == "internal:brotli" {
        return brotli::module(vm_of(rt));
    }
    if spec == "internal:markdown-native" {
        return markdown::module(vm_of(rt));
    }
    if spec == "internal:openssl" {
        return openssl::module(vm_of(rt));
    }
    if spec == "internal:jsonl" {
        return json::jsonl_module(vm_of(rt));
    }
    if spec == "internal:clone" {
        return structured_clone::clone_module(vm_of(rt));
    }
    if spec == "internal:serialize" {
        return serialize::module(vm_of(rt));
    }
    #[cfg(not(target_os = "emscripten"))]
    if spec == "internal:ffi" {
        return ffi::module(vm_of(rt));
    }
    if spec == "internal:py" {
        return pyglue::module(vm_of(rt));
    }
    if spec == "internal:types" {
        return proxy::types_module(vm_of(rt));
    }
    if spec == "internal:vm" {
        return dynamic_source::script_module(vm_of(rt));
    }
    if spec == "internal:jsc" {
        return jsc::module(vm_of(rt));
    }
    if spec == "internal:commonjs" {
        return commonjs::bind(vm_of(rt), arg(args, 1));
    }
    if spec == "internal:modules" {
        return commonjs::natives(vm_of(rt));
    }
    if spec == "internal:napi-natives" {
        return napi_api::natives(vm_of(rt));
    }
    if spec == "internal:spawn" {
        return spawn_native::spawn_module(vm_of(rt));
    }
    if spec == "internal:net" {
        return net_native::net_module(vm_of(rt));
    }
    if spec == "internal:worker" {
        return worker::module(vm_of(rt));
    }
    if spec == "internal:runtime" {
        return runtime_native::runtime_module(vm_of(rt));
    }
    #[cfg(target_os = "emscripten")]
    if matches!(
        spec.as_ref(),
        "internal:spawn" | "internal:runtime" | "internal:net" | "internal:worker" | "internal:ffi"
    ) {
        return Err(rt.raise(
            Exc::NotImplementedError,
            "native process, networking, worker and FFI services are unavailable in the browser",
        ));
    }
    if spec == "internal:module" {
        return modules::prologue(vm_of(rt), arg(args, 1));
    }
    if spec == "internal:link" {
        return modules::link(vm_of(rt), arg(args, 1), arg(args, 2));
    }
    if spec == "internal:meta" {
        return modules::import_meta(vm_of(rt));
    }
    if spec == "internal:binding" {
        return modules::binding(vm_of(rt), arg(args, 1), arg(args, 2));
    }
    if spec.starts_with("internal:")
        && let Some(init) = vm_of(rt).interpreter().js_internal_modules.get(&*spec).copied()
    {
        return load_registered_internal(vm_of(rt), args[0], init);
    }
    let from = Gc::<Str>::exact(arg(args, 1));
    let from = from.as_ref().map_or_default(borrowed_rust_text);
    let with_type = Gc::<Str>::exact(arg(args, 3));
    let with_type = with_type.as_ref().map(borrowed_rust_text);
    loader::import(vm_of(rt), &spec, &from, with_type.as_deref())
}

/// Loads (or finds in `sys.modules`) the module at `path`, keyed by its path text.
pub fn load_path(vm: &mut VmThread, path: &Path) -> PyResult<Value> {
    let key_text = path.to_string_lossy();
    let key = new_str(&mut vm.rt, &key_text)?;
    if let Some(modules) = Gc::<Dict>::downcast(vm.modules())
        && let Some(module) = dict::lookup(&mut vm.rt, modules, key)?
    {
        return Ok(module);
    }
    tsconfig::visit_file(path);
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if extension == "py" {
        return load_python_file(vm, path, key);
    }
    match TS_LOADER.get() {
        Some(loader) => loader(vm, path, &key_text),
        None => Err(vm.rt.raise(
            Exc::ImportError,
            format_args!("no TypeScript loader is registered to import '{key_text}'"),
        )),
    }
}

/// Runs a Python source file as a module through `importlib.util`, registered in
/// `sys.modules` under `key` before its body runs.
fn load_python_file(vm: &mut VmThread, path: &Path, key: Value) -> PyResult<Value> {
    let util_name = new_str(&mut vm.rt, "importlib.util")?;
    let util = crate::import::import_module(vm, util_name)?;
    let rt = &mut vm.rt;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("module");
    let module_name = new_str(rt, stem)?;
    let location = new_str(rt, &path.to_string_lossy())?;
    let attr = name(rt, "spec_from_file_location")?;
    let from_location = attribute::getattr(rt, util, attr)?;
    let spec = call::call(rt, from_location, &[module_name, location], Value::NONE)?;
    let attr = name(rt, "module_from_spec")?;
    let from_spec = attribute::getattr(rt, util, attr)?;
    let module = call::call(rt, from_spec, &[spec], Value::NONE)?;
    if let Some(modules) = Gc::<Dict>::downcast(vm.modules()) {
        dict::setitem(&mut vm.rt, modules, key, module)?;
    }
    let rt = &mut vm.rt;
    let attr = name(rt, "loader")?;
    let loader = attribute::getattr(rt, spec, attr)?;
    let attr = name(rt, "exec_module")?;
    let exec = attribute::getattr(rt, loader, attr)?;
    if let Err(raised) = call::call(rt, exec, &[module], Value::NONE) {
        if let Some(modules) = Gc::<Dict>::downcast(vm.modules()) {
            let _ = dict::remove_fast(&mut vm.rt, modules, key);
        }
        return Err(raised);
    }
    Ok(module)
}

/// Borrow ASCII (including NUL) directly; materialize lossy Rust text only for Unicode.
pub(crate) fn borrowed_rust_text(text: &Gc<Str>) -> std::borrow::Cow<'_, str> {
    if string::is_ascii(*text) && let Some(bytes) = string::narrow_units(text) {
        // SAFETY: the immutable string has the ASCII flag set.
        std::borrow::Cow::Borrowed(unsafe { core::str::from_utf8_unchecked(bytes) })
    } else { std::borrow::Cow::Owned(rust_text(*text)) }
}
