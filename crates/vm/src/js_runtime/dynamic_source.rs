//! Source compiled at run time: the global `eval`, direct eval calls and the `Function`
//! constructor.
//!
//! The compiler front end ([`ts::dynamic`]) turns the source into the body of a function
//! nested in its environment; this module creates that function with the environment
//! cells it selects as its closure and calls it, returning the completion value.
//!
//! - A direct `eval(…)` call compiles to `Intrinsic::JsDirectEval(callee, env, …args)`
//!   ([`DIRECT_EVAL`]): when `callee` is this realm's `eval`, the code runs with the
//!   caller's globals and the cells of `env` (the call site's described environment and
//!   cells), so it reads and writes the caller's bindings, `this`, `arguments` and `super`;
//!   otherwise `callee(…args)` is an ordinary call.
//! - `eval(x)` called any other way is indirect: the code runs in the global environment
//!   (the JS globals dict, `this` the global object). Its non-strict top-level `var` and
//!   function declarations are properties of the global object.
//! - `Function(p1, …, pn, body)` (with or without `new`) compiles
//!   `function anonymous(p1,…,pn\n) {\nbody\n}` in the global environment.
//!
//! A string argument that does not compile throws a JS `SyntaxError`; a non-string `eval`
//! argument is returned unchanged.

use abi::{FUNC_SLOT, Value};
use objects::dict::{self, Dict};
use objects::list;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, call, typeops};

use super::ops_helpers::to_text;
use super::properties::{self, Attributes};
use super::{
    JS_BUILTINS_KEY, JS_FUNCTION_PROTO_KEY, add_natives, lazy_globals, name, put, rust_text,
    state_rt, syntax_error, type_namespace, type_rt, vm_of,
};
use crate::code::Code;
use crate::function::{self, FunctionField};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// The realm's `eval` function, which makes a call of it direct.
static JS_EVAL_KEY: StateKey = StateKey::new("js.eval");
/// `Function` (the constructor class).
static JS_FUNCTION_CTOR: TypeKey = TypeKey::new("js.Function");
/// `%GeneratorFunction%`, `%AsyncFunction%` and `%AsyncGeneratorFunction%`: constructors
/// reachable only as their prototypes' `constructor`.
static JS_GENERATOR_FUNCTION_CTOR: TypeKey = TypeKey::new("js.GeneratorFunction");
static JS_ASYNC_FUNCTION_CTOR: TypeKey = TypeKey::new("js.AsyncFunction");
static JS_ASYNC_GENERATOR_FUNCTION_CTOR: TypeKey = TypeKey::new("js.AsyncGeneratorFunction");

/// A function kind with a constructor of its own: its name, the keyword its source
/// starts with, the constructor's key, its prototype's key, and whether its functions
/// have a `prototype` (generators: inheriting from this prototype's `prototype`).
struct FunctionKind {
    name: &'static str,
    keyword: &'static str,
    ctor: &'static TypeKey,
    proto: &'static StateKey,
    methods: &'static [MethodDef],
    generator: Option<bool>,
}

static FUNCTION_KINDS: [FunctionKind; 3] = [
    FunctionKind {
        name: "GeneratorFunction",
        keyword: "function*",
        ctor: &JS_GENERATOR_FUNCTION_CTOR,
        proto: &super::JS_GENERATOR_FUNCTION_PROTO_KEY,
        methods: GENERATOR_FUNCTION_METHODS,
        generator: Some(false),
    },
    FunctionKind {
        name: "AsyncFunction",
        keyword: "async function",
        ctor: &JS_ASYNC_FUNCTION_CTOR,
        proto: &super::JS_ASYNC_FUNCTION_PROTO_KEY,
        methods: ASYNC_FUNCTION_METHODS,
        generator: None,
    },
    FunctionKind {
        name: "AsyncGeneratorFunction",
        keyword: "async function*",
        ctor: &JS_ASYNC_GENERATOR_FUNCTION_CTOR,
        proto: &super::JS_ASYNC_GENERATOR_FUNCTION_PROTO_KEY,
        methods: ASYNC_GENERATOR_FUNCTION_METHODS,
        generator: Some(true),
    },
];

