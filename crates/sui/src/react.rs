//! Built-in React compatibility shim and `.tsx` / `.jsx` reconciler targeting [`UiHost`].
//!
//! Provides native JS module namespaces for:
//! - `"react"` (`useState`, `useReducer`, `useEffect`, `useLayoutEffect`, `useMemo`,
//!   `useCallback`, `useRef`, `useContext`, `createContext`, `useId`,
//!   `useSyncExternalStore`, `startTransition`, `memo`, `forwardRef`, `Fragment`,
//!   `createElement`, `cloneElement`, `isValidElement`, `Children`)
//! - `"react/jsx-runtime"` & `"react/jsx-dev-runtime"` (`jsx`, `jsxs`, `jsxDEV`, `Fragment`)
//! - `"react-dom/client"` (`createRoot`)
//! - `"react-dom"` (`createPortal`, `flushSync`)
//! - `"x2:ui"` (`mount`, `flush`, `hotReload`, `renderToString`, `publish`, `inspect`, `TestHost`)
//!
//! Elements reconcile directly onto [`UiHost`] nodes with LIS keyed diffing,
//! prop normalization (`className`, camelCase `style`, React event handlers, controlled
//! inputs, `ref`, `x2:*` directives), bidirectional `.sui` <-> `.tsx` nesting with shared
//! `Context`, automatic reactive subscription to passed heap objects (`Topic::Obj`), and
//! Fast Refresh state-preserving hot reload.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use abi::Value;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, descr, intern, typeops,
};
use vm::{TypeKey, VmThread, js_runtime};

use crate::ast::ScriptLang;
use crate::compile::compile_sui;
use crate::host::{
    DragSpec, DropSpec, EventModifiers, EventSpec, ExitSpec, FlipSpec, HandlerId, HostNode,
    HostValue, InputSync, RetentionMode, SwipeSpec, UiHost,
};
use crate::hosts::memory::TestHost;
use crate::memo::values_structurally_equal;
use crate::reactive::{ScriptDepInfo, SubscriberId, Topic, UiPubSub};
use crate::reconcile::{KeyedItem, longest_increasing_subsequence};
use crate::runtime::{
    HandlerKind, InstanceId, SubTarget, SuiInstance, SuiRuntime, host_value_to_value,
    invoke_callable, is_callable, is_truthy, take_vm_error, value_to_host_value,
    value_to_plain_string,
};

// ── Native TypeKeys ───────────────────────────────────────────────────────────────────────

static SUI_ELEMENT_TYPE: TypeKey = TypeKey::new("sui.ReactElement");
static REACT_SENTINEL_TYPE: TypeKey = TypeKey::new("sui.ReactSentinel");
static REACT_CONTEXT_TYPE: TypeKey = TypeKey::new("sui.ReactContext");
static REACT_PROVIDER_TYPE: TypeKey = TypeKey::new("sui.ReactContextProvider");
static REACT_MEMO_TYPE: TypeKey = TypeKey::new("sui.ReactMemo");
static REACT_FORWARD_REF_TYPE: TypeKey = TypeKey::new("sui.ReactForwardRef");
static SET_STATE_HANDLE_TYPE: TypeKey = TypeKey::new("sui.SetStateHandle");
static REACT_ROOT_HANDLE_TYPE: TypeKey = TypeKey::new("sui.ReactRootHandle");
static JS_TEST_HOST_TYPE: TypeKey = TypeKey::new("sui.JsTestHost");

static NEXT_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);

// ── Native React Object Definitions ───────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SentinelKind {
    Fragment,
    Portal,
}

struct ReactSentinelData {
    kind: SentinelKind,
}

// SAFETY: `ReactSentinelData` holds no GC `Value` references.
unsafe impl NativeObject for ReactSentinelData {
    fn trace(&self, _tracer: &mut Tracer) {}
}

struct SuiElementData {
    tag: Cell<Value>,
    props: Cell<Value>,
    key: Cell<Value>,
}

// SAFETY: Every GC `Value` field is visited in `trace`.
unsafe impl NativeObject for SuiElementData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.tag.get());
        tracer.value(self.props.get());
        tracer.value(self.key.get());
    }
}

struct ReactContextData {
    context_id: String,
    default_value: Cell<Value>,
    provider: Cell<Value>,
}

// SAFETY: Every GC `Value` field is visited in `trace`.
unsafe impl NativeObject for ReactContextData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.default_value.get());
        tracer.value(self.provider.get());
    }
}

struct ReactProviderData {
    context_id: String,
    default_value: Cell<Value>,
}

// SAFETY: Every GC `Value` field is visited in `trace`.
unsafe impl NativeObject for ReactProviderData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.default_value.get());
    }
}

struct ReactMemoData {
    component: Cell<Value>,
    compare: Cell<Value>,
}

// SAFETY: Every GC `Value` field is visited in `trace`.
unsafe impl NativeObject for ReactMemoData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.component.get());
        tracer.value(self.compare.get());
    }
}

struct ReactForwardRefData {
    render: Cell<Value>,
}

// SAFETY: Every GC `Value` field is visited in `trace`.
unsafe impl NativeObject for ReactForwardRefData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.render.get());
    }
}

struct SetStateHandleData {
    hooks_list: Cell<Value>,
    reducer: Cell<Value>,
    hook_index: usize,
    instance_id: u32,
    bus: Rc<RefCell<UiPubSub>>,
}

// SAFETY: Every GC `Value` field (`hooks_list`, `reducer`) is visited in `trace`.
unsafe impl NativeObject for SetStateHandleData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.hooks_list.get());
        tracer.value(self.reducer.get());
    }
}

struct ReactRootData {
    container: HostNode,
    mounted_instance: Cell<Option<InstanceId>>,
    host: Rc<RefCell<TestHost>>,
    runtime: Rc<RefCell<SuiRuntime>>,
}

// SAFETY: `ReactRootData` holds no GC `Value` references.
unsafe impl NativeObject for ReactRootData {
    fn trace(&self, _tracer: &mut Tracer) {}
}

struct JsTestHostData {
    host: Rc<RefCell<TestHost>>,
    runtime: Rc<RefCell<SuiRuntime>>,
}

// SAFETY: `JsTestHostData` holds no GC `Value` references.
unsafe impl NativeObject for JsTestHostData {
    fn trace(&self, _tracer: &mut Tracer) {}
}

// ── Hook Store & Active Render Context ────────────────────────────────────────────────────

/// Discriminant for validating hook signature stability across Fast Refresh reloads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HookKind {
    State,
    Reducer,
    Ref,
    Memo,
    Callback,
    Effect,
    LayoutEffect,
    Id,
    ExternalStore,
}

#[derive(Clone, Debug)]
struct PendingEffect {
    hook_index: usize,
    is_layout: bool,
}

/// Live mounted state of one React `.tsx` function component instance.
#[derive(Debug)]
pub(crate) struct ReactInstanceState {
    /// GC-rooted slot pointing to the component function (or `ReactMemo`/`ReactForwardRef`).
    pub func_root: usize,
    /// GC-rooted slot pointing to the current props dict/object.
    pub props_root: usize,
    /// GC-rooted slot pointing to the `List` storing hook states.
    pub hooks_list_root: usize,
    /// Recorded hook kinds for Fast Refresh compatibility checks.
    pub hook_kinds: Vec<HookKind>,
    /// Hook indices whose `useEffect` / `useLayoutEffect` setup needs to run after commit.
    pending_effects: Vec<PendingEffect>,
    /// Reactive subscriber for this React component (`SubTarget::ReactComponent`).
    pub subscriber: SubscriberId,
    /// Live reconciled VNode tree produced by the last render.
    pub tree: LiveVNode,
    /// Ancestor React Context bindings (`context_id -> root_slot`), inherited down the tree.
    pub context_values: HashMap<String, usize>,
}

impl ReactInstanceState {
    /// Returns the top-level [`HostNode`]s currently owned by this React component instance.
    #[must_use]
    pub fn root_nodes(&self) -> Vec<HostNode> {
        let mut out = Vec::new();
        self.tree.collect_root_nodes(&mut out);
        out
    }
}

/// Reconciled live virtual DOM node tree owned by a React component instance.
#[derive(Debug, Default)]
pub(crate) enum LiveVNode {
    /// Null / boolean / undefined / empty render output.
    #[default]
    Empty,
    /// Mounted host text node.
    Text {
        /// Host text node handle.
        node: HostNode,
        /// Last committed text content.
        text: String,
    },
    /// Mounted host element node.
    Element {
        /// Element tag name.
        tag: String,
        /// Host element handle.
        node: HostNode,
        /// Committed attributes (`name -> value`).
        attrs: BTreeMap<String, String>,
        /// Committed CSS classes.
        classes: Vec<String>,
        /// Committed inline styles (`kebab-prop -> value`).
        styles: BTreeMap<String, String>,
        /// Bound event handlers (`(event, HandlerId)`).
        handlers: Vec<(String, HandlerId)>,
        /// Reconciled keyed children.
        children: Vec<KeyedItem<LiveVNode>>,
        /// Whether this element is a form input (`input`/`textarea`/`select`).
        is_input: bool,
    },
    /// Transparent fragment wrapper.
    Fragment {
        /// Reconciled keyed children.
        children: Vec<KeyedItem<LiveVNode>>,
    },
    /// Portal rendering children into an alternate `container` [`HostNode`].
    Portal {
        /// Destination container node.
        container: HostNode,
        /// Reconciled keyed children inside `container`.
        children: Vec<KeyedItem<LiveVNode>>,
    },
    /// React Context provider scope.
    ContextProvider {
        /// Context identifier.
        context_id: String,
        /// GC root slot of the provided value.
        val_root: usize,
        /// Anchor host node carrying `provide_context`.
        anchor: HostNode,
        /// Reconciled keyed children.
        children: Vec<KeyedItem<LiveVNode>>,
    },
    /// Nested child component (either React function component or `.sui` `SuiComponent`).
    ChildComponent {
        /// Mounted child instance id.
        child_instance: InstanceId,
        /// GC root slot of the component function or `SuiComponent`.
        comp_root: usize,
        /// GC root slot of last rendered props (used for `React.memo` shallow checks).
        last_props_root: usize,
    },
}

impl LiveVNode {
    fn collect_root_nodes(&self, out: &mut Vec<HostNode>) {
        match self {
            Self::Empty => {}
            Self::Text { node, .. } | Self::Element { node, .. } => out.push(*node),
            Self::Fragment { children } | Self::ContextProvider { children, .. } => {
                for c in children {
                    c.payload.collect_root_nodes(out);
                }
            }
            Self::Portal { .. } => {
                // Portal children live in their target container, not the parent flow.
            }
            Self::ChildComponent { .. } => {}
        }
    }

    fn first_host_node(&self, rt: &SuiRuntime) -> Option<HostNode> {
        match self {
            Self::Empty | Self::Portal { .. } => None,
            Self::Text { node, .. } | Self::Element { node, .. } => Some(*node),
            Self::Fragment { children } | Self::ContextProvider { children, .. } => {
                children.iter().find_map(|c| c.payload.first_host_node(rt))
            }
            Self::ChildComponent { child_instance, .. } => {
                rt.instance_root_nodes(*child_instance).into_iter().next()
            }
        }
    }
}

/// Scoped active render state accessed by React hooks during component invocation.
struct ActiveRender {
    instance_id: InstanceId,
    hooks_list: Value,
    hook_cursor: usize,
    existing_kinds: Vec<HookKind>,
    new_kinds: Vec<HookKind>,
    signature_mismatch: bool,
    pending_effects: Vec<PendingEffect>,
    bus: Rc<RefCell<UiPubSub>>,
    context_values: HashMap<String, usize>,
    host_context_snapshot: HashMap<String, HostValue>,
}

thread_local! {
    static ACTIVE_RENDER: RefCell<Vec<ActiveRender>> = const { RefCell::new(Vec::new()) };
    static DEFAULT_JS_HOST: RefCell<Option<(Rc<RefCell<TestHost>>, Rc<RefCell<SuiRuntime>>)>> =
        const { RefCell::new(None) };
}

