//! `internal:transpiler`: the native frontend behind `Bun.Transpiler.transformSync`.

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use super::{add_natives, borrowed_rust_text, new_str, syntax_error, type_error};
use crate::registry::StateKey;
use crate::state::VmThread;

static MODULE: StateKey = StateKey::new("js.transpiler");
static SIG: NativeSig = NativeSig {
    entry: transform_typed as *const (), thread: true, args: &[SigArg::Value; 6], ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};
static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("transform", NativeFn::Positional { min: 6, max: 6, f: transform }).with_sig(&SIG),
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

fn transform(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(source) = Gc::<Str>::exact(args[0]) else { return Err(type_error(rt,"expected JavaScript source text")); };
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
    let result = ts::emit_js::transform(&borrowed_rust_text(&source), dialect, jsx.as_ref()).map_err(|e| syntax_error(rt,e))?;
    new_str(rt,&result)
}

extern "C" fn transform_typed(th: *mut Thread, code: Value, loader: Value, runtime: Value, factory: Value, fragment: Value, source: Value) -> Value {
    // SAFETY: the fast-call ABI passes the current mutator's thread, exclusively borrowed during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    transform(&mut vm.rt, Value::UNDEFINED, &[code,loader,runtime,factory,fragment,source]).unwrap_or(Value::ERR)
}
