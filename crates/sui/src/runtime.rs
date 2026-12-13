//! Host-agnostic `.sui` & `.tsx` runtime: mounts compiled templates onto any [`UiHost`],
//! manages GC-rooted component state, drives Svelte-style compile-time pub/sub reactivity
//! ([`UiPubSub`]) and automatic `MemoNode` memoization, runs surgical O(dirty) updates,
//! dispatches events/inputs/shortcuts, and isolates errors behind non-fatal boundaries.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use abi::Value;
use frontend::ast::Mode;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{
    BuiltinType, Gc, MethodDef, Name, NativeFn, PyResult, Rt, TypeFlags, container, descr,
    intern, number, repr, typeops,
};
use vm::{StateKey, TypeKey, VmThread, call, function, source};

use crate::ast::ScriptLang;
use crate::compile::{CompileError, compile_sui};
use crate::host::{
    DragSpec, DrawCmd, DropSpec, ErrorDiagnostic, EventModifiers, EventSpec, ExitSpec, FlipSpec,
    HandlerId, HostNode, HostValue, InputSync, LayerDismiss, LayerFocus, LayerKind, LayerSpec,
    SheetId, ShortcutClaim, SwipeSpec, UiHost, VListSpec,
};
use crate::memo::{MemoStats, MemoStore, values_structurally_equal};
use crate::reactive::{
    EqKey, PubSubStats, ScriptDepInfo, SubscriberId, Topic, UiPubSub, extract_expr_dep_vars,
    instrument_python_script, instrument_ts_script,
};
use crate::reconcile::{KeyScopePool, KeyedItem, compute_vlist_window, reconcile_keyed};
use crate::template::{
    BlueprintKind, CompiledExpr, CompiledSui, CompiledTemplate, ControlBlock, DirectiveKind,
    NodeRef, PatchKind, PropSpec,
};

/// Interpreter-wide GC-traced list holding all `SuiRuntime` rooted values (module dicts,
/// memo caches, event handler closures, React `HookStore` state, ref handles).
static SUI_ROOTS_KEY: StateKey = StateKey::new("sui.roots");
/// Native object type holding a `(Rc<RefCell<UiPubSub>>, InstanceId)` binding for `__sui_pub__`.
static PUB_HANDLE_TYPE: TypeKey = TypeKey::new("sui.PubHandle");

/// Handle to a mounted `.sui` or `.tsx` component instance inside [`SuiRuntime`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct InstanceId(pub u32);

/// DevTools introspection snapshot returned by [`SuiRuntime::inspect`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InspectSnapshot {
    /// Underlying Svelte-style [`UiPubSub`] statistics.
    pub pubsub_stats: PubSubStats,
    /// Automatic `MemoNode` cache hit/skip statistics.
    pub memo_stats: MemoStats,
    /// Number of currently mounted component instances.
    pub mounted_instances: usize,
    /// Number of live reactive leaf `PatchSlot`s.
    pub active_slots: usize,
    /// Number of live reactive `ControlBlock`s.
    pub active_blocks: usize,
    /// Cumulative `flush_dirty` cycles executed.
    pub flush_count: u64,
}

/// Identifies what a [`SubscriberId`] updates during `flush_dirty`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SubTarget {
    /// A [`PatchSlot`] inside a live [`Fragment`].
    Slot {
        instance: InstanceId,
        fragment: usize,
        slot_index: usize,
    },
    /// A [`ControlBlock`] inside a live [`Fragment`].
    Block {
        instance: InstanceId,
        fragment: usize,
        block_index: usize,
    },
    /// A mounted React `.tsx` function component instance.
    ReactComponent { instance: InstanceId },
}

/// Registered event / input / shortcut callback entry.
#[derive(Clone, Debug)]
pub(crate) enum HandlerKind {
    /// Invokes a Python/JS callable (or evaluates an inline handler expression).
    ScriptExpr {
        instance: InstanceId,
        fragment: usize,
        expr: CompiledExpr,
        lang: ScriptLang,
    },
    /// Two-way `bind:value` write-back into the component scope.
    BindValue {
        instance: InstanceId,
        fragment: usize,
        target: String,
        lang: ScriptLang,
    },
    /// Direct GC-rooted callable `Value` (used by `@shortcut` and React `onClick={fn}`).
    Callable {
        instance: InstanceId,
        root_slot: usize,
    },
}

/// Live mounted state of one [`ControlBlock`].
#[derive(Debug)]
pub(crate) enum LiveBlock {
    If {
        active_branch: Option<usize>, // usize::MAX = else branch
        child_fragment: Option<usize>,
    },
    Match {
        active_case: Option<usize>,
        child_fragment: Option<usize>,
    },
    Each {
        items: Vec<KeyedItem<usize>>, // payload = child fragment id
        empty_fragment: Option<usize>,
    },
    Memo {
        last_key_root: usize,
        has_key: bool,
        child_fragment: usize,
    },
    VList {
        container: HostNode,
        items: Vec<KeyedItem<usize>>,
        scroll_top: f64,
        viewport_height: f64,
    },
    Layer {
        container: HostNode,
        child_fragment: usize,
    },
    Split {
        container: HostNode,
        child_fragment: usize,
    },
    Canvas {
        container: HostNode,
    },
    Embed {
        node: HostNode,
    },
    HostComponent {
        node: HostNode,
        name: String,
    },
    ChildComponent {
        child_instance: InstanceId,
    },
    Slot {
        child_fragment: Option<usize>,
    },
}

/// Cached last-rendered value for a `PatchSlot` so unchanged updates emit 0 host DOM ops.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum SlotCache {
    #[default]
    Empty,
    Text(String),
    Bool(bool),
    OptStr(Option<String>),
}

/// Pre-parsed simple expression atom evaluated directly in Rust without entering a VM frame.
#[derive(Clone, Debug)]
enum FastAtom {
    Ident(String),
    Field { base: String, key: String },
    Int(i64),
    Bool(bool),
    Str(String),
}

/// Pre-parsed simple expression evaluated directly in Rust (0 VM frame overhead) with automatic
/// O(1) `Topic::VarEq` selector indexing for `local_expr == global_var` comparisons.
#[derive(Clone, Debug)]
enum FastExpr {
    Atom(FastAtom),
    Cmp {
        lhs: FastAtom,
        rhs: FastAtom,
        equal: bool,
    },
}

/// A live mounted instantiation of a [`CompiledTemplate`].
#[derive(Debug)]
pub(crate) struct Fragment {
    pub instance: InstanceId,
    pub template: CompiledTemplate,
    pub parent_node: HostNode,
    pub after_anchor: Option<HostNode>,
    pub key_scope: Option<String>,
    pub nodes: Vec<HostNode>,
    pub slot_subs: Vec<SubscriberId>,
    pub slot_cache: Vec<SlotCache>,
    pub block_subs: Vec<SubscriberId>,
    pub blocks: Vec<LiveBlock>,
    /// Local loop variable bindings `(name, root_slot)` visible inside this fragment (inherited + own).
    pub locals: Vec<(String, usize)>,
    /// Root slots allocated & owned by this fragment (freed on unmount).
    pub owned_roots: Vec<usize>,
    pub handlers: Vec<HandlerId>,
}

/// Mounted `.sui` or `.tsx` component instance.
#[derive(Debug)]
pub(crate) struct SuiInstance {
    pub id: InstanceId,
    pub path: String,
    pub compiled: Option<CompiledSui>,
    pub lang: ScriptLang,
    pub dep_info: ScriptDepInfo,
    pub parent: HostNode,
    pub globals_root: usize,
    pub last_pub_mask: i64,
    pub sheet_id: Option<SheetId>,
    pub root_fragment: Option<usize>,
    pub slot_template: Option<(CompiledTemplate, usize, ScriptLang)>,
    pub shortcuts: Vec<HandlerId>,
    pub react_state: Option<crate::react::ReactInstanceState>,
}

struct PubHandleData {
    bus: Rc<RefCell<UiPubSub>>,
    instance_id: u32,
}

// SAFETY: `PubHandleData` holds no GC `Value` references.
unsafe impl NativeObject for PubHandleData {
    fn trace(&self, _tracer: &mut gc::Tracer) {}
}

fn sui_pub_native(_rt: &mut Rt, self_: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let Some(handle) = native::get::<PubHandleData>(&self_) else {
        return Ok(Value::NONE);
    };
    let name = args.first().copied().unwrap_or(Value::NONE);
    let val = args.get(1).copied();
    if let Some(s) = Gc::<Str>::exact(name) {
        handle
            .bus
            .borrow_mut()
            .publish_var(handle.instance_id, &s.to_string(), val);
    } else if let Some(v) = val
        && v.is_heap()
    {
        handle.bus.borrow_mut().publish_object(v.addr());
    }
    Ok(Value::NONE)
}

static SUI_PUB_DEF: MethodDef =
    MethodDef::method("__sui_pub__", NativeFn::Keywords(sui_pub_native));

/// Host-agnostic UI runtime driving `.sui` and `.tsx` components on any [`UiHost`].
pub struct SuiRuntime {
    next_instance_id: u32,
    next_sub_id: u32,
    next_handler_id: u64,
    pub(crate) bus: Rc<RefCell<UiPubSub>>,
    pub(crate) instances: HashMap<InstanceId, SuiInstance>,
    pub(crate) fragments: Vec<Option<Fragment>>,
    pub(crate) subscribers: HashMap<SubscriberId, SubTarget>,
    pub(crate) handlers: HashMap<HandlerId, HandlerKind>,
    pub(crate) memos: MemoStore,
    pub(crate) key_scopes: KeyScopePool<usize>,
    pub(crate) compiled_by_path: HashMap<String, CompiledSui>,
    /// Recycled root slot indices inside `SUI_ROOTS_KEY`.
    free_roots: Vec<usize>,
    /// Compiled callable cache: `instance_id -> expr_src -> [(param_names, fn_root_slot)]`.
    expr_fn_cache: HashMap<u32, HashMap<String, Vec<(Vec<String>, usize)>>>,
    /// Cached static dependency variable names: `instance_id -> expr_src -> dep_vars`.
    expr_dep_vars_cache: HashMap<u32, HashMap<String, Vec<String>>>,
    /// Cached fast-path AST for simple template expressions (identifiers, field/dict lookups, `==`/`!=`).
    expr_fast_cache: HashMap<String, Option<FastExpr>>,
    flush_count: u64,
}