fn default_js_env() -> (Rc<RefCell<TestHost>>, Rc<RefCell<SuiRuntime>>) {
    DEFAULT_JS_HOST.with(|cell| {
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

/// Resets the thread-local default JS UI environment (useful between isolated test runs).
pub fn reset_default_js_env() {
    DEFAULT_JS_HOST.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

// ── Type Registration Helpers ─────────────────────────────────────────────────────────────

fn ensure_type(vm: &mut VmThread, key: &'static TypeKey, name: &'static str) -> PyResult<Gc<objects::Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name,
            module: "sui.react",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

fn int_val(n: i64) -> Value {
    Value::int(n).unwrap_or(Value::NONE)
}

fn ensure_js_object(vm: &mut VmThread) -> PyResult<Value> {
    let _ = js_runtime::ensure_installed(vm);
    let proto = js_runtime::object_proto(vm);
    if proto.is_unbound() || proto.is_none() {
        dict::new(&mut vm.rt)
    } else {
        js_runtime::new_proto_dict(vm, proto)
    }
}

fn prop_dict(rt: &Rt, val: Value) -> Option<Gc<Dict>> {
    js_runtime::exact_property_dict(rt, val).or_else(|| Gc::<Dict>::exact(val))
}

fn dict_get_str(vm: &mut VmThread, d: Gc<Dict>, key: &str) -> Option<Value> {
    let k = string::from_str(&mut vm.rt, key).ok()?;
    dict::lookup(&mut vm.rt, d, k).ok().flatten()
}

fn dict_set_str(vm: &mut VmThread, d: Gc<Dict>, key: &str, val: Value) -> PyResult<()> {
    let k = string::from_str(&mut vm.rt, key)?;
    dict::setitem(&mut vm.rt, d, k, val)
}

fn alloc_element(vm: &mut VmThread, tag: Value, props: Value, key: Value) -> PyResult<Value> {
    let ty = ensure_type(vm, &SUI_ELEMENT_TYPE, "ReactElement")?;
    native::alloc(
        &mut vm.rt,
        ty,
        SuiElementData {
            tag: Cell::new(tag),
            props: Cell::new(props),
            key: Cell::new(key),
        },
    )
}

fn alloc_sentinel(vm: &mut VmThread, kind: SentinelKind) -> PyResult<Value> {
    let ty = ensure_type(vm, &REACT_SENTINEL_TYPE, "ReactSentinel")?;
    native::alloc(&mut vm.rt, ty, ReactSentinelData { kind })
}

// ── SuiRuntime React Lifecycle Methods ────────────────────────────────────────────────────

impl SuiRuntime {
    /// Mounts a React `.tsx` function component (or `React.memo`/`React.forwardRef` wrapper)
    /// onto `host` under `parent`.
    pub fn mount_react_component(
        &mut self,
        vm: &mut VmThread,
        func: Value,
        props: &BTreeMap<String, Value>,
        host: &mut dyn UiHost,
        parent: HostNode,
    ) -> Result<InstanceId, String> {
        self.mount_react_component_with_context(vm, func, props, host, parent, HashMap::new())
    }

    pub(crate) fn mount_react_component_with_context(
        &mut self,
        vm: &mut VmThread,
        func: Value,
        props: &BTreeMap<String, Value>,
        host: &mut dyn UiHost,
        parent: HostNode,
        inherited_context: HashMap<String, usize>,
    ) -> Result<InstanceId, String> {
        let props_obj = ensure_js_object(vm).map_err(|_| take_vm_error(vm))?;
        if let Some(d) = prop_dict(&vm.rt, props_obj) {
            for (k, &v) in props {
                let _ = dict_set_str(vm, d, k, v);
            }
        }
        self.mount_react_value_props(vm, func, props_obj, host, parent, inherited_context)
    }

    /// Mounts a React component directly with a JS/Python `props` dict/object `Value`.
    pub fn mount_react_value_props(
        &mut self,
        vm: &mut VmThread,
        func: Value,
        props_obj: Value,
        host: &mut dyn UiHost,
        parent: HostNode,
        inherited_context: HashMap<String, usize>,
    ) -> Result<InstanceId, String> {
        let id = self.alloc_instance_id();
        let func_root = Self::alloc_root(vm, func);
        let props_root = Self::alloc_root(vm, props_obj);
        let hooks_list = list::from_slice(&mut vm.rt, &[]).map_err(|_| take_vm_error(vm))?;
        let hooks_list_root = Self::alloc_root(vm, hooks_list);
        let subscriber = self.alloc_sub();

        self.subscribers
            .insert(subscriber, SubTarget::ReactComponent { instance: id });
        {
            let mut bus = self.bus.borrow_mut();
            bus.subscribe(subscriber, Topic::Var(id.0, "__react_state__".to_owned()));
        }

        let globals = dict::new(&mut vm.rt).map_err(|_| take_vm_error(vm))?;
        let globals_root = Self::alloc_root(vm, globals);

        let state = ReactInstanceState {
            func_root,
            props_root,
            hooks_list_root,
            hook_kinds: Vec::new(),
            pending_effects: Vec::new(),
            subscriber,
            tree: LiveVNode::Empty,
            context_values: inherited_context,
        };

        self.instances.insert(
            id,
            SuiInstance {
                id,
                path: format!("<react:{}>", id.0),
                compiled: None,
                lang: ScriptLang::TypeScript,
                dep_info: ScriptDepInfo::default(),
                parent,
                globals_root,
                last_pub_mask: -1,
                sheet_id: None,
                root_fragment: None,
                slot_template: None,
                shortcuts: Vec::new(),
                react_state: Some(state),
            },
        );

        self.update_react_instance(vm, id, host);
        Ok(id)
    }

    /// Mounts a pre-built React element (`<App />` created by `jsx`/`createElement`) onto `host`.
    pub fn mount_react_element(
        &mut self,
        vm: &mut VmThread,
        element: Value,
        host: &mut dyn UiHost,
        parent: HostNode,
    ) -> Result<InstanceId, String> {
        if let Some(el) = native::get::<SuiElementData>(&element) {
            let tag = el.tag.get();
            let props = el.props.get();
            if is_callable(vm, tag)
                || native::get::<ReactMemoData>(&tag).is_some()
                || native::get::<ReactForwardRefData>(&tag).is_some()
            {
                return self.mount_react_value_props(vm, tag, props, host, parent, HashMap::new());
            }
            if let Some(compiled) = crate::py_module::extract_compiled_sui(tag) {
                let map = extract_props_map(vm, props);
                return self.mount_compiled(vm, compiled, host, parent, &map);
            }
        }
        // Wrap arbitrary element/text in a synthetic wrapper function component.
        let el_root = Self::alloc_root(vm, element);
        let id = self.alloc_instance_id();
        let hooks_list = list::from_slice(&mut vm.rt, &[]).map_err(|_| take_vm_error(vm))?;
        let hooks_list_root = Self::alloc_root(vm, hooks_list);
        let subscriber = self.alloc_sub();
        self.subscribers
            .insert(subscriber, SubTarget::ReactComponent { instance: id });
        let globals = dict::new(&mut vm.rt).map_err(|_| take_vm_error(vm))?;
        let globals_root = Self::alloc_root(vm, globals);

        let mut tree = LiveVNode::Empty;
        self.reconcile_vnode(
            vm,
            id,
            &mut tree,
            element,
            host,
            parent,
            None,
            &HashMap::new(),
        );

        self.instances.insert(
            id,
            SuiInstance {
                id,
                path: format!("<react-el:{}>", id.0),
                compiled: None,
                lang: ScriptLang::TypeScript,
                dep_info: ScriptDepInfo::default(),
                parent,
                globals_root,
                last_pub_mask: -1,
                sheet_id: None,
                root_fragment: None,
                slot_template: None,
                shortcuts: Vec::new(),
                react_state: Some(ReactInstanceState {
                    func_root: el_root,
                    props_root: el_root,
                    hooks_list_root,
                    hook_kinds: Vec::new(),
                    pending_effects: Vec::new(),
                    subscriber,
                    tree,
                    context_values: HashMap::new(),
                }),
            },
        );
        Ok(id)
    }

    /// Re-renders a live React component instance, reconciles its VNode tree against `host`,
    /// and runs any pending layout & passive effects.
    pub(crate) fn update_react_instance(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        host: &mut dyn UiHost,
    ) {
        let Some((func_root, props_root, hooks_list_root, subscriber, parent, existing_kinds, ctx_vals)) =
            self.instances.get(&instance).and_then(|inst| {
                inst.react_state.as_ref().map(|rs| {
                    (
                        rs.func_root,
                        rs.props_root,
                        rs.hooks_list_root,
                        rs.subscriber,
                        inst.parent,
                        rs.hook_kinds.clone(),
                        rs.context_values.clone(),
                    )
                })
            })
        else {
            return;
        };

        let func_val = Self::get_root(vm, func_root);
        let props_val = Self::get_root(vm, props_root);
        let hooks_list = Self::get_root(vm, hooks_list_root);

        // Subscribe to `__react_state__` and every heap object passed in props (or context)
        // so mutating/publishing a shared Python/Rust object automatically re-renders React!
        {
            let mut bus = self.bus.borrow_mut();
            bus.unsubscribe(subscriber);
            bus.subscribe(
                subscriber,
                Topic::Var(instance.0, "__react_state__".to_owned()),
            );
            subscribe_heap_props(&vm.rt, &mut bus, subscriber, props_val, 0);
        }
        self.sync_all_pub_masks(vm);

        // Unwrap `React.memo` and `React.forwardRef`.
        let actual_callable = if let Some(m) = native::get::<ReactMemoData>(&func_val) {
            m.component.get()
        } else if let Some(f) = native::get::<ReactForwardRefData>(&func_val) {
            f.render.get()
        } else {
            func_val
        };

        if !is_callable(vm, actual_callable) {
            return;
        }

        // Snapshot any UiHost context values for `.sui` -> `.tsx` context bridging.
        let mut host_context_snapshot = HashMap::new();
        for key in ctx_vals.keys() {
            if let Some(hv) = host.read_context(parent, key) {
                host_context_snapshot.insert(key.clone(), hv);
            }
        }

        // Push active render context for hook calls.
        let render_frame = ActiveRender {
            instance_id: instance,
            hooks_list,
            hook_cursor: 0,
            existing_kinds,
            new_kinds: Vec::new(),
            signature_mismatch: false,
            pending_effects: Vec::new(),
            bus: Rc::clone(&self.bus),
            context_values: ctx_vals.clone(),
            host_context_snapshot,
        };
        ACTIVE_RENDER.with(|stack| stack.borrow_mut().push(render_frame));

        let call_args = if native::get::<ReactForwardRefData>(&func_val).is_some() {
            let ref_val = prop_dict(&vm.rt, props_val)
                .and_then(|d| dict_get_str(vm, d, "ref"))
                .unwrap_or(Value::NONE);
            vec![props_val, ref_val]
        } else {
            vec![props_val]
        };

        let render_result = invoke_callable(vm, actual_callable, &call_args);
        let finished = ACTIVE_RENDER.with(|stack| stack.borrow_mut().pop());

        let vnode_val = match render_result {
            Ok(v) => v,
            Err(msg) => {
                self.report_instance_error(instance, host, None, msg);
                return;
            }
        };

        let mut pending_effects = Vec::new();
        if let Some(fin) = finished {
            pending_effects = fin.pending_effects;
            if let Some(inst) = self.instances.get_mut(&instance)
                && let Some(rs) = inst.react_state.as_mut()
            {
                rs.hook_kinds = fin.new_kinds;
            }
        }

        // Take out the live tree temporarily while reconciling so `&mut self` is free.
        let mut tree = self
            .instances
            .get_mut(&instance)
            .and_then(|i| i.react_state.as_mut())
            .map_or(LiveVNode::Empty, |rs| std::mem::take(&mut rs.tree));

        self.reconcile_vnode(
            vm,
            instance,
            &mut tree,
            vnode_val,
            host,
            parent,
            None,
            &ctx_vals,
        );

        if let Some(inst) = self.instances.get_mut(&instance)
            && let Some(rs) = inst.react_state.as_mut()
        {
            rs.tree = tree;
            rs.pending_effects = pending_effects;
        }

        // Run layout effects first (synchronously after commit), then passive effects.
        self.run_react_effects(vm, instance, host, true);
        self.run_react_effects(vm, instance, host, false);
    }

    fn run_react_effects(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        host: &mut dyn UiHost,
        layout_only: bool,
    ) {
        let Some((hooks_list_root, effects)) = self.instances.get_mut(&instance).and_then(|inst| {
            inst.react_state.as_mut().map(|rs| {
                let mut run = Vec::new();
                let mut keep = Vec::new();
                for eff in rs.pending_effects.drain(..) {
                    if eff.is_layout == layout_only {
                        run.push(eff);
                    } else {
                        keep.push(eff);
                    }
                }
                rs.pending_effects = keep;
                (rs.hooks_list_root, run)
            })
        }) else {
            return;
        };

        let hooks_list = Self::get_root(vm, hooks_list_root);
        let Some(hlist) = Gc::<List>::exact(hooks_list) else {
            return;
        };

        for eff in effects {
            let Some(entry) = list::item_at(hlist, eff.hook_index) else {
                continue;
            };
            let Some(elist) = Gc::<List>::exact(entry) else {
                continue;
            };
            // Entry layout: [deps, setup_fn, cleanup_fn]
            if let Some(prev_cleanup) = list::item_at(elist, 2)
                && is_callable(vm, prev_cleanup)
            {
                if let Err(msg) = invoke_callable(vm, prev_cleanup, &[]) {
                    self.report_instance_error(instance, host, None, msg);
                }
                // SAFETY: index 2 is in bounds (effect entry has length 3).
                unsafe { list::set_item_unchecked(&vm.rt, elist, 2, Value::NONE) };
            }
            if let Some(setup_fn) = list::item_at(elist, 1)
                && is_callable(vm, setup_fn)
            {
                match invoke_callable(vm, setup_fn, &[]) {
                    Ok(cleanup) => {
                        if is_callable(vm, cleanup) {
                            // SAFETY: index 2 is in bounds (effect entry has length 3).
                            unsafe { list::set_item_unchecked(&vm.rt, elist, 2, cleanup) };
                        }
                    }
                    Err(msg) => {
                        self.report_instance_error(instance, host, None, msg);
                    }
                }
            }
        }
    }

    /// Updates props passed to a mounted React component instance and re-renders it
    /// (respecting `React.memo` shallow equality when wrapped in `memo()`).
    pub(crate) fn update_react_props(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        props: &BTreeMap<String, Value>,
        host: &mut dyn UiHost,
    ) {
        let props_obj = match ensure_js_object(vm) {
            Ok(v) => v,
            Err(_) => return,
        };
        if let Some(d) = prop_dict(&vm.rt, props_obj) {
            for (k, &v) in props {
                let _ = dict_set_str(vm, d, k, v);
            }
        }
        self.update_react_value_props(vm, instance, props_obj, host);
    }

    pub(crate) fn update_react_value_props(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        props_obj: Value,
        host: &mut dyn UiHost,
    ) {
        let Some((func_root, props_root)) = self
            .instances
            .get(&instance)
            .and_then(|i| i.react_state.as_ref().map(|rs| (rs.func_root, rs.props_root)))
        else {
            return;
        };

        let func_val = Self::get_root(vm, func_root);
        let prev_props = Self::get_root(vm, props_root);
        if let Some(memo) = native::get::<ReactMemoData>(&func_val) {
            let cmp = memo.compare.get();
            let equal = if is_callable(vm, cmp) {
                invoke_callable(vm, cmp, &[prev_props, props_obj])
                    .map(|v| is_truthy(vm, v))
                    .unwrap_or(false)
            } else {
                shallow_props_equal(vm, prev_props, props_obj)
            };
            if equal {
                return;
            }
        }

        Self::set_root(vm, props_root, props_obj);
        self.update_react_instance(vm, instance, host);
    }

    /// React Fast Refresh hot reload: replaces the component function on a live React
    /// instance while preserving its `HookStore` state if the hook signature matches.
    pub fn reload_react_component(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        new_func: Value,
        host: &mut dyn UiHost,
    ) -> bool {
        let Some((func_root, hooks_list_root)) = self
            .instances
            .get(&instance)
            .and_then(|i| i.react_state.as_ref().map(|rs| (rs.func_root, rs.hooks_list_root)))
        else {
            return false;
        };
        Self::set_root(vm, func_root, new_func);

        // Try rendering with existing HookStore; if hook signature changed, reset and retry.
        let prev_kinds = self
            .instances
            .get(&instance)
            .and_then(|i| i.react_state.as_ref().map(|rs| rs.hook_kinds.clone()))
            .unwrap_or_default();

        self.update_react_instance(vm, instance, host);

        let new_kinds = self
            .instances
            .get(&instance)
            .and_then(|i| i.react_state.as_ref().map(|rs| rs.hook_kinds.clone()))
            .unwrap_or_default();

        if !prev_kinds.is_empty() && prev_kinds != new_kinds {
            // Hook signature changed: clear hook store and re-render cleanly.
            if let Ok(fresh) = list::from_slice(&mut vm.rt, &[]) {
                Self::set_root(vm, hooks_list_root, fresh);
            }
            if let Some(inst) = self.instances.get_mut(&instance)
                && let Some(rs) = inst.react_state.as_mut()
            {
                rs.hook_kinds.clear();
            }
            self.update_react_instance(vm, instance, host);
            return false;
        }
        true
    }

    /// Unmounts a React instance: runs all effect cleanup functions, removes host nodes,
    /// and unsubscribes from `UiPubSub`.
    pub(crate) fn unmount_react_state(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        state: ReactInstanceState,
        host: &mut dyn UiHost,
    ) {
        // Run cleanup functions for all `useEffect` / `useLayoutEffect` hooks.
        let hooks_list = Self::get_root(vm, state.hooks_list_root);
        if let Some(hlist) = Gc::<List>::exact(hooks_list) {
            for (idx, kind) in state.hook_kinds.iter().enumerate() {
                if matches!(kind, HookKind::Effect | HookKind::LayoutEffect)
                    && let Some(entry) = list::item_at(hlist, idx)
                    && let Some(elist) = Gc::<List>::exact(entry)
                    && let Some(cleanup) = list::item_at(elist, 2)
                    && is_callable(vm, cleanup)
                {
                    let _ = invoke_callable(vm, cleanup, &[]);
                }
            }
        }

        self.subscribers.remove(&state.subscriber);
        self.bus.borrow_mut().unsubscribe(state.subscriber);
        self.unmount_vnode(vm, state.tree, host);
        let _ = instance;
    }

    // ── VNode Reconciler ──────────────────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments, reason = "reconciler threads VM, host, anchor, and context")]
    fn reconcile_vnode(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        slot: &mut LiveVNode,
        next: Value,
        host: &mut dyn UiHost,
        parent: HostNode,
        before: Option<HostNode>,
        ctx_vals: &HashMap<String, usize>,
    ) {
        // Null / undefined / boolean render as empty.
        if next.is_none() || next.is_undefined() || next.is_bool() {
            let old = std::mem::take(slot);
            self.unmount_vnode(vm, old, host);
            return;
        }

        // Array of children -> implicit Fragment.
        if let Some(arr) = Gc::<List>::exact(next) {
            let mut items = Vec::with_capacity(list::len(arr));
            for i in 0..list::len(arr) {
                if let Some(item) = list::item_at(arr, i) {
                    items.push(item);
                }
            }
            if !matches!(slot, LiveVNode::Fragment { .. }) {
                let old = std::mem::take(slot);
                self.unmount_vnode(vm, old, host);
                *slot = LiveVNode::Fragment {
                    children: Vec::new(),
                };
            }
            if let LiveVNode::Fragment { children } = slot {
                self.reconcile_children(vm, instance, children, &items, host, parent, before, ctx_vals);
            }
            return;
        }

        // Primitive text (string / int / float).
        if Gc::<Str>::exact(next).is_some() || next.is_int() || next.is_float() {
            let text = value_to_plain_string(vm, next);
            if let LiveVNode::Text {
                node,
                text: prev_text,
            } = slot
            {
                if *prev_text != text {
                    host.set_text(*node, &text);
                    *prev_text = text;
                }
                return;
            }
            let old = std::mem::take(slot);
            self.unmount_vnode(vm, old, host);
            let node = host.create_text(&text);
            insert_host_node(host, parent, node, before);
            *slot = LiveVNode::Text { node, text };
            return;
        }

        // ReactElement (`SuiElementData`).
        let Some(el) = native::get::<SuiElementData>(&next) else {
            // Fallback: render unknown object as text.
            let text = value_to_plain_string(vm, next);
            let old = std::mem::take(slot);
            self.unmount_vnode(vm, old, host);
            let node = host.create_text(&text);
            insert_host_node(host, parent, node, before);
            *slot = LiveVNode::Text { node, text };
            return;
        };
        let tag = el.tag.get();
        let props = el.props.get();

        // 1. Fragment / Portal sentinels.
        if let Some(sent) = native::get::<ReactSentinelData>(&tag) {
            match sent.kind {
                SentinelKind::Fragment => {
                    let child_vals = extract_children_vec(vm, props);
                    if !matches!(slot, LiveVNode::Fragment { .. }) {
                        let old = std::mem::take(slot);
                        self.unmount_vnode(vm, old, host);
                        *slot = LiveVNode::Fragment {
                            children: Vec::new(),
                        };
                    }
                    if let LiveVNode::Fragment { children } = slot {
                        self.reconcile_children(
                            vm, instance, children, &child_vals, host, parent, before, ctx_vals,
                        );
                    }
                    return;
                }
                SentinelKind::Portal => {
                    let child_vals = extract_children_vec(vm, props);
                    let container_id = prop_dict(&vm.rt, props)
                        .and_then(|d| dict_get_str(vm, d, "container"))
                        .and_then(|v| if v.is_int() { Some(HostNode(v.as_int() as u64)) } else { None })
                        .unwrap_or(parent);
                    let same_container = matches!(
                        slot,
                        LiveVNode::Portal { container, .. } if *container == container_id
                    );
                    if !same_container {
                        let old = std::mem::take(slot);
                        self.unmount_vnode(vm, old, host);
                        *slot = LiveVNode::Portal {
                            container: container_id,
                            children: Vec::new(),
                        };
                    }
                    if let LiveVNode::Portal {
                        container,
                        children,
                    } = slot
                    {
                        self.reconcile_children(
                            vm,
                            instance,
                            children,
                            &child_vals,
                            host,
                            *container,
                            None,
                            ctx_vals,
                        );
                    }
                    return;
                }
            }
        }

        // 2. React Context Provider.
        if let Some(prov) = native::get::<ReactProviderData>(&tag) {
            let ctx_id = prov.context_id.clone();
            let provided = prop_dict(&vm.rt, props)
                .and_then(|d| dict_get_str(vm, d, "value"))
                .unwrap_or_else(|| prov.default_value.get());
            let child_vals = extract_children_vec(vm, props);

            let same_provider = matches!(
                slot,
                LiveVNode::ContextProvider { context_id, .. } if *context_id == ctx_id
            );
            if !same_provider {
                let old = std::mem::take(slot);
                self.unmount_vnode(vm, old, host);
                let val_root = Self::alloc_root(vm, provided);
                let hv = value_to_host_value(vm, provided);
                host.provide_context(parent, &ctx_id, hv);
                *slot = LiveVNode::ContextProvider {
                    context_id: ctx_id.clone(),
                    val_root,
                    anchor: parent,
                    children: Vec::new(),
                };
            } else if let LiveVNode::ContextProvider {
                val_root, anchor, ..
            } = slot
            {
                Self::set_root(vm, *val_root, provided);
                let hv = value_to_host_value(vm, provided);
                host.provide_context(*anchor, &ctx_id, hv);
            }

            if let LiveVNode::ContextProvider {
                val_root, children, ..
            } = slot
            {
                let mut child_ctx = ctx_vals.clone();
                child_ctx.insert(ctx_id, *val_root);
                self.reconcile_children(
                    vm, instance, children, &child_vals, host, parent, before, &child_ctx,
                );
            }
            return;
        }

        // 3. Nested `.sui` component (`SuiComponent`) rendered inside React JSX!
        if let Some(compiled) = crate::py_module::extract_compiled_sui(tag) {
            let prop_map = extract_props_map(vm, props);
            if let LiveVNode::ChildComponent {
                child_instance,
                comp_root,
                ..
            } = slot
            {
                let prev_comp = Self::get_root(vm, *comp_root);
                if prev_comp == tag {
                    let child_id = *child_instance;
                    if let Some(inst) = self.instances.get(&child_id) {
                        let globals = Self::get_root(vm, inst.globals_root);
                        if let Some(gdict) = Gc::<Dict>::exact(globals) {
                            let mut changed = Vec::new();
                            for (k, &v) in &prop_map {
                                if let Ok(key) = string::from_str(&mut vm.rt, k) {
                                    let _ = dict::setitem(&mut vm.rt, gdict, key, v);
                                    changed.push((k.clone(), v));
                                }
                            }
                            let mut bus = self.bus.borrow_mut();
                            for (name, val) in changed {
                                bus.publish_var(child_id.0, &name, Some(val));
                            }
                        }
                    }
                    return;
                }
            }
            let old = std::mem::take(slot);
            self.unmount_vnode(vm, old, host);
            match self.mount_compiled(vm, compiled, host, parent, &prop_map) {
                Ok(child_instance) => {
                    let comp_root = Self::alloc_root(vm, tag);
                    let last_props_root = Self::alloc_root(vm, props);
                    *slot = LiveVNode::ChildComponent {
                        child_instance,
                        comp_root,
                        last_props_root,
                    };
                }
                Err(msg) => {
                    self.report_instance_error(instance, host, None, msg);
                }
            }
            return;
        }

        // 4. Nested React function component (including `memo` / `forwardRef`).
        if is_callable(vm, tag)
            || native::get::<ReactMemoData>(&tag).is_some()
            || native::get::<ReactForwardRefData>(&tag).is_some()
        {
            if let LiveVNode::ChildComponent {
                child_instance,
                comp_root,
                last_props_root,
            } = slot
            {
                let prev_comp = Self::get_root(vm, *comp_root);
                if prev_comp == tag {
                    let cid = *child_instance;
                    Self::set_root(vm, *last_props_root, props);
                    if let Some(inst) = self.instances.get_mut(&cid)
                        && let Some(rs) = inst.react_state.as_mut()
                    {
                        rs.context_values = ctx_vals.clone();
                    }
                    self.update_react_value_props(vm, cid, props, host);
                    return;
                }
            }
            let old = std::mem::take(slot);
            self.unmount_vnode(vm, old, host);
            match self.mount_react_value_props(vm, tag, props, host, parent, ctx_vals.clone()) {
                Ok(child_instance) => {
                    let comp_root = Self::alloc_root(vm, tag);
                    let last_props_root = Self::alloc_root(vm, props);
                    *slot = LiveVNode::ChildComponent {
                        child_instance,
                        comp_root,
                        last_props_root,
                    };
                }
                Err(msg) => {
                    self.report_instance_error(instance, host, None, msg);
                }
            }
            return;
        }

        // 5. Host HTML/SVG element (`tag` is a string).
        let tag_str = value_to_plain_string(vm, tag);
        let is_same_tag = matches!(
            slot,
            LiveVNode::Element { tag: prev_tag, .. } if *prev_tag == tag_str
        );
        if !is_same_tag {
            let old = std::mem::take(slot);
            self.unmount_vnode(vm, old, host);
            let node = host.create_element(&tag_str);
            insert_host_node(host, parent, node, before);
            let is_input = matches!(tag_str.as_str(), "input" | "textarea" | "select");
            *slot = LiveVNode::Element {
                tag: tag_str,
                node,
                attrs: BTreeMap::new(),
                classes: Vec::new(),
                styles: BTreeMap::new(),
                handlers: Vec::new(),
                children: Vec::new(),
                is_input,
            };
        }

        if let LiveVNode::Element {
            node,
            attrs,
            classes,
            styles,
            handlers,
            children,
            is_input,
            ..
        } = slot
        {
            let node = *node;
            let is_input = *is_input;
            self.patch_element_props(
                vm, instance, node, is_input, props, attrs, classes, styles, handlers, host,
            );
            let child_vals = extract_children_vec(vm, props);
            self.reconcile_children(vm, instance, children, &child_vals, host, node, None, ctx_vals);
        }
    }

    #[allow(clippy::too_many_arguments, reason = "patches attrs, classes, styles, handlers, and x2 directives on one node")]
    fn patch_element_props(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        node: HostNode,
        is_input: bool,
        props: Value,
        prev_attrs: &mut BTreeMap<String, String>,
        prev_classes: &mut Vec<String>,
        prev_styles: &mut BTreeMap<String, String>,
        prev_handlers: &mut Vec<(String, HandlerId)>,
        host: &mut dyn UiHost,
    ) {
        // Drop old handlers from runtime dispatch table before rebinding.
        for (_ev, hid) in prev_handlers.drain(..) {
            self.handlers.remove(&hid);
        }

        let mut next_attrs = BTreeMap::new();
        let mut next_classes = Vec::new();
        let mut next_styles = BTreeMap::new();

        if let Some(pdict) = prop_dict(&vm.rt, props) {
            let mut cursor = 0;
            while let Some((k, v)) = dict::next_item(pdict, &mut cursor) {
                let key = value_to_plain_string(vm, k);
                if key == "children" || key == "key" {
                    continue;
                }
                if key == "className" || key == "class" {
                    if !v.is_none() && !v.is_undefined() && !v.is_bool() {
                        let s = value_to_plain_string(vm, v);
                        for cls in s.split_whitespace() {
                            next_classes.push(cls.to_owned());
                        }
                    }
                    continue;
                }
                if key == "style" {
                    if let Some(sdict) = prop_dict(&vm.rt, v) {
                        let mut sc = 0;
                        while let Some((sk, sv)) = dict::next_item(sdict, &mut sc) {
                            if sv.is_none() || sv.is_undefined() {
                                continue;
                            }
                            let raw_k = value_to_plain_string(vm, sk);
                            let prop_name = camel_to_kebab(&raw_k);
                            let prop_val = style_value_to_string(vm, &prop_name, sv);
                            next_styles.insert(prop_name, prop_val);
                        }
                    }
                    continue;
                }
                if key == "ref" {
                    let handle_val = Value::int(node.0 as i64).unwrap_or(Value::NONE);
                    if is_callable(vm, v) {
                        let _ = invoke_callable(vm, v, &[handle_val]);
                    } else if let Some(rd) = prop_dict(&vm.rt, v) {
                        let _ = dict_set_str(vm, rd, "current", handle_val);
                    }
                    continue;
                }
                if key == "value" && is_input {
                    let s = if v.is_none() || v.is_undefined() {
                        String::new()
                    } else {
                        value_to_plain_string(vm, v)
                    };
                    host.sync_input_value(node, &s, InputSync::default());
                    next_attrs.insert("value".to_owned(), s);
                    continue;
                }
                if key == "defaultValue" && is_input {
                    if !prev_attrs.contains_key("value") {
                        let s = value_to_plain_string(vm, v);
                        host.sync_input_value(node, &s, InputSync::default());
                        next_attrs.insert("value".to_owned(), s);
                    }
                    continue;
                }
                if key == "checked" && is_input {
                    let b = is_truthy(vm, v);
                    if b {
                        next_attrs.insert("checked".to_owned(), "true".to_owned());
                    }
                    continue;
                }
                if let Some(ev_name) = react_event_name(&key) {
                    if is_callable(vm, v) {
                        let root_slot = Self::alloc_root(vm, v);
                        let hid = self.alloc_handler_id();
                        self.handlers.insert(
                            hid,
                            HandlerKind::Callable {
                                instance,
                                root_slot,
                            },
                        );
                        host.bind_event(
                            node,
                            EventSpec {
                                event: ev_name.clone(),
                                modifiers: EventModifiers::EMPTY,
                            },
                            hid,
                        );
                        prev_handlers.push((ev_name.clone(), hid));

                        // React controlled inputs fire `onChange` on every input keystroke.
                        if is_input && key == "onChange" {
                            let hid_in = self.alloc_handler_id();
                            self.handlers.insert(
                                hid_in,
                                HandlerKind::Callable {
                                    instance,
                                    root_slot,
                                },
                            );
                            host.bind_event(
                                node,
                                EventSpec {
                                    event: "input".to_owned(),
                                    modifiers: EventModifiers::EMPTY,
                                },
                                hid_in,
                            );
                            prev_handlers.push(("input".to_owned(), hid_in));
                        }
                    }
                    continue;
                }

                // `x2:*` native UI directives in TSX (`x2:flip`, `x2:exit`, `x2:drag`, etc.).
                if let Some(directive) = key.strip_prefix("x2:") {
                    apply_x2_directive(vm, host, node, directive, v);
                    continue;
                }

                // Standard HTML/SVG attribute.
                let attr_name = match key.as_str() {
                    "htmlFor" => "for".to_owned(),
                    "tabIndex" => "tabindex".to_owned(),
                    "readOnly" => "readonly".to_owned(),
                    _ => key,
                };
                if v.is_none() || v.is_undefined() || (v.is_bool() && !v.as_bool()) {
                    continue;
                }
                let val_str = if v.is_bool() {
                    "true".to_owned()
                } else {
                    value_to_plain_string(vm, v)
                };
                next_attrs.insert(attr_name, val_str);
            }
        }

        // Diff classes.
        for old_cls in prev_classes.iter() {
            if !next_classes.contains(old_cls) {
                host.toggle_class(node, old_cls, false);
            }
        }
        for new_cls in &next_classes {
            if !prev_classes.contains(new_cls) {
                host.toggle_class(node, new_cls, true);
            }
        }
        *prev_classes = next_classes;

        // Diff styles.
        for old_k in prev_styles.keys() {
            if !next_styles.contains_key(old_k) {
                host.set_style(node, old_k, None);
            }
        }
        for (k, v) in &next_styles {
            if prev_styles.get(k) != Some(v) {
                host.set_style(node, k, Some(v));
            }
        }
        *prev_styles = next_styles;

        // Diff attributes.
        for old_k in prev_attrs.keys() {
            if !next_attrs.contains_key(old_k) {
                host.set_attr(node, old_k, None);
            }
        }
        for (k, v) in &next_attrs {
            if prev_attrs.get(k) != Some(v) {
                host.set_attr(node, k, Some(v));
            }
        }
        *prev_attrs = next_attrs;
    }

    #[allow(clippy::too_many_arguments, reason = "reconciles keyed child array via LIS diff")]
    fn reconcile_children(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        old_children: &mut Vec<KeyedItem<LiveVNode>>,
        next_vals: &[Value],
        host: &mut dyn UiHost,
        parent: HostNode,
        after_anchor: Option<HostNode>,
        ctx_vals: &HashMap<String, usize>,
    ) {
        let keys: Vec<String> = next_vals
            .iter()
            .enumerate()
            .map(|(idx, &v)| extract_element_key(vm, v).unwrap_or_else(|| format!("__idx_{idx}")))
            .collect();

        let mut old_by_key: HashMap<String, (usize, Option<KeyedItem<LiveVNode>>)> =
            HashMap::with_capacity(old_children.len());
        for (idx, item) in old_children.drain(..).enumerate() {
            old_by_key.insert(item.key.clone(), (idx, Some(item)));
        }

        let mut new_list: Vec<KeyedItem<LiveVNode>> = Vec::with_capacity(next_vals.len());
        let mut old_indices: Vec<usize> = Vec::with_capacity(next_vals.len());
        let mut inserted_flags: Vec<bool> = Vec::with_capacity(next_vals.len());

        for (i, key) in keys.into_iter().enumerate() {
            if let Some((old_idx, slot)) = old_by_key.get_mut(&key)
                && let Some(mut item) = slot.take()
            {
                self.reconcile_vnode(
                    vm,
                    instance,
                    &mut item.payload,
                    next_vals[i],
                    host,
                    parent,
                    after_anchor,
                    ctx_vals,
                );
                let mut nodes = Vec::new();
                collect_vnode_nodes_with_rt(&item.payload, self, &mut nodes);
                item.anchor = nodes.first().copied().unwrap_or(HostNode(0));
                item.nodes = nodes;
                new_list.push(item);
                old_indices.push(*old_idx);
                inserted_flags.push(false);
            } else {
                let mut fresh = LiveVNode::Empty;
                self.reconcile_vnode(
                    vm,
                    instance,
                    &mut fresh,
                    next_vals[i],
                    host,
                    parent,
                    after_anchor,
                    ctx_vals,
                );
                let mut nodes = Vec::new();
                collect_vnode_nodes_with_rt(&fresh, self, &mut nodes);
                let anchor = nodes.first().copied().unwrap_or(HostNode(0));
                new_list.push(KeyedItem {
                    key,
                    anchor,
                    nodes,
                    payload: fresh,
                });
                old_indices.push(usize::MAX);
                inserted_flags.push(true);
            }
        }

        // Unmount removed old children.
        for (_, (_, slot)) in old_by_key {
            if let Some(removed) = slot {
                self.unmount_vnode(vm, removed.payload, host);
            }
        }

        // Compute LIS over reused indices to minimize host DOM moves.
        let reused_seq: Vec<usize> = old_indices
            .iter()
            .copied()
            .filter(|&x| x != usize::MAX)
            .collect();
        let lis = longest_increasing_subsequence(&reused_seq);
        let mut lis_set = std::collections::HashSet::with_capacity(lis.len());
        for pos in lis {
            lis_set.insert(reused_seq[pos]);
        }

        let mut next_anchor = after_anchor;
        for i in (0..new_list.len()).rev() {
            let needs_place = inserted_flags[i] || !lis_set.contains(&old_indices[i]);
            if needs_place {
                let mut nodes = Vec::new();
                collect_vnode_nodes_with_rt(&new_list[i].payload, self, &mut nodes);
                for hn in nodes {
                    insert_host_node(host, parent, hn, next_anchor);
                }
            }
            if let Some(first) = new_list[i].payload.first_host_node(self) {
                next_anchor = Some(first);
            }
        }

        *old_children = new_list;
    }

    fn unmount_vnode(&mut self, vm: &mut VmThread, vnode: LiveVNode, host: &mut dyn UiHost) {
        match vnode {
            LiveVNode::Empty => {}
            LiveVNode::Text { node, .. } => host.remove(node),
            LiveVNode::Element {
                node,
                handlers,
                children,
                ..
            } => {
                for (_ev, hid) in handlers {
                    self.handlers.remove(&hid);
                }
                for child in children {
                    self.unmount_vnode(vm, child.payload, host);
                }
                host.remove(node);
            }
            LiveVNode::Fragment { children }
            | LiveVNode::Portal { children, .. }
            | LiveVNode::ContextProvider { children, .. } => {
                for child in children {
                    self.unmount_vnode(vm, child.payload, host);
                }
            }
            LiveVNode::ChildComponent { child_instance, .. } => {
                self.unmount(vm, child_instance, host);
            }
        }
    }
}

fn collect_vnode_nodes_with_rt(vnode: &LiveVNode, rt: &SuiRuntime, out: &mut Vec<HostNode>) {
    match vnode {
        LiveVNode::Empty | LiveVNode::Portal { .. } => {}
        LiveVNode::Text { node, .. } | LiveVNode::Element { node, .. } => out.push(*node),
        LiveVNode::Fragment { children } | LiveVNode::ContextProvider { children, .. } => {
            for c in children {
                collect_vnode_nodes_with_rt(&c.payload, rt, out);
            }
        }
        LiveVNode::ChildComponent { child_instance, .. } => {
            out.extend(rt.instance_root_nodes(*child_instance));
        }
    }
}

fn insert_host_node(host: &mut dyn UiHost, parent: HostNode, node: HostNode, before: Option<HostNode>) {
    if let Some(anchor) = before {
        host.insert_before(parent, node, anchor);
    } else {
        host.append(parent, node);
    }
}

fn extract_element_key(vm: &mut VmThread, v: Value) -> Option<String> {
    let el = native::get::<SuiElementData>(&v)?;
    let key = el.key.get();
    if key.is_none() || key.is_undefined() {
        return None;
    }
    Some(value_to_plain_string(vm, key))
}

fn extract_children_vec(vm: &mut VmThread, props: Value) -> Vec<Value> {
    let Some(d) = prop_dict(&vm.rt, props) else {
        return Vec::new();
    };
    let Some(children) = dict_get_str(vm, d, "children") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    flatten_children(children, &mut out);
    out
}

fn flatten_children(val: Value, out: &mut Vec<Value>) {
    if val.is_none() || val.is_undefined() || val.is_bool() {
        return;
    }
    if let Some(arr) = Gc::<List>::exact(val) {
        for i in 0..list::len(arr) {
            if let Some(item) = list::item_at(arr, i) {
                flatten_children(item, out);
            }
        }
        return;
    }
    out.push(val);
}

fn extract_props_map(vm: &mut VmThread, props: Value) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    if let Some(d) = prop_dict(&vm.rt, props) {
        let mut cursor = 0;
        while let Some((k, v)) = dict::next_item(d, &mut cursor) {
            let ks = value_to_plain_string(vm, k);
            if ks != "key" {
                map.insert(ks, v);
            }
        }
    }
    map
}

fn subscribe_heap_props(
    rt: &Rt,
    bus: &mut UiPubSub,
    sub: SubscriberId,
    props: Value,
    depth: usize,
) {
    if depth > 2 {
        return;
    }
    if let Some(d) = prop_dict(rt, props) {
        let mut cursor = 0;
        while let Some((_k, v)) = dict::next_item(d, &mut cursor) {
            if v.is_heap()
                && !v.is_str()
                && !v.is_func()
                && native::get::<SuiElementData>(&v).is_none()
            {
                bus.subscribe(sub, Topic::Obj(v.addr()));
                subscribe_heap_props(rt, bus, sub, v, depth + 1);
            }
        }
    }
}

fn shallow_props_equal(vm: &mut VmThread, a: Value, b: Value) -> bool {
    if a == b {
        return true;
    }
    let (Some(da), Some(db)) = (prop_dict(&vm.rt, a), prop_dict(&vm.rt, b)) else {
        return false;
    };
    if dict::len(da) != dict::len(db) {
        return false;
    }
    let mut cursor = 0;
    while let Some((k, va)) = dict::next_item(da, &mut cursor) {
        let Ok(Some(vb)) = dict::lookup(&mut vm.rt, db, k) else {
            return false;
        };
        if !values_structurally_equal(va, vb) {
            return false;
        }
    }
    true
}

fn camel_to_kebab(s: &str) -> String {
    if s.starts_with("--") {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_unitless_css_prop(prop: &str) -> bool {
    matches!(
        prop,
        "opacity"
            | "z-index"
            | "font-weight"
            | "line-height"
            | "flex"
            | "flex-grow"
            | "flex-shrink"
            | "order"
            | "zoom"
    )
}

fn style_value_to_string(vm: &mut VmThread, prop: &str, v: Value) -> String {
    if v.is_int() {
        let n = v.as_int();
        if n == 0 || is_unitless_css_prop(prop) || prop.starts_with("--") {
            return n.to_string();
        }
        return format!("{n}px");
    }
    if v.is_float() {
        let f = v.as_f64();
        if f == 0.0 || is_unitless_css_prop(prop) || prop.starts_with("--") {
            return f.to_string();
        }
        return format!("{f}px");
    }
    value_to_plain_string(vm, v)
}

fn react_event_name(prop: &str) -> Option<String> {
    let rest = prop.strip_prefix("on")?;
    let first = rest.chars().next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "doubleclick" => "dblclick",
        other => other,
    };
    Some(mapped.to_owned())
}

fn apply_x2_directive(
    vm: &mut VmThread,
    host: &mut dyn UiHost,
    node: HostNode,
    directive: &str,
    val: Value,
) {
    match directive {
        "flip" => {
            if val.is_bool() && !val.as_bool() {
                host.set_flip(node, None);
            } else {
                let duration_ms = prop_dict(&vm.rt, val)
                    .and_then(|d| dict_get_str(vm, d, "ms"))
                    .and_then(|v| {
                        if v.is_int() {
                            Some(v.as_int() as f64)
                        } else if v.is_float() {
                            Some(v.as_f64())
                        } else {
                            None
                        }
                    })
                    .unwrap_or(200.0);
                host.set_flip(
                    node,
                    Some(FlipSpec {
                        duration_ms,
                        easing: None,
                    }),
                );
            }
        }
        "glide" => {
            if val.is_none() || val.is_undefined() || (val.is_bool() && !val.as_bool()) {
                host.set_glide(node, None);
            } else {
                let k = value_to_plain_string(vm, val);
                host.set_glide(node, Some(&k));
            }
        }
        "exit" => {
            if val.is_none() || val.is_undefined() || (val.is_bool() && !val.as_bool()) {
                host.set_exit(node, None);
            } else {
                let kind = value_to_plain_string(vm, val);
                host.set_exit(
                    node,
                    Some(ExitSpec {
                        kind,
                        is_class: false,
                        duration_ms: 150,
                    }),
                );
            }
        }
        "drag" => {
            if val.is_bool() && !val.as_bool() {
                host.set_drag(node, None);
            } else {
                let data = value_to_host_value(vm, val);
                host.set_drag(node, Some(DragSpec { data }));
            }
        }
        "drop" => {
            if val.is_bool() && !val.as_bool() {
                host.set_drop(node, None);
            } else {
                let options = value_to_host_value(vm, val);
                host.set_drop(node, Some(DropSpec { options }));
            }
        }
        "swipe" => {
            if val.is_bool() && !val.as_bool() {
                host.set_swipe(node, None);
            } else {
                let options = value_to_host_value(vm, val);
                host.set_swipe(node, Some(SwipeSpec { options }));
            }
        }
        "follow" => {
            host.set_follow(node, is_truthy(vm, val));
        }
        "retain" => {
            let mode = match value_to_plain_string(vm, val).as_str() {
                "alive" | "fragment" => RetentionMode::Fragment,
                "scroll" | "windowed" => RetentionMode::Windowed,
                _ => RetentionMode::None,
            };
            host.set_retention(node, mode);
        }
        other => {
            let s = value_to_plain_string(vm, val);
            host.set_attr(node, &format!("data-x2-{other}"), Some(&s));
        }
    }
}

// ── React Hooks Native Functions ──────────────────────────────────────────────────────────

fn deps_changed(prev_deps: Value, next_deps: Value) -> bool {
    // Missing/undefined/None deps array means "run every render".
    if next_deps.is_none() || next_deps.is_undefined() {
        return true;
    }
    if prev_deps.is_none() || prev_deps.is_undefined() {
        return true;
    }
    let (Some(pa), Some(na)) = (Gc::<List>::exact(prev_deps), Gc::<List>::exact(next_deps)) else {
        return !values_structurally_equal(prev_deps, next_deps);
    };
    if list::len(pa) != list::len(na) {
        return true;
    }
    for i in 0..list::len(pa) {
        let a = list::item_at(pa, i).unwrap_or(Value::UNDEFINED);
        let b = list::item_at(na, i).unwrap_or(Value::UNDEFINED);
        if !values_structurally_equal(a, b) {
            return true;
        }
    }
    false
}

fn next_hook_slot(kind: HookKind) -> Option<(usize, Value, InstanceId, Rc<RefCell<UiPubSub>>, bool)> {
    ACTIVE_RENDER.with(|stack| {
        let mut guard = stack.borrow_mut();
        let active = guard.last_mut()?;
        let idx = active.hook_cursor;
        active.hook_cursor += 1;
        active.new_kinds.push(kind);
        let is_mount = idx >= active.existing_kinds.len();
        if !is_mount && active.existing_kinds[idx] != kind {
            active.signature_mismatch = true;
        }
        Some((
            idx,
            active.hooks_list,
            active.instance_id,
            Rc::clone(&active.bus),
            is_mount,
        ))
    })
}

fn ensure_hook_entry(rt: &mut Rt, hlist: Gc<List>, idx: usize, init: Value) -> PyResult<Value> {
    while list::len(hlist) <= idx {
        list::append(rt, hlist, Value::UNDEFINED)?;
    }
    let cur = list::item_at(hlist, idx).unwrap_or(Value::UNDEFINED);
    if cur.is_undefined() {
        // SAFETY: `idx < list::len(hlist)` guaranteed by loop above.
        unsafe { list::set_item_unchecked(rt, hlist, idx, init) };
        Ok(init)
    } else {
        Ok(cur)
    }
}

fn set_state_invoke(rt: &mut Rt, self_: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native method invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(handle) = native::get::<SetStateHandleData>(&self_) else {
        return Ok(Value::UNDEFINED);
    };
    let arg = args.first().copied().unwrap_or(Value::UNDEFINED);
    let hooks_list = handle.hooks_list.get();
    let reducer = handle.reducer.get();
    let idx = handle.hook_index;
    let inst_id = handle.instance_id;
    let bus = Rc::clone(&handle.bus);

    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return Ok(Value::UNDEFINED);
    };
    let prev = list::item_at(hlist, idx).unwrap_or(Value::UNDEFINED);

    let next = if !reducer.is_none() && !reducer.is_undefined() && is_callable(vm, reducer) {
        invoke_callable(vm, reducer, &[prev, arg]).unwrap_or(prev)
    } else if is_callable(vm, arg) {
        invoke_callable(vm, arg, &[prev]).unwrap_or(prev)
    } else {
        arg
    };

    if !values_structurally_equal(prev, next) && idx < list::len(hlist) {
        // SAFETY: `idx < list::len(hlist)` checked above.
        unsafe { list::set_item_unchecked(&vm.rt, hlist, idx, next) };
        bus.borrow_mut().publish_var(inst_id, "__react_state__", None);
    }
    Ok(Value::UNDEFINED)
}

static SET_STATE_CALL_DEF: MethodDef =
    MethodDef::method("setState", NativeFn::Keywords(set_state_invoke));

fn make_setter(
    vm: &mut VmThread,
    hooks_list: Value,
    reducer: Value,
    hook_index: usize,
    instance_id: InstanceId,
    bus: Rc<RefCell<UiPubSub>>,
) -> PyResult<Value> {
    let ty = ensure_type(vm, &SET_STATE_HANDLE_TYPE, "SetStateHandle")?;
    let handle = native::alloc(
        &mut vm.rt,
        ty,
        SetStateHandleData {
            hooks_list: Cell::new(hooks_list),
            reducer: Cell::new(reducer),
            hook_index,
            instance_id: instance_id.0,
            bus,
        },
    )?;
    descr::new_native_function(&mut vm.rt, &SET_STATE_CALL_DEF, handle)
}

fn react_use_state(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let initial = args.first().copied().unwrap_or(Value::UNDEFINED);
    let Some((idx, hooks_list, inst_id, bus, _is_mount)) = next_hook_slot(HookKind::State) else {
        return list::from_slice(&mut vm.rt, &[initial, Value::NONE]);
    };
    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return list::from_slice(&mut vm.rt, &[initial, Value::NONE]);
    };

    let needs_init = list::len(hlist) <= idx
        || list::item_at(hlist, idx).is_none_or(Value::is_undefined);
    let val = if needs_init {
        let init_val = if is_callable(vm, initial) {
            invoke_callable(vm, initial, &[]).unwrap_or(Value::UNDEFINED)
        } else {
            initial
        };
        while list::len(hlist) <= idx {
            list::append(&mut vm.rt, hlist, Value::UNDEFINED)?;
        }
        // SAFETY: `idx < list::len(hlist)` guaranteed by loop above.
        unsafe { list::set_item_unchecked(&vm.rt, hlist, idx, init_val) };
        init_val
    } else {
        list::item_at(hlist, idx).unwrap_or(Value::UNDEFINED)
    };

    let setter = make_setter(vm, hooks_list, Value::NONE, idx, inst_id, bus)?;
    list::from_slice(&mut vm.rt, &[val, setter])
}

fn react_use_reducer(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let reducer = args.first().copied().unwrap_or(Value::NONE);
    let initial_arg = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    let init_fn = args.get(2).copied().unwrap_or(Value::UNDEFINED);

    let Some((idx, hooks_list, inst_id, bus, _)) = next_hook_slot(HookKind::Reducer) else {
        return list::from_slice(&mut vm.rt, &[initial_arg, Value::NONE]);
    };
    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return list::from_slice(&mut vm.rt, &[initial_arg, Value::NONE]);
    };

    let needs_init = list::len(hlist) <= idx
        || list::item_at(hlist, idx).is_none_or(Value::is_undefined);
    let val = if needs_init {
        let init_val = if is_callable(vm, init_fn) {
            invoke_callable(vm, init_fn, &[initial_arg]).unwrap_or(initial_arg)
        } else {
            initial_arg
        };
        while list::len(hlist) <= idx {
            list::append(&mut vm.rt, hlist, Value::UNDEFINED)?;
        }
        // SAFETY: `idx < list::len(hlist)` guaranteed by loop above.
        unsafe { list::set_item_unchecked(&vm.rt, hlist, idx, init_val) };
        init_val
    } else {
        list::item_at(hlist, idx).unwrap_or(Value::UNDEFINED)
    };

    let dispatch = make_setter(vm, hooks_list, reducer, idx, inst_id, bus)?;
    list::from_slice(&mut vm.rt, &[val, dispatch])
}

fn react_use_ref(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let initial = args.first().copied().unwrap_or(Value::UNDEFINED);
    let make_ref = |vm: &mut VmThread| -> PyResult<Value> {
        let obj = ensure_js_object(vm)?;
        if let Some(d) = prop_dict(&vm.rt, obj) {
            dict_set_str(vm, d, "current", initial)?;
        }
        Ok(obj)
    };
    let Some((idx, hooks_list, _, _, _)) = next_hook_slot(HookKind::Ref) else {
        return make_ref(vm);
    };
    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return make_ref(vm);
    };
    if list::len(hlist) <= idx || list::item_at(hlist, idx).is_none_or(Value::is_undefined) {
        let r = make_ref(vm)?;
        return ensure_hook_entry(&mut vm.rt, hlist, idx, r);
    }
    Ok(list::item_at(hlist, idx).unwrap_or(Value::UNDEFINED))
}

