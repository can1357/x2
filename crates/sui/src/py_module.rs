//! Python `x2.ui` built-in module, `SuiComponent` / `TestHost` / `Instance` native types,
//! `.sui` Python import hook (`sys.meta_path`), and `.sui` JS module loader.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

use abi::Value;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, descr, intern, typeops,
};
use vm::{TypeKey, VmThread, import, module};

use crate::compile::compile_sui;
use crate::host::HostNode;
use crate::hosts::memory::TestHost;
use crate::hosts::script::ScriptHost;
use crate::hot_reload::ReloadTier;
use crate::runtime::{InstanceId, SuiRuntime, take_vm_error, value_to_plain_string};
use crate::template::CompiledSui;

static SUI_COMPONENT_TYPE: TypeKey = TypeKey::new("sui.SuiComponent");
static PY_TEST_HOST_TYPE: TypeKey = TypeKey::new("sui.PyTestHost");
static PY_INSTANCE_TYPE: TypeKey = TypeKey::new("sui.PyInstance");
static PY_SUI_FINDER_TYPE: TypeKey = TypeKey::new("sui.SuiMetaPathFinder");

// ── Native Object Payloads ────────────────────────────────────────────────────────────────

struct SuiComponentData {
    compiled: CompiledSui,
}

// SAFETY: `SuiComponentData` holds no GC `Value` references.
unsafe impl NativeObject for SuiComponentData {
    fn trace(&self, _tracer: &mut Tracer) {}
}

struct PyTestHostData {
    host: Rc<RefCell<TestHost>>,
    runtime: Rc<RefCell<SuiRuntime>>,
}

// SAFETY: `PyTestHostData` holds no GC `Value` references.
unsafe impl NativeObject for PyTestHostData {
    fn trace(&self, _tracer: &mut Tracer) {}
}

enum HostBinding {
    Test(Rc<RefCell<TestHost>>),
    Script(Rc<RefCell<ScriptHost>>, Value),
}

struct PyInstanceData {
    id: InstanceId,
    runtime: Rc<RefCell<SuiRuntime>>,
    host: HostBinding,
}

// SAFETY: When `HostBinding::Script(_, obj)` is active, `obj` is visited by `trace`.
unsafe impl NativeObject for PyInstanceData {
    fn trace(&self, tracer: &mut Tracer) {
        if let HostBinding::Script(_, obj) = &self.host {
            tracer.value(*obj);
        }
    }
}

struct SuiMetaFinderData;

// SAFETY: `SuiMetaFinderData` holds no GC `Value` references.
unsafe impl NativeObject for SuiMetaFinderData {
    fn trace(&self, _tracer: &mut Tracer) {}
}

thread_local! {
    static DEFAULT_PY_RUNTIME: RefCell<Option<(Rc<RefCell<TestHost>>, Rc<RefCell<SuiRuntime>>)>> =
        const { RefCell::new(None) };
}

fn default_py_env() -> (Rc<RefCell<TestHost>>, Rc<RefCell<SuiRuntime>>) {
    DEFAULT_PY_RUNTIME.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some((h, r)) = guard.as_ref() {
            return (Rc::clone(h), Rc::clone(r));
        }
        let pair = (
            Rc::new(RefCell::new(TestHost::new())),
            Rc::new(RefCell::new(SuiRuntime::new())),
        );
        *guard = Some((Rc::clone(&pair.0), Rc::clone(&pair.1)));
        pair
    })
}

/// Resets the thread-local default Python UI environment (useful between test runs).
pub fn reset_default_py_env() {
    DEFAULT_PY_RUNTIME.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

// ── Public Helpers ────────────────────────────────────────────────────────────────────────

fn ensure_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    methods: &'static [MethodDef],
) -> PyResult<Gc<objects::Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name,
            module: "x2.ui",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods,
        },
        &[base],
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

/// Extracts a cloned [`CompiledSui`] from a Python/JS `SuiComponent` value, if it is one.
#[must_use]
pub fn extract_compiled_sui(val: Value) -> Option<CompiledSui> {
    native::get::<SuiComponentData>(&val).map(|d| d.compiled.clone())
}

/// Wraps a [`CompiledSui`] into a Python/JS `SuiComponent` native object.
///
/// # Errors
/// Propagates VM allocation errors.
pub fn new_sui_component(vm: &mut VmThread, compiled: CompiledSui) -> PyResult<Value> {
    let ty = ensure_type(vm, &SUI_COMPONENT_TYPE, "SuiComponent", SUI_COMPONENT_METHODS)?;
    native::alloc(&mut vm.rt, ty, SuiComponentData { compiled })
}