impl Default for SuiRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl SuiRuntime {
    /// Creates a new empty [`SuiRuntime`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_instance_id: 1,
            next_sub_id: 1,
            next_handler_id: 1,
            bus: Rc::new(RefCell::new(UiPubSub::new())),
            instances: HashMap::new(),
            fragments: Vec::new(),
            subscribers: HashMap::new(),
            handlers: HashMap::new(),
            memos: MemoStore::new(),
            key_scopes: KeyScopePool::new(),
            compiled_by_path: HashMap::new(),
            free_roots: Vec::new(),
            expr_fn_cache: HashMap::new(),
            expr_dep_vars_cache: HashMap::new(),
            expr_fast_cache: HashMap::new(),
            flush_count: 0,
        }
    }

    /// Returns a shared handle to the runtime's [`UiPubSub`] bus (e.g. so external Rust
    /// `OpaqueType` host objects can call `bus.borrow_mut().publish_object(ptr)`).
    #[must_use]
    pub fn bus(&self) -> Rc<RefCell<UiPubSub>> {
        Rc::clone(&self.bus)
    }

    /// Publishes an update to component variable `(instance, name)` (and its current value if
    /// it is a heap object), marking all readers dirty.
    pub fn publish_var(&self, vm: &VmThread, instance: InstanceId, name: &str) -> bool {
        let val = self.instance_globals(vm, instance).and_then(|g| {
            let d = Gc::<Dict>::exact(g)?;
            let mut cursor = 0;
            while let Some((k, v)) = dict::next_item(d, &mut cursor) {
                if let Some(ks) = Gc::<Str>::exact(k)
                    && ks.to_string() == name
                {
                    return Some(v);
                }
            }
            None
        });
        self.bus.borrow_mut().publish_var(instance.0, name, val)
    }

    /// Publishes an update to a shared heap object (notifying all readers of that object across
    /// every `.sui` and `.tsx` component).
    pub fn publish_object(&self, obj: Value) -> bool {
        if obj.is_heap() {
            self.bus.borrow_mut().publish_object(obj.addr())
        } else {
            false
        }
    }

    /// Allocates a new unique [`SubscriberId`].
    pub(crate) fn alloc_sub(&mut self) -> SubscriberId {
        let id = SubscriberId(self.next_sub_id);
        self.next_sub_id += 1;
        id
    }

    /// Allocates a new unique [`HandlerId`].
    pub(crate) fn alloc_handler_id(&mut self) -> HandlerId {
        let id = HandlerId(self.next_handler_id);
        self.next_handler_id += 1;
        id
    }

    /// Allocates a new unique [`InstanceId`].
    pub(crate) fn alloc_instance_id(&mut self) -> InstanceId {
        let id = InstanceId(self.next_instance_id);
        self.next_instance_id += 1;
        id
    }

    /// Ensures the GC-traced root list exists on `vm` and returns it.
    pub(crate) fn ensure_root_list(vm: &mut VmThread) -> Gc<List> {
        let existing = vm.state(&SUI_ROOTS_KEY);
        if let Some(list) = Gc::<List>::exact(existing) {
            return list;
        }
        let val = list::from_slice(&mut vm.rt, &[]).expect("alloc sui root list");
        vm.set_state(&SUI_ROOTS_KEY, val);
        Gc::<List>::exact(val).expect("exact list")
    }

    /// Allocates a GC-rooted slot initialized to `value`, returning its slot index.
    pub(crate) fn alloc_root(vm: &mut VmThread, value: Value) -> usize {
        let roots = Self::ensure_root_list(vm);
        let idx = list::len(roots);
        list::append(&mut vm.rt, roots, value).expect("append sui root");
        idx
    }

    /// Reads GC-rooted slot `idx`.
    pub(crate) fn get_root(vm: &VmThread, idx: usize) -> Value {
        let existing = vm.state(&SUI_ROOTS_KEY);
        let Some(roots) = Gc::<List>::exact(existing) else {
            return Value::NONE;
        };
        list::item_at(roots, idx).unwrap_or(Value::NONE)
    }

    /// Overwrites GC-rooted slot `idx` with `value` (running the GC write barrier).
    pub(crate) fn set_root(vm: &mut VmThread, idx: usize, value: Value) {
        let roots = Self::ensure_root_list(vm);
        if idx < list::len(roots) {
            // SAFETY: `idx < list::len(roots)` verified just above; `set_item_unchecked` runs GC barrier.
            unsafe { list::set_item_unchecked(&vm.rt, roots, idx, value) };
        }
    }

    /// Allocates a GC-rooted slot, reusing recycled slots from `free_roots` when available.
    pub(crate) fn alloc_root_slot(&mut self, vm: &mut VmThread, value: Value) -> usize {
        if let Some(slot) = self.free_roots.pop() {
            Self::set_root(vm, slot, value);
            slot
        } else {
            Self::alloc_root(vm, value)
        }
    }

    /// Clears GC-rooted slot `idx` to `None` and returns it to the free-list for reuse.
    pub(crate) fn free_root_slot(&mut self, vm: &mut VmThread, idx: usize) {
        Self::set_root(vm, idx, Value::NONE);
        self.free_roots.push(idx);
    }

    /// Drops compiled expression callables and cached static dependency lists for `instance`.
    pub(crate) fn clear_instance_caches(&mut self, vm: &mut VmThread, instance: InstanceId) {
        if let Some(exprs) = self.expr_fn_cache.remove(&instance.0) {
            for entries in exprs.into_values() {
                for (_, root_slot) in entries {
                    self.free_root_slot(vm, root_slot);
                }
            }
        }
        self.expr_dep_vars_cache.remove(&instance.0);
    }

    /// Parses, compiles, and mounts a `.sui` source string onto `host` under `parent`.
    pub fn mount_source(
        &mut self,
        vm: &mut VmThread,
        path: &str,
        source_text: &str,
        host: &mut dyn UiHost,
        parent: HostNode,
        props: &BTreeMap<String, Value>,
    ) -> Result<InstanceId, CompileError> {
        let compiled = compile_sui(path, source_text)?;
        self.compiled_by_path
            .insert(path.to_owned(), compiled.clone());
        self.mount_compiled(vm, compiled, host, parent, props)
            .map_err(|msg| CompileError {
                file: path.to_owned(),
                line: 1,
                col: 1,
                message: msg,
            })
    }

    /// Mounts a precompiled [`CompiledSui`] onto `host` under `parent`.
    pub fn mount_compiled(
        &mut self,
        vm: &mut VmThread,
        compiled: CompiledSui,
        host: &mut dyn UiHost,
        parent: HostNode,
        props: &BTreeMap<String, Value>,
    ) -> Result<InstanceId, String> {
        let id = self.alloc_instance_id();
        let lang = compiled
            .script
            .as_ref()
            .map_or(ScriptLang::Python, |s| s.lang);

        let globals = dict::new(&mut vm.rt).map_err(|_| take_vm_error(vm))?;
        let globals_root = Self::alloc_root(vm, globals);
        let gdict = Gc::<Dict>::exact(globals).expect("dict");

        let dunder_name = vm.rt.name(Name::DunderName);
        let mod_name =
            string::from_str(&mut vm.rt, &compiled.scope).map_err(|_| take_vm_error(vm))?;
        dict::setitem(&mut vm.rt, gdict, dunder_name, mod_name).map_err(|_| take_vm_error(vm))?;

        let dunder_file = vm.rt.name(Name::File);
        let file_str =
            string::from_str(&mut vm.rt, &compiled.path).map_err(|_| take_vm_error(vm))?;
        dict::setitem(&mut vm.rt, gdict, dunder_file, file_str).map_err(|_| take_vm_error(vm))?;

        // Install `__sui_pub__`, `@shortcut`, `@effect`, and `props` into component scope.
        let shortcuts_list = list::from_slice(&mut vm.rt, &[]).map_err(|_| take_vm_error(vm))?;
        self.install_pub_helper(vm, gdict, id)
            .map_err(|_| take_vm_error(vm))?;
        install_sui_script_helpers(vm, gdict, shortcuts_list, props)
            .map_err(|_| take_vm_error(vm))?;

        // Instrument & execute `<script>` block (Python or TypeScript).
        let mut dep_info = ScriptDepInfo::default();
        if let Some(script) = &compiled.script {
            let (instrumented, info) = match script.lang {
                ScriptLang::Python => instrument_python_script(&script.source),
                ScriptLang::TypeScript => instrument_ts_script(&script.source),
            };
            dep_info = info;
            if let Err(msg) =
                exec_component_script(vm, &compiled.path, script.lang, &instrumented, globals)
            {
                host.report_error(
                    parent,
                    &ErrorDiagnostic {
                        file: compiled.path.clone(),
                        line: Some(script.start_line),
                        col: Some(1),
                        message: msg.clone(),
                    },
                );
                return Err(msg);
            }
        }

        // Mount optional `<style>` sheet.
        let sheet_id = if let Some(style) = &compiled.style {
            match host.mount_sheet(&style.scope, &style.css) {
                Ok(sid) => Some(sid),
                Err(err) => {
                    host.report_error(
                        parent,
                        &ErrorDiagnostic {
                            file: compiled.path.clone(),
                            line: None,
                            col: None,
                            message: format!("stylesheet error: {err}"),
                        },
                    );
                    None
                }
            }
        } else {
            None
        };

        // Bind any `@shortcut(...)` claims collected during `<script>` execution.
        let shortcut_handlers = self.bind_collected_shortcuts(vm, id, parent, shortcuts_list, host);

        let template = compiled.template.clone();
        self.instances.insert(
            id,
            SuiInstance {
                id,
                path: compiled.path.clone(),
                compiled: Some(compiled),
                lang,
                dep_info,
                parent,
                globals_root,
                last_pub_mask: -1,
                sheet_id,
                root_fragment: None,
                slot_template: None,
                shortcuts: shortcut_handlers,
                react_state: None,
            },
        );

        let root_frag = self.mount_fragment(
            vm,
            id,
            template,
            host,
            parent,
            None,
            Vec::new(),
            Vec::new(),
            None,
        );
        if let Some(inst) = self.instances.get_mut(&id) {
            inst.root_fragment = Some(root_frag);
        }
        self.sync_all_pub_masks(vm);
        if self.bus.borrow().stats().pending_dirty > 0 {
            self.flush_dirty(vm, host);
        }
        Ok(id)
    }

    /// Refreshes `__sui_mask__` on every mounted component's globals dict so the JIT fast-path
    /// `(__sui_mask__ & PRECOMPUTED_BIT) != 0` stays in sync with active `UiPubSub` topics.
    pub(crate) fn sync_all_pub_masks(&mut self, vm: &mut VmThread) {
        let Ok(mask_key) = intern::intern_static(&mut vm.rt, crate::reactive::PUB_MASK_NAME) else {
            return;
        };
        let bus = self.bus.borrow();
        for (&inst_id, inst) in &mut self.instances {
            let mask = bus.active_mask_for(inst_id.0);
            if mask == inst.last_pub_mask {
                continue;
            }
            let globals = Self::get_root(vm, inst.globals_root);
            if let Some(gdict) = Gc::<Dict>::exact(globals) {
                let val = Value::int(mask).unwrap_or(Value::NONE);
                let _ = dict::setitem(&mut vm.rt, gdict, mask_key, val);
                inst.last_pub_mask = mask;
            }
        }
    }

    /// Updates `__sui_mask__` for a single instance only if its active topic mask changed.
    fn sync_pub_mask_for(&mut self, vm: &mut VmThread, inst_id: InstanceId) {
        let mask = self.bus.borrow().active_mask_for(inst_id.0);
        let Some(inst) = self.instances.get_mut(&inst_id) else {
            return;
        };
        if mask == inst.last_pub_mask {
            return;
        }
        let globals = Self::get_root(vm, inst.globals_root);
        let Ok(mask_key) = intern::intern_static(&mut vm.rt, crate::reactive::PUB_MASK_NAME) else {
            return;
        };
        if let Some(gdict) = Gc::<Dict>::exact(globals) {
            let val = Value::int(mask).unwrap_or(Value::NONE);
            let _ = dict::setitem(&mut vm.rt, gdict, mask_key, val);
            inst.last_pub_mask = mask;
        }
    }

    pub(crate) fn install_pub_helper(
        &self,
        vm: &mut VmThread,
        gdict: Gc<Dict>,
        id: InstanceId,
    ) -> PyResult<()> {
        let ty = match vm.registered_type(&PUB_HANDLE_TYPE) {
            Some(ty) => ty,
            None => {
                let base = vm.rt.ty(BuiltinType::Object);
                let ty = typeops::new_static_type(
                    &mut vm.rt,
                    &typeops::StaticTypeSpec {
                        name: "PubHandle",
                        module: "sui",
                        doc: None,
                        layout: native::layout(0),
                        flags: TypeFlags::NONE,
                        methods: &[],
                    },
                    &[base],
                )?;
                vm.register_type(&PUB_HANDLE_TYPE, ty);
                ty
            }
        };
        let handle = native::alloc(
            &mut vm.rt,
            ty,
            PubHandleData {
                bus: Rc::clone(&self.bus),
                instance_id: id.0,
            },
        )?;
        let pub_fn = descr::new_native_function(&mut vm.rt, &SUI_PUB_DEF, handle)?;
        let key = intern::intern_static(&mut vm.rt, crate::reactive::PUB_HELPER_NAME)?;
        dict::setitem(&mut vm.rt, gdict, key, pub_fn)?;
        let mask_key = intern::intern_static(&mut vm.rt, crate::reactive::PUB_MASK_NAME)?;
        let init_mask = self.bus.borrow().active_mask_for(id.0);
        dict::setitem(
            &mut vm.rt,
            gdict,
            mask_key,
            Value::int(init_mask).unwrap_or(Value::NONE),
        )?;
        Ok(())
    }

    /// Installs a fresh `@shortcut(...)` decorator into `gdict` and returns the backing list
    /// where decorated shortcut claims are collected during script execution.
    pub(crate) fn install_shortcut_decorator(
        vm: &mut VmThread,
        gdict: Gc<Dict>,
    ) -> PyResult<Value> {
        let shortcuts_list = list::from_slice(&mut vm.rt, &[])?;
        let shortcut_fn =
            descr::new_native_function(&mut vm.rt, &SHORTCUT_DECORATOR_DEF, shortcuts_list)?;
        let k = intern::intern_static(&mut vm.rt, "shortcut")?;
        dict::setitem(&mut vm.rt, gdict, k, shortcut_fn)?;
        Ok(shortcuts_list)
    }

    /// Registers every `@shortcut(...)` claim recorded in `shortcuts_list` onto `host`.
    pub(crate) fn bind_collected_shortcuts(
        &mut self,
        vm: &mut VmThread,
        id: InstanceId,
        parent: HostNode,
        shortcuts_list: Value,
        host: &mut dyn UiHost,
    ) -> Vec<HandlerId> {
        let mut shortcut_handlers = Vec::new();
        if let Some(list_gc) = Gc::<List>::exact(shortcuts_list) {
            let n = list::len(list_gc);
            for i in 0..n {
                if let Some(entry) = list::item_at(list_gc, i)
                    && let Some(tup_gc) = Gc::<objects::tuple::Tuple>::exact(entry)
                {
                    let tup = objects::tuple::as_slice(&tup_gc);
                    if tup.len() == 5 {
                        let claim = ShortcutClaim {
                            chord: value_to_plain_string(vm, tup[0]),
                            label: value_to_plain_string(vm, tup[1]),
                            category: value_to_plain_string(vm, tup[2]),
                            when: if tup[3].is_none() {
                                None
                            } else {
                                Some(value_to_plain_string(vm, tup[3]))
                            },
                        };
                        let fn_root = Self::alloc_root(vm, tup[4]);
                        let hid = self.alloc_handler_id();
                        self.handlers.insert(
                            hid,
                            HandlerKind::Callable {
                                instance: id,
                                root_slot: fn_root,
                            },
                        );
                        host.bind_shortcut(parent, claim, hid);
                        shortcut_handlers.push(hid);
                    }
                }
            }
        }
        shortcut_handlers
    }

    /// Unmounts component `id`, removing its host nodes and unsubscribing all pub/sub edges.
    pub fn unmount(&mut self, vm: &mut VmThread, id: InstanceId, host: &mut dyn UiHost) {
        let Some(inst) = self.instances.remove(&id) else {
            return;
        };
        if let Some(frag_id) = inst.root_fragment {
            self.unmount_fragment(vm, frag_id, host);
        }
        if let Some(react_state) = inst.react_state {
            self.unmount_react_state(vm, id, react_state, host);
        }
        if !inst.shortcuts.is_empty() {
            host.clear_shortcuts(inst.parent);
            for hid in inst.shortcuts {
                self.handlers.remove(&hid);
            }
        }
        let mut bus = self.bus.borrow_mut();
        self.memos.remove_instance(&mut bus, id.0);
        drop(bus);
        self.clear_instance_caches(vm, id);
        self.free_root_slot(vm, inst.globals_root);
        self.sync_all_pub_masks(vm);
    }

    /// Returns the GC-rooted module globals dict `Value` of component `id`, if mounted.
    #[must_use]
    pub fn instance_globals(&self, vm: &VmThread, id: InstanceId) -> Option<Value> {
        let inst = self.instances.get(&id)?;
        Some(Self::get_root(vm, inst.globals_root))
    }

    /// Returns the mounted stylesheet handle of component `id`, if any.
    #[must_use]
    pub fn instance_sheet(&self, id: InstanceId) -> Option<SheetId> {
        self.instances.get(&id).and_then(|i| i.sheet_id)
    }

    /// Returns the top-level [`HostNode`]s currently owned by component `id`.
    #[must_use]
    pub fn instance_root_nodes(&self, id: InstanceId) -> Vec<HostNode> {
        let Some(inst) = self.instances.get(&id) else {
            return Vec::new();
        };
        if let Some(frag_id) = inst.root_fragment {
            return self.fragment_root_nodes(frag_id);
        }
        if let Some(rs) = &inst.react_state {
            return rs.root_nodes();
        }
        Vec::new()
    }

    /// Flushes all dirty reactive subscribers (`MemoNode`s, `PatchSlot`s, `ControlBlock`s,
    /// React components) in O(dirty). Returns the number of subscribers updated.
    pub fn flush_dirty(&mut self, vm: &mut VmThread, host: &mut dyn UiHost) -> usize {
        self.flush_count += 1;
        let mut updated = 0usize;

        for _round in 0..32 {
            let dirty = self.bus.borrow_mut().drain_dirty();
            if dirty.is_empty() {
                break;
            }
            for sub in dirty {
                if let Some(memo_idx) = self.memos.lookup_subscriber(sub) {
                    self.memos.mark_dirty(memo_idx);
                    if let Some(dependents) = self.memos.get(memo_idx).map(|m| m.dependents.clone())
                    {
                        let mut bus = self.bus.borrow_mut();
                        for dep in dependents {
                            bus.mark_dirty(dep);
                        }
                    }
                    updated += 1;
                    continue;
                }

                let Some(&target) = self.subscribers.get(&sub) else {
                    continue;
                };
                updated += 1;
                match target {
                    SubTarget::Slot {
                        instance,
                        fragment,
                        slot_index,
                    } => {
                        self.update_slot(vm, instance, fragment, slot_index, host);
                    }
                    SubTarget::Block {
                        instance,
                        fragment,
                        block_index,
                    } => {
                        self.update_block(vm, instance, fragment, block_index, host);
                    }
                    SubTarget::ReactComponent { instance } => {
                        self.update_react_instance(vm, instance, host);
                    }
                }
            }
        }

        let unclaimed = self.key_scopes.drain_unclaimed(host);
        for item in unclaimed {
            self.unmount_fragment(vm, item.payload, host);
        }

        updated
    }

    /// Dispatches a registered handler ID directly, catching errors via `host.report_error`.
    pub fn dispatch_handler(
        &mut self,
        vm: &mut VmThread,
        host: &mut dyn UiHost,
        handler_id: HandlerId,
        payload: Option<Value>,
    ) -> bool {
        let Some(kind) = self.handlers.get(&handler_id).cloned() else {
            return false;
        };
        match kind {
            HandlerKind::Callable {
                instance,
                root_slot,
            } => {
                let func = Self::get_root(vm, root_slot);
                let args: Vec<Value> = payload.into_iter().collect();
                if let Err(msg) = invoke_callable_flex(vm, func, &args) {
                    self.report_instance_error(instance, host, None, msg);
                }
                true
            }
            HandlerKind::ScriptExpr {
                instance,
                fragment,
                expr,
                ..
            } => {
                match self.eval_fragment_expr(vm, instance, fragment, &expr.source) {
                    Ok(val) => {
                        if is_callable(vm, val) {
                            let args: Vec<Value> = payload.into_iter().collect();
                            if let Err(msg) = invoke_callable_flex(vm, val, &args) {
                                self.report_instance_error(
                                    instance,
                                    host,
                                    Some(expr.line),
                                    msg,
                                );
                            }
                        }
                    }
                    Err(msg) => {
                        self.report_instance_error(instance, host, Some(expr.line), msg);
                    }
                }
                true
            }
            HandlerKind::BindValue {
                instance,
                fragment: _,
                target,
                lang,
            } => {
                let new_val = payload.unwrap_or(Value::NONE);
                let scope = self.instance_globals(vm, instance).unwrap_or(Value::NONE);
                if let Err(msg) = assign_bind_target(vm, lang, &target, new_val, scope) {
                    self.report_instance_error(instance, host, None, msg);
                } else {
                    let root_name = target
                        .trim()
                        .split(['.', '['])
                        .next()
                        .unwrap_or(target.trim());
                    self.publish_var(vm, instance, root_name);
                }
                true
            }
        }
    }

    /// Dispatches a simulated input text change on `node` and flushes dirty subscribers.
    pub fn dispatch_input(
        &mut self,
        vm: &mut VmThread,
        host: &mut crate::hosts::memory::TestHost,
        node: HostNode,
        text: &str,
    ) -> usize {
        host.sync_input_value(node, text, InputSync::default());
        let val = string::from_str(&mut vm.rt, text).unwrap_or(Value::NONE);
        let dispatched = host.collect_handlers(node, "input");
        for hid in dispatched.handlers {
            self.dispatch_handler(vm, host, hid, Some(val));
        }
        self.flush_dirty(vm, host)
    }

    /// Dispatches an event on `TestHost` (honoring synchronous modifiers) and flushes dirty updates.
    pub fn dispatch_event(
        &mut self,
        vm: &mut VmThread,
        host: &mut crate::hosts::memory::TestHost,
        target: HostNode,
        event: &str,
        payload: Option<Value>,
    ) -> usize {
        let dispatched = host.collect_handlers(target, event);
        for hid in dispatched.handlers {
            self.dispatch_handler(vm, host, hid, payload);
        }
        self.flush_dirty(vm, host)
    }

    /// Dispatches a keyboard shortcut chord on `TestHost` and flushes dirty updates.
    pub fn dispatch_shortcut(
        &mut self,
        vm: &mut VmThread,
        host: &mut crate::hosts::memory::TestHost,
        chord: &str,
    ) -> usize {
        let handlers = host.collect_shortcuts(chord);
        for hid in handlers {
            self.dispatch_handler(vm, host, hid, None);
        }
        self.flush_dirty(vm, host)
    }

    /// Updates the simulated viewport of any `<#vlist>` blocks inside `instance_id` and
    /// reconciles their visible row window immediately.
    pub fn set_vlist_viewport(
        &mut self,
        vm: &mut VmThread,
        host: &mut dyn UiHost,
        instance_id: InstanceId,
        scroll_top: f64,
        viewport_height: f64,
    ) {
        let mut to_update = Vec::new();
        for (frag_id, slot) in self.fragments.iter_mut().enumerate() {
            let Some(frag) = slot.as_mut() else {
                continue;
            };
            if frag.instance != instance_id {
                continue;
            }
            for (bidx, block) in frag.blocks.iter_mut().enumerate() {
                if let LiveBlock::VList {
                    scroll_top: st,
                    viewport_height: vh,
                    ..
                } = block
                {
                    *st = scroll_top;
                    *vh = viewport_height;
                    to_update.push((frag_id, bidx));
                }
            }
        }
        for (frag_id, bidx) in to_update {
            self.update_block(vm, instance_id, frag_id, bidx, host);
        }
    }

    /// Returns a diagnostic snapshot of live subscriptions, memo hits/skips, and mounted components.
    #[must_use]
    pub fn inspect(&self) -> InspectSnapshot {
        let mut active_slots = 0;
        let mut active_blocks = 0;
        for target in self.subscribers.values() {
            match target {
                SubTarget::Slot { .. } => active_slots += 1,
                SubTarget::Block { .. } => active_blocks += 1,
                SubTarget::ReactComponent { .. } => {}
            }
        }
        InspectSnapshot {
            pubsub_stats: self.bus.borrow().stats(),
            memo_stats: self.memos.stats(),
            mounted_instances: self.instances.len(),
            active_slots,
            active_blocks,
            flush_count: self.flush_count,
        }
    }

    // ── Fragment mounting & updating ─────────────────────────────────────────────────

    pub(crate) fn mount_fragment(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        template: CompiledTemplate,
        host: &mut dyn UiHost,
        parent: HostNode,
        after_anchor: Option<HostNode>,
        locals: Vec<(String, usize)>,
        owned_roots: Vec<usize>,
        inherited_key_scope: Option<String>,
    ) -> usize {
        let tpl_id = if template.nodes.len() >= 2 {
            Some(template.blueprint_hash())
        } else {
            None
        };
        self.mount_fragment_with_id(
            vm,
            instance,
            template,
            tpl_id,
            host,
            parent,
            after_anchor,
            locals,
            owned_roots,
            inherited_key_scope,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn mount_fragment_with_id(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        template: CompiledTemplate,
        tpl_id: Option<u64>,
        host: &mut dyn UiHost,
        parent: HostNode,
        after_anchor: Option<HostNode>,
        locals: Vec<(String, usize)>,
        owned_roots: Vec<usize>,
        inherited_key_scope: Option<String>,
    ) -> usize {
        let frag_id = self.fragments.len();
        let node_count = template.nodes.len();
        let nodes = if let Some(tid) = tpl_id
            && let Some(cloned) = host.clone_blueprint(tid, &template, parent, after_anchor)
        {
            cloned
        } else {
            let mut nodes = vec![HostNode(0); node_count];
            for (i, bp) in template.nodes.iter().enumerate() {
                let hn = match &bp.kind {
                    BlueprintKind::Element(tag) => host.create_element(tag),
                    BlueprintKind::Text(txt) => host.create_text(txt),
                    BlueprintKind::Icon(name) => host.create_icon(name),
                };
                for cls in &bp.static_classes {
                    host.toggle_class(hn, cls, true);
                }
                for (k, v) in &bp.static_attrs {
                    host.set_attr(hn, k, Some(v));
                }
                if let Some(part) = &bp.part {
                    host.set_attr(hn, "part", Some(part));
                }
                if bp.retain != crate::host::RetentionMode::None {
                    host.set_retention(hn, bp.retain);
                }
                nodes[i] = hn;
            }

            for (i, bp) in template.nodes.iter().enumerate() {
                let p = nodes[i];
                for &child_ref in &bp.children {
                    if let NodeRef::Blueprint(cid) = child_ref {
                        host.append(p, nodes[cid as usize]);
                    }
                }
            }

            for &root_ref in &template.roots {
                if let NodeRef::Blueprint(nid) = root_ref {
                    if let Some(before) = after_anchor {
                        host.insert_before(parent, nodes[nid as usize], before);
                    } else {
                        host.append(parent, nodes[nid as usize]);
                    }
                }
            }
            nodes
        };

        let slot_subs: Vec<SubscriberId> = (0..template.slots.len())
            .map(|slot_index| {
                let sub = self.alloc_sub();
                self.subscribers.insert(
                    sub,
                    SubTarget::Slot {
                        instance,
                        fragment: frag_id,
                        slot_index,
                    },
                );
                sub
            })
            .collect();

        let block_subs: Vec<SubscriberId> = (0..template.blocks.len())
            .map(|block_index| {
                let sub = self.alloc_sub();
                self.subscribers.insert(
                    sub,
                    SubTarget::Block {
                        instance,
                        fragment: frag_id,
                        block_index,
                    },
                );
                sub
            })
            .collect();

        // Seed `slot_cache` from each target blueprint node's initial static state so
        // no-op initial patches (e.g. `class:danger={False}` on 1,000 rows) emit 0 host ops.
        let slot_cache: Vec<SlotCache> = template
            .slots
            .iter()
            .map(|slot| {
                let bp = template.nodes.get(slot.target_node as usize);
                match &slot.kind {
                    PatchKind::Text { .. } => match bp.map(|n| &n.kind) {
                        Some(BlueprintKind::Text(s)) => SlotCache::Text(s.clone()),
                        _ => SlotCache::Empty,
                    },
                    PatchKind::ClassToggle(cls) => {
                        let initially_on = bp
                            .is_some_and(|n| n.static_classes.iter().any(|c| c == cls));
                        SlotCache::Bool(initially_on)
                    }
                    PatchKind::Attr(name) => {
                        let initial = bp.and_then(|n| {
                            n.static_attrs
                                .iter()
                                .find(|(k, _)| k == name)
                                .map(|(_, v)| v.clone())
                        });
                        SlotCache::OptStr(initial)
                    }
                    PatchKind::StyleProp(_) => SlotCache::OptStr(None),
                    PatchKind::BindValue { .. } | PatchKind::IconName => SlotCache::Empty,
                }
            })
            .collect();
        self.fragments.push(Some(Fragment {
            instance,
            template: template.clone(),
            parent_node: parent,
            after_anchor,
            key_scope: inherited_key_scope,
            nodes: nodes.clone(),
            slot_subs,
            slot_cache,
            block_subs,
            blocks: Vec::new(),
            locals,
            owned_roots,
            handlers: Vec::new(),
        }));

        let lang = self
            .instances
            .get(&instance)
            .map_or(ScriptLang::Python, |i| i.lang);
        let mut bound_handlers = Vec::new();
        for dir in &template.directives {
            let target_node = nodes[dir.target_node as usize];
            match &dir.kind {
                DirectiveKind::Event {
                    event,
                    modifiers,
                    handler,
                } => {
                    let hid = self.alloc_handler_id();
                    self.handlers.insert(
                        hid,
                        HandlerKind::ScriptExpr {
                            instance,
                            fragment: frag_id,
                            expr: handler.clone(),
                            lang,
                        },
                    );
                    host.bind_event(
                        target_node,
                        EventSpec {
                            event: event.clone(),
                            modifiers: *modifiers,
                        },
                        hid,
                    );
                    bound_handlers.push(hid);
                }
                DirectiveKind::BindValueWrite { target, .. } => {
                    let hid = self.alloc_handler_id();
                    self.handlers.insert(
                        hid,
                        HandlerKind::BindValue {
                            instance,
                            fragment: frag_id,
                            target: target.clone(),
                            lang,
                        },
                    );
                    host.bind_event(
                        target_node,
                        EventSpec {
                            event: "input".to_owned(),
                            modifiers: EventModifiers::EMPTY,
                        },
                        hid,
                    );
                    bound_handlers.push(hid);
                }
                DirectiveKind::Ref { target } => {
                    let scope = self.instance_globals(vm, instance).unwrap_or(Value::NONE);
                    let handle_val = Value::int(target_node.0 as i64).unwrap_or(Value::NONE);
                    let _ = assign_bind_target(vm, lang, target, handle_val, scope);
                }
                DirectiveKind::Flip(expr) => {
                    let duration_ms = self
                        .eval_fragment_expr(vm, instance, frag_id, &expr.source)
                        .ok()
                        .and_then(|v| extract_dict_number(vm, v, "ms"))
                        .unwrap_or(200.0);
                    host.set_flip(
                        target_node,
                        Some(FlipSpec {
                            duration_ms,
                            easing: None,
                        }),
                    );
                }
                DirectiveKind::Glide(expr) => {
                    if let Ok(val) = self.eval_fragment_expr(vm, instance, frag_id, &expr.source) {
                        let key = value_to_plain_string(vm, val);
                        host.set_glide(target_node, Some(&key));
                    }
                }
                DirectiveKind::Exit {
                    is_class,
                    value,
                    is_expr,
                } => {
                    let kind = if *is_expr {
                        self.eval_fragment_expr(vm, instance, frag_id, value)
                            .map(|v| value_to_plain_string(vm, v))
                            .unwrap_or_else(|_| "fade".to_owned())
                    } else {
                        value.clone()
                    };
                    host.set_exit(
                        target_node,
                        Some(ExitSpec {
                            kind,
                            is_class: *is_class,
                            duration_ms: 150,
                        }),
                    );
                }
                DirectiveKind::Drag(opt_expr) => {
                    let data = opt_expr
                        .as_ref()
                        .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                        .map_or(HostValue::Null, |v| value_to_host_value(vm, v));
                    host.set_drag(target_node, Some(DragSpec { data }));
                }
                DirectiveKind::Drop(opt_expr) => {
                    let options = opt_expr
                        .as_ref()
                        .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                        .map_or(HostValue::Null, |v| value_to_host_value(vm, v));
                    host.set_drop(target_node, Some(DropSpec { options }));
                }
                DirectiveKind::Swipe(opt_expr) => {
                    let options = opt_expr
                        .as_ref()
                        .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                        .map_or(HostValue::Null, |v| value_to_host_value(vm, v));
                    host.set_swipe(target_node, Some(SwipeSpec { options }));
                }
                DirectiveKind::Follow(opt_expr) => {
                    let on = opt_expr
                        .as_ref()
                        .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                        .map_or(true, |v| is_truthy(vm, v));
                    host.set_follow(target_node, on);
                }
                DirectiveKind::PreserveFocus => {
                    host.set_attr(target_node, "data-preserve-focus", Some("true"));
                }
            }
        }
        if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
            f.handlers = bound_handlers;
        }

        for slot_index in 0..template.slots.len() {
            self.update_slot(vm, instance, frag_id, slot_index, host);
        }

        let mut live_blocks = Vec::with_capacity(template.blocks.len());
        for block_index in 0..template.blocks.len() {
            let init = self.init_block(vm, instance, frag_id, block_index, host);
            live_blocks.push(init);
        }
        if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
            f.blocks = live_blocks;
        }
        for block_index in 0..template.blocks.len() {
            self.update_block(vm, instance, frag_id, block_index, host);
        }

        frag_id
    }

    pub(crate) fn unmount_fragment(
        &mut self,
        vm: &mut VmThread,
        frag_id: usize,
        host: &mut dyn UiHost,
    ) {
        let Some(frag) = self.fragments.get_mut(frag_id).and_then(Option::take) else {
            return;
        };
        {
            let mut bus = self.bus.borrow_mut();
            for sub in frag.slot_subs.iter().chain(frag.block_subs.iter()) {
                self.subscribers.remove(sub);
                bus.unsubscribe(*sub);
            }
        }
        for hid in frag.handlers {
            self.handlers.remove(&hid);
        }
        for block in frag.blocks {
            match block {
                LiveBlock::If { child_fragment, .. }
                | LiveBlock::Match { child_fragment, .. }
                | LiveBlock::Slot { child_fragment } => {
                    if let Some(cf) = child_fragment {
                        self.unmount_fragment(vm, cf, host);
                    }
                }
                LiveBlock::Each {
                    items,
                    empty_fragment,
                } => {
                    for item in items {
                        self.unmount_fragment(vm, item.payload, host);
                    }
                    if let Some(ef) = empty_fragment {
                        self.unmount_fragment(vm, ef, host);
                    }
                }
                LiveBlock::Memo { child_fragment, .. } => {
                    self.unmount_fragment(vm, child_fragment, host);
                }
                LiveBlock::VList {
                    container, items, ..
                } => {
                    for item in items {
                        self.unmount_fragment(vm, item.payload, host);
                    }
                    host.remove(container);
                }
                LiveBlock::Layer {
                    container,
                    child_fragment,
                } => {
                    self.unmount_fragment(vm, child_fragment, host);
                    host.hide_layer(container);
                    host.remove(container);
                }
                LiveBlock::Split {
                    container,
                    child_fragment,
                } => {
                    self.unmount_fragment(vm, child_fragment, host);
                    host.remove(container);
                }
                LiveBlock::Canvas { container } => host.remove(container),
                LiveBlock::Embed { node } | LiveBlock::HostComponent { node, .. } => {
                    host.remove(node);
                }
                LiveBlock::ChildComponent { child_instance } => {
                    self.unmount(vm, child_instance, host);
                }
            }
        }
        for root_ref in &frag.template.roots {
            if let NodeRef::Blueprint(nid) = *root_ref {
                host.remove(frag.nodes[nid as usize]);
            }
        }
        for root_slot in frag.owned_roots {
            self.free_root_slot(vm, root_slot);
        }
    }

    pub(crate) fn fragment_root_nodes(&self, frag_id: usize) -> Vec<HostNode> {
        let Some(Some(frag)) = self.fragments.get(frag_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &r in &frag.template.roots {
            match r {
                NodeRef::Blueprint(nid) => out.push(frag.nodes[nid as usize]),
                NodeRef::Block(bid) => {
                    if let Some(b) = frag.blocks.get(bid as usize) {
                        self.collect_block_nodes(b, &mut out);
                    }
                }
            }
        }
        out
    }

    fn collect_block_nodes(&self, block: &LiveBlock, out: &mut Vec<HostNode>) {
        match block {
            LiveBlock::If { child_fragment, .. }
            | LiveBlock::Match { child_fragment, .. }
            | LiveBlock::Slot { child_fragment } => {
                if let Some(cf) = child_fragment {
                    out.extend(self.fragment_root_nodes(*cf));
                }
            }
            LiveBlock::Each {
                items,
                empty_fragment,
            } => {
                for item in items {
                    out.extend_from_slice(&item.nodes);
                }
                if let Some(ef) = empty_fragment {
                    out.extend(self.fragment_root_nodes(*ef));
                }
            }
            LiveBlock::Memo { child_fragment, .. } => {
                out.extend(self.fragment_root_nodes(*child_fragment));
            }
            LiveBlock::VList { container, .. }
            | LiveBlock::Layer { container, .. }
            | LiveBlock::Split { container, .. }
            | LiveBlock::Canvas { container } => out.push(*container),
            LiveBlock::Embed { node } | LiveBlock::HostComponent { node, .. } => out.push(*node),
            LiveBlock::ChildComponent { child_instance } => {
                out.extend(self.instance_root_nodes(*child_instance));
            }
        }
    }

    fn block_mount_point(
        &self,
        frag_id: usize,
        block_index: usize,
    ) -> (HostNode, Option<HostNode>, Option<String>) {
        let Some(Some(frag)) = self.fragments.get(frag_id) else {
            return (HostNode(0), None, None);
        };
        let target = NodeRef::Block(block_index as u32);
        if let Some(pos) = frag.template.roots.iter().position(|&r| r == target) {
            let next_bp = frag.template.roots[pos + 1..]
                .iter()
                .find_map(|&r| match r {
                    NodeRef::Blueprint(nid) => Some(frag.nodes[nid as usize]),
                    NodeRef::Block(_) => None,
                });
            return (
                frag.parent_node,
                next_bp.or(frag.after_anchor),
                frag.key_scope.clone(),
            );
        }
        for (nid, bp) in frag.template.nodes.iter().enumerate() {
            if let Some(pos) = bp.children.iter().position(|&r| r == target) {
                let next_bp = bp.children[pos + 1..].iter().find_map(|&r| match r {
                    NodeRef::Blueprint(cid) => Some(frag.nodes[cid as usize]),
                    NodeRef::Block(_) => None,
                });
                let scope = bp
                    .key_scope
                    .clone()
                    .or_else(|| self.find_ancestor_key_scope(frag, nid))
                    .or_else(|| frag.key_scope.clone());
                return (frag.nodes[nid], next_bp, scope);
            }
        }
        (frag.parent_node, frag.after_anchor, frag.key_scope.clone())
    }

    fn find_ancestor_key_scope(&self, frag: &Fragment, mut node_idx: usize) -> Option<String> {
        loop {
            let mut parent_idx = None;
            for (i, bp) in frag.template.nodes.iter().enumerate() {
                if bp.children.contains(&NodeRef::Blueprint(node_idx as u32)) {
                    parent_idx = Some(i);
                    break;
                }
            }
            let pid = parent_idx?;
            if let Some(ks) = &frag.template.nodes[pid].key_scope {
                return Some(ks.clone());
            }
            node_idx = pid;
        }
    }

    /// Returns (or compiles & caches) a GC-rooted callable `Function` for `(instance, expr_src, param_names)`
    /// bound to the component's live `globals` dict.
    fn get_or_compile_expr_fn(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        expr_src: &str,
        param_names: &[&str],
    ) -> Result<Value, String> {
        if let Some(entries) = self
            .expr_fn_cache
            .get(&instance.0)
            .and_then(|m| m.get(expr_src))
            && let Some((_, root_slot)) = entries
                .iter()
                .find(|(p, _)| p.len() == param_names.len() && p.iter().zip(param_names).all(|(a, b)| a == b))
        {
            return Ok(Self::get_root(vm, *root_slot));
        }

        let (lang, globals) = self
            .instances
            .get(&instance)
            .map_or((ScriptLang::Python, Value::NONE), |i| {
                (i.lang, Self::get_root(vm, i.globals_root))
            });

        let params_joined = param_names.join(", ");
        let wrapped = match lang {
            ScriptLang::Python => {
                if param_names.is_empty() {
                    format!("lambda: (\n{expr_src}\n)")
                } else {
                    format!("lambda {params_joined}: (\n{expr_src}\n)")
                }
            }
            ScriptLang::TypeScript => {
                format!("(function({params_joined}) {{ return ({expr_src}); }})")
            }
        };

        let func_val = eval_expression(vm, lang, &wrapped, globals)?;
        let root_slot = self.alloc_root_slot(vm, func_val);
        let owned_params: Vec<String> = param_names.iter().map(|s| (*s).to_owned()).collect();
        self.expr_fn_cache
            .entry(instance.0)
            .or_default()
            .entry(expr_src.to_owned())
            .or_default()
            .push((owned_params, root_slot));
        Ok(func_val)
    }

    /// Evaluates `expr_src` against the component's live globals and the given `(name, value)` locals
    /// using the compiled expression callable cache (0 parses/compiles/dict clones on cache hit).
    fn eval_expr_with_locals(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        expr_src: &str,
        param_names: &[&str],
        param_vals: &[Value],
    ) -> Result<Value, String> {
        match self.get_or_compile_expr_fn(vm, instance, expr_src, param_names) {
            Ok(func_val) => invoke_callable(vm, func_val, param_vals),
            Err(compile_err) => {
                // Fallback for expressions that cannot be wrapped in a lambda (if any).
                let (lang, globals) = self
                    .instances
                    .get(&instance)
                    .map_or((ScriptLang::Python, Value::NONE), |i| {
                        (i.lang, Self::get_root(vm, i.globals_root))
                    });
                if param_names.is_empty() {
                    eval_expression(vm, lang, expr_src, globals).map_err(|_| compile_err)
                } else {
                    Err(compile_err)
                }
            }
        }
    }

    /// Evaluates `expr_src` in the context of fragment `frag_id` (inheriting any `#each` loop locals).
    fn eval_fragment_expr(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        expr_src: &str,
    ) -> Result<Value, String> {
        let local_slots: Vec<(String, usize)> = self
            .fragments
            .get(frag_id)
            .and_then(Option::as_ref)
            .map(|f| f.locals.clone())
            .unwrap_or_default();
        if local_slots.is_empty() {
            return self.eval_expr_with_locals(vm, instance, expr_src, &[], &[]);
        }
        let param_names: Vec<&str> = local_slots.iter().map(|(n, _)| n.as_str()).collect();
        let param_vals: Vec<Value> = local_slots
            .iter()
            .map(|(_, slot)| Self::get_root(vm, *slot))
            .collect();
        self.eval_expr_with_locals(vm, instance, expr_src, &param_names, &param_vals)
    }

    /// Computes Svelte-style pub/sub topics for `expr_src`:
    /// - Static root variables in component globals -> `Topic::Var(instance, name)` + `Topic::Obj(addr)` if heap
    /// - Loop-local variables in `frag.locals` -> `Topic::Obj(addr)` if heap (so `row["label"] = ...`
    ///   surgically notifies only that row's slots!)
    fn topics_for_expr(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        expr_src: &str,
    ) -> Vec<Topic> {
        let vars: Vec<String> = if let Some(cached) = self
            .expr_dep_vars_cache
            .get(&instance.0)
            .and_then(|m| m.get(expr_src))
        {
            cached.clone()
        } else {
            let computed = self
                .instances
                .get(&instance)
                .map(|i| extract_expr_dep_vars(expr_src, &i.dep_info))
                .unwrap_or_default();
            self.expr_dep_vars_cache
                .entry(instance.0)
                .or_default()
                .insert(expr_src.to_owned(), computed.clone());
            computed
        };

        let mut topics = Vec::with_capacity(vars.len() * 2);
        let globals = self
            .instances
            .get(&instance)
            .map_or(Value::NONE, |i| Self::get_root(vm, i.globals_root));
        let globals_dict = Gc::<Dict>::exact(globals);
        let frag_locals: Vec<(String, usize)> = self
            .fragments
            .get(frag_id)
            .and_then(Option::as_ref)
            .map(|f| f.locals.clone())
            .unwrap_or_default();

        for var in vars {
            if let Some((_, slot)) = frag_locals.iter().rev().find(|(n, _)| n == &var) {
                let v = Self::get_root(vm, *slot);
                if v.is_heap() {
                    topics.push(Topic::Obj(v.addr()));
                }
                continue;
            }
            topics.push(Topic::Var(instance.0, var.clone()));
            if let Some(gd) = globals_dict
                && let Ok(k) = intern::intern_str(&mut vm.rt, &var)
                && let Ok(Some(v)) = dict::lookup(&mut vm.rt, gd, k)
                && v.is_heap()
            {
                topics.push(Topic::Obj(v.addr()));
            }
        }
        topics
    }

    fn get_fast_expr(&mut self, src: &str) -> Option<FastExpr> {
        if let Some(cached) = self.expr_fast_cache.get(src) {
            return cached.clone();
        }
        let parsed = parse_fast_expr(src);
        self.expr_fast_cache.insert(src.to_owned(), parsed.clone());
        parsed
    }

    fn eval_subscribed_expr(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        sub: SubscriberId,
        expr: &CompiledExpr,
    ) -> Result<Value, String> {
        let frag_locals: Vec<(String, usize)> = self
            .fragments
            .get(frag_id)
            .and_then(Option::as_ref)
            .map(|f| f.locals.clone())
            .unwrap_or_default();
        let has_locals = !frag_locals.is_empty();

        // Fast-path for simple expressions (identifiers, field/dict lookups, `==`/`!=`),
        // avoiding VM frame overhead and automatically using O(1) `Topic::VarEq` selector
        // subscriptions for `local_expr == global_var` (like SolidJS `createSelector`).
        if !expr.has_call
            && let Some(fast) = self.get_fast_expr(&expr.source)
        {
            let globals = self
                .instances
                .get(&instance)
                .map_or(Value::NONE, |i| Self::get_root(vm, i.globals_root));
            let local_vals: Vec<(&str, Value)> = frag_locals
                .iter()
                .map(|(n, slot)| (n.as_str(), Self::get_root(vm, *slot)))
                .collect();

            if let FastExpr::Cmp {
                ref lhs,
                ref rhs,
                equal,
            } = fast
            {
                // Detect `local_atom == global_ident` or `global_ident == local_atom`.
                let selector = match (
                    atom_is_local_only(lhs, &local_vals),
                    atom_global_ident(rhs, &local_vals),
                ) {
                    (true, Some(gvar)) => Some((lhs, gvar)),
                    _ => match (
                        atom_is_local_only(rhs, &local_vals),
                        atom_global_ident(lhs, &local_vals),
                    ) {
                        (true, Some(gvar)) => Some((rhs, gvar)),
                        _ => None,
                    },
                };
                if let Some((local_atom, gvar)) = selector
                    && let Some(local_val) = eval_fast_atom(vm, globals, &local_vals, local_atom)
                    && let Some(local_key) = EqKey::from_value(local_val)
                    && let Some(global_val) =
                        eval_fast_atom(vm, globals, &local_vals, &FastAtom::Ident(gvar.to_owned()))
                {
                    let mut topics = Vec::with_capacity(2);
                    topics.push(Topic::VarEq(instance.0, gvar.to_owned(), local_key));
                    if let Some(base_name) = atom_root_ident(local_atom)
                        && let Some((_, bv)) = local_vals.iter().rev().find(|(n, _)| *n == base_name)
                        && bv.is_heap()
                    {
                        topics.push(Topic::Obj(bv.addr()));
                    }
                    {
                        let mut bus = self.bus.borrow_mut();
                        if let Some(gkey) = EqKey::from_value(global_val) {
                            bus.seed_var_eq(instance.0, gvar, gkey);
                        }
                        bus.set_topics(sub, topics);
                    }
                    self.sync_pub_mask_for(vm, instance);
                    let eq = values_structurally_equal(local_val, global_val);
                    return Ok(Value::from_bool(if equal { eq } else { !eq }));
                }
            }

            if let Some(val) = eval_fast_expr(vm, globals, &local_vals, &fast) {
                let topics = self.topics_for_expr(vm, instance, frag_id, &expr.source);
                self.bus.borrow_mut().set_topics(sub, topics);
                self.sync_pub_mask_for(vm, instance);
                return Ok(val);
            }
        }

        let topics = self.topics_for_expr(vm, instance, frag_id, &expr.source);

        // Automatic MemoNode caching for component-scoped call expressions!
        if expr.has_call && !has_locals {
            let next_sub = self.next_sub_id;
            let mut allocated_sub = false;
            let memo_idx = self.memos.get_or_create(
                instance.0,
                &expr.source,
                || {
                    allocated_sub = true;
                    SubscriberId(next_sub)
                },
                || Self::alloc_root(vm, Value::NONE),
            );
            if allocated_sub {
                self.next_sub_id += 1;
            }
            self.memos.add_dependent(memo_idx, sub);

            let fn_val = self.get_or_compile_expr_fn(vm, instance, &expr.source, &[])?;
            let root_slot = self.memos.get(memo_idx).expect("memo").root_slot;
            let prev_val = Self::get_root(vm, root_slot);
            let (val, _changed) = self.memos.eval_or_cached(
                vm,
                &self.bus,
                memo_idx,
                prev_val,
                topics,
                |vm| invoke_callable(vm, fn_val, &[]),
            )?;
            Self::set_root(vm, root_slot, val);
            self.sync_pub_mask_for(vm, instance);
            return Ok(val);
        }

        self.bus.borrow_mut().set_topics(sub, topics);
        self.sync_pub_mask_for(vm, instance);
        self.eval_fragment_expr(vm, instance, frag_id, &expr.source)
    }

    pub(crate) fn update_slot(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        slot_index: usize,
        host: &mut dyn UiHost,
    ) {
        let (slot, target_node, sub) = {
            let Some(Some(frag)) = self.fragments.get(frag_id) else {
                return;
            };
            let Some(slot) = frag.template.slots.get(slot_index).cloned() else {
                return;
            };
            let target_node = frag.nodes[slot.target_node as usize];
            let sub = frag.slot_subs[slot_index];
            (slot, target_node, sub)
        };

        let val = match self.eval_subscribed_expr(vm, instance, frag_id, sub, &slot.expr) {
            Ok(v) => v,
            Err(msg) => {
                self.report_instance_error(instance, host, Some(slot.expr.line), msg);
                return;
            }
        };

        match &slot.kind {
            PatchKind::Text { format_spec } => {
                let text = format_display_value(vm, val, format_spec.as_deref());
                if let Some(Some(frag)) = self.fragments.get_mut(frag_id)
                    && let Some(cache) = frag.slot_cache.get_mut(slot_index)
                {
                    if matches!(cache, SlotCache::Text(prev) if prev == &text) {
                        return;
                    }
                    *cache = SlotCache::Text(text.clone());
                }
                host.set_text(target_node, &text);
            }
            PatchKind::Attr(name) => {
                let next = if val.is_none() || val.is_undefined() || (val.is_bool() && !val.as_bool()) {
                    None
                } else if val.is_bool() && val.as_bool() {
                    Some("true".to_owned())
                } else {
                    Some(value_to_plain_string(vm, val))
                };
                if let Some(Some(frag)) = self.fragments.get_mut(frag_id)
                    && let Some(cache) = frag.slot_cache.get_mut(slot_index)
                {
                    if matches!(cache, SlotCache::OptStr(prev) if prev == &next) {
                        return;
                    }
                    *cache = SlotCache::OptStr(next.clone());
                }
                host.set_attr(target_node, name, next.as_deref());
            }
            PatchKind::ClassToggle(cls) => {
                let on = is_truthy(vm, val);
                if let Some(Some(frag)) = self.fragments.get_mut(frag_id)
                    && let Some(cache) = frag.slot_cache.get_mut(slot_index)
                {
                    if *cache == SlotCache::Bool(on) {
                        return;
                    }
                    *cache = SlotCache::Bool(on);
                }
                host.toggle_class(target_node, cls, on);
            }
            PatchKind::StyleProp(prop) => {
                let next = if val.is_none() || val.is_undefined() {
                    None
                } else {
                    Some(value_to_plain_string(vm, val))
                };
                if let Some(Some(frag)) = self.fragments.get_mut(frag_id)
                    && let Some(cache) = frag.slot_cache.get_mut(slot_index)
                {
                    if matches!(cache, SlotCache::OptStr(prev) if prev == &next) {
                        return;
                    }
                    *cache = SlotCache::OptStr(next.clone());
                }
                host.set_style(target_node, prop, next.as_deref());
            }
            PatchKind::BindValue { debounce_ms } => {
                let s = if val.is_none() || val.is_undefined() {
                    String::new()
                } else {
                    value_to_plain_string(vm, val)
                };
                host.sync_input_value(
                    target_node,
                    &s,
                    InputSync {
                        debounce_ms: *debounce_ms,
                        preserve_caret: true,
                    },
                );
            }
            PatchKind::IconName => {
                let s = value_to_plain_string(vm, val);
                if let Some(Some(frag)) = self.fragments.get_mut(frag_id)
                    && let Some(cache) = frag.slot_cache.get_mut(slot_index)
                {
                    if matches!(cache, SlotCache::Text(prev) if prev == &s) {
                        return;
                    }
                    *cache = SlotCache::Text(s.clone());
                }
                host.set_text(target_node, &s);
            }
        }
    }

    fn init_block(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        block_index: usize,
        host: &mut dyn UiHost,
    ) -> LiveBlock {
        let block = {
            let Some(Some(frag)) = self.fragments.get(frag_id) else {
                return LiveBlock::If {
                    active_branch: None,
                    child_fragment: None,
                };
            };
            frag.template.blocks[block_index].clone()
        };
        let (parent, after, key_scope) = self.block_mount_point(frag_id, block_index);
        let parent_locals = self.fragments[frag_id]
            .as_ref()
            .map(|f| f.locals.clone())
            .unwrap_or_default();

        match block {
            ControlBlock::If { .. } => LiveBlock::If {
                active_branch: None,
                child_fragment: None,
            },
            ControlBlock::Match { .. } => LiveBlock::Match {
                active_case: None,
                child_fragment: None,
            },
            ControlBlock::Each { .. } => LiveBlock::Each {
                items: Vec::new(),
                empty_fragment: None,
            },
            ControlBlock::Memo { body, .. } => {
                let last_key_root = self.alloc_root_slot(vm, Value::NONE);
                let child_fragment = self.mount_fragment(
                    vm,
                    instance,
                    body,
                    host,
                    parent,
                    after,
                    parent_locals,
                    Vec::new(),
                    key_scope,
                );
                LiveBlock::Memo {
                    last_key_root,
                    has_key: false,
                    child_fragment,
                }
            }
            ControlBlock::VList { is_grid, .. } => {
                let container = host.create_element(if is_grid { "x-vgrid" } else { "x-vlist" });
                if let Some(before) = after {
                    host.insert_before(parent, container, before);
                } else {
                    host.append(parent, container);
                }
                LiveBlock::VList {
                    container,
                    items: Vec::new(),
                    scroll_top: 0.0,
                    viewport_height: 400.0,
                }
            }
            ControlBlock::Layer { body, .. } => {
                let container = host.create_element("x-layer");
                if let Some(before) = after {
                    host.insert_before(parent, container, before);
                } else {
                    host.append(parent, container);
                }
                let child_fragment = self.mount_fragment(
                    vm,
                    instance,
                    body,
                    host,
                    container,
                    None,
                    parent_locals,
                    Vec::new(),
                    key_scope,
                );
                LiveBlock::Layer {
                    container,
                    child_fragment,
                }
            }
            ControlBlock::Split { body, .. } => {
                let container = host.create_element("x-split");
                if let Some(before) = after {
                    host.insert_before(parent, container, before);
                } else {
                    host.append(parent, container);
                }
                let child_fragment = self.mount_fragment(
                    vm,
                    instance,
                    body,
                    host,
                    container,
                    None,
                    parent_locals,
                    Vec::new(),
                    key_scope,
                );
                LiveBlock::Split {
                    container,
                    child_fragment,
                }
            }
            ControlBlock::Canvas { .. } => {
                let container = host.create_element("canvas");
                if let Some(before) = after {
                    host.insert_before(parent, container, before);
                } else {
                    host.append(parent, container);
                }
                LiveBlock::Canvas { container }
            }
            ControlBlock::Embed { kind, .. } => {
                let node = host.create_element("x-embed");
                host.set_attr(node, "kind", Some(&kind));
                if let Some(before) = after {
                    host.insert_before(parent, node, before);
                } else {
                    host.append(parent, node);
                }
                LiveBlock::Embed { node }
            }
            ControlBlock::Component {
                name,
                props,
                children,
            } => self.init_component_block(vm, instance, frag_id, parent, &name, &props, children, host),
            ControlBlock::Slot { fallback, .. } => {
                let slot_tpl = self
                    .instances
                    .get(&instance)
                    .and_then(|i| i.slot_template.clone());
                let child_fragment = if let Some((tpl, _parent_globals, _lang)) = slot_tpl {
                    Some(self.mount_fragment(
                        vm,
                        instance,
                        tpl,
                        host,
                        parent,
                        after,
                        parent_locals,
                        Vec::new(),
                        key_scope,
                    ))
                } else if let Some(fb) = fallback {
                    Some(self.mount_fragment(
                        vm,
                        instance,
                        fb,
                        host,
                        parent,
                        after,
                        parent_locals,
                        Vec::new(),
                        key_scope,
                    ))
                } else {
                    None
                };
                LiveBlock::Slot { child_fragment }
            }
        }
    }

    fn init_component_block(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        parent: HostNode,
        name: &str,
        props: &[PropSpec],
        children: Option<CompiledTemplate>,
        host: &mut dyn UiHost,
    ) -> LiveBlock {
        let lang = self
            .instances
            .get(&instance)
            .map_or(ScriptLang::Python, |i| i.lang);

        let mut val_props = BTreeMap::new();
        let mut host_props = Vec::new();
        for p in props {
            match p {
                PropSpec::Static { name: k, value: v } => {
                    if let Ok(sv) = string::from_str(&mut vm.rt, v) {
                        val_props.insert(k.clone(), sv);
                    }
                    host_props.push((k.clone(), HostValue::Str(v.clone())));
                }
                PropSpec::Dynamic { name: k, expr } => {
                    if let Ok(v) = self.eval_fragment_expr(vm, instance, frag_id, &expr.source) {
                        val_props.insert(k.clone(), v);
                        host_props.push((k.clone(), value_to_host_value(vm, v)));
                    }
                }
                PropSpec::Event { event, handler } => {
                    if let Ok(v) = self.eval_fragment_expr(vm, instance, frag_id, &handler.source) {
                        val_props.insert(format!("on_{event}"), v);
                    }
                }
            }
        }

        if let Ok(comp_val) = self.eval_fragment_expr(vm, instance, frag_id, name)
            && !comp_val.is_none()
            && !comp_val.is_undefined()
        {
            if let Some(compiled) = crate::py_module::extract_compiled_sui(comp_val)
                && let Ok(child_id) = self.mount_compiled(vm, compiled, host, parent, &val_props)
            {
                if let Some(child_tpl) = children {
                    let parent_globals = self.instances[&instance].globals_root;
                    if let Some(inst) = self.instances.get_mut(&child_id) {
                        inst.slot_template = Some((child_tpl, parent_globals, lang));
                    }
                }
                return LiveBlock::ChildComponent {
                    child_instance: child_id,
                };
            }
            if is_callable(vm, comp_val)
                && let Ok(child_id) =
                    self.mount_react_component(vm, comp_val, &val_props, host, parent)
            {
                return LiveBlock::ChildComponent {
                    child_instance: child_id,
                };
            }
        }

        let prop_refs: Vec<(&str, HostValue)> = host_props
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let node = host
            .mount_host_component(parent, name, &prop_refs)
            .unwrap_or_else(|| {
                let fallback = host.create_element("x-component");
                host.set_attr(fallback, "data-component", Some(name));
                host.append(parent, fallback);
                fallback
            });
        LiveBlock::HostComponent {
            node,
            name: name.to_owned(),
        }
    }

    pub(crate) fn update_block(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        block_index: usize,
        host: &mut dyn UiHost,
    ) {
        let (block_def, sub) = {
            let Some(Some(frag)) = self.fragments.get(frag_id) else {
                return;
            };
            let Some(b) = frag.template.blocks.get(block_index).cloned() else {
                return;
            };
            (b, frag.block_subs[block_index])
        };
        let (parent, after, key_scope) = self.block_mount_point(frag_id, block_index);
        let parent_locals = self.fragments[frag_id]
            .as_ref()
            .map(|f| f.locals.clone())
            .unwrap_or_default();

        match block_def {
            ControlBlock::If {
                branches,
                else_template,
            } => {
                let mut chosen: Option<usize> = None;
                let mut topics = Vec::new();
                for (cond, _) in &branches {
                    topics.extend(self.topics_for_expr(vm, instance, frag_id, &cond.source));
                }
                self.bus.borrow_mut().set_topics(sub, topics);
                self.sync_pub_mask_for(vm, instance);

                for (i, (cond, _)) in branches.iter().enumerate() {
                    match self.eval_fragment_expr(vm, instance, frag_id, &cond.source) {
                        Ok(v) => {
                            if is_truthy(vm, v) {
                                chosen = Some(i);
                                break;
                            }
                        }
                        Err(msg) => {
                            self.report_instance_error(instance, host, Some(cond.line), msg);
                            return;
                        }
                    }
                }
                if chosen.is_none() && else_template.is_some() {
                    chosen = Some(usize::MAX);
                }

                let prev_state =
                    match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                        LiveBlock::If {
                            active_branch,
                            child_fragment,
                        } => (*active_branch, *child_fragment),
                        _ => return,
                    };
                if prev_state.0 == chosen {
                    return;
                }
                if let Some(old_cf) = prev_state.1 {
                    self.unmount_fragment(vm, old_cf, host);
                }
                let new_cf = match chosen {
                    Some(usize::MAX) => else_template.map(|tpl| {
                        self.mount_fragment(
                            vm,
                            instance,
                            tpl,
                            host,
                            parent,
                            after,
                            parent_locals,
                            Vec::new(),
                            key_scope,
                        )
                    }),
                    Some(idx) => Some(self.mount_fragment(
                        vm,
                        instance,
                        branches[idx].1.clone(),
                        host,
                        parent,
                        after,
                        parent_locals,
                        Vec::new(),
                        key_scope,
                    )),
                    None => None,
                };
                if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
                    f.blocks[block_index] = LiveBlock::If {
                        active_branch: chosen,
                        child_fragment: new_cf,
                    };
                }
            }

            ControlBlock::Match { subject, cases } => {
                let subj_val =
                    match self.eval_subscribed_expr(vm, instance, frag_id, sub, &subject) {
                        Ok(v) => v,
                        Err(msg) => {
                            self.report_instance_error(instance, host, Some(subject.line), msg);
                            return;
                        }
                    };
                let mut chosen = None;
                for (i, (pat, _)) in cases.iter().enumerate() {
                    match pat {
                        None => {
                            chosen = Some(i);
                            break;
                        }
                        Some(pexpr) => {
                            if let Ok(pv) =
                                self.eval_fragment_expr(vm, instance, frag_id, &pexpr.source)
                                && values_structurally_equal(subj_val, pv)
                            {
                                chosen = Some(i);
                                break;
                            }
                        }
                    }
                }
                let prev_state =
                    match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                        LiveBlock::Match {
                            active_case,
                            child_fragment,
                        } => (*active_case, *child_fragment),
                        _ => return,
                    };
                if prev_state.0 == chosen {
                    return;
                }
                if let Some(old_cf) = prev_state.1 {
                    self.unmount_fragment(vm, old_cf, host);
                }
                let new_cf = chosen.map(|idx| {
                    self.mount_fragment(
                        vm,
                        instance,
                        cases[idx].1.clone(),
                        host,
                        parent,
                        after,
                        parent_locals,
                        Vec::new(),
                        key_scope,
                    )
                });
                if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
                    f.blocks[block_index] = LiveBlock::Match {
                        active_case: chosen,
                        child_fragment: new_cf,
                    };
                }
            }

            ControlBlock::Each {
                iterable,
                item_var,
                index_var,
                key_expr,
                body,
                empty,
            } => {
                let iter_val =
                    match self.eval_subscribed_expr(vm, instance, frag_id, sub, &iterable) {
                        Ok(v) => v,
                        Err(msg) => {
                            self.report_instance_error(instance, host, Some(iterable.line), msg);
                            return;
                        }
                    };
                let elements = collect_iterable(vm, iter_val);
                let elem_count = elements.len();
                // Root the collected elements list in GC across the entire reconciliation so
                // mounting 1,000+ rows can never sweep live item values.
                let elems_list_val =
                    list::from_slice(&mut vm.rt, &elements).unwrap_or(Value::NONE);
                let elems_root = self.alloc_root_slot(vm, elems_list_val);

                let mut key_param_names: Vec<&str> =
                    parent_locals.iter().map(|(n, _)| n.as_str()).collect();
                key_param_names.push(item_var.as_str());
                if let Some(ivar) = &index_var {
                    key_param_names.push(ivar.as_str());
                }
                let mut key_param_vals: Vec<Value> = Vec::with_capacity(key_param_names.len());

                let key_fast = key_expr.as_ref().and_then(|ke| self.get_fast_expr(&ke.source));
                let globals_for_keys = self
                    .instances
                    .get(&instance)
                    .map_or(Value::NONE, |i| Self::get_root(vm, i.globals_root));
                let mut key_locals_scratch: Vec<(&str, Value)> =
                    Vec::with_capacity(key_param_names.len());

                let mut keys = Vec::with_capacity(elem_count);
                for idx in 0..elem_count {
                    let item_val = Gc::<List>::exact(Self::get_root(vm, elems_root))
                        .and_then(|l| list::item_at(l, idx))
                        .unwrap_or(Value::NONE);
                    let key_str = if let Some(ke) = &key_expr {
                        if let Some(ref fast) = key_fast {
                            key_locals_scratch.clear();
                            for (n, slot) in &parent_locals {
                                key_locals_scratch.push((n.as_str(), Self::get_root(vm, *slot)));
                            }
                            key_locals_scratch.push((item_var.as_str(), item_val));
                            if let Some(ivar) = &index_var {
                                key_locals_scratch.push((
                                    ivar.as_str(),
                                    Value::int(idx as i64).unwrap_or(Value::NONE),
                                ));
                            }
                            if let Some(v) =
                                eval_fast_expr(vm, globals_for_keys, &key_locals_scratch, fast)
                            {
                                value_to_plain_string(vm, v)
                            } else {
                                key_param_vals.clear();
                                for (_, v) in &key_locals_scratch {
                                    key_param_vals.push(*v);
                                }
                                self.eval_expr_with_locals(
                                    vm,
                                    instance,
                                    &ke.source,
                                    &key_param_names,
                                    &key_param_vals,
                                )
                                .map(|v| value_to_plain_string(vm, v))
                                .unwrap_or_else(|_| idx.to_string())
                            }
                        } else {
                            key_param_vals.clear();
                            for (_, slot) in &parent_locals {
                                key_param_vals.push(Self::get_root(vm, *slot));
                            }
                            key_param_vals.push(item_val);
                            if index_var.is_some() {
                                key_param_vals.push(Value::int(idx as i64).unwrap_or(Value::NONE));
                            }
                            self.eval_expr_with_locals(
                                vm,
                                instance,
                                &ke.source,
                                &key_param_names,
                                &key_param_vals,
                            )
                            .map(|v| value_to_plain_string(vm, v))
                            .unwrap_or_else(|_| idx.to_string())
                        }
                    } else {
                        idx.to_string()
                    };
                    keys.push(key_str);
                }

                let (mut old_items, mut empty_frag) = match &mut self.fragments[frag_id]
                    .as_mut()
                    .unwrap()
                    .blocks[block_index]
                {
                    LiveBlock::Each {
                        items,
                        empty_fragment,
                    } => (core::mem::take(items), empty_fragment.take()),
                    _ => {
                        self.free_root_slot(vm, elems_root);
                        return;
                    }
                };

                if elem_count == 0 {
                    for item in old_items.drain(..) {
                        if let Some(ks) = &key_scope {
                            self.key_scopes.park(ks, item);
                        } else {
                            self.unmount_fragment(vm, item.payload, host);
                        }
                    }
                    if empty_frag.is_none()
                        && let Some(empty_tpl) = empty
                    {
                        empty_frag = Some(self.mount_fragment(
                            vm,
                            instance,
                            empty_tpl,
                            host,
                            parent,
                            after,
                            parent_locals,
                            Vec::new(),
                            key_scope.clone(),
                        ));
                    }
                } else {
                    if let Some(ef) = empty_frag.take() {
                        self.unmount_fragment(vm, ef, host);
                    }
                    let body_tpl_id = if body.nodes.len() >= 2 {
                        Some(body.blueprint_hash())
                    } else {
                        None
                    };
                    let mut scope_pool = core::mem::take(&mut self.key_scopes);
                    let mut removed_frags = Vec::new();
                    let mut to_update_frags: Vec<(usize, usize)> = Vec::new();
                    reconcile_keyed(
                        host,
                        parent,
                        after,
                        key_scope.as_deref(),
                        &mut scope_pool,
                        &mut old_items,
                        &keys,
                        |h, new_idx, k| {
                            let item_val = Gc::<List>::exact(Self::get_root(vm, elems_root))
                                .and_then(|l| list::item_at(l, new_idx))
                                .unwrap_or(Value::NONE);
                            let mut row_locals = parent_locals.clone();
                            let mut owned = Vec::with_capacity(2);
                            let item_slot = self.alloc_root_slot(vm, item_val);
                            row_locals.push((item_var.clone(), item_slot));
                            owned.push(item_slot);
                            if let Some(ivar) = &index_var {
                                let idx_slot = self.alloc_root_slot(
                                    vm,
                                    Value::int(new_idx as i64).unwrap_or(Value::NONE),
                                );
                                row_locals.push((ivar.clone(), idx_slot));
                                owned.push(idx_slot);
                            }
                            let cf = self.mount_fragment_with_id(
                                vm,
                                instance,
                                body.clone(),
                                body_tpl_id,
                                h,
                                parent,
                                after,
                                row_locals,
                                owned,
                                key_scope.clone(),
                            );
                            let rnodes = self.fragment_root_nodes(cf);
                            let anchor = rnodes.first().copied().unwrap_or(parent);
                            KeyedItem {
                                key: k.to_owned(),
                                anchor,
                                nodes: rnodes,
                                payload: cf,
                            }
                        },
                        |_h, new_idx, existing| {
                            to_update_frags.push((existing.payload, new_idx));
                        },
                        |_h, removed| {
                            removed_frags.push(removed.payload);
                        },
                    );
                    self.key_scopes = scope_pool;
                    for cf in removed_frags {
                        self.unmount_fragment(vm, cf, host);
                    }
                    for (cf, new_idx) in to_update_frags {
                        let new_item_val = Gc::<List>::exact(Self::get_root(vm, elems_root))
                            .and_then(|l| list::item_at(l, new_idx))
                            .unwrap_or(Value::NONE);
                        let mut changed = false;
                        if let Some(Some(f)) = self.fragments.get(cf) {
                            let item_slot = f.owned_roots.first().copied();
                            let idx_slot = f.owned_roots.get(1).copied();
                            if let Some(slot) = item_slot {
                                let prev = Self::get_root(vm, slot);
                                if prev != new_item_val {
                                    Self::set_root(vm, slot, new_item_val);
                                    changed = true;
                                }
                            }
                            if let Some(slot) = idx_slot {
                                let next_idx = Value::int(new_idx as i64).unwrap_or(Value::NONE);
                                let prev = Self::get_root(vm, slot);
                                if prev != next_idx {
                                    Self::set_root(vm, slot, next_idx);
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            self.refresh_fragment(vm, cf, host);
                        }
                    }
                }

                self.free_root_slot(vm, elems_root);
                if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
                    f.blocks[block_index] = LiveBlock::Each {
                        items: old_items,
                        empty_fragment: empty_frag,
                    };
                }
            }

            ControlBlock::Memo { key_expr, .. } => {
                let new_key =
                    match self.eval_subscribed_expr(vm, instance, frag_id, sub, &key_expr) {
                        Ok(v) => v,
                        Err(msg) => {
                            self.report_instance_error(instance, host, Some(key_expr.line), msg);
                            return;
                        }
                    };
                let (root_slot, had_key, child_frag) =
                    match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                        LiveBlock::Memo {
                            last_key_root,
                            has_key,
                            child_fragment,
                        } => (*last_key_root, *has_key, *child_fragment),
                        _ => return,
                    };
                let prev_key = Self::get_root(vm, root_slot);
                if had_key && values_structurally_equal(prev_key, new_key) {
                    return;
                }
                Self::set_root(vm, root_slot, new_key);
                if let Some(Some(f)) = self.fragments.get_mut(frag_id)
                    && let LiveBlock::Memo { has_key, .. } = &mut f.blocks[block_index]
                {
                    *has_key = true;
                }
                if had_key {
                    self.refresh_fragment(vm, child_frag, host);
                }
            }

            ControlBlock::VList {
                source: src_expr,
                stride: stride_expr,
                overscan: overscan_expr,
                pin: pin_expr,
                item_var,
                index_var,
                key_expr,
                body,
                ..
            } => {
                let src_val =
                    match self.eval_subscribed_expr(vm, instance, frag_id, sub, &src_expr) {
                        Ok(v) => v,
                        Err(msg) => {
                            self.report_instance_error(instance, host, Some(src_expr.line), msg);
                            return;
                        }
                    };
                let elements = collect_iterable(vm, src_val);
                let elem_count = elements.len();
                let elems_list_val =
                    list::from_slice(&mut vm.rt, &elements).unwrap_or(Value::NONE);
                let elems_root = self.alloc_root_slot(vm, elems_list_val);

                let stride = stride_expr
                    .as_ref()
                    .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                    .and_then(value_to_f64)
                    .unwrap_or(25.0);
                let overscan = overscan_expr
                    .as_ref()
                    .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                    .and_then(value_to_usize)
                    .unwrap_or(8);
                let pin = pin_expr
                    .as_ref()
                    .and_then(|e| self.eval_fragment_expr(vm, instance, frag_id, &e.source).ok())
                    .and_then(value_to_usize);

                let (container, mut old_items, scroll_top, viewport_height) =
                    match &mut self.fragments[frag_id].as_mut().unwrap().blocks[block_index] {
                        LiveBlock::VList {
                            container,
                            items,
                            scroll_top,
                            viewport_height,
                        } => (*container, core::mem::take(items), *scroll_top, *viewport_height),
                        _ => {
                            self.free_root_slot(vm, elems_root);
                            return;
                        }
                    };

                host.set_vlist(
                    container,
                    VListSpec {
                        total_count: elem_count,
                        stride,
                        overscan,
                        pin,
                    },
                );

                let window = compute_vlist_window(
                    elem_count,
                    scroll_top,
                    viewport_height,
                    stride,
                    overscan,
                    pin,
                );
                let mut key_param_names: Vec<&str> =
                    parent_locals.iter().map(|(n, _)| n.as_str()).collect();
                key_param_names.push(item_var.as_str());
                if let Some(ivar) = &index_var {
                    key_param_names.push(ivar.as_str());
                }
                let mut key_param_vals: Vec<Value> = Vec::with_capacity(key_param_names.len());
                let mut keys = Vec::with_capacity(window.len());
                for &idx in &window {
                    let item_val = Gc::<List>::exact(Self::get_root(vm, elems_root))
                        .and_then(|l| list::item_at(l, idx))
                        .unwrap_or(Value::NONE);
                    let key_str = if let Some(ke) = &key_expr {
                        key_param_vals.clear();
                        for (_, slot) in &parent_locals {
                            key_param_vals.push(Self::get_root(vm, *slot));
                        }
                        key_param_vals.push(item_val);
                        if index_var.is_some() {
                            key_param_vals.push(Value::int(idx as i64).unwrap_or(Value::NONE));
                        }
                        self.eval_expr_with_locals(
                            vm,
                            instance,
                            &ke.source,
                            &key_param_names,
                            &key_param_vals,
                        )
                        .map(|v| value_to_plain_string(vm, v))
                        .unwrap_or_else(|_| idx.to_string())
                    } else {
                        idx.to_string()
                    };
                    keys.push(key_str);
                }

                let mut scope_pool = core::mem::take(&mut self.key_scopes);
                let mut removed = Vec::new();
                let mut to_update: Vec<(usize, usize)> = Vec::new();
                reconcile_keyed(
                    host,
                    container,
                    None,
                    None,
                    &mut scope_pool,
                    &mut old_items,
                    &keys,
                    |h, new_pos, k| {
                        let idx = window[new_pos];
                        let item_val = Gc::<List>::exact(Self::get_root(vm, elems_root))
                            .and_then(|l| list::item_at(l, idx))
                            .unwrap_or(Value::NONE);
                        let mut row_locals = parent_locals.clone();
                        let mut owned = Vec::with_capacity(2);
                        let item_slot = self.alloc_root_slot(vm, item_val);
                        row_locals.push((item_var.clone(), item_slot));
                        owned.push(item_slot);
                        if let Some(ivar) = &index_var {
                            let idx_slot = self.alloc_root_slot(
                                vm,
                                Value::int(idx as i64).unwrap_or(Value::NONE),
                            );
                            row_locals.push((ivar.clone(), idx_slot));
                            owned.push(idx_slot);
                        }
                        let cf = self.mount_fragment(
                            vm,
                            instance,
                            body.clone(),
                            h,
                            container,
                            None,
                            row_locals,
                            owned,
                            None,
                        );
                        let rnodes = self.fragment_root_nodes(cf);
                        let anchor = rnodes.first().copied().unwrap_or(container);
                        KeyedItem {
                            key: k.to_owned(),
                            anchor,
                            nodes: rnodes,
                            payload: cf,
                        }
                    },
                    |_h, new_pos, existing| {
                        to_update.push((existing.payload, window[new_pos]));
                    },
                    |_h, item| removed.push(item.payload),
                );
                self.key_scopes = scope_pool;
                for cf in removed {
                    self.unmount_fragment(vm, cf, host);
                }
                for (cf, idx) in to_update {
                    let new_item_val = Gc::<List>::exact(Self::get_root(vm, elems_root))
                        .and_then(|l| list::item_at(l, idx))
                        .unwrap_or(Value::NONE);
                    let mut changed = false;
                    if let Some(Some(f)) = self.fragments.get(cf) {
                        if let Some(&slot) = f.owned_roots.first() {
                            if Self::get_root(vm, slot) != new_item_val {
                                Self::set_root(vm, slot, new_item_val);
                                changed = true;
                            }
                        }
                        if let Some(&slot) = f.owned_roots.get(1) {
                            let next_idx = Value::int(idx as i64).unwrap_or(Value::NONE);
                            if Self::get_root(vm, slot) != next_idx {
                                Self::set_root(vm, slot, next_idx);
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        self.refresh_fragment(vm, cf, host);
                    }
                }

                self.free_root_slot(vm, elems_root);
                if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
                    f.blocks[block_index] = LiveBlock::VList {
                        container,
                        items: old_items,
                        scroll_top,
                        viewport_height,
                    };
                }
            }

            ControlBlock::Layer { props, .. } => {
                let container =
                    match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                        LiveBlock::Layer { container, .. } => *container,
                        _ => return,
                    };
                let mut spec = LayerSpec {
                    kind: LayerKind::Popover,
                    anchor: None,
                    side: None,
                    dismiss: LayerDismiss::Light,
                    trap: None,
                    focus: LayerFocus::Restore,
                };
                for p in &props {
                    match p {
                        PropSpec::Static { name, value } => match name.as_str() {
                            "popover" => spec.kind = LayerKind::Popover,
                            "modal" => spec.kind = LayerKind::Modal,
                            "sheet" => spec.kind = LayerKind::Sheet,
                            "tooltip" => spec.kind = LayerKind::Tooltip,
                            "menu" => spec.kind = LayerKind::Menu,
                            "side" => spec.side = Some(value.clone()),
                            "dismiss" => {
                                spec.dismiss = match value.as_str() {
                                    "modal" => LayerDismiss::Modal,
                                    "none" => LayerDismiss::None,
                                    _ => LayerDismiss::Light,
                                };
                            }
                            "trap" => spec.trap = Some(value.clone()),
                            "focus" => {
                                spec.focus = match value.as_str() {
                                    "move" => LayerFocus::Move,
                                    "keep" => LayerFocus::Keep,
                                    _ => LayerFocus::Restore,
                                };
                            }
                            _ => {}
                        },
                        PropSpec::Dynamic { name, expr } if name == "anchor" => {
                            if let Ok(v) =
                                self.eval_fragment_expr(vm, instance, frag_id, &expr.source)
                                && v.is_int()
                            {
                                spec.anchor = Some(HostNode(v.as_int() as u64));
                            }
                        }
                        _ => {}
                    }
                }
                host.show_layer(container, spec);
            }

            ControlBlock::Canvas { body, .. } => {
                let container =
                    match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                        LiveBlock::Canvas { container } => *container,
                        _ => return,
                    };
                let mut cmds = Vec::new();
                for bp in &body.nodes {
                    if let BlueprintKind::Element(tag) = &bp.kind {
                        let attr_f64 = |name: &str| -> f64 {
                            bp.static_attrs
                                .iter()
                                .find(|(k, _)| k == name)
                                .and_then(|(_, v)| v.parse::<f64>().ok())
                                .unwrap_or(0.0)
                        };
                        let attr_str = |name: &str| -> Option<String> {
                            bp.static_attrs
                                .iter()
                                .find(|(k, _)| k == name)
                                .map(|(_, v)| v.clone())
                        };
                        match tag.as_str() {
                            "rect" => cmds.push(DrawCmd::Rect {
                                x: attr_f64("x"),
                                y: attr_f64("y"),
                                w: attr_f64("width"),
                                h: attr_f64("height"),
                                fill: attr_str("fill"),
                                stroke: attr_str("stroke"),
                            }),
                            "path" => cmds.push(DrawCmd::Path {
                                d: attr_str("d").unwrap_or_default(),
                                fill: attr_str("fill"),
                                stroke: attr_str("stroke"),
                            }),
                            "text" => cmds.push(DrawCmd::Text {
                                x: attr_f64("x"),
                                y: attr_f64("y"),
                                text: attr_str("text").unwrap_or_default(),
                                fill: attr_str("fill"),
                            }),
                            "hit" => cmds.push(DrawCmd::Hit {
                                id: attr_str("id").unwrap_or_default(),
                                x: attr_f64("x"),
                                y: attr_f64("y"),
                                w: attr_f64("width"),
                                h: attr_f64("height"),
                            }),
                            _ => {}
                        }
                    }
                }
                host.set_canvas(container, &cmds);
            }

            ControlBlock::Embed { kind, props } => {
                let node = match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                    LiveBlock::Embed { node } => *node,
                    _ => return,
                };
                let mut evaluated = Vec::new();
                for p in &props {
                    match p {
                        PropSpec::Static { name, value } => {
                            evaluated.push((name.clone(), HostValue::Str(value.clone())));
                        }
                        PropSpec::Dynamic { name, expr } => {
                            if let Ok(v) =
                                self.eval_fragment_expr(vm, instance, frag_id, &expr.source)
                            {
                                evaluated.push((name.clone(), value_to_host_value(vm, v)));
                            }
                        }
                        PropSpec::Event { .. } => {}
                    }
                }
                let refs: Vec<(&str, HostValue)> =
                    evaluated.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                host.mount_embed(node, &kind, &refs);
            }

            ControlBlock::Component { props, .. } => {
                let live = match &self.fragments[frag_id].as_ref().unwrap().blocks[block_index] {
                    LiveBlock::HostComponent { node, name } => Some((*node, name.clone(), None)),
                    LiveBlock::ChildComponent { child_instance } => {
                        Some((HostNode(0), String::new(), Some(*child_instance)))
                    }
                    _ => None,
                };
                let Some((node, name, child_inst)) = live else {
                    return;
                };
                let mut topics = Vec::new();
                let mut val_props = BTreeMap::new();
                let mut host_props = Vec::new();
                for p in &props {
                    match p {
                        PropSpec::Static { name: k, value: v } => {
                            if let Ok(sv) = string::from_str(&mut vm.rt, v) {
                                val_props.insert(k.clone(), sv);
                            }
                            host_props.push((k.clone(), HostValue::Str(v.clone())));
                        }
                        PropSpec::Dynamic { name: k, expr } => {
                            topics.extend(self.topics_for_expr(vm, instance, frag_id, &expr.source));
                            if let Ok(v) =
                                self.eval_fragment_expr(vm, instance, frag_id, &expr.source)
                            {
                                val_props.insert(k.clone(), v);
                                host_props.push((k.clone(), value_to_host_value(vm, v)));
                            }
                        }
                        PropSpec::Event { event, handler } => {
                            if let Ok(v) =
                                self.eval_fragment_expr(vm, instance, frag_id, &handler.source)
                            {
                                val_props.insert(format!("on_{event}"), v);
                            }
                        }
                    }
                }
                self.bus.borrow_mut().set_topics(sub, topics);
                self.sync_pub_mask_for(vm, instance);
                if let Some(child_id) = child_inst {
                    self.patch_child_component_props(vm, child_id, &val_props, host);
                } else {
                    let refs: Vec<(&str, HostValue)> =
                        host_props.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                    host.patch_host_component(node, &name, &refs);
                }
            }

            ControlBlock::Split { .. } | ControlBlock::Slot { .. } => {}
        }
    }

    pub(crate) fn refresh_fragment(
        &mut self,
        vm: &mut VmThread,
        frag_id: usize,
        host: &mut dyn UiHost,
    ) {
        let Some((instance, nslots, nblocks)) = self.fragments.get(frag_id).and_then(|opt| {
            opt.as_ref()
                .map(|f| (f.instance, f.template.slots.len(), f.template.blocks.len()))
        }) else {
            return;
        };
        for s in 0..nslots {
            self.update_slot(vm, instance, frag_id, s, host);
        }
        for b in 0..nblocks {
            self.update_block(vm, instance, frag_id, b, host);
        }
    }

    fn patch_child_component_props(
        &mut self,
        vm: &mut VmThread,
        child_id: InstanceId,
        props: &BTreeMap<String, Value>,
        host: &mut dyn UiHost,
    ) {
        let Some(inst) = self.instances.get(&child_id) else {
            return;
        };
        if inst.react_state.is_some() {
            self.update_react_props(vm, child_id, props, host);
            return;
        }
        let globals = Self::get_root(vm, inst.globals_root);
        let mut changed_names = Vec::new();
        if let Some(gdict) = Gc::<Dict>::exact(globals) {
            for (k, &v) in props {
                if let Ok(key) = string::from_str(&mut vm.rt, k) {
                    let _ = dict::setitem(&mut vm.rt, gdict, key, v);
                    changed_names.push((k.clone(), v));
                }
            }
        }
        let mut bus = self.bus.borrow_mut();
        for (name, val) in changed_names {
            bus.publish_var(child_id.0, &name, Some(val));
        }
    }

    pub(crate) fn report_instance_error(
        &self,
        instance: InstanceId,
        host: &mut dyn UiHost,
        line: Option<u32>,
        message: String,
    ) {
        let (file, parent) = self.instances.get(&instance).map_or_else(
            || ("<unknown>".to_owned(), HostNode(0)),
            |i| (i.path.clone(), i.parent),
        );
        host.report_error(
            parent,
            &ErrorDiagnostic {
                file,
                line,
                col: None,
                message,
            },
        );
    }
}