fn react_use_memo(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let factory = args.first().copied().unwrap_or(Value::NONE);
    let deps = args.get(1).copied().unwrap_or(Value::UNDEFINED);

    let Some((idx, hooks_list, _, _, _)) = next_hook_slot(HookKind::Memo) else {
        return Ok(invoke_callable(vm, factory, &[]).unwrap_or(Value::UNDEFINED));
    };
    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return Ok(invoke_callable(vm, factory, &[]).unwrap_or(Value::UNDEFINED));
    };

    if let Some(entry) = list::item_at(hlist, idx)
        && let Some(elist) = Gc::<List>::exact(entry)
    {
        let prev_deps = list::item_at(elist, 0).unwrap_or(Value::UNDEFINED);
        if !deps_changed(prev_deps, deps) {
            return Ok(list::item_at(elist, 1).unwrap_or(Value::UNDEFINED));
        }
    }

    let computed = invoke_callable(vm, factory, &[]).unwrap_or(Value::UNDEFINED);
    let entry = list::from_slice(&mut vm.rt, &[deps, computed])?;
    while list::len(hlist) <= idx {
        list::append(&mut vm.rt, hlist, Value::UNDEFINED)?;
    }
    // SAFETY: `idx < list::len(hlist)` guaranteed by loop above.
    unsafe { list::set_item_unchecked(&vm.rt, hlist, idx, entry) };
    Ok(computed)
}

