//! [`ScriptHost`]: bridges any Python or JavaScript/TypeScript object to [`UiHost`].
//!
//! A script object can implement any subset of the [`UiHost`] methods (`create_element`,
//! `create_text`, `create_icon`, `append`, `insert_before`, `remove`, `set_text`, `set_attr`,
//! `toggle_class`, `set_style`, `sync_input_value`, `bind_event`, `mount_sheet`,
//! `replace_sheet`, `provide_context`, `request_flush`, etc., in snake_case or camelCase).
//!
//! To avoid mutably aliasing `VmThread` during Rust reconciliation, `ScriptHost` records host
//! mutations in order and replays them into the target script object on [`ScriptHost::drain_to_script`],
//! while mirroring tree structure and context locally so `read_context` and `to_html` work
//! synchronously.

use std::collections::HashMap;

use abi::Value;
use objects::{attribute, call as object_call, intern, string};
use vm::VmThread;

use crate::host::{
    ErrorDiagnostic, EventSpec, HandlerId, HostNode, HostValue, InputSync, LayoutCbId, SheetId,
    ShortcutClaim, TimerId, UiHost,
};
use crate::hosts::memory::TestHost;

/// One recorded mutation queued for replay into a Python or JS/TS host object.
#[derive(Clone, Debug)]
pub enum ScriptHostOp {
    /// `create_element(tag) -> node`
    CreateElement(HostNode, String),
    /// `create_text(text) -> node`
    CreateText(HostNode, String),
    /// `create_icon(name) -> node`
    CreateIcon(HostNode, String),
    /// `append(parent, child)`
    Append(HostNode, HostNode),
    /// `insert_before(parent, child, before)`
    InsertBefore(HostNode, HostNode, HostNode),
    /// `remove(node)`
    Remove(HostNode),
    /// `set_text(node, text)`
    SetText(HostNode, String),
    /// `set_attr(node, name, value_or_none)`
    SetAttr(HostNode, String, Option<String>),
    /// `toggle_class(node, class, on)`
    ToggleClass(HostNode, String, bool),
    /// `set_style(node, prop, value_or_none)`
    SetStyle(HostNode, String, Option<String>),
    /// `sync_input_value(node, value)`
    SyncInputValue(HostNode, String),
    /// `bind_event(node, event, handler_id)`
    BindEvent(HostNode, String, HandlerId),
    /// `mount_sheet(scope, css)`
    MountSheet(SheetId, String, String),
    /// `replace_sheet(sheet_id, css)`
    ReplaceSheet(SheetId, String),
    /// `request_flush()`
    RequestFlush,
}

/// Bridges a Python or JS/TS object into [`UiHost`].
#[derive(Clone, Debug)]
pub struct ScriptHost {
    mirror: TestHost,
    pending: Vec<ScriptHostOp>,
    /// Maps Rust [`HostNode`] IDs to the script object's returned node handles (populated by
    /// [`Self::drain_to_script`]).
    node_handles: HashMap<HostNode, Value>,
}