fn props_dict_to_map(vm: &mut VmThread, val: Value) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    if let Some(d) = Gc::<Dict>::exact(val) {
        let mut cursor = 0;
        while let Some((k, v)) = dict::next_item(d, &mut cursor) {
            map.insert(value_to_plain_string(vm, k), v);
        }
    }
    map
}

fn int_val(n: i64) -> Value {
    Value::int(n).unwrap_or(Value::NONE)
}

fn kwarg_or_pos(args: &[Value], names: Value, pos: usize, kw: &str) -> Option<Value> {
    let t = Gc::<objects::tuple::Tuple>::exact(names);
    let knames: &[Value] = t.as_ref().map_or(&[], objects::tuple::as_slice);
    let pos_count = args.len().saturating_sub(knames.len());
    if pos < pos_count {
        return Some(args[pos]);
    }
    for (i, &kname) in knames.iter().enumerate() {
        if let Some(s) = Gc::<Str>::exact(kname)
            && s.to_string() == kw
        {
            return Some(args[pos_count + i]);
        }
    }
    None
}

// ── SuiComponent Methods ──────────────────────────────────────────────────────────────────

fn comp_path(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<SuiComponentData>(&self_) else {
        return string::from_str(rt, "");
    };
    string::from_str(rt, &data.compiled.path)
}

fn comp_render_to_html(rt: &mut Rt, self_: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<SuiComponentData>(&self_) else {
        return string::from_str(&mut vm.rt, "");
    };
    let compiled = data.compiled.clone();
    let props_val = kwarg_or_pos(args, names, 0, "props").unwrap_or(Value::NONE);
    let props = props_dict_to_map(vm, props_val);

    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();
    if let Err(msg) = runtime.mount_compiled(vm, compiled, &mut host, root, &props) {
        return Err(vm.rt.raise(Exc::RuntimeError, format_args!("{msg}")));
    }
    let html = host.to_html();
    string::from_str(&mut vm.rt, &html)
}

fn comp_to_bytes(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<SuiComponentData>(&self_) else {
        return objects::bytes::from_bytes(rt, &[]);
    };
    let bytes = data.compiled.to_bytes();
    objects::bytes::from_bytes(rt, &bytes)
}

fn comp_mount(rt: &mut Rt, self_: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let host_val = kwarg_or_pos(args, names, 0, "host").unwrap_or(Value::NONE);
    let props_val = kwarg_or_pos(args, names, 1, "props").unwrap_or(Value::NONE);
    mount_impl(vm, self_, host_val, props_val)
}

static SUI_COMPONENT_METHODS: &[MethodDef] = &[
    MethodDef::method("path", NativeFn::Keywords(comp_path)),
    MethodDef::method("render_to_html", NativeFn::Keywords(comp_render_to_html)),
    MethodDef::method("to_bytes", NativeFn::Keywords(comp_to_bytes)),
    MethodDef::method("mount", NativeFn::Keywords(comp_mount)),
];

// ── PyTestHost Methods ────────────────────────────────────────────────────────────────────

fn py_th_to_html(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return string::from_str(rt, "");
    };
    let html = data.host.borrow().to_html();
    string::from_str(rt, &html)
}

fn py_th_root(_rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return Ok(int_val(0));
    };
    Ok(int_val(data.host.borrow().root().0 as i64))
}

fn py_th_find_by_tag(rt: &mut Rt, self_: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return list::from_slice(&mut vm.rt, &[]);
    };
    let tag = args
        .first()
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let nodes = data.host.borrow().find_all_by_tag(&tag);
    let vals: Vec<Value> = nodes
        .into_iter()
        .map(|n| int_val(n.0 as i64))
        .collect();
    list::from_slice(&mut vm.rt, &vals)
}

fn py_th_dispatch_event(
    rt: &mut Rt,
    self_: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return Ok(int_val(0));
    };
    let target = args
        .first()
        .and_then(|v| if v.is_int() { Some(HostNode(v.as_int() as u64)) } else { None })
        .unwrap_or_else(|| data.host.borrow().root());
    let event = args
        .get(1)
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let payload = args.get(2).copied();
    let mut host = data.host.borrow_mut();
    let mut runtime = data.runtime.borrow_mut();
    let count = runtime.dispatch_event(vm, &mut host, target, &event, payload);
    Ok(int_val(count as i64))
}