fn react_use_callback(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let func = args.first().copied().unwrap_or(Value::NONE);
    let deps = args.get(1).copied().unwrap_or(Value::UNDEFINED);

    let Some((idx, hooks_list, _, _, _)) = next_hook_slot(HookKind::Callback) else {
        return Ok(func);
    };
    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return Ok(func);
    };

    if let Some(entry) = list::item_at(hlist, idx)
        && let Some(elist) = Gc::<List>::exact(entry)
    {
        let prev_deps = list::item_at(elist, 0).unwrap_or(Value::UNDEFINED);
        if !deps_changed(prev_deps, deps) {
            return Ok(list::item_at(elist, 1).unwrap_or(func));
        }
    }

    let entry = list::from_slice(&mut vm.rt, &[deps, func])?;
    while list::len(hlist) <= idx {
        list::append(&mut vm.rt, hlist, Value::UNDEFINED)?;
    }
    // SAFETY: `idx < list::len(hlist)` guaranteed by loop above.
    unsafe { list::set_item_unchecked(&vm.rt, hlist, idx, entry) };
    Ok(func)
}

fn register_effect(rt: &mut Rt, args: &[Value], is_layout: bool) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let setup = args.first().copied().unwrap_or(Value::NONE);
    let deps = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    let kind = if is_layout {
        HookKind::LayoutEffect
    } else {
        HookKind::Effect
    };

    let Some((idx, hooks_list, _, _, _)) = next_hook_slot(kind) else {
        return Ok(Value::UNDEFINED);
    };
    let Some(hlist) = Gc::<List>::exact(hooks_list) else {
        return Ok(Value::UNDEFINED);
    };

    let mut should_run = true;
    let mut prev_cleanup = Value::NONE;
    if let Some(entry) = list::item_at(hlist, idx)
        && let Some(elist) = Gc::<List>::exact(entry)
    {
        let prev_deps = list::item_at(elist, 0).unwrap_or(Value::UNDEFINED);
        prev_cleanup = list::item_at(elist, 2).unwrap_or(Value::NONE);
        should_run = deps_changed(prev_deps, deps);
    }

    let entry = list::from_slice(&mut vm.rt, &[deps, setup, prev_cleanup])?;
    while list::len(hlist) <= idx {
        list::append(&mut vm.rt, hlist, Value::UNDEFINED)?;
    }
    // SAFETY: `idx < list::len(hlist)` guaranteed by loop above.
    unsafe { list::set_item_unchecked(&vm.rt, hlist, idx, entry) };

    if should_run {
        ACTIVE_RENDER.with(|stack| {
            if let Some(active) = stack.borrow_mut().last_mut() {
                active.pending_effects.push(PendingEffect {
                    hook_index: idx,
                    is_layout,
                });
            }
        });
    }
    Ok(Value::UNDEFINED)
}