impl Default for ScriptHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptHost {
    /// Creates a new `ScriptHost`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mirror: TestHost::new(),
            pending: Vec::new(),
            node_handles: HashMap::new(),
        }
    }

    /// Root container node.
    #[must_use]
    pub const fn root(&self) -> HostNode {
        self.mirror.root()
    }

    /// Underlying in-memory mirror (for `to_html()` or event inspection).
    #[must_use]
    pub const fn mirror(&self) -> &TestHost {
        &self.mirror
    }

    /// Mutable reference to the underlying mirror.
    pub const fn mirror_mut(&mut self) -> &mut TestHost {
        &mut self.mirror
    }

    /// Registers a script-side root handle for `HostNode(0)` (optional; defaults to `0`).
    pub fn set_root_handle(&mut self, handle: Value) {
        self.node_handles.insert(self.mirror.root(), handle);
    }

    /// Replays all queued operations into the Python or JS/TS `target` host object.
    pub fn drain_to_script(&mut self, vm: &mut VmThread, target: Value) -> objects::PyResult<()> {
        let ops = core::mem::take(&mut self.pending);
        for op in ops {
            match op {
                ScriptHostOp::CreateElement(id, tag) => {
                    let s = string::from_str(&mut vm.rt, &tag)?;
                    let res = call_host_method(vm, target, "create_element", "createElement", &[s])?
                        .unwrap_or_else(|| Value::int(id.0 as i64).unwrap_or(Value::NONE));
                    self.node_handles.insert(id, res);
                }
                ScriptHostOp::CreateText(id, text) => {
                    let s = string::from_str(&mut vm.rt, &text)?;
                    let res = call_host_method(vm, target, "create_text", "createText", &[s])?
                        .unwrap_or_else(|| Value::int(id.0 as i64).unwrap_or(Value::NONE));
                    self.node_handles.insert(id, res);
                }
                ScriptHostOp::CreateIcon(id, name) => {
                    let s = string::from_str(&mut vm.rt, &name)?;
                    let res = call_host_method(vm, target, "create_icon", "createIcon", &[s])?
                        .unwrap_or_else(|| Value::int(id.0 as i64).unwrap_or(Value::NONE));
                    self.node_handles.insert(id, res);
                }
                ScriptHostOp::Append(parent, child) => {
                    let p = self.handle_of(parent);
                    let c = self.handle_of(child);
                    let _ = call_host_method(vm, target, "append", "append", &[p, c])?;
                }
                ScriptHostOp::InsertBefore(parent, child, before) => {
                    let p = self.handle_of(parent);
                    let c = self.handle_of(child);
                    let b = self.handle_of(before);
                    let _ = call_host_method(vm, target, "insert_before", "insertBefore", &[p, c, b])?;
                }
                ScriptHostOp::Remove(node) => {
                    let n = self.handle_of(node);
                    let _ = call_host_method(vm, target, "remove", "remove", &[n])?;
                }
                ScriptHostOp::SetText(node, text) => {
                    let n = self.handle_of(node);
                    let s = string::from_str(&mut vm.rt, &text)?;
                    let _ = call_host_method(vm, target, "set_text", "setText", &[n, s])?;
                }
                ScriptHostOp::SetAttr(node, name, value) => {
                    let n = self.handle_of(node);
                    let k = string::from_str(&mut vm.rt, &name)?;
                    let v = match value {
                        Some(v) => string::from_str(&mut vm.rt, &v)?,
                        None => Value::NONE,
                    };
                    let _ = call_host_method(vm, target, "set_attr", "setAttr", &[n, k, v])?;
                }
                ScriptHostOp::ToggleClass(node, class, on) => {
                    let n = self.handle_of(node);
                    let c = string::from_str(&mut vm.rt, &class)?;
                    let b = Value::from_bool(on);
                    let _ = call_host_method(vm, target, "toggle_class", "toggleClass", &[n, c, b])?;
                }
                ScriptHostOp::SetStyle(node, prop, value) => {
                    let n = self.handle_of(node);
                    let p = string::from_str(&mut vm.rt, &prop)?;
                    let v = match value {
                        Some(v) => string::from_str(&mut vm.rt, &v)?,
                        None => Value::NONE,
                    };
                    let _ = call_host_method(vm, target, "set_style", "setStyle", &[n, p, v])?;
                }
                ScriptHostOp::SyncInputValue(node, value) => {
                    let n = self.handle_of(node);
                    let v = string::from_str(&mut vm.rt, &value)?;
                    let _ = call_host_method(vm, target, "sync_input_value", "syncInputValue", &[n, v])?;
                }
                ScriptHostOp::BindEvent(node, event, handler) => {
                    let n = self.handle_of(node);
                    let ev = string::from_str(&mut vm.rt, &event)?;
                    let hid = Value::int(handler.0 as i64).unwrap_or(Value::NONE);
                    let _ = call_host_method(vm, target, "bind_event", "bindEvent", &[n, ev, hid])?;
                }
                ScriptHostOp::MountSheet(_id, scope, css) => {
                    let s = string::from_str(&mut vm.rt, &scope)?;
                    let c = string::from_str(&mut vm.rt, &css)?;
                    let _ = call_host_method(vm, target, "mount_sheet", "mountSheet", &[s, c])?;
                }
                ScriptHostOp::ReplaceSheet(id, css) => {
                    let sid = Value::int(id.0 as i64).unwrap_or(Value::NONE);
                    let c = string::from_str(&mut vm.rt, &css)?;
                    let _ = call_host_method(vm, target, "replace_sheet", "replaceSheet", &[sid, c])?;
                }
                ScriptHostOp::RequestFlush => {
                    let _ = call_host_method(vm, target, "request_flush", "requestFlush", &[])?;
                }
            }
        }
        Ok(())
    }

    fn handle_of(&self, node: HostNode) -> Value {
        self.node_handles
            .get(&node)
            .copied()
            .unwrap_or_else(|| Value::int(node.0 as i64).unwrap_or(Value::NONE))
    }
}

