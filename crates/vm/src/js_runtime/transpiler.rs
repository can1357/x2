//! `internal:transpiler`: the native frontend behind `Bun.Transpiler.transformSync`.

mod css;

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use super::{add_natives, borrowed_rust_text, new_str, resolve, syntax_error, type_error};
use crate::registry::StateKey;
use crate::state::VmThread;

static MODULE: StateKey = StateKey::new("js.transpiler");
static SIG: NativeSig = NativeSig {
    entry: transform_typed as *const (), thread: true, args: &[SigArg::Value; 6], ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};
static BUNDLE_SIG: NativeSig = NativeSig {
    entry: bundle_typed as *const (), thread: true, args: &[SigArg::Value; 7], ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};
static MINIFY_SIG: NativeSig = NativeSig {
    entry: minify_typed as *const (), thread: true, args: &[SigArg::Value; 2], ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};
static RESOLVE_BUILD_SIG: NativeSig = NativeSig {
    entry: resolve_build_typed as *const (), thread: true, args: &[SigArg::Value; 5], ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};
static FUNCTIONS: &[MethodDef] = &[
    css::PREPARE,
    MethodDef::method("transform", NativeFn::Positional { min: 6, max: 6, f: transform }).with_sig(&SIG),
    MethodDef::method("prepareBundle", NativeFn::Positional { min: 7, max: 7, f: bundle }).with_sig(&BUNDLE_SIG),
    MethodDef::method("minifyBundle", NativeFn::Positional { min: 2, max: 2, f: minify }).with_sig(&MINIFY_SIG),
    MethodDef::method("resolveBuild", NativeFn::Positional { min: 5, max: 5, f: resolve_build }).with_sig(&RESOLVE_BUILD_SIG),
];

pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() { return Ok(cached); }
    abi::rooted(&mut vm.rt, 1, |rt, roots| {
        let module = dict::new(rt)?;
        roots.set(0,module);
        add_natives(rt, Gc::<Dict>::exact(module).expect("fresh dict"), FUNCTIONS)?;
        Ok(module)
    }).map(|value| { vm.set_state(&MODULE,value); value })
}

fn options(rt: &mut Rt, args: &[Value]) -> PyResult<(ts::Dialect, Option<ts::JsxOptions>)> {
    // The facade encodes the four loaders as two bits: 1 for TS, 2 for JSX.
    let bits = args[1];
    if !bits.is_int() || !(0..=3).contains(&bits.as_int()) { return Err(type_error(rt,"invalid transpiler loader")); }
    let dialect = if bits.as_int() & 1 != 0 { ts::Dialect::TypeScript } else { ts::Dialect::JavaScript };
    let jsx = (bits.as_int() & 2 != 0).then(|| {
        let mut o = ts::JsxOptions::default();
        if let Some(s) = Gc::<Str>::exact(args[2]) && let Some((kind, dev)) = ts::JsxOptions::runtime_named(&borrowed_rust_text(&s)) {
            o.runtime = kind; if let Some(dev) = dev { o.development = dev; }
        }
        if let Some(s) = Gc::<Str>::exact(args[3]) && let Some(parts) = ts::JsxOptions::member_parts(&borrowed_rust_text(&s)) { o.factory = parts; }
        if let Some(s) = Gc::<Str>::exact(args[4]) && let Some(parts) = ts::JsxOptions::member_parts(&borrowed_rust_text(&s)) { o.fragment = parts; }
        if let Some(s) = Gc::<Str>::exact(args[5]) { o.import_source = borrowed_rust_text(&s).into(); }
        o
    });
    Ok((dialect, jsx))
}

fn transform(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(source) = Gc::<Str>::exact(args[0]) else { return Err(type_error(rt,"expected JavaScript source text")); };
    let (dialect, jsx) = options(rt, args)?;
    let result = ts::emit_js::transform(&borrowed_rust_text(&source), dialect, jsx.as_ref()).map_err(|e| syntax_error(rt,e))?;
    new_str(rt,&result)
}

fn bundle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(source), Some(defines)) = (Gc::<Str>::exact(args[0]), Gc::<Str>::exact(args[6])) else {
        return Err(type_error(rt,"expected JavaScript source and define names"));
    };
    let (dialect, jsx) = options(rt, args)?;
    let result = ts::emit_js::prepare_bundle(&borrowed_rust_text(&source), dialect, jsx.as_ref(), &borrowed_rust_text(&defines));
    new_str(rt,&result)
}

fn minify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(source) = Gc::<Str>::exact(args[0]) else { return Err(type_error(rt, "expected JavaScript source text")); };
    let flags = args[1];
    if !flags.is_int() || !(0..32).contains(&flags.as_int()) { return Err(type_error(rt, "invalid minification flags")); }
    let result = ts::emit_js::minify_bundle(&borrowed_rust_text(&source), flags.as_int() as u8).map_err(|e| syntax_error(rt, e))?;
    new_str(rt, &result)
}

extern "C" fn minify_typed(th: *mut Thread, code: Value, flags: Value) -> Value {
    // SAFETY: the fast-call ABI passes the current mutator's thread, exclusively borrowed during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    minify(&mut vm.rt, Value::UNDEFINED, &[code, flags]).unwrap_or(Value::ERR)
}

fn resolve_build(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(specifier), Some(dir), Some(target), Some(conditions)) = (
        Gc::<Str>::exact(args[0]), Gc::<Str>::exact(args[1]), Gc::<Str>::exact(args[3]), Gc::<Str>::exact(args[4]),
    ) else { return Err(type_error(rt, "expected a specifier, directory, target and conditions")); };
    let target = match borrowed_rust_text(&target).as_ref() {
        "browser" => resolve::BuildTarget::Browser,
        "node" => resolve::BuildTarget::Node,
        "bun" => resolve::BuildTarget::Bun,
        _ => return Err(type_error(rt, "invalid build target")),
    };
    let kind = if args[2] == Value::TRUE { resolve::Kind::Require } else { resolve::Kind::Import };
    match resolve::resolve_build(&borrowed_rust_text(&specifier), &borrowed_rust_text(&dir), kind, target, &borrowed_rust_text(&conditions)) {
        Ok(resolve::Resolved::File(path)) => new_str(rt, &path),
        Ok(resolve::Resolved::Builtin(name)) => new_str(rt, name),
        _ => Ok(Value::NONE),
    }
}

extern "C" fn resolve_build_typed(th: *mut Thread, specifier: Value, dir: Value, require: Value, target: Value, conditions: Value) -> Value {
    // SAFETY: the fast-call ABI passes the current mutator's thread, exclusively borrowed during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    resolve_build(&mut vm.rt, Value::UNDEFINED, &[specifier,dir,require,target,conditions]).unwrap_or(Value::ERR)
}

extern "C" fn bundle_typed(th: *mut Thread, code: Value, loader: Value, runtime: Value, factory: Value, fragment: Value, source: Value, defines: Value) -> Value {
    // SAFETY: the fast-call ABI passes the current mutator's thread, exclusively borrowed during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    bundle(&mut vm.rt, Value::UNDEFINED, &[code,loader,runtime,factory,fragment,source,defines]).unwrap_or(Value::ERR)
}

extern "C" fn transform_typed(th: *mut Thread, code: Value, loader: Value, runtime: Value, factory: Value, fragment: Value, source: Value) -> Value {
    // SAFETY: the fast-call ABI passes the current mutator's thread, exclusively borrowed during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    transform(&mut vm.rt, Value::UNDEFINED, &[code,loader,runtime,factory,fragment,source]).unwrap_or(Value::ERR)
}