fn react_use_effect(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    register_effect(rt, args, false)
}

fn react_use_layout_effect(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    register_effect(rt, args, true)
}

fn react_use_context(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ctx_val = args.first().copied().unwrap_or(Value::NONE);
    let Some(ctx) = native::get::<ReactContextData>(&ctx_val) else {
        return Ok(Value::UNDEFINED);
    };
    let ctx_id = ctx.context_id.clone();
    let default_val = ctx.default_value.get();

    let found_root = ACTIVE_RENDER.with(|stack| {
        stack
            .borrow()
            .last()
            .and_then(|active| active.context_values.get(&ctx_id).copied())
    });
    if let Some(root_slot) = found_root {
        return Ok(SuiRuntime::get_root(vm, root_slot));
    }

    let host_val = ACTIVE_RENDER.with(|stack| {
        stack
            .borrow()
            .last()
            .and_then(|active| active.host_context_snapshot.get(&ctx_id).cloned())
    });
    if let Some(hv) = host_val {
        return Ok(host_value_to_value(vm, &hv));
    }
    Ok(default_val)
}

fn react_create_context(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let default_val = args.first().copied().unwrap_or(Value::UNDEFINED);
    let ctx_id = format!("react-ctx-{}", NEXT_CONTEXT_ID.fetch_add(1, Ordering::Relaxed));

    let prov_ty = ensure_type(vm, &REACT_PROVIDER_TYPE, "ContextProvider")?;
    let provider = native::alloc(
        &mut vm.rt,
        prov_ty,
        ReactProviderData {
            context_id: ctx_id.clone(),
            default_value: Cell::new(default_val),
        },
    )?;

    let ctx_ty = ensure_type(vm, &REACT_CONTEXT_TYPE, "ReactContext")?;
    let ctx = native::alloc(
        &mut vm.rt,
        ctx_ty,
        ReactContextData {
            context_id: ctx_id,
            default_value: Cell::new(default_val),
            provider: Cell::new(provider),
        },
    )?;

    // Also attach `.Provider` / `.Consumer` via JS expando or return a JS object wrapping it?
    // Wait: JS property access `Ctx.Provider` needs `Provider` on the object!
    // Let's check: if `ReactContext` is a JS object with `Provider`, `_defaultValue`, AND we
    // also support `ReactContextData` via attribute lookup OR attach `Provider` as a descriptor
    // on `REACT_CONTEXT_TYPE`! Adding a descriptor / `tp_getattro` or storing `ctx` on a
    // `proto_dict` is super clean. Let's use a `proto_dict` that stores `Provider`, `_ctx`!
    let obj = ensure_js_object(vm)?;
    if let Some(d) = prop_dict(&vm.rt, obj) {
        dict_set_str(vm, d, "Provider", provider)?;
        dict_set_str(vm, d, "_currentValue", default_val)?;
        dict_set_str(vm, d, "__sui_ctx__", ctx)?;
    }
    Ok(obj)
}