static GENERATOR_FUNCTION_METHODS: &[MethodDef] =
    &[MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: generator_function_new })];
static ASYNC_FUNCTION_METHODS: &[MethodDef] =
    &[MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: async_function_new })];
static ASYNC_GENERATOR_FUNCTION_METHODS: &[MethodDef] =
    &[MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: async_generator_function_new })];

/// `Intrinsic::JsDirectEval`: `js_direct_eval(callee, env, *args)`.
pub(super) static DIRECT_EVAL: MethodDef = MethodDef::method(
    "_js_direct_eval",
    NativeFn::Positional {
        min: 2,
        max: NativeFn::VARARGS,
        f: direct_eval,
    },
);

static GLOBAL_FUNCTIONS: &[MethodDef] = &[MethodDef::method(
    "eval",
    NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: indirect_eval,
    },
)
.with_js_length(1)];

static FUNCTION_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Positional {
    min: 0,
    max: NativeFn::VARARGS,
    f: function_new,
})];

/// Adds `eval` and `Function` to the JS globals; `Function.prototype` is the shared
/// prototype of functions, whose `constructor` is `Function`.
pub(super) fn install(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    let rt = &mut vm.rt;
    add_natives(rt, globals, GLOBAL_FUNCTIONS)?;
    let key = name(rt, "eval")?;
    let eval = dict::lookup(rt, globals, key)?.expect("eval was just added");
    vm_of(rt).set_state(&JS_EVAL_KEY, eval);

    let base = rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "Function",
            module: "js",
            doc: None,
            layout: base.layout(),
            flags: TypeFlags::NONE,
            methods: FUNCTION_METHODS,
        },
        &[base],
    )?;
    vm_of(rt).register_type(&JS_FUNCTION_CTOR, ty);
    let class = ty.value(rt);
    let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
    put(rt, type_namespace(ty), "prototype", proto)?;
    if let Some(storage) = Gc::<Dict>::downcast(proto) {
        let key = name(rt, "constructor")?;
        properties::install_data(
            rt,
            storage,
            key,
            class,
            Attributes {
                writable: true,
                enumerable: false,
                configurable: true,
            },
        )?;
    }
    put(rt, globals, "Function", class)?;
    install_function_kinds(rt, ty)
}

/// The function kinds' constructors (subclasses of `Function`, so `Function` is their
/// `[[Prototype]]`) and prototypes (inheriting from `Function.prototype`, own `prototype` for
/// the generator kinds, `constructor` and `Symbol.toStringTag`, all configurable only), and
/// the generator prototypes' `constructor`, first among their keys.
fn install_function_kinds(rt: &mut Rt, function: Gc<Type>) -> PyResult<()> {
    let fixed = Attributes { writable: false, enumerable: false, configurable: true };
    let tag_key = super::symbols::to_string_tag(rt);
    for kind in &FUNCTION_KINDS {
        let ty = typeops::new_static_type(
            rt,
            &typeops::StaticTypeSpec {
                name: kind.name,
                module: "js",
                doc: None,
                layout: function.layout(),
                flags: TypeFlags::NONE,
                methods: kind.methods,
            },
            &[function],
        )?;
        vm_of(rt).register_type(kind.ctor, ty);
        let function_proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        let proto = properties::create(rt, function_proto)?;
        vm_of(rt).set_state(kind.proto, proto);
        put(rt, type_namespace(ty), "prototype", proto)?;
        let storage = Gc::<Dict>::downcast(proto).expect("a fresh prototype dict");
        if let Some(asynchronous) = kind.generator {
            let instances = super::iterators::generator_proto(rt, asynchronous);
            let key = name(rt, "prototype")?;
            properties::install_data(rt, storage, key, instances, fixed)?;
            if let Some(instances) = Gc::<Dict>::downcast(instances) {
                prepend_constructor(rt, instances, proto, fixed)?;
            }
        }
        let key = name(rt, "constructor")?;
        properties::install_data(rt, storage, key, ty.value(rt), fixed)?;
        if !tag_key.is_unbound() {
            let tag = super::new_str(rt, kind.name)?;
            properties::install_data(rt, storage, tag_key, tag, fixed)?;
        }
    }
    Ok(())
}