fn call_host_method(
    vm: &mut VmThread,
    target: Value,
    py_name: &str,
    js_name: &str,
    args: &[Value],
) -> objects::PyResult<Option<Value>> {
    // Try Python snake_case attribute, then JS camelCase attribute / dict property.
    let py_key = intern::intern_static(&mut vm.rt, py_name)?;
    if let Some(method) = attribute::getattr_opt(&mut vm.rt, target, py_key)?
        && !method.is_none()
        && !method.is_undefined()
    {
        return object_call::call(&mut vm.rt, method, args, Value::NONE).map(Some);
    }
    if py_name != js_name {
        let js_key = intern::intern_static(&mut vm.rt, js_name)?;
        if let Some(method) = attribute::getattr_opt(&mut vm.rt, target, js_key)?
            && !method.is_none()
            && !method.is_undefined()
        {
            return object_call::call(&mut vm.rt, method, args, Value::NONE).map(Some);
        }
        if let Some(d) = vm::js_runtime::exact_property_dict(&vm.rt, target)
            .or_else(|| objects::Gc::<objects::dict::Dict>::exact(target))
        {
            if let Ok(Some(val)) = objects::dict::lookup(&mut vm.rt, d, js_key)
                && !val.is_undefined()
                && !val.is_none()
            {
                return object_call::call(&mut vm.rt, val, args, Value::NONE).map(Some);
            }
            if let Ok(Some(val)) = objects::dict::lookup(&mut vm.rt, d, py_key)
                && !val.is_undefined()
                && !val.is_none()
            {
                return object_call::call(&mut vm.rt, val, args, Value::NONE).map(Some);
            }
        }
    } else if let Some(d) = vm::js_runtime::exact_property_dict(&vm.rt, target)
        .or_else(|| objects::Gc::<objects::dict::Dict>::exact(target))
    {
        if let Ok(Some(val)) = objects::dict::lookup(&mut vm.rt, d, py_key)
            && !val.is_undefined()
            && !val.is_none()
        {
            return object_call::call(&mut vm.rt, val, args, Value::NONE).map(Some);
        }
    }
    Ok(None)
}

impl UiHost for ScriptHost {
    fn create_element(&mut self, tag: &str) -> HostNode {
        let id = self.mirror.create_element(tag);
        self.pending
            .push(ScriptHostOp::CreateElement(id, tag.to_owned()));
        id
    }

    fn create_text(&mut self, text: &str) -> HostNode {
        let id = self.mirror.create_text(text);
        self.pending
            .push(ScriptHostOp::CreateText(id, text.to_owned()));
        id
    }