fn react_use_context_checked(
    rt: &mut Rt,
    self_: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    // Unwrap JS object `{ Provider, __sui_ctx__ }` if created by `createContext`.
    if let Some(first) = args.first().copied()
        && let Some(d) = prop_dict(rt, first)
    {
        // SAFETY: Native function invoked by active VM thread.
        let vm = unsafe { VmThread::from_rt(rt) };
        if let Some(inner) = dict_get_str(vm, d, "__sui_ctx__") {
            return react_use_context(&mut vm.rt, self_, &[inner], names);
        }
    }
    react_use_context(rt, self_, args, names)
}

fn react_use_id(rt: &mut Rt, _self: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let id_str = match next_hook_slot(HookKind::Id) {
        Some((idx, _, inst_id, _, _)) => format!(":r{}_{idx}:", inst_id.0),
        None => ":r0:".to_owned(),
    };
    string::from_str(rt, &id_str)
}

fn external_store_notify(
    _rt: &mut Rt,
    self_: Value,
    _args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    if let Some(handle) = native::get::<SetStateHandleData>(&self_) {
        handle
            .bus
            .borrow_mut()
            .publish_var(handle.instance_id, "__react_state__", None);
    }
    Ok(Value::UNDEFINED)
}

static EXT_STORE_NOTIFY_DEF: MethodDef =
    MethodDef::method("_extStoreNotify", NativeFn::Keywords(external_store_notify));