// ── Script execution & expression helpers ────────────────────────────────────────

static SHORTCUT_DECORATOR_DEF: MethodDef =
    MethodDef::method("shortcut", NativeFn::Keywords(shortcut_decorator_factory));
static EFFECT_DECORATOR_DEF: MethodDef =
    MethodDef::method("effect", NativeFn::Keywords(effect_decorator));

fn shortcut_decorator_factory(
    rt: &mut Rt,
    shortcuts_list: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let chord = args.first().copied().unwrap_or(Value::NONE);
    let label = args.get(1).copied().unwrap_or(Value::NONE);
    let category = args.get(2).copied().unwrap_or(Value::NONE);
    let mut when = Value::NONE;
    if let Some(t) = Gc::<objects::tuple::Tuple>::exact(names) {
        let knames = objects::tuple::as_slice(&t);
        let pos_count = args.len().saturating_sub(knames.len());
        for (i, &kname) in knames.iter().enumerate() {
            if let Some(s) = Gc::<Str>::exact(kname)
                && s.to_string() == "when"
            {
                when = args[pos_count + i];
            }
        }
    }
    let state = objects::tuple::from_slice(rt, &[shortcuts_list, chord, label, category, when])?;
    descr::new_native_function(rt, &SHORTCUT_APPLY_DEF, state)
}