fn py_th_dispatch_input(
    rt: &mut Rt,
    self_: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return Ok(int_val(0));
    };
    let target = args
        .first()
        .and_then(|v| if v.is_int() { Some(HostNode(v.as_int() as u64)) } else { None })
        .unwrap_or_else(|| data.host.borrow().root());
    let text = args
        .get(1)
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let mut host = data.host.borrow_mut();
    let mut runtime = data.runtime.borrow_mut();
    let count = runtime.dispatch_input(vm, &mut host, target, &text);
    Ok(int_val(count as i64))
}

fn py_th_dispatch_shortcut(
    rt: &mut Rt,
    self_: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return Ok(int_val(0));
    };
    let chord = args
        .first()
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let mut host = data.host.borrow_mut();
    let mut runtime = data.runtime.borrow_mut();
    let count = runtime.dispatch_shortcut(vm, &mut host, &chord);
    Ok(int_val(count as i64))
}

fn py_th_counters(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let d_val = dict::new(rt)?;
    let d = Gc::<Dict>::exact(d_val).expect("dict");
    if let Some(data) = native::get::<PyTestHostData>(&self_) {
        let c = data.host.borrow().counters();
        let fields = [
            ("creates", c.creates),
            ("removes", c.removes),
            ("moves", c.moves),
            ("set_text", c.set_text),
            ("set_attr", c.set_attr),
            ("toggle_class", c.toggle_class),
            ("set_style", c.set_style),
            ("sync_input", c.sync_input),
            ("sheet_mounts", c.sheet_mounts),
            ("sheet_replaces", c.sheet_replaces),
        ];
        for (name, val) in fields {
            let k = intern::intern_static(rt, name)?;
            dict::setitem(rt, d, k, int_val(val as i64))?;
        }
    }
    Ok(d_val)
}

fn py_th_reset_counters(
    _rt: &mut Rt,
    self_: Value,
    _args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    if let Some(data) = native::get::<PyTestHostData>(&self_) {
        data.host.borrow_mut().reset_counters();
    }
    Ok(Value::NONE)
}

fn py_th_errors(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<PyTestHostData>(&self_) else {
        return list::from_slice(rt, &[]);
    };
    let errs: Vec<String> = data
        .host
        .borrow()
        .errors()
        .iter()
        .map(|(_, e)| e.message.clone())
        .collect();
    let mut vals = Vec::with_capacity(errs.len());
    for msg in errs {
        vals.push(string::from_str(rt, &msg)?);
    }
    list::from_slice(rt, &vals)
}

static PY_TEST_HOST_METHODS: &[MethodDef] = &[
    MethodDef::method("to_html", NativeFn::Keywords(py_th_to_html)),
    MethodDef::method("root", NativeFn::Keywords(py_th_root)),
    MethodDef::method("find_by_tag", NativeFn::Keywords(py_th_find_by_tag)),
    MethodDef::method("dispatch_event", NativeFn::Keywords(py_th_dispatch_event)),
    MethodDef::method("dispatch_input", NativeFn::Keywords(py_th_dispatch_input)),
    MethodDef::method("dispatch_shortcut", NativeFn::Keywords(py_th_dispatch_shortcut)),
    MethodDef::method("counters", NativeFn::Keywords(py_th_counters)),
    MethodDef::method("reset_counters", NativeFn::Keywords(py_th_reset_counters)),
    MethodDef::method("errors", NativeFn::Keywords(py_th_errors)),
];

// ── PyInstance Methods ────────────────────────────────────────────────────────────────────

fn py_inst_flush(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyInstanceData>(&self_) else {
        return Ok(int_val(0));
    };
    let mut runtime = data.runtime.borrow_mut();
    let count = match &data.host {
        HostBinding::Test(h) => {
            let mut host = h.borrow_mut();
            runtime.flush_dirty(vm, &mut *host)
        }
        HostBinding::Script(h, target) => {
            let mut host = h.borrow_mut();
            let c = runtime.flush_dirty(vm, &mut *host);
            host.drain_to_script(vm, *target)?;
            c
        }
    };
    Ok(int_val(count as i64))
}

fn py_inst_unmount(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyInstanceData>(&self_) else {
        return Ok(Value::NONE);
    };
    let mut runtime = data.runtime.borrow_mut();
    match &data.host {
        HostBinding::Test(h) => {
            let mut host = h.borrow_mut();
            runtime.unmount(vm, data.id, &mut *host);
        }
        HostBinding::Script(h, target) => {
            let mut host = h.borrow_mut();
            runtime.unmount(vm, data.id, &mut *host);
            host.drain_to_script(vm, *target)?;
        }
    }
    Ok(Value::NONE)
}