fn react_use_sync_external_store(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let subscribe = args.first().copied().unwrap_or(Value::NONE);
    let get_snapshot = args.get(1).copied().unwrap_or(Value::NONE);

    let snap = if is_callable(vm, get_snapshot) {
        invoke_callable(vm, get_snapshot, &[]).unwrap_or(Value::UNDEFINED)
    } else {
        Value::UNDEFINED
    };

    if let Some((idx, hooks_list, inst_id, bus, is_mount)) =
        next_hook_slot(HookKind::ExternalStore)
        && is_mount
        && is_callable(vm, subscribe)
    {
        let ty = ensure_type(vm, &SET_STATE_HANDLE_TYPE, "SetStateHandle")?;
        let handle = native::alloc(
            &mut vm.rt,
            ty,
            SetStateHandleData {
                hooks_list: Cell::new(hooks_list),
                reducer: Cell::new(Value::NONE),
                hook_index: idx,
                instance_id: inst_id.0,
                bus,
            },
        )?;
        let notify_fn = descr::new_native_function(&mut vm.rt, &EXT_STORE_NOTIFY_DEF, handle)?;
        let unsub = invoke_callable(vm, subscribe, &[notify_fn]).unwrap_or(Value::NONE);
        if let Some(hlist) = Gc::<List>::exact(hooks_list) {
            let entry = list::from_slice(&mut vm.rt, &[Value::NONE, Value::NONE, unsub])?;
            let _ = ensure_hook_entry(&mut vm.rt, hlist, idx, entry);
        }
    }
    Ok(snap)
}

fn react_start_transition(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if let Some(&cb) = args.first()
        && is_callable(vm, cb)
    {
        let _ = invoke_callable(vm, cb, &[]);
    }
    Ok(Value::UNDEFINED)
}

fn react_memo(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let component = args.first().copied().unwrap_or(Value::NONE);
    let compare = args.get(1).copied().unwrap_or(Value::NONE);
    let ty = ensure_type(vm, &REACT_MEMO_TYPE, "ReactMemo")?;
    native::alloc(
        &mut vm.rt,
        ty,
        ReactMemoData {
            component: Cell::new(component),
            compare: Cell::new(compare),
        },
    )
}

fn react_forward_ref(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let render = args.first().copied().unwrap_or(Value::NONE);
    let ty = ensure_type(vm, &REACT_FORWARD_REF_TYPE, "ReactForwardRef")?;
    native::alloc(
        &mut vm.rt,
        ty,
        ReactForwardRefData {
            render: Cell::new(render),
        },
    )
}

// ── Element Factories (`jsx`, `jsxs`, `jsxDEV`, `createElement`, `cloneElement`) ──────────

fn react_jsx(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let tag = args.first().copied().unwrap_or(Value::NONE);
    let props = args.get(1).copied().unwrap_or(Value::NONE);
    let mut key = args.get(2).copied().unwrap_or(Value::NONE);

    let props_obj = if prop_dict(&vm.rt, props).is_some() {
        if (key.is_none() || key.is_undefined())
            && let Some(d) = prop_dict(&vm.rt, props)
            && let Some(pk) = dict_get_str(vm, d, "key")
        {
            key = pk;
        }
        props
    } else {
        ensure_js_object(vm)?
    };
    alloc_element(vm, tag, props_obj, key)
}

fn react_create_element(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let tag = args.first().copied().unwrap_or(Value::NONE);
    let raw_props = args.get(1).copied().unwrap_or(Value::NONE);

    let props_obj = ensure_js_object(vm)?;
    let mut key = Value::NONE;
    if let Some(target_d) = prop_dict(&vm.rt, props_obj) {
        if let Some(src_d) = prop_dict(&vm.rt, raw_props) {
            let mut cursor = 0;
            while let Some((k, v)) = dict::next_item(src_d, &mut cursor) {
                if let Some(ks) = Gc::<Str>::exact(k)
                    && ks.to_string() == "key"
                {
                    key = v;
                    continue;
                }
                dict::setitem(&mut vm.rt, target_d, k, v)?;
            }
        }
        if args.len() == 3 {
            dict_set_str(vm, target_d, "children", args[2])?;
        } else if args.len() > 3 {
            let arr = list::from_slice(&mut vm.rt, &args[2..])?;
            dict_set_str(vm, target_d, "children", arr)?;
        }
    }
    alloc_element(vm, tag, props_obj, key)
}

fn react_clone_element(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let elem = args.first().copied().unwrap_or(Value::NONE);
    let extra_props = args.get(1).copied().unwrap_or(Value::NONE);
    let Some(el) = native::get::<SuiElementData>(&elem) else {
        return Ok(elem);
    };
    let tag = el.tag.get();
    let old_props = el.props.get();
    let mut key = el.key.get();

    let merged = ensure_js_object(vm)?;
    if let Some(md) = prop_dict(&vm.rt, merged) {
        if let Some(od) = prop_dict(&vm.rt, old_props) {
            let mut cursor = 0;
            while let Some((k, v)) = dict::next_item(od, &mut cursor) {
                dict::setitem(&mut vm.rt, md, k, v)?;
            }
        }
        if let Some(ed) = prop_dict(&vm.rt, extra_props) {
            let mut cursor = 0;
            while let Some((k, v)) = dict::next_item(ed, &mut cursor) {
                if let Some(ks) = Gc::<Str>::exact(k)
                    && ks.to_string() == "key"
                {
                    key = v;
                    continue;
                }
                dict::setitem(&mut vm.rt, md, k, v)?;
            }
        }
        if args.len() == 3 {
            dict_set_str(vm, md, "children", args[2])?;
        } else if args.len() > 3 {
            let arr = list::from_slice(&mut vm.rt, &args[2..])?;
            dict_set_str(vm, md, "children", arr)?;
        }
    }
    alloc_element(vm, tag, merged, key)
}

fn react_is_valid_element(
    _rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    let ok = args
        .first()
        .is_some_and(|v| native::get::<SuiElementData>(v).is_some());
    Ok(Value::from_bool(ok))
}

fn children_to_array(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let mut out = Vec::new();
    if let Some(&c) = args.first() {
        flatten_children(c, &mut out);
    }
    list::from_slice(rt, &out)
}

fn children_count(_rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let mut out = Vec::new();
    if let Some(&c) = args.first() {
        flatten_children(c, &mut out);
    }
    Ok(int_val(out.len() as i64))
}

fn children_map(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mut items = Vec::new();
    if let Some(&c) = args.first() {
        flatten_children(c, &mut items);
    }
    let func = args.get(1).copied().unwrap_or(Value::NONE);
    let mut mapped = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        let idx = int_val(i as i64);
        if is_callable(vm, func)
            && let Ok(res) = invoke_callable(vm, func, &[item, idx])
            && !res.is_none()
            && !res.is_undefined()
        {
            mapped.push(res);
        }
    }
    list::from_slice(&mut vm.rt, &mapped)
}

fn children_for_each(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mut items = Vec::new();
    if let Some(&c) = args.first() {
        flatten_children(c, &mut items);
    }
    let func = args.get(1).copied().unwrap_or(Value::NONE);
    for (i, item) in items.into_iter().enumerate() {
        let idx = int_val(i as i64);
        if is_callable(vm, func) {
            let _ = invoke_callable(vm, func, &[item, idx]);
        }
    }
    Ok(Value::UNDEFINED)
}

fn children_only(_rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let mut items = Vec::new();
    if let Some(&c) = args.first() {
        flatten_children(c, &mut items);
    }
    Ok(items.first().copied().unwrap_or(Value::UNDEFINED))
}

// ── `react-dom` & `react-dom/client` ──────────────────────────────────────────────────────

fn react_dom_create_portal(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let children = args.first().copied().unwrap_or(Value::NONE);
    let container = args.get(1).copied().unwrap_or_else(|| int_val(0));
    let key = args.get(2).copied().unwrap_or(Value::NONE);

    let portal = alloc_sentinel(vm, SentinelKind::Portal)?;
    let props = ensure_js_object(vm)?;
    if let Some(d) = prop_dict(&vm.rt, props) {
        dict_set_str(vm, d, "children", children)?;
        dict_set_str(vm, d, "container", container)?;
    }
    alloc_element(vm, portal, props, key)
}

fn react_dom_flush_sync(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let res = if let Some(&cb) = args.first()
        && is_callable(vm, cb)
    {
        invoke_callable(vm, cb, &[]).unwrap_or(Value::UNDEFINED)
    } else {
        Value::UNDEFINED
    };
    let (host, runtime) = default_js_env();
    let mut h = host.borrow_mut();
    let mut r = runtime.borrow_mut();
    r.flush_dirty(vm, &mut *h);
    Ok(res)
}

fn react_root_render(rt: &mut Rt, self_: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(root_data) = native::get::<ReactRootData>(&self_) else {
        return Ok(Value::UNDEFINED);
    };
    let elem = args.first().copied().unwrap_or(Value::NONE);
    let mut host = root_data.host.borrow_mut();
    let mut runtime = root_data.runtime.borrow_mut();
    if let Some(prev) = root_data.mounted_instance.take() {
        runtime.unmount(vm, prev, &mut *host);
    }
    if let Ok(id) = runtime.mount_react_element(vm, elem, &mut *host, root_data.container) {
        root_data.mounted_instance.set(Some(id));
    }
    Ok(Value::UNDEFINED)
}

fn react_root_unmount(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(root_data) = native::get::<ReactRootData>(&self_) else {
        return Ok(Value::UNDEFINED);
    };
    if let Some(prev) = root_data.mounted_instance.take() {
        let mut host = root_data.host.borrow_mut();
        let mut runtime = root_data.runtime.borrow_mut();
        runtime.unmount(vm, prev, &mut *host);
    }
    Ok(Value::UNDEFINED)
}

static ROOT_RENDER_DEF: MethodDef =
    MethodDef::method("render", NativeFn::Keywords(react_root_render));
static ROOT_UNMOUNT_DEF: MethodDef =
    MethodDef::method("unmount", NativeFn::Keywords(react_root_unmount));

fn react_dom_create_root(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (host, runtime) = default_js_env();
    let container = args
        .first()
        .and_then(|v| {
            if v.is_int() {
                Some(HostNode(v.as_int() as u64))
            } else {
                None
            }
        })
        .unwrap_or_else(|| host.borrow().root());

    let ty = ensure_type(vm, &REACT_ROOT_HANDLE_TYPE, "ReactRootHandle")?;
    let handle = native::alloc(
        &mut vm.rt,
        ty,
        ReactRootData {
            container,
            mounted_instance: Cell::new(None),
            host,
            runtime,
        },
    )?;

    let obj = ensure_js_object(vm)?;
    if let Some(d) = prop_dict(&vm.rt, obj) {
        let render_fn = descr::new_native_function(&mut vm.rt, &ROOT_RENDER_DEF, handle)?;
        let unmount_fn = descr::new_native_function(&mut vm.rt, &ROOT_UNMOUNT_DEF, handle)?;
        dict_set_str(vm, d, "render", render_fn)?;
        dict_set_str(vm, d, "unmount", unmount_fn)?;
    }
    Ok(obj)
}

// ── `x2:ui` JavaScript Module ─────────────────────────────────────────────────────────────

fn js_testhost_to_html(rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<JsTestHostData>(&self_) else {
        return string::from_str(rt, "");
    };
    let html = data.host.borrow().to_html();
    string::from_str(rt, &html)
}

fn js_testhost_root(_rt: &mut Rt, self_: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(data) = native::get::<JsTestHostData>(&self_) else {
        return Ok(int_val(0));
    };
    let r = data.host.borrow().root();
    Ok(int_val(r.0 as i64))
}

fn js_testhost_dispatch(
    rt: &mut Rt,
    self_: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(data) = native::get::<JsTestHostData>(&self_) else {
        return Ok(int_val(0));
    };
    let node_id = args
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
    let count = runtime.dispatch_event(vm, &mut host, node_id, &event, payload);
    Ok(int_val(count as i64))
}

static JS_TH_TO_HTML_DEF: MethodDef =
    MethodDef::method("toHtml", NativeFn::Keywords(js_testhost_to_html));
static JS_TH_ROOT_DEF: MethodDef =
    MethodDef::method("root", NativeFn::Keywords(js_testhost_root));
static JS_TH_DISPATCH_DEF: MethodDef =
    MethodDef::method("dispatchEvent", NativeFn::Keywords(js_testhost_dispatch));

fn x2_ui_create_test_host(
    rt: &mut Rt,
    _self: Value,
    _args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = ensure_type(vm, &JS_TEST_HOST_TYPE, "JsTestHost")?;
    let host = Rc::new(RefCell::new(TestHost::new()));
    let runtime = Rc::new(RefCell::new(SuiRuntime::new()));
    let handle = native::alloc(
        &mut vm.rt,
        ty,
        JsTestHostData {
            host: Rc::clone(&host),
            runtime: Rc::clone(&runtime),
        },
    )?;

    let obj = ensure_js_object(vm)?;
    if let Some(d) = prop_dict(&vm.rt, obj) {
        let to_html = descr::new_native_function(&mut vm.rt, &JS_TH_TO_HTML_DEF, handle)?;
        let root_fn = descr::new_native_function(&mut vm.rt, &JS_TH_ROOT_DEF, handle)?;
        let dispatch = descr::new_native_function(&mut vm.rt, &JS_TH_DISPATCH_DEF, handle)?;
        dict_set_str(vm, d, "toHtml", to_html)?;
        dict_set_str(vm, d, "root", root_fn)?;
        dict_set_str(vm, d, "dispatchEvent", dispatch)?;
        dict_set_str(vm, d, "__sui_host__", handle)?;
    }
    Ok(obj)
}