static SHORTCUT_APPLY_DEF: MethodDef =
    MethodDef::method("_shortcut_apply", NativeFn::Keywords(shortcut_apply));

fn shortcut_apply(rt: &mut Rt, state: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    let func = args.first().copied().unwrap_or(Value::NONE);
    if let Some(t) = Gc::<objects::tuple::Tuple>::exact(state) {
        let parts = objects::tuple::as_slice(&t);
        if parts.len() == 5
            && let Some(list_gc) = Gc::<List>::exact(parts[0])
        {
            let entry =
                objects::tuple::from_slice(rt, &[parts[1], parts[2], parts[3], parts[4], func])?;
            list::append(rt, list_gc, entry)?;
        }
    }
    Ok(func)
}

fn effect_decorator(_rt: &mut Rt, _self: Value, args: &[Value], _names: Value) -> PyResult<Value> {
    Ok(args.first().copied().unwrap_or(Value::NONE))
}

fn install_sui_script_helpers(
    vm: &mut VmThread,
    gdict: Gc<Dict>,
    shortcuts_list: Value,
    props: &BTreeMap<String, Value>,
) -> PyResult<()> {
    let shortcut_fn =
        descr::new_native_function(&mut vm.rt, &SHORTCUT_DECORATOR_DEF, shortcuts_list)?;
    let k = intern::intern_static(&mut vm.rt, "shortcut")?;
    dict::setitem(&mut vm.rt, gdict, k, shortcut_fn)?;

    let effect_fn = descr::new_native_function(&mut vm.rt, &EFFECT_DECORATOR_DEF, Value::NONE)?;
    let ek = intern::intern_static(&mut vm.rt, "effect")?;
    dict::setitem(&mut vm.rt, gdict, ek, effect_fn)?;

    let props_dict = dict::new(&mut vm.rt)?;
    let pd = Gc::<Dict>::exact(props_dict).expect("dict");
    for (name, &val) in props {
        let key = string::from_str(&mut vm.rt, name)?;
        dict::setitem(&mut vm.rt, pd, key, val)?;
        dict::setitem(&mut vm.rt, gdict, key, val)?;
    }
    let pk = intern::intern_static(&mut vm.rt, "props")?;
    dict::setitem(&mut vm.rt, gdict, pk, props_dict)?;
    Ok(())
}