fn py_inst_reload(rt: &mut Rt, self_: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<PyInstanceData>(&self_) else {
        return string::from_str(&mut vm.rt, "unchanged");
    };
    let new_src = args
        .first()
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let mut runtime = data.runtime.borrow_mut();
    let path = runtime
        .instances
        .get(&data.id)
        .map(|i| i.path.clone())
        .unwrap_or_else(|| "<reload.sui>".to_owned());
    let tier = match &data.host {
        HostBinding::Test(h) => {
            let mut host = h.borrow_mut();
            runtime.reload(vm, &path, &new_src, &mut *host)
        }
        HostBinding::Script(h, target) => {
            let mut host = h.borrow_mut();
            let t = runtime.reload(vm, &path, &new_src, &mut *host);
            host.drain_to_script(vm, *target)?;
            t
        }
    };
    string::from_str(&mut vm.rt, tier_name(tier.tier))
}

fn py_inst_id(_rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let id = native::get::<PyInstanceData>(&self_).map_or(0, |d| i64::from(d.id.0));
    Ok(int_val(id))
}

static PY_INSTANCE_METHODS: &[MethodDef] = &[
    MethodDef::method("flush", NativeFn::Keywords(py_inst_flush)),
    MethodDef::method("unmount", NativeFn::Keywords(py_inst_unmount)),
    MethodDef::method("reload", NativeFn::Keywords(py_inst_reload)),
    MethodDef::method("id", NativeFn::Keywords(py_inst_id)),
];

fn tier_name(tier: ReloadTier) -> &'static str {
    match tier {
        ReloadTier::Unchanged => "unchanged",
        ReloadTier::StyleOnly => "style_only",
        ReloadTier::Template => "template",
        ReloadTier::Script => "script",
        ReloadTier::ErrorPreserved => "error_preserved",
    }
}

// ── `x2.ui` Module Functions ──────────────────────────────────────────────────────────────

fn mount_impl(
    vm: &mut VmThread,
    comp_val: Value,
    host_val: Value,
    props_val: Value,
) -> PyResult<Value> {
    let props = props_dict_to_map(vm, props_val);
    let compiled = if let Some(c) = extract_compiled_sui(comp_val) {
        c
    } else if let Some(s) = Gc::<Str>::exact(comp_val) {
        let src = s.to_string();
        compile_sui("<inline.sui>", &src)
            .map_err(|e| vm.rt.raise(Exc::SyntaxError, format_args!("{e}")))?
    } else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("x2.ui.mount expected a SuiComponent or .sui source string"),
        ));
    };

    let inst_ty = ensure_type(vm, &PY_INSTANCE_TYPE, "Instance", PY_INSTANCE_METHODS)?;

    // Case 1: Built-in `TestHost` (or `None` -> default TestHost).
    if host_val.is_none() || native::get::<PyTestHostData>(&host_val).is_some() {
        let (host, runtime) = if let Some(th) = native::get::<PyTestHostData>(&host_val) {
            (Rc::clone(&th.host), Rc::clone(&th.runtime))
        } else {
            default_py_env()
        };
        let root = host.borrow().root();
        let id = {
            let mut h = host.borrow_mut();
            let mut r = runtime.borrow_mut();
            r.mount_compiled(vm, compiled, &mut *h, root, &props)
                .map_err(|msg| vm.rt.raise(Exc::RuntimeError, format_args!("{msg}")))?
        };
        return native::alloc(
            &mut vm.rt,
            inst_ty,
            PyInstanceData {
                id,
                runtime,
                host: HostBinding::Test(host),
            },
        );
    }

    // Case 2: Custom Python host object bridged via `ScriptHost`.
    let script_host = Rc::new(RefCell::new(ScriptHost::new()));
    let runtime = Rc::new(RefCell::new(SuiRuntime::new()));
    let root = script_host.borrow().root();
    let id = {
        let mut h = script_host.borrow_mut();
        let mut r = runtime.borrow_mut();
        let id = r
            .mount_compiled(vm, compiled, &mut *h, root, &props)
            .map_err(|msg| vm.rt.raise(Exc::RuntimeError, format_args!("{msg}")))?;
        h.drain_to_script(vm, host_val)?;
        id
    };
    native::alloc(
        &mut vm.rt,
        inst_ty,
        PyInstanceData {
            id,
            runtime,
            host: HostBinding::Script(script_host, host_val),
        },
    )
}