fn x2_ui_render_to_string(
    rt: &mut Rt,
    _self: Value,
    args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let comp_or_el = args.first().copied().unwrap_or(Value::NONE);
    let props_val = args.get(1).copied().unwrap_or(Value::NONE);

    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    if let Some(compiled) = crate::py_module::extract_compiled_sui(comp_or_el) {
        let map = extract_props_map(vm, props_val);
        let _ = runtime.mount_compiled(vm, compiled, &mut host, root, &map);
    } else if native::get::<SuiElementData>(&comp_or_el).is_some() {
        let _ = runtime.mount_react_element(vm, comp_or_el, &mut host, root);
    } else if is_callable(vm, comp_or_el) {
        let props_obj = if prop_dict(&vm.rt, props_val).is_some() {
            props_val
        } else {
            ensure_js_object(vm)?
        };
        let _ =
            runtime.mount_react_value_props(vm, comp_or_el, props_obj, &mut host, root, HashMap::new());
    } else if let Some(src) = Gc::<Str>::exact(comp_or_el) {
        let text = src.to_string();
        if let Ok(compiled) = compile_sui("<inline.sui>", &text) {
            let map = extract_props_map(vm, props_val);
            let _ = runtime.mount_compiled(vm, compiled, &mut host, root, &map);
        }
    }

    let html = host.to_html();
    string::from_str(&mut vm.rt, &html)
}

fn x2_ui_mount(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let comp = args.first().copied().unwrap_or(Value::NONE);
    let host_arg = args.get(1).copied().unwrap_or(Value::NONE);
    let props_arg = args.get(2).copied().unwrap_or(Value::NONE);

    let (host, runtime) = if let Some(d) = prop_dict(&vm.rt, host_arg)
        && let Some(h) = dict_get_str(vm, d, "__sui_host__")
        && let Some(data) = native::get::<JsTestHostData>(&h)
    {
        (Rc::clone(&data.host), Rc::clone(&data.runtime))
    } else {
        default_js_env()
    };

    let root = host.borrow().root();
    let mut h = host.borrow_mut();
    let mut r = runtime.borrow_mut();

    let id = if let Some(compiled) = crate::py_module::extract_compiled_sui(comp) {
        let map = extract_props_map(vm, props_arg);
        r.mount_compiled(vm, compiled, &mut *h, root, &map).ok()
    } else if native::get::<SuiElementData>(&comp).is_some() {
        r.mount_react_element(vm, comp, &mut *h, root).ok()
    } else if is_callable(vm, comp) {
        let props_obj = if prop_dict(&vm.rt, props_arg).is_some() {
            props_arg
        } else {
            ensure_js_object(vm)?
        };
        r.mount_react_value_props(vm, comp, props_obj, &mut *h, root, HashMap::new())
            .ok()
    } else {
        None
    };

    Ok(int_val(id.map_or(0, |i| i64::from(i.0))))
}

fn x2_ui_flush(rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let host_arg = args.first().copied().unwrap_or(Value::NONE);
    let (host, runtime) = if let Some(d) = prop_dict(&vm.rt, host_arg)
        && let Some(h) = dict_get_str(vm, d, "__sui_host__")
        && let Some(data) = native::get::<JsTestHostData>(&h)
    {
        (Rc::clone(&data.host), Rc::clone(&data.runtime))
    } else {
        default_js_env()
    };
    let mut h = host.borrow_mut();
    let mut r = runtime.borrow_mut();
    let count = r.flush_dirty(vm, &mut *h);
    Ok(int_val(count as i64))
}

fn x2_ui_publish(_rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let (_, runtime) = default_js_env();
    let obj = args.first().copied().unwrap_or(Value::NONE);
    let notified = runtime.borrow().publish_object(obj);
    Ok(Value::from_bool(notified))
}

fn x2_ui_inspect(rt: &mut Rt, _self: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    // SAFETY: Native function invoked by active VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (_, runtime) = default_js_env();
    let snap = runtime.borrow().inspect();
    let obj = ensure_js_object(vm)?;
    if let Some(d) = prop_dict(&vm.rt, obj) {
        dict_set_str(vm, d, "mountedInstances", int_val(snap.mounted_instances as i64))?;
        dict_set_str(vm, d, "activeSlots", int_val(snap.active_slots as i64))?;
        dict_set_str(vm, d, "activeBlocks", int_val(snap.active_blocks as i64))?;
        dict_set_str(vm, d, "flushCount", int_val(snap.flush_count as i64))?;
        dict_set_str(vm, d, "memoHits", int_val(snap.memo_stats.hits as i64))?;
        dict_set_str(vm, d, "memoSkips", int_val(snap.memo_stats.unchanged_skips as i64))?;
        dict_set_str(vm, d, "memoEvaluations", int_val(snap.memo_stats.evaluations as i64))?;
    }
    Ok(obj)
}

// ── JS Module Tables & Builders ───────────────────────────────────────────────────────────

static REACT_EXPORTS: &[MethodDef] = &[
    MethodDef::method("useState", NativeFn::Keywords(react_use_state)),
    MethodDef::method("useReducer", NativeFn::Keywords(react_use_reducer)),
    MethodDef::method("useEffect", NativeFn::Keywords(react_use_effect)),
    MethodDef::method("useLayoutEffect", NativeFn::Keywords(react_use_layout_effect)),
    MethodDef::method("useMemo", NativeFn::Keywords(react_use_memo)),
    MethodDef::method("useCallback", NativeFn::Keywords(react_use_callback)),
    MethodDef::method("useRef", NativeFn::Keywords(react_use_ref)),
    MethodDef::method("useContext", NativeFn::Keywords(react_use_context_checked)),
    MethodDef::method("createContext", NativeFn::Keywords(react_create_context)),
    MethodDef::method("useId", NativeFn::Keywords(react_use_id)),
    MethodDef::method(
        "useSyncExternalStore",
        NativeFn::Keywords(react_use_sync_external_store),
    ),
    MethodDef::method("startTransition", NativeFn::Keywords(react_start_transition)),
    MethodDef::method("memo", NativeFn::Keywords(react_memo)),
    MethodDef::method("forwardRef", NativeFn::Keywords(react_forward_ref)),
    MethodDef::method("createElement", NativeFn::Keywords(react_create_element)),
    MethodDef::method("cloneElement", NativeFn::Keywords(react_clone_element)),
    MethodDef::method("isValidElement", NativeFn::Keywords(react_is_valid_element)),
];

static CHILDREN_EXPORTS: &[MethodDef] = &[
    MethodDef::method("map", NativeFn::Keywords(children_map)),
    MethodDef::method("forEach", NativeFn::Keywords(children_for_each)),
    MethodDef::method("count", NativeFn::Keywords(children_count)),
    MethodDef::method("toArray", NativeFn::Keywords(children_to_array)),
    MethodDef::method("only", NativeFn::Keywords(children_only)),
];

static JSX_RUNTIME_EXPORTS: &[MethodDef] = &[
    MethodDef::method("jsx", NativeFn::Keywords(react_jsx)),
    MethodDef::method("jsxs", NativeFn::Keywords(react_jsx)),
    MethodDef::method("jsxDEV", NativeFn::Keywords(react_jsx)),
];

static REACT_DOM_CLIENT_EXPORTS: &[MethodDef] = &[MethodDef::method(
    "createRoot",
    NativeFn::Keywords(react_dom_create_root),
)];

static REACT_DOM_EXPORTS: &[MethodDef] = &[
    MethodDef::method("createPortal", NativeFn::Keywords(react_dom_create_portal)),
    MethodDef::method("flushSync", NativeFn::Keywords(react_dom_flush_sync)),
];

static X2_UI_EXPORTS: &[MethodDef] = &[
    MethodDef::method("mount", NativeFn::Keywords(x2_ui_mount)),
    MethodDef::method("flush", NativeFn::Keywords(x2_ui_flush)),
    MethodDef::method("renderToString", NativeFn::Keywords(x2_ui_render_to_string)),
    MethodDef::method("createTestHost", NativeFn::Keywords(x2_ui_create_test_host)),
    MethodDef::method("publish", NativeFn::Keywords(x2_ui_publish)),
    MethodDef::method("inspect", NativeFn::Keywords(x2_ui_inspect)),
];

/// Builds the `"react"` JS module namespace dict (including `default` export).
pub fn react_module(vm: &mut VmThread) -> PyResult<Value> {
    let ns_val = dict::new(&mut vm.rt)?;
    let ns = Gc::<Dict>::exact(ns_val).expect("fresh dict");
    js_runtime::add_natives(&mut vm.rt, ns, REACT_EXPORTS)?;

    let fragment = alloc_sentinel(vm, SentinelKind::Fragment)?;
    dict_set_str(vm, ns, "Fragment", fragment)?;

    let children_obj = ensure_js_object(vm)?;
    if let Some(cd) = prop_dict(&vm.rt, children_obj) {
        js_runtime::add_natives(&mut vm.rt, cd, CHILDREN_EXPORTS)?;
    }
    dict_set_str(vm, ns, "Children", children_obj)?;

    // Build `default` JS object mirroring all named exports so `import React from "react"` works.
    let default_obj = ensure_js_object(vm)?;
    if let Some(dd) = prop_dict(&vm.rt, default_obj) {
        let mut cursor = 0;
        while let Some((k, v)) = dict::next_item(ns, &mut cursor) {
            dict::setitem(&mut vm.rt, dd, k, v)?;
        }
    }
    let def_key = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, def_key, default_obj)?;
    Ok(ns_val)
}

/// Builds the `"react/jsx-runtime"` and `"react/jsx-dev-runtime"` JS module namespace dict.
pub fn jsx_runtime_module(vm: &mut VmThread) -> PyResult<Value> {
    let ns_val = dict::new(&mut vm.rt)?;
    let ns = Gc::<Dict>::exact(ns_val).expect("fresh dict");
    js_runtime::add_natives(&mut vm.rt, ns, JSX_RUNTIME_EXPORTS)?;
    let fragment = alloc_sentinel(vm, SentinelKind::Fragment)?;
    dict_set_str(vm, ns, "Fragment", fragment)?;
    let def_key = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, def_key, ns_val)?;
    Ok(ns_val)
}

/// Builds the `"react-dom/client"` JS module namespace dict.
pub fn react_dom_client_module(vm: &mut VmThread) -> PyResult<Value> {
    let ns_val = dict::new(&mut vm.rt)?;
    let ns = Gc::<Dict>::exact(ns_val).expect("fresh dict");
    js_runtime::add_natives(&mut vm.rt, ns, REACT_DOM_CLIENT_EXPORTS)?;
    let default_obj = ensure_js_object(vm)?;
    if let Some(dd) = prop_dict(&vm.rt, default_obj) {
        js_runtime::add_natives(&mut vm.rt, dd, REACT_DOM_CLIENT_EXPORTS)?;
    }
    let def_key = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, def_key, default_obj)?;
    Ok(ns_val)
}

/// Builds the `"react-dom"` JS module namespace dict.
pub fn react_dom_module(vm: &mut VmThread) -> PyResult<Value> {
    let ns_val = dict::new(&mut vm.rt)?;
    let ns = Gc::<Dict>::exact(ns_val).expect("fresh dict");
    js_runtime::add_natives(&mut vm.rt, ns, REACT_DOM_EXPORTS)?;
    let default_obj = ensure_js_object(vm)?;
    if let Some(dd) = prop_dict(&vm.rt, default_obj) {
        js_runtime::add_natives(&mut vm.rt, dd, REACT_DOM_EXPORTS)?;
    }
    let def_key = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, def_key, default_obj)?;
    Ok(ns_val)
}

/// Builds the `"x2:ui"` JS module namespace dict.
pub fn x2_ui_js_module(vm: &mut VmThread) -> PyResult<Value> {
    let ns_val = dict::new(&mut vm.rt)?;
    let ns = Gc::<Dict>::exact(ns_val).expect("fresh dict");
    js_runtime::add_natives(&mut vm.rt, ns, X2_UI_EXPORTS)?;
    let default_obj = ensure_js_object(vm)?;
    if let Some(dd) = prop_dict(&vm.rt, default_obj) {
        js_runtime::add_natives(&mut vm.rt, dd, X2_UI_EXPORTS)?;
    }
    let def_key = intern::intern_static(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, ns, def_key, default_obj)?;
    Ok(ns_val)
}