pub(crate) fn exec_component_script(
    vm: &mut VmThread,
    path: &str,
    lang: ScriptLang,
    script_source: &str,
    globals: Value,
) -> Result<(), String> {
    match lang {
        ScriptLang::Python => {
            let unit = source::compile_text_mode(
                vm,
                script_source,
                path,
                &compiler::Options {
                    ui_pubsub: true,
                    ..compiler::Options::default()
                },
                Mode::Module,
            )
            .map_err(|_| take_vm_error(vm))?;
            let code = vm.load_code(&unit).map_err(|_| take_vm_error(vm))?;
            let builtins = vm.builtins();
            let func = function::new(vm, code, globals, builtins).map_err(|_| take_vm_error(vm))?;
            call::run_with_locals(vm, func, globals).map_err(|_| take_vm_error(vm))?;
            Ok(())
        }
        ScriptLang::TypeScript => {
            vm::js_runtime::ensure_installed(vm).map_err(|_| take_vm_error(vm))?;
            let jsx = ts::JsxOptions::default();
            let unit = ts::compile_script(script_source, path, &jsx)
                .map_err(|e| format!("{path}: TypeScript compile error: {}", e.message))?;
            let code = vm.load_code(&unit).map_err(|_| take_vm_error(vm))?;
            let builtins = vm::js_runtime::builtins_dict(vm).map_err(|_| take_vm_error(vm))?;
            let func = function::new(vm, code, globals, builtins).map_err(|_| take_vm_error(vm))?;
            call::run_with_locals(vm, func, globals).map_err(|_| take_vm_error(vm))?;
            Ok(())
        }
    }
}