fn py_ui_compile(rt: &mut Rt, _self: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let path = kwarg_or_pos(args, names, 0, "path")
        .map(|v| value_to_plain_string(vm, v))
        .unwrap_or_else(|| "<inline.sui>".to_owned());
    let src = kwarg_or_pos(args, names, 1, "source")
        .map(|v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let compiled = compile_sui(&path, &src)
        .map_err(|e| vm.rt.raise(Exc::SyntaxError, format_args!("{e}")))?;
    new_sui_component(vm, compiled)
}

fn py_ui_load_file(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let path = args
        .first()
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let src = std::fs::read_to_string(&path)
        .map_err(|e| vm.rt.raise(Exc::OSError, format_args!("cannot read {path}: {e}")))?;
    let compiled = compile_sui(&path, &src)
        .map_err(|e| vm.rt.raise(Exc::SyntaxError, format_args!("{e}")))?;
    new_sui_component(vm, compiled)
}

fn py_ui_mount(rt: &mut Rt, _self: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let comp = kwarg_or_pos(args, names, 0, "component").unwrap_or(Value::NONE);
    let host = kwarg_or_pos(args, names, 1, "host").unwrap_or(Value::NONE);
    let props = kwarg_or_pos(args, names, 2, "props").unwrap_or(Value::NONE);
    mount_impl(vm, comp, host, props)
}

fn py_ui_flush(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if let Some(&arg) = args.first() {
        if native::get::<PyInstanceData>(&arg).is_some() {
            return py_inst_flush(&mut vm.rt, arg, &[], Value::NONE);
        }
        if let Some(th) = native::get::<PyTestHostData>(&arg) {
            let mut h = th.host.borrow_mut();
            let mut r = th.runtime.borrow_mut();
            let c = r.flush_dirty(vm, &mut *h);
            return Ok(int_val(c as i64));
        }
    }
    let (host, runtime) = default_py_env();
    let mut h = host.borrow_mut();
    let mut r = runtime.borrow_mut();
    let c = r.flush_dirty(vm, &mut *h);
    Ok(int_val(c as i64))
}

fn py_ui_hot_reload(rt: &mut Rt, _self: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let path = kwarg_or_pos(args, names, 0, "path")
        .map(|v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let new_src = kwarg_or_pos(args, names, 1, "source")
        .map(|v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let host_arg = kwarg_or_pos(args, names, 2, "host").unwrap_or(Value::NONE);

    let (host, runtime) = if let Some(th) = native::get::<PyTestHostData>(&host_arg) {
        (Rc::clone(&th.host), Rc::clone(&th.runtime))
    } else {
        default_py_env()
    };
    let mut h = host.borrow_mut();
    let mut r = runtime.borrow_mut();
    let tier = r.reload(vm, &path, &new_src, &mut *h);
    string::from_str(&mut vm.rt, tier_name(tier.tier))
}

fn py_ui_render_to_string(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let comp = kwarg_or_pos(args, names, 0, "component").unwrap_or(Value::NONE);
    let props_val = kwarg_or_pos(args, names, 1, "props").unwrap_or(Value::NONE);
    let props = props_dict_to_map(vm, props_val);

    let compiled = if let Some(c) = extract_compiled_sui(comp) {
        c
    } else if let Some(s) = Gc::<Str>::exact(comp) {
        let src = s.to_string();
        compile_sui("<inline.sui>", &src)
            .map_err(|e| vm.rt.raise(Exc::SyntaxError, format_args!("{e}")))?
    } else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("render_to_string expected a SuiComponent or source string"),
        ));
    };

    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();
    runtime
        .mount_compiled(vm, compiled, &mut host, root, &props)
        .map_err(|msg| vm.rt.raise(Exc::RuntimeError, format_args!("{msg}")))?;
    let html = host.to_html();
    string::from_str(&mut vm.rt, &html)
}

fn py_ui_test_host(rt: &mut Rt, _self: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = ensure_type(vm, &PY_TEST_HOST_TYPE, "TestHost", PY_TEST_HOST_METHODS)?;
    native::alloc(
        &mut vm.rt,
        ty,
        PyTestHostData {
            host: Rc::new(RefCell::new(TestHost::new())),
            runtime: Rc::new(RefCell::new(SuiRuntime::new())),
        },
    )
}

fn py_ui_publish(_rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let obj = args.first().copied().unwrap_or(Value::NONE);
    let host_arg = args.get(1).copied().unwrap_or(Value::NONE);
    let runtime = if let Some(th) = native::get::<PyTestHostData>(&host_arg) {
        Rc::clone(&th.runtime)
    } else {
        default_py_env().1
    };
    let notified = runtime.borrow().publish_object(obj);
    Ok(Value::from_bool(notified))
}