    fn create_icon(&mut self, name: &str) -> HostNode {
        let id = self.mirror.create_icon(name);
        self.pending
            .push(ScriptHostOp::CreateIcon(id, name.to_owned()));
        id
    }

    fn append(&mut self, parent: HostNode, child: HostNode) {
        self.mirror.append(parent, child);
        self.pending.push(ScriptHostOp::Append(parent, child));
    }

    fn insert_before(&mut self, parent: HostNode, child: HostNode, before: HostNode) {
        self.mirror.insert_before(parent, child, before);
        self.pending
            .push(ScriptHostOp::InsertBefore(parent, child, before));
    }

    fn remove(&mut self, node: HostNode) {
        self.mirror.remove(node);
        self.pending.push(ScriptHostOp::Remove(node));
    }

    fn set_text(&mut self, node: HostNode, text: &str) {
        self.mirror.set_text(node, text);
        self.pending
            .push(ScriptHostOp::SetText(node, text.to_owned()));
    }

    fn set_attr(&mut self, node: HostNode, name: &str, value: Option<&str>) {
        self.mirror.set_attr(node, name, value);
        self.pending.push(ScriptHostOp::SetAttr(
            node,
            name.to_owned(),
            value.map(ToOwned::to_owned),
        ));
    }

    fn toggle_class(&mut self, node: HostNode, class: &str, on: bool) {
        self.mirror.toggle_class(node, class, on);
        self.pending
            .push(ScriptHostOp::ToggleClass(node, class.to_owned(), on));
    }

    fn set_style(&mut self, node: HostNode, prop: &str, value: Option<&str>) {
        self.mirror.set_style(node, prop, value);
        self.pending.push(ScriptHostOp::SetStyle(
            node,
            prop.to_owned(),
            value.map(ToOwned::to_owned),
        ));
    }

    fn sync_input_value(&mut self, node: HostNode, value: &str, mode: InputSync) {
        self.mirror.sync_input_value(node, value, mode);
        self.pending
            .push(ScriptHostOp::SyncInputValue(node, value.to_owned()));
    }

    fn bind_event(&mut self, node: HostNode, spec: EventSpec, handler: HandlerId) {
        let ev = spec.event.clone();
        self.mirror.bind_event(node, spec, handler);
        self.pending.push(ScriptHostOp::BindEvent(node, ev, handler));
    }

    fn bind_shortcut(&mut self, scope_root: HostNode, claim: ShortcutClaim, handler: HandlerId) {
        self.mirror.bind_shortcut(scope_root, claim, handler);
    }

    fn mount_sheet(&mut self, scope: &str, css: &str) -> Result<SheetId, String> {
        let id = self.mirror.mount_sheet(scope, css)?;
        self.pending
            .push(ScriptHostOp::MountSheet(id, scope.to_owned(), css.to_owned()));
        Ok(id)
    }

    fn replace_sheet(&mut self, id: SheetId, css: &str) -> Result<(), String> {
        self.mirror.replace_sheet(id, css)?;
        self.pending
            .push(ScriptHostOp::ReplaceSheet(id, css.to_owned()));
        Ok(())
    }

    fn provide_context(&mut self, node: HostNode, key: &str, val: HostValue) {
        self.mirror.provide_context(node, key, val);
    }

    fn read_context(&self, node: HostNode, key: &str) -> Option<HostValue> {
        self.mirror.read_context(node, key)
    }

    fn report_error(&mut self, owner: HostNode, diag: &ErrorDiagnostic) {
        self.mirror.report_error(owner, diag);
    }

    fn schedule_after(&mut self, owner: HostNode, ms: f64, cb: TimerId) {
        self.mirror.schedule_after(owner, ms, cb);
    }

    fn schedule_after_layout(&mut self, owner: HostNode, cb: LayoutCbId) {
        self.mirror.schedule_after_layout(owner, cb);
    }

    fn request_flush(&mut self) {
        self.mirror.request_flush();
        self.pending.push(ScriptHostOp::RequestFlush);
    }
}