pub(crate) fn eval_expression(
    vm: &mut VmThread,
    lang: ScriptLang,
    expr: &str,
    globals: Value,
) -> Result<Value, String> {
    match lang {
        ScriptLang::Python => {
            let unit = source::compile_text_mode(
                vm,
                expr,
                "<sui-expr>",
                &compiler::Options::default(),
                Mode::Expression,
            )
            .map_err(|_| take_vm_error(vm))?;
            let code = vm.load_code(&unit).map_err(|_| take_vm_error(vm))?;
            let builtins = vm.builtins();
            let func = function::new(vm, code, globals, builtins).map_err(|_| take_vm_error(vm))?;
            call::run_with_locals(vm, func, globals).map_err(|_| take_vm_error(vm))
        }
        ScriptLang::TypeScript => {
            vm::js_runtime::ensure_installed(vm).map_err(|_| take_vm_error(vm))?;
            let wrapped = format!("({expr})");
            let jsx = ts::JsxOptions::default();
            let unit = ts::compile_script(&wrapped, "<sui-ts-expr>", &jsx)
                .map_err(|e| format!("TS expr error: {}", e.message))?;
            let code = vm.load_code(&unit).map_err(|_| take_vm_error(vm))?;
            let builtins = vm::js_runtime::builtins_dict(vm).map_err(|_| take_vm_error(vm))?;
            let func = function::new(vm, code, globals, builtins).map_err(|_| take_vm_error(vm))?;
            call::run_with_locals(vm, func, globals).map_err(|_| take_vm_error(vm))
        }
    }
}