fn py_ui_inspect(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let runtime = args
        .first()
        .and_then(|v| native::get::<PyTestHostData>(v).map(|th| Rc::clone(&th.runtime)))
        .unwrap_or_else(|| default_py_env().1);
    let snap = runtime.borrow().inspect();
    let d_val = dict::new(rt)?;
    let d = Gc::<Dict>::exact(d_val).expect("dict");
    let entries = [
        ("mounted_instances", snap.mounted_instances as i64),
        ("active_slots", snap.active_slots as i64),
        ("active_blocks", snap.active_blocks as i64),
        ("flush_count", snap.flush_count as i64),
        ("memo_hits", snap.memo_stats.hits as i64),
        ("memo_skips", snap.memo_stats.unchanged_skips as i64),
        ("memo_evaluations", snap.memo_stats.evaluations as i64),
        ("pubsub_topics", snap.pubsub_stats.topics as i64),
        ("pubsub_subscriptions", snap.pubsub_stats.total_subscriptions as i64),
        ("pubsub_publishes", snap.pubsub_stats.publish_count as i64),
    ];
    for (name, val) in entries {
        let k = intern::intern_static(rt, name)?;
        dict::setitem(rt, d, k, int_val(val))?;
    }
    Ok(d_val)
}

static PY_UI_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("compile", NativeFn::Keywords(py_ui_compile)),
    MethodDef::method("load_file", NativeFn::Keywords(py_ui_load_file)),
    MethodDef::method("mount", NativeFn::Keywords(py_ui_mount)),
    MethodDef::method("flush", NativeFn::Keywords(py_ui_flush)),
    MethodDef::method("hot_reload", NativeFn::Keywords(py_ui_hot_reload)),
    MethodDef::method("render_to_string", NativeFn::Keywords(py_ui_render_to_string)),
    MethodDef::method("TestHost", NativeFn::Keywords(py_ui_test_host)),
    MethodDef::method("publish", NativeFn::Keywords(py_ui_publish)),
    MethodDef::method("inspect", NativeFn::Keywords(py_ui_inspect)),
];

/// Builds the Python `x2.ui` (`_x2_ui`) native module.
///
/// # Errors
/// Propagates VM allocation errors.
pub fn python_ui_module(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "x2.ui")?;
    let m = module::new(&mut vm.rt, name)?;
    let val = m.value(&vm.rt);
    let ns = module::namespace(m);

    for def in PY_UI_FUNCTIONS {
        let k = intern::intern_static(&mut vm.rt, def.name)?;
        let f = descr::new_native_function(&mut vm.rt, def, val)?;
        dict::setitem(&mut vm.rt, ns, k, f)?;
    }

    let comp_ty = ensure_type(vm, &SUI_COMPONENT_TYPE, "SuiComponent", SUI_COMPONENT_METHODS)?;
    let comp_ty_val = comp_ty.value(&vm.rt);
    let ck = intern::intern_static(&mut vm.rt, "SuiComponent")?;
    dict::setitem(&mut vm.rt, ns, ck, comp_ty_val)?;

    Ok(val)
}

/// Builds the top-level Python `x2` package module exposing `x2.ui`.
///
/// # Errors
/// Propagates VM allocation errors.
pub fn python_x2_package(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "x2")?;
    let m = module::new(&mut vm.rt, name)?;
    let val = m.value(&vm.rt);
    let ns = module::namespace(m);

    let ui_mod = python_ui_module(vm)?;
    let ui_key = intern::intern_static(&mut vm.rt, "ui")?;
    dict::setitem(&mut vm.rt, ns, ui_key, ui_mod)?;

    // Mark `x2` as a package with empty `__path__` so `import x2.ui` / `from x2.ui import ...` works.
    let path_key = intern::intern_static(&mut vm.rt, "__path__")?;
    let empty_path = list::from_slice(&mut vm.rt, &[])?;
    dict::setitem(&mut vm.rt, ns, path_key, empty_path)?;

    // Also register `x2.ui` directly in `sys.modules`.
    let sys_name = intern::intern_static(&mut vm.rt, "sys")?;
    let mods_key = intern::intern_static(&mut vm.rt, "modules")?;
    if let Ok(sys_mod) = import::import_module(vm, sys_name)
        && let Ok(modules_val) = objects::attribute::getattr(&mut vm.rt, sys_mod, mods_key)
        && let Some(mods) = Gc::<Dict>::exact(modules_val)
    {
        let full_key = string::from_str(&mut vm.rt, "x2.ui")?;
        dict::setitem(&mut vm.rt, mods, full_key, ui_mod)?;
    }

    Ok(val)
}