/// Gives the prototype dict `storage` the data property `constructor` = `value` with
/// `attributes`, first among its own keys (`Object.getOwnPropertyNames` order).
fn prepend_constructor(rt: &mut Rt, storage: Gc<Dict>, value: Value, attributes: Attributes) -> PyResult<()> {
    let mut entries = Vec::new();
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
        // Symbols follow every string key anyway (and `@@iterator` may live in a slot).
        if key.is_str() {
            entries.push(key);
        }
    }
    let key = name(rt, "constructor")?;
    let mut moved = Vec::with_capacity(entries.len());
    for &entry in &entries {
        // A builtin prototype's own entries are data (its methods and tag); an accessor
        // stays where it is.
        match properties::own(rt, storage, entry)? {
            Some(property) if !property.accessor() => {
                dict::delitem(rt, storage, entry)?;
                moved.push((entry, property));
            }
            _ => {}
        }
    }
    properties::install_data(rt, storage, key, value, attributes)?;
    for (entry, property) in moved {
        dict::setitem(rt, storage, entry, property.value())?;
        properties::save(rt, storage, entry, property)?;
    }
    Ok(())
}

/// The constructor and prototype of the function kind named `name`, for the layouts.
pub(super) fn function_kinds(rt: &Rt) -> impl Iterator<Item = (Gc<Type>, &'static str)> + '_ {
    FUNCTION_KINDS.iter().filter_map(|kind| type_rt(rt, kind.ctor).map(|ty| (ty, kind.name)))
}

/// Whether `ctor` is the JS `Function` constructor (every callable is an instance).
pub(super) fn is_function_ctor(rt: &Rt, ctor: Value) -> bool {
    type_rt(rt, &JS_FUNCTION_CTOR).is_some_and(|ty| ty.value(rt) == ctor)
}

/// The source text of `value` when it is a string.
fn source_text(value: Value) -> Option<String> {
    Gc::<Str>::exact(value).map(rust_text)
}

/// Raises the JS `SyntaxError` of a rejected dynamic source.
fn compile_error(rt: &mut Rt, error: &ts::CompileError) -> objects::Raised {
    syntax_error(rt, error)
}

/// `eval(x)` called indirectly: global code.
fn indirect_eval(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(&argument) = args.first() else {
        return Ok(Value::UNDEFINED);
    };
    let Some(source) = source_text(argument) else {
        return Ok(argument);
    };
    let code = ts::dynamic::compile_eval(&source, ts::dynamic::Scope::Global)
        .map_err(|error| compile_error(rt, &error))?;
    run_global(rt, code)
}

/// `Intrinsic::JsDirectEval(callee, env, …args)`.
fn direct_eval(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (callee, env, rest) = (args[0], args[1], &args[2..]);
    if callee != state_rt(rt, &JS_EVAL_KEY) {
        return call::call(rt, callee, rest, Value::NONE);
    }
    let Some(&argument) = rest.first() else {
        return Ok(Value::UNDEFINED);
    };
    let Some(source) = source_text(argument) else {
        return Ok(argument);
    };
    let Some(env) = Gc::<Tuple>::exact(env) else {
        return Err(rt.raise(Exc::SystemError, "direct eval without an environment"));
    };
    let items = tuple::as_slice(&env);
    let Some(description) = items.first().copied().and_then(source_text) else {
        return Err(rt.raise(Exc::SystemError, "direct eval without an environment"));
    };
    let code = ts::dynamic::compile_eval(&source, ts::dynamic::Scope::Direct(&description))
        .map_err(|error| compile_error(rt, &error))?;
    let cells: Vec<Value> = code
        .cells
        .iter()
        .map(|&index| items.get(index as usize + 1).copied())
        .collect::<Option<_>>()
        .ok_or_else(|| rt.raise(Exc::SystemError, "direct eval environment mismatch"))?;
    let (globals, builtins) = caller_namespaces(rt);
    run(rt, code.unit, globals, builtins, &cells)
}

/// The globals and builtins of the running JS frame (the JS globals for neither).
fn caller_namespaces(rt: &mut Rt) -> (Value, Value) {
    let js_globals = state_rt(rt, &JS_BUILTINS_KEY);
    // SAFETY: natives run with the caller's frame published, or above the bottom sentinel
    // whose function word is zero.
    let word = unsafe { crate::frame::header(rt.thread().base, FUNC_SLOT) };
    if word.to_bits() == 0 {
        return (js_globals, js_globals);
    }
    // SAFETY: a non-sentinel frame's function word is an exact function.
    let caller = unsafe { function::frame_function(word) };
    (caller.globals(), caller.builtins())
}

/// Runs global code `code`: its one environment cell holds the global object as `this`,
/// and the global `var`/function names it declares exist before it runs.
fn run_global(rt: &mut Rt, code: ts::dynamic::EvalCode) -> PyResult<Value> {
    // Indirect eval and Function called by a vm.Script see that Script's global
    // environment, not the module that installed the shared native constructors.
    // Script frames carry the name-resolution proxy as globals and the actual
    // global object (independent of its writable `globalThis` property) as builtins.
    let (environment, object) = caller_namespaces(rt);
    if super::proxy::is_proxy(rt, environment) {
        for declared in &code.global_vars {
            let key = super::new_str(rt, declared)?;
            if !super::proxy::has(rt, object, key)? {
                super::proxy::set(rt, object, key, Value::UNDEFINED, object)?;
            }
        }
        let this = crate::cell::new(rt, object)?.value(rt);
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, this);
            run(rt, code.unit, environment, object, &[this])
        });
    }
    let globals = state_rt(rt, &JS_BUILTINS_KEY);
    let Some(storage) = Gc::<Dict>::exact(globals) else {
        return Err(rt.raise(Exc::SystemError, "the JavaScript runtime is not installed"));
    };
    for declared in &code.global_vars {
        let key = super::new_str(rt, declared)?;
        if lazy_globals::pending(rt, globals, key) || properties::has_own(rt, storage, key)? {
            continue;
        }
        dict::setitem(rt, storage, key, Value::UNDEFINED)?;
    }
    let this = crate::cell::new(rt, globals)?.value(rt);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, this);
        run(rt, code.unit, globals, globals, &[this])
    })
}