fn assign_bind_target(
    vm: &mut VmThread,
    lang: ScriptLang,
    target: &str,
    val: Value,
    scope: Value,
) -> Result<(), String> {
    let trimmed = target.trim();
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && let Some(gdict) = Gc::<Dict>::exact(scope)
    {
        let key = string::from_str(&mut vm.rt, trimmed).map_err(|_| take_vm_error(vm))?;
        dict::setitem(&mut vm.rt, gdict, key, val).map_err(|_| take_vm_error(vm))?;
        return Ok(());
    }
    if let Some(gdict) = Gc::<Dict>::exact(scope) {
        let tmp = intern::intern_static(&mut vm.rt, "__sui_bind_val__")
            .map_err(|_| take_vm_error(vm))?;
        dict::setitem(&mut vm.rt, gdict, tmp, val).map_err(|_| take_vm_error(vm))?;
        let stmt = format!("{trimmed} = __sui_bind_val__");
        exec_component_script(vm, "<bind>", lang, &stmt, scope)?;
    }
    Ok(())
}

pub(crate) fn invoke_callable(
    vm: &mut VmThread,
    func: Value,
    args: &[Value],
) -> Result<Value, String> {
    objects::call::call(&mut vm.rt, func, args, Value::NONE).map_err(|_| take_vm_error(vm))
}