// ── Python `.sui` Import Hook (`sys.meta_path`) ───────────────────────────────────────────

fn finder_find_spec(rt: &mut Rt, self_: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let fullname = args
        .first()
        .map(|&v| value_to_plain_string(vm, v))
        .unwrap_or_default();
    let search_path = args.get(1).copied().unwrap_or(Value::NONE);

    let rel_name = fullname.rsplit('.').next().unwrap_or(&fullname);
    let filename = format!("{rel_name}.sui");

    let mut dirs: Vec<String> = Vec::new();
    if let Some(plist) = Gc::<List>::exact(search_path) {
        for i in 0..list::len(plist) {
            if let Some(item) = list::item_at(plist, i) {
                dirs.push(value_to_plain_string(vm, item));
            }
        }
    } else {
        // Fallback to `sys.path`.
        let sys_name = intern::intern_static(&mut vm.rt, "sys")?;
        let path_attr = intern::intern_static(&mut vm.rt, "path")?;
        if let Ok(sys_mod) = import::import_module(vm, sys_name)
            && let Ok(sp) = objects::attribute::getattr(&mut vm.rt, sys_mod, path_attr)
            && let Some(plist) = Gc::<List>::exact(sp)
        {
            for i in 0..list::len(plist) {
                if let Some(item) = list::item_at(plist, i) {
                    dirs.push(value_to_plain_string(vm, item));
                }
            }
        }
    }

    for dir in dirs {
        let base = if dir.is_empty() { "." } else { dir.as_str() };
        let candidate = Path::new(base).join(&filename);
        if candidate.is_file() {
            let origin = candidate.to_string_lossy().into_owned();
            // Build a lightweight ModuleSpec-compatible object with zero stdlib dependency
            // (works even in minimal / wasm32 interpreters without `importlib` on disk).
            let spec_name = intern::intern_static(&mut vm.rt, "_sui_spec")?;
            let spec_mod = module::new(&mut vm.rt, spec_name)?;
            let ns = module::namespace(spec_mod);
            let name_k = intern::intern_static(&mut vm.rt, "name")?;
            let loader_k = intern::intern_static(&mut vm.rt, "loader")?;
            let origin_k = intern::intern_static(&mut vm.rt, "origin")?;
            let has_loc_k = intern::intern_static(&mut vm.rt, "has_location")?;
            let submod_k = intern::intern_static(&mut vm.rt, "submodule_search_locations")?;
            let cached_k = intern::intern_static(&mut vm.rt, "cached")?;
            let parent_k = intern::intern_static(&mut vm.rt, "parent")?;
            let state_k = intern::intern_static(&mut vm.rt, "loader_state")?;

            let name_v = string::from_str(&mut vm.rt, &fullname)?;
            let origin_v = string::from_str(&mut vm.rt, &origin)?;
            let parent_str = fullname
                .rsplit_once('.')
                .map_or("", |(p, _)| p);
            let parent_v = string::from_str(&mut vm.rt, parent_str)?;

            dict::setitem(&mut vm.rt, ns, name_k, name_v)?;
            dict::setitem(&mut vm.rt, ns, loader_k, self_)?;
            dict::setitem(&mut vm.rt, ns, origin_k, origin_v)?;
            dict::setitem(&mut vm.rt, ns, has_loc_k, Value::TRUE)?;
            dict::setitem(&mut vm.rt, ns, submod_k, Value::NONE)?;
            dict::setitem(&mut vm.rt, ns, cached_k, Value::NONE)?;
            dict::setitem(&mut vm.rt, ns, parent_k, parent_v)?;
            dict::setitem(&mut vm.rt, ns, state_k, Value::NONE)?;
            return Ok(spec_mod.value(&vm.rt));
        }
    }
    Ok(Value::NONE)
}

fn finder_create_module(
    _rt: &mut Rt,
    _self: Value,
    _args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    Ok(Value::NONE)
}