/// Creates the function of compiled `unit` with `cells` (the environment cells its
/// closure takes, in order) and calls it.
fn run(
    rt: &mut Rt,
    unit: compiler::CodeUnit,
    globals: Value,
    builtins: Value,
    cells: &[Value],
) -> PyResult<Value> {
    let unit = crate::code::load_owned(vm_of(rt), unit)?;
    run_loaded(rt, unit, globals, builtins, cells)
}

fn run_loaded(rt: &mut Rt, unit: Gc<Code>, globals: Value, builtins: Value, cells: &[Value]) -> PyResult<Value> {
    crate::scratch::rooted(vm_of(rt), 2, |vm, roots| {
        roots.set(0, unit.value(&vm.rt));
        let function = function::new(vm, unit, globals, builtins)?;
        roots.set(1, function.value(&vm.rt));
        if !cells.is_empty() {
            let closure = tuple::from_slice(&mut vm.rt, cells)?;
            function::init_field(&vm.rt, function, FunctionField::Closure, closure);
        }
        let function = function.value(&vm.rt);
        call::call(&mut vm.rt, function, &[], Value::NONE)
    })
}

static SCRIPT_MODULE: StateKey = StateKey::new("js.vm.module");
static SCRIPT_UNITS: StateKey = StateKey::new("js.vm.compiled");
static SCRIPT_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("compileScript", NativeFn::JsTwoArgs(compile_script)),
    MethodDef::method("executeScript", NativeFn::Positional { min: 3, max: 3, f: execute_script }),
];

/// The JS facade owns context and declaration bookkeeping; the native side compiles
/// once and retains the executable unit for as long as its declaration record is live.
pub(super) fn script_module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&SCRIPT_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let units = super::weak_collections::new_map(&mut vm.rt)?;
    vm.set_state(&SCRIPT_UNITS, units);
    crate::scratch::rooted(vm, 1, |vm, roots| {
        let module = dict::new(&mut vm.rt)?;
        roots.set(0, module);
        add_natives(&mut vm.rt, Gc::<Dict>::exact(module).expect("fresh dict"), SCRIPT_FUNCTIONS)?;
        vm.set_state(&SCRIPT_MODULE, module);
        Ok(module)
    })
}