pub(crate) fn invoke_callable_flex(
    vm: &mut VmThread,
    func: Value,
    args: &[Value],
) -> Result<Value, String> {
    if !args.is_empty() {
        match objects::call::call(&mut vm.rt, func, args, Value::NONE) {
            Ok(v) => return Ok(v),
            Err(_) if vm.rt.catch(objects::Exc::TypeError) => {
                return objects::call::call(&mut vm.rt, func, &[], Value::NONE)
                    .map_err(|_| take_vm_error(vm));
            }
            Err(_) => return Err(take_vm_error(vm)),
        }
    }
    objects::call::call(&mut vm.rt, func, &[], Value::NONE).map_err(|_| take_vm_error(vm))
}

pub(crate) fn is_callable(vm: &VmThread, val: Value) -> bool {
    if val.is_func() {
        return true;
    }
    if val.is_none()
        || val.is_undefined()
        || val.is_int()
        || val.is_float()
        || val.is_bool()
        || val.is_str()
    {
        return false;
    }
    vm.rt.type_of(val).slot(objects::Slot::Call).is_some()
}

pub(crate) fn is_truthy(vm: &mut VmThread, val: Value) -> bool {
    if val.is_bool() {
        return val.as_bool();
    }
    if val.is_none() || val.is_undefined() {
        return false;
    }
    if val.is_int() {
        return val.as_int() != 0;
    }
    number::truthy(&mut vm.rt, val).unwrap_or(false)
}

pub(crate) fn value_to_plain_string(vm: &mut VmThread, val: Value) -> String {
    if let Some(s) = Gc::<Str>::exact(val) {
        return s.to_string();
    }
    if val.is_int() {
        return val.as_int().to_string();
    }
    if val.is_bool() {
        return if val.as_bool() { "True" } else { "False" }.to_owned();
    }
    if val.is_none() {
        return "None".to_owned();
    }
    if val.is_undefined() {
        return String::new();
    }
    if let Ok(s) = repr::to_str(&mut vm.rt, val)
        && let Some(str_gc) = Gc::<Str>::exact(s)
    {
        return str_gc.to_string();
    }
    format!("{val:?}")
}

fn format_display_value(vm: &mut VmThread, val: Value, spec: Option<&str>) -> String {
    if let Some(spec_str) = spec
        && let Ok(spec_val) = string::from_str(&mut vm.rt, spec_str)
        && let Ok(formatted) = repr::format(&mut vm.rt, val, spec_val)
        && let Some(s) = Gc::<Str>::exact(formatted)
    {
        return s.to_string();
    }
    value_to_plain_string(vm, val)
}

pub(crate) fn value_to_host_value(vm: &mut VmThread, val: Value) -> HostValue {
    if val.is_none() || val.is_undefined() {
        return HostValue::Null;
    }
    if val.is_bool() {
        return HostValue::Bool(val.as_bool());
    }
    if val.is_int() {
        return HostValue::Int(val.as_int());
    }
    if val.is_float() {
        return HostValue::Float(val.as_f64());
    }
    if let Some(s) = Gc::<Str>::exact(val) {
        return HostValue::Str(s.to_string());
    }
    if let Some(list_gc) = Gc::<List>::exact(val) {
        let mut items = Vec::with_capacity(list::len(list_gc));
        for i in 0..list::len(list_gc) {
            if let Some(item) = list::item_at(list_gc, i) {
                items.push(value_to_host_value(vm, item));
            }
        }
        return HostValue::List(items);
    }
    if let Some(dict_gc) = Gc::<Dict>::exact(val) {
        let mut map = BTreeMap::new();
        let mut cursor = 0;
        while let Some((k, v)) = dict::next_item(dict_gc, &mut cursor) {
            map.insert(value_to_plain_string(vm, k), value_to_host_value(vm, v));
        }
        return HostValue::Map(map);
    }
    HostValue::Str(value_to_plain_string(vm, val))
}

pub(crate) fn host_value_to_value(vm: &mut VmThread, hv: &HostValue) -> Value {
    match hv {
        HostValue::Null => Value::NONE,
        HostValue::Bool(b) => Value::from_bool(*b),
        HostValue::Int(n) => Value::int(*n).unwrap_or(Value::NONE),
        HostValue::Float(f) => Value::from_f64(*f),
        HostValue::Str(s) => string::from_str(&mut vm.rt, s).unwrap_or(Value::NONE),
        HostValue::Node(n) => Value::int(n.0 as i64).unwrap_or(Value::NONE),
        HostValue::Handler(h) => Value::int(h.0 as i64).unwrap_or(Value::NONE),
        HostValue::List(items) => {
            let vals: Vec<Value> = items.iter().map(|i| host_value_to_value(vm, i)).collect();
            list::from_slice(&mut vm.rt, &vals).unwrap_or(Value::NONE)
        }
        HostValue::Map(map) => {
            let d = dict::new(&mut vm.rt).unwrap_or(Value::NONE);
            if let Some(dg) = Gc::<Dict>::exact(d) {
                for (k, v) in map {
                    if let Ok(ks) = string::from_str(&mut vm.rt, k) {
                        let vv = host_value_to_value(vm, v);
                        let _ = dict::setitem(&mut vm.rt, dg, ks, vv);
                    }
                }
            }
            d
        }
    }
}

fn value_to_f64(val: Value) -> Option<f64> {
    if val.is_int() {
        Some(val.as_int() as f64)
    } else if val.is_float() {
        Some(val.as_f64())
    } else {
        None
    }
}

fn value_to_usize(val: Value) -> Option<usize> {
    if val.is_int() && val.as_int() >= 0 {
        Some(val.as_int() as usize)
    } else {
        None
    }
}

fn extract_dict_number(vm: &mut VmThread, val: Value, key_name: &str) -> Option<f64> {
    let d = Gc::<Dict>::exact(val)?;
    let k = string::from_str(&mut vm.rt, key_name).ok()?;
    let v = dict::lookup(&mut vm.rt, d, k).ok()??;
    value_to_f64(v)
}

fn collect_iterable(vm: &mut VmThread, val: Value) -> Vec<Value> {
    if let Some(list_gc) = Gc::<List>::exact(val) {
        let len = list::len(list_gc);
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            if let Some(item) = list::item_at(list_gc, i) {
                out.push(item);
            }
        }
        return out;
    }
    if let Some(t) = Gc::<objects::tuple::Tuple>::exact(val) {
        return objects::tuple::as_slice(&t).to_vec();
    }
    let Ok(iter) = container::iter(&mut vm.rt, val) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(Some(item)) = container::next(&mut vm.rt, iter) {
        out.push(item);
    }
    out
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
        return false;
    }
    !matches!(
        s,
        "True"
            | "False"
            | "None"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "not"
            | "and"
            | "or"
            | "in"
            | "is"
    )
}

fn parse_simple_str_lit(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if (q != b'"' && q != b'\'') || bytes[bytes.len() - 1] != q {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    if inner.contains('\\') || inner.contains(q as char) {
        return None;
    }
    Some(inner.to_owned())
}

fn parse_fast_atom(src: &str) -> Option<FastAtom> {
    let s = src.trim();
    if s.is_empty() {
        return None;
    }
    if s == "True" || s == "true" {
        return Some(FastAtom::Bool(true));
    }
    if s == "False" || s == "false" {
        return Some(FastAtom::Bool(false));
    }
    if let Some(lit) = parse_simple_str_lit(s) {
        return Some(FastAtom::Str(lit));
    }
    if let Ok(n) = s.parse::<i64>() {
        return Some(FastAtom::Int(n));
    }
    if is_valid_ident(s) {
        return Some(FastAtom::Ident(s.to_owned()));
    }
    // `base["key"]` or `base['key']`
    if let Some(open) = s.find('[')
        && s.ends_with(']')
    {
        let base = s[..open].trim();
        let inner = s[open + 1..s.len() - 1].trim();
        if is_valid_ident(base)
            && let Some(key) = parse_simple_str_lit(inner)
        {
            return Some(FastAtom::Field {
                base: base.to_owned(),
                key,
            });
        }
    }
    // `base.key`
    if let Some(dot) = s.find('.')
        && !s[dot + 1..].contains('.')
    {
        let base = s[..dot].trim();
        let key = s[dot + 1..].trim();
        if is_valid_ident(base) && is_valid_ident(key) {
            return Some(FastAtom::Field {
                base: base.to_owned(),
                key: key.to_owned(),
            });
        }
    }
    None
}

fn find_top_level_cmp(s: &str) -> Option<(usize, usize, bool)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut depth = 0i32;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'=' if depth == 0 && bytes.get(i + 1) == Some(&b'=') => {
                let len = if bytes.get(i + 2) == Some(&b'=') { 3 } else { 2 };
                return Some((i, len, true));
            }
            b'!' if depth == 0 && bytes.get(i + 1) == Some(&b'=') => {
                let len = if bytes.get(i + 2) == Some(&b'=') { 3 } else { 2 };
                return Some((i, len, false));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_fast_expr(src: &str) -> Option<FastExpr> {
    let s = src.trim();
    if let Some((pos, len, equal)) = find_top_level_cmp(s) {
        let lhs = parse_fast_atom(&s[..pos])?;
        let rhs = parse_fast_atom(&s[pos + len..])?;
        return Some(FastExpr::Cmp { lhs, rhs, equal });
    }
    parse_fast_atom(s).map(FastExpr::Atom)
}

fn atom_root_ident(atom: &FastAtom) -> Option<&str> {
    match atom {
        FastAtom::Ident(name) | FastAtom::Field { base: name, .. } => Some(name.as_str()),
        FastAtom::Int(_) | FastAtom::Bool(_) | FastAtom::Str(_) => None,
    }
}

fn atom_is_local_only(atom: &FastAtom, locals: &[(&str, Value)]) -> bool {
    match atom {
        FastAtom::Ident(name) | FastAtom::Field { base: name, .. } => {
            locals.iter().any(|(n, _)| *n == name.as_str())
        }
        FastAtom::Int(_) | FastAtom::Bool(_) | FastAtom::Str(_) => false,
    }
}

fn atom_global_ident<'a>(atom: &'a FastAtom, locals: &[(&str, Value)]) -> Option<&'a str> {
    match atom {
        FastAtom::Ident(name) if !locals.iter().any(|(n, _)| *n == name.as_str()) => {
            Some(name.as_str())
        }
        _ => None,
    }
}

fn eval_fast_atom(
    vm: &mut VmThread,
    globals: Value,
    locals: &[(&str, Value)],
    atom: &FastAtom,
) -> Option<Value> {
    match atom {
        FastAtom::Int(n) => Value::int(*n),
        FastAtom::Bool(b) => Some(Value::from_bool(*b)),
        FastAtom::Str(s) => intern::intern_str(&mut vm.rt, s).ok(),
        FastAtom::Ident(name) => {
            if let Some((_, v)) = locals.iter().rev().find(|(n, _)| *n == name.as_str()) {
                return Some(*v);
            }
            let gd = Gc::<Dict>::exact(globals)?;
            let k = intern::intern_str(&mut vm.rt, name).ok()?;
            dict::lookup(&mut vm.rt, gd, k).ok().flatten()
        }
        FastAtom::Field { base, key } => {
            let base_val = if let Some((_, v)) = locals.iter().rev().find(|(n, _)| *n == base.as_str())
            {
                *v
            } else {
                let gd = Gc::<Dict>::exact(globals)?;
                let bk = intern::intern_str(&mut vm.rt, base).ok()?;
                dict::lookup(&mut vm.rt, gd, bk).ok().flatten()?
            };
            let prop_dict = vm::js_runtime::exact_property_dict(&vm.rt, base_val)
                .or_else(|| Gc::<Dict>::exact(base_val))?;
            let k = intern::intern_str(&mut vm.rt, key).ok()?;
            dict::lookup(&mut vm.rt, prop_dict, k).ok().flatten()
        }
    }
}

fn eval_fast_expr(
    vm: &mut VmThread,
    globals: Value,
    locals: &[(&str, Value)],
    expr: &FastExpr,
) -> Option<Value> {
    match expr {
        FastExpr::Atom(a) => eval_fast_atom(vm, globals, locals, a),
        FastExpr::Cmp { lhs, rhs, equal } => {
            let lv = eval_fast_atom(vm, globals, locals, lhs)?;
            let rv = eval_fast_atom(vm, globals, locals, rhs)?;
            let eq = values_structurally_equal(lv, rv);
            Some(Value::from_bool(if *equal { eq } else { !eq }))
        }
    }
}

pub(crate) fn take_vm_error(vm: &mut VmThread) -> String {
    let exc = vm.rt.take_exception();
    vm::traceback::format_exception(vm, exc)
}