fn finder_exec_module(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mod_val = args.first().copied().unwrap_or(Value::NONE);
    let file_attr = intern::intern_static(&mut vm.rt, "__file__")?;
    let origin = objects::attribute::getattr(&mut vm.rt, mod_val, file_attr)
        .map(|v| value_to_plain_string(vm, v))
        .unwrap_or_default();

    let src = std::fs::read_to_string(&origin)
        .map_err(|e| vm.rt.raise(Exc::OSError, format_args!("cannot read {origin}: {e}")))?;
    let compiled = compile_sui(&origin, &src)
        .map_err(|e| vm.rt.raise(Exc::SyntaxError, format_args!("{e}")))?;
    let comp_val = new_sui_component(vm, compiled)?;

    let ns = if let Some(m) = Gc::<module::Module>::downcast(mod_val) {
        module::namespace(m)
    } else {
        return Ok(Value::NONE);
    };
    let ck = intern::intern_static(&mut vm.rt, "Component")?;
    dict::setitem(&mut vm.rt, ns, ck, comp_val)?;
    let dk = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, dk, comp_val)?;

    // Also bind `.mount` and `.render_to_html` directly on the module for ergonomic use!
    let mk = intern::intern_static(&mut vm.rt, "mount")?;
    let mount_fn = descr::new_native_function(&mut vm.rt, &SUI_COMPONENT_METHODS[3], comp_val)?;
    dict::setitem(&mut vm.rt, ns, mk, mount_fn)?;

    let rk = intern::intern_static(&mut vm.rt, "render_to_html")?;
    let render_fn = descr::new_native_function(&mut vm.rt, &SUI_COMPONENT_METHODS[1], comp_val)?;
    dict::setitem(&mut vm.rt, ns, rk, render_fn)?;

    Ok(Value::NONE)
}

static PY_SUI_FINDER_METHODS: &[MethodDef] = &[
    MethodDef::method("find_spec", NativeFn::Keywords(finder_find_spec)),
    MethodDef::method("create_module", NativeFn::Keywords(finder_create_module)),
    MethodDef::method("exec_module", NativeFn::Keywords(finder_exec_module)),
];

/// Installs the `.sui` import hook on Python's `sys.meta_path` (idempotent).
///
/// # Errors
/// Propagates VM allocation errors.
pub fn install_python_sui_import_hook(vm: &mut VmThread) -> PyResult<()> {
    let sys_name = intern::intern_static(&mut vm.rt, "sys")?;
    let Ok(sys_mod) = import::import_module(vm, sys_name) else {
        return Ok(());
    };
    let mp_key = intern::intern_static(&mut vm.rt, "meta_path")?;
    let Ok(meta_path) = objects::attribute::getattr(&mut vm.rt, sys_mod, mp_key) else {
        return Ok(());
    };
    let Some(mp_list) = Gc::<List>::exact(meta_path) else {
        return Ok(());
    };

    // Avoid duplicate registration.
    for i in 0..list::len(mp_list) {
        if let Some(item) = list::item_at(mp_list, i)
            && native::get::<SuiMetaFinderData>(&item).is_some()
        {
            return Ok(());
        }
    }

    let ty = ensure_type(
        vm,
        &PY_SUI_FINDER_TYPE,
        "SuiMetaPathFinder",
        PY_SUI_FINDER_METHODS,
    )?;
    let finder = native::alloc(&mut vm.rt, ty, SuiMetaFinderData)?;
    list::append(&mut vm.rt, mp_list, finder)?;
    Ok(())
}

// ── JS `.sui` File Loader ─────────────────────────────────────────────────────────────────

/// Loads a `.sui` file for JavaScript/TypeScript `import Foo from "./foo.sui"`, returning
/// a dict of exports (`default`, `Component`, `path`).
///
/// # Errors
/// Raises `OSError` / `SyntaxError` if reading or compiling the `.sui` file fails.
pub fn load_sui_js_module(vm: &mut VmThread, path: &Path) -> PyResult<Value> {
    let path_str = path.to_string_lossy().into_owned();
    let src = std::fs::read_to_string(path)
        .map_err(|e| vm.rt.raise(Exc::OSError, format_args!("cannot read {path_str}: {e}")))?;
    let compiled = compile_sui(&path_str, &src)
        .map_err(|e| vm.rt.raise(Exc::SyntaxError, format_args!("{e}")))?;
    let comp = new_sui_component(vm, compiled)?;

    let ns_val = dict::new(&mut vm.rt)?;
    let ns = Gc::<Dict>::exact(ns_val).expect("fresh dict");
    let dk = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, dk, comp)?;
    let ck = intern::intern_static(&mut vm.rt, "Component")?;
    dict::setitem(&mut vm.rt, ns, ck, comp)?;
    let pk = intern::intern_static(&mut vm.rt, "path")?;
    let pv = string::from_str(&mut vm.rt, &path_str)?;
    dict::setitem(&mut vm.rt, ns, pk, pv)?;
    let _ = take_vm_error; // keep import clean
    Ok(ns_val)
}