fn compile_script(rt: &mut Rt, _: Value, source: Value, filename: Value) -> PyResult<Value> {
    let (Some(source), Some(filename)) = (Gc::<Str>::exact(source), Gc::<Str>::exact(filename)) else {
        return Err(super::type_error(rt, "script source and filename must be strings"));
    };
    let (script, strict) = ts::dynamic::compile_script(
        &super::borrowed_rust_text(&source), &super::borrowed_rust_text(&filename),
    ).map_err(|error| compile_error(rt, &error))?;
    abi::rooted(rt, 2, |rt, roots| {
        let record = dict::new(rt)?;
        roots.set(0, record);
        let storage = Gc::<Dict>::exact(record).expect("fresh dict");
        let unit = crate::code::load_owned(vm_of(rt), script.unit)?.value(rt);
        let units = state_rt(rt, &SCRIPT_UNITS);
        super::weak_collections::put(rt, units, record, unit)?;
        put(rt, storage, "strict", Value::from_bool(strict))?;
        let vars = list::with_capacity(rt, script.global_vars.len())?;
        roots.set(1, vars.value(rt));
        put(rt, storage, "vars", vars.value(rt))?;
        for name in &script.global_vars {
            let name = super::new_str(rt, name)?;
            list::append(rt, vars, name)?;
        }
        let lexicals = list::with_capacity(rt, script.global_lexicals.len() * 2)?;
        roots.set(1, lexicals.value(rt));
        put(rt, storage, "lexicals", lexicals.value(rt))?;
        for (name, immutable) in &script.global_lexicals {
            let name = super::new_str(rt, name)?;
            list::append(rt, lexicals, name)?;
            list::append(rt, lexicals, Value::from_bool(*immutable))?;
        }
        Ok(record)
    })
}

fn execute_script(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = state_rt(rt, &SCRIPT_UNITS);
    let code = super::weak_collections::get(rt, units, args[0])?
        .and_then(Gc::<Code>::downcast)
        .ok_or_else(|| super::type_error(rt, "invalid compiled script"))?;
    let globals = args[1];
    if !super::proxy::is_proxy(rt, globals) {
        return Err(super::type_error(rt, "invalid script environment"));
    }
    if !super::is_js_object(args[2]) {
        return Err(super::type_error(rt, "invalid script global"));
    }
    if code.free_count() == 0 {
        return run_loaded(rt, code, globals, args[2], &[]);
    }
    let this = crate::cell::new(rt, args[2])?.value(rt);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, this);
        run_loaded(rt, code, globals, args[2], &[this])
    })
}

/// `Function(p1, …, pn, body)`, with or without `new` (the class is the receiver).
fn function_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    dynamic_function(rt, "function", args)
}

/// `GeneratorFunction(p1, …, pn, body)`.
fn generator_function_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    dynamic_function(rt, FUNCTION_KINDS[0].keyword, args)
}

/// `AsyncFunction(p1, …, pn, body)`.
fn async_function_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    dynamic_function(rt, FUNCTION_KINDS[1].keyword, args)
}

/// `AsyncGeneratorFunction(p1, …, pn, body)`.
fn async_generator_function_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    dynamic_function(rt, FUNCTION_KINDS[2].keyword, args)
}

/// `CreateDynamicFunction`: `keyword anonymous(p1,…,pn\n) {\nbody\n}` compiled in the global
/// environment.
fn dynamic_function(rt: &mut Rt, keyword: &str, args: &[Value]) -> PyResult<Value> {
    let (body, params) = match args.split_last() {
        Some((&body, params)) => (to_text(rt, body)?, params),
        None => (String::new(), args),
    };
    let mut joined = String::new();
    for (index, &param) in params.iter().enumerate() {
        if index > 0 {
            joined.push(',');
        }
        joined.push_str(&to_text(rt, param)?);
    }
    let code = ts::dynamic::compile_function_kind(keyword, &joined, &body)
        .map_err(|error| compile_error(rt, &error))?;
    run_global(rt, code)
}
