//! Svelte-style compile-time pub/sub reactivity for `.sui` and `.tsx` UI code.
//!
//! Instead of instrumenting low-level VM opcodes, GC barriers, or JIT codegen across the
//! entire runtime, only UI code (`.sui` `<script>`, template expressions, React components)
//! carries pub/sub metadata:
//! - For Python `.sui` scripts, [`compiler::Options::ui_pubsub`] emits bytecode-level
//!   `__sui_pub__(var_name_or_none, target_obj)` notifications directly after reactive mutations
//!   (`x = z`, `x += z`, `x.y = z`, `x[k] = z`, `del x[k]`, `x.append(...)`, etc.) with exact
//!   source line numbers and zero source-text rewriting.
//! - For TypeScript `<script lang="ts">`, [`instrument_ts_script`] emits matching same-line
//!   `__sui_pub__("x", x)` notifications while preserving line numbers.
//! - Template expressions and `MemoNode`s statically extract their read roots (expanded
//!   transitively through the component script's call graph via [`analyze_python_script_deps`])
//!   and subscribe in [`UiPubSub`].
//! - External Rust host objects can publish directly via [`UiPubSub::publish_object`].

use std::collections::{BTreeMap, HashMap, HashSet};

use abi::Value;
use compiler::ui_pubsub::{PUB_OBJ_BIT, pub_var_mask};
use frontend::ast::{Ast, Expr, ExprId, Mod, Mode, Stmt, StmtId};
use objects::Gc;
use objects::string::Str;

pub use compiler::ui_pubsub::{PUB_HELPER_NAME, PUB_MASK_NAME};

/// Identifies a reactive subscriber (`PatchSlot`, `ControlBlock`, `MemoNode`, or React component).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct SubscriberId(pub u32);

/// Scalar key for automatic O(1) selector subscriptions (`row["id"] == selected`).
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum EqKey {
    /// Immediate integer value.
    Int(i64),
    /// String value.
    Str(String),
}

impl EqKey {
    /// Extracts a scalar selector key from a VM [`Value`], if it is an immediate int or `Str`.
    #[must_use]
    pub fn from_value(val: Value) -> Option<Self> {
        if val.is_int() {
            Some(Self::Int(val.as_int()))
        } else if let Some(s) = Gc::<Str>::exact(val) {
            Some(Self::Str(s.to_string()))
        } else {
            None
        }
    }
}

/// Coarse-grained pub/sub topic.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Topic {
    /// Component-scoped root variable `(instance_id, name)`.
    Var(u32, String),
    /// Automatic O(1) selector index `(instance_id, var_name, expected_key)`: notified only
    /// when `var_name` transitions into or out of `expected_key` (like SolidJS `createSelector`).
    VarEq(u32, String, EqKey),
    /// Shared heap object address (notifies all readers of `x` across components and hosts).
    Obj(usize),
}

/// Diagnostic counters exposed by [`crate::SuiRuntime::inspect`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PubSubStats {
    /// Number of distinct active pub/sub topics.
    pub topics: usize,
    /// Total `(topic, subscriber)` edges currently registered.
    pub total_subscriptions: usize,
    /// Subscribers currently queued as dirty.
    pub pending_dirty: usize,
    /// Cumulative publishes that dirtied at least one subscriber.
    pub publish_count: u64,
    /// Cumulative subscriptions registered.
    pub subscribe_count: u64,
}

#[derive(Debug, Default)]
struct DirtyBitSet {
    words: Vec<u64>,
}

impl DirtyBitSet {
    #[inline]
    fn insert(&mut self, id: u32) -> bool {
        let idx = (id as usize) >> 6;
        let mask = 1u64 << (id & 63);
        if idx >= self.words.len() {
            self.words.resize(idx + 1, 0);
        }
        let prev = self.words[idx];
        if prev & mask != 0 {
            return false;
        }
        self.words[idx] = prev | mask;
        true
    }

    #[inline]
    fn remove(&mut self, id: u32) {
        let idx = (id as usize) >> 6;
        if let Some(word) = self.words.get_mut(idx) {
            *word &= !(1u64 << (id & 63));
        }
    }

    fn clear_many(&mut self, ids: &[SubscriberId]) {
        for &sub in ids {
            self.remove(sub.0);
        }
    }
}

/// Self-contained Svelte-style pub/sub bus owned by [`crate::SuiRuntime`].
#[derive(Debug, Default)]
pub struct UiPubSub {
    by_topic: HashMap<Topic, Vec<SubscriberId>>,
    by_sub: HashMap<SubscriberId, Vec<Topic>>,
    /// Per-instance active variable bitmask (low bits `0..45`), maintained in O(1) via
    /// `instance_bucket_counts` for [`Self::active_mask_for`].
    instance_masks: HashMap<u32, i64>,
    instance_bucket_counts: HashMap<(u32, u8), u32>,
    /// Total active `(Topic::Obj(_), subscriber)` subscription edges.
    obj_sub_count: usize,
    /// Last observed scalar key for `(instance_id, var_name)` to drive O(1) `Topic::VarEq` transitions.
    last_var_eq: HashMap<(u32, String), EqKey>,
    dirty_queue: Vec<SubscriberId>,
    dirty_set: DirtyBitSet,
    publish_count: u64,
    subscribe_count: u64,
    epoch: u64,
}

impl UiPubSub {
    /// Creates an empty pub/sub bus.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds the last known scalar key for `(instance_id, name)` if not yet tracked.
    pub fn seed_var_eq(&mut self, instance_id: u32, name: &str, key: EqKey) {
        self.last_var_eq
            .entry((instance_id, name.to_owned()))
            .or_insert(key);
    }

    fn note_topic_added(&mut self, topic: &Topic) {
        match topic {
            Topic::Var(instance_id, name) | Topic::VarEq(instance_id, name, _) => {
                let bit = pub_var_mask(name);
                let bucket = bit.trailing_zeros() as u8;
                let count = self
                    .instance_bucket_counts
                    .entry((*instance_id, bucket))
                    .or_insert(0);
                if *count == 0 {
                    *self.instance_masks.entry(*instance_id).or_insert(0) |= bit;
                }
                *count += 1;
            }
            Topic::Obj(_) => {
                self.obj_sub_count += 1;
            }
        }
    }

    fn note_topic_removed(&mut self, topic: &Topic) {
        match topic {
            Topic::Var(instance_id, name) | Topic::VarEq(instance_id, name, _) => {
                let bit = pub_var_mask(name);
                let bucket = bit.trailing_zeros() as u8;
                let zeroed = if let Some(count) =
                    self.instance_bucket_counts.get_mut(&(*instance_id, bucket))
                {
                    *count = count.saturating_sub(1);
                    *count == 0
                } else {
                    false
                };
                if zeroed {
                    self.instance_bucket_counts.remove(&(*instance_id, bucket));
                    if let Some(mask) = self.instance_masks.get_mut(instance_id) {
                        *mask &= !bit;
                        if *mask == 0 {
                            self.instance_masks.remove(instance_id);
                        }
                    }
                }
            }
            Topic::Obj(_) => {
                self.obj_sub_count = self.obj_sub_count.saturating_sub(1);
            }
        }
    }

    /// Returns the active [`PUB_MASK_NAME`] (`__sui_mask__`) bitmask for `instance_id`.
    ///
    /// Combines the component's subscribed variable hash bits with [`PUB_OBJ_BIT`] whenever
    /// any `Topic::Obj` subscriber is active. Always fits in an unboxed immediate `abi::Value`
    /// integer (`0..=abi::Value::INT_MAX`).
    #[must_use]
    pub fn active_mask_for(&self, instance_id: u32) -> i64 {
        let var_mask = self.instance_masks.get(&instance_id).copied().unwrap_or(0);
        if self.obj_sub_count > 0 {
            var_mask | PUB_OBJ_BIT
        } else {
            var_mask
        }
    }

    /// Subscribes `sub` to an additional `topic` without replacing its existing subscriptions.
    pub fn subscribe(&mut self, sub: SubscriberId, topic: Topic) {
        let sub_topics = self.by_sub.entry(sub).or_default();
        if sub_topics.contains(&topic) {
            return;
        }
        sub_topics.push(topic.clone());
        self.subscribe_count += 1;
        let list = self.by_topic.entry(topic.clone()).or_default();
        if !list.contains(&sub) {
            list.push(sub);
            self.note_topic_added(&topic);
        }
    }

    /// Replaces the subscribed topic list for `sub`.
    pub fn set_topics(&mut self, sub: SubscriberId, topics: Vec<Topic>) {
        let mut unique = Vec::with_capacity(topics.len());
        for t in topics {
            if !unique.contains(&t) {
                unique.push(t);
            }
        }
        if let Some(existing) = self.by_sub.get(&sub)
            && *existing == unique
        {
            return;
        }
        self.unsubscribe_topics_only(sub);
        if unique.is_empty() {
            return;
        }
        for topic in &unique {
            self.subscribe_count += 1;
            let list = self.by_topic.entry(topic.clone()).or_default();
            list.push(sub);
            self.note_topic_added(topic);
        }
        self.by_sub.insert(sub, unique);
    }

    /// Unsubscribes `sub` from all topics and removes it from the dirty queue.
    pub fn unsubscribe(&mut self, sub: SubscriberId) {
        self.unsubscribe_topics_only(sub);
        self.dirty_set.remove(sub.0);
        if let Some(pos) = self.dirty_queue.iter().position(|&id| id == sub) {
            self.dirty_queue.swap_remove(pos);
        }
    }

    fn unsubscribe_topics_only(&mut self, sub: SubscriberId) {
        let Some(old) = self.by_sub.remove(&sub) else {
            return;
        };
        for topic in old {
            let mut removed = false;
            let empty = if let Some(list) = self.by_topic.get_mut(&topic) {
                if let Some(pos) = list.iter().position(|&id| id == sub) {
                    list.swap_remove(pos);
                    removed = true;
                }
                list.is_empty()
            } else {
                false
            };
            if removed {
                self.note_topic_removed(&topic);
            }
            if empty {
                self.by_topic.remove(&topic);
            }
        }
    }

    /// Publishes an update to a single [`Topic`], marking all its subscribers dirty.
    pub fn publish(&mut self, topic: &Topic) -> bool {
        let Some(subs) = self.by_topic.get(topic) else {
            return false;
        };
        let mut hit = false;
        for &sub in subs {
            hit = true;
            if self.dirty_set.insert(sub.0) {
                self.dirty_queue.push(sub);
            }
        }
        if hit {
            self.publish_count += 1;
            self.epoch = self.epoch.wrapping_add(1);
        }
        hit
    }

    /// Publishes an update to variable `(instance_id, name)`, to any O(1) `Topic::VarEq`
    /// selector subscribers whose key matches the old or new value, and (when `val` is a heap
    /// object) to `Topic::Obj(addr)`.
    pub fn publish_var(&mut self, instance_id: u32, name: &str, val: Option<Value>) -> bool {
        let mut hit = self.publish(&Topic::Var(instance_id, name.to_owned()));
        let new_eq = val.and_then(EqKey::from_value);
        let var_key = (instance_id, name.to_owned());
        match new_eq {
            Some(next_key) => {
                let prev_key = self.last_var_eq.insert(var_key, next_key.clone());
                if let Some(old_key) = prev_key
                    && old_key != next_key
                {
                    hit |= self.publish(&Topic::VarEq(instance_id, name.to_owned(), old_key));
                }
                hit |= self.publish(&Topic::VarEq(instance_id, name.to_owned(), next_key));
            }
            None => {
                if let Some(old_key) = self.last_var_eq.remove(&var_key) {
                    hit |= self.publish(&Topic::VarEq(instance_id, name.to_owned(), old_key));
                }
            }
        }
        if let Some(v) = val
            && v.is_heap()
        {
            hit |= self.publish(&Topic::Obj(v.addr()));
        }
        hit
    }

    /// Publishes an update to a shared heap object (e.g. from a Rust host `OpaqueType` or a
    /// local/parameter object mutation `__sui_pub__(None, obj)`).
    pub fn publish_object(&mut self, obj_addr: usize) -> bool {
        self.publish(&Topic::Obj(obj_addr))
    }

    /// Directly marks `sub` dirty (e.g. from React `useState` / `useReducer` setters).
    pub fn mark_dirty(&mut self, sub: SubscriberId) {
        if self.dirty_set.insert(sub.0) {
            self.dirty_queue.push(sub);
            self.epoch = self.epoch.wrapping_add(1);
        }
    }

    /// Drains all currently dirty subscribers in FIFO order.
    pub fn drain_dirty(&mut self) -> Vec<SubscriberId> {
        let out = core::mem::take(&mut self.dirty_queue);
        self.dirty_set.clear_many(&out);
        out
    }

    /// Clears `sub` from the pending dirty set/queue (preventing a subscriber or memo from
    /// self-retriggering on mutations performed during its own evaluation).
    pub fn clear_dirty(&mut self, sub: SubscriberId) {
        self.dirty_set.remove(sub.0);
        self.dirty_queue.retain(|&s| s != sub);
    }

    /// Whether any subscriber is currently dirty.
    #[must_use]
    pub fn has_dirty(&self) -> bool {
        !self.dirty_queue.is_empty()
    }

    /// Monotonic publish epoch counter.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Diagnostic statistics for `x2.ui.inspect()`.
    #[must_use]
    pub fn stats(&self) -> PubSubStats {
        let total_subscriptions = self.by_topic.values().map(Vec::len).sum();
        PubSubStats {
            topics: self.by_topic.len(),
            total_subscriptions,
            pending_dirty: self.dirty_queue.len(),
            publish_count: self.publish_count,
            subscribe_count: self.subscribe_count,
        }
    }
}

// ── Static Python & TS Dependency Analysis + TS `__sui_pub__` Instrumentation ─────────

/// Mutating JS/TS container method names whose invocation `x.<method>(...)` publishes to readers
/// of `x`.
const TS_MUTATING_METHODS: &[&str] = &[
    "push",
    "pop",
    "shift",
    "unshift",
    "splice",
    "sort",
    "reverse",
    "fill",
    "copyWithin",
    "set",
    "add",
    "delete",
    "clear",
];

/// Common pure Python/JS builtin callees that should not be treated as reactive state variables
/// when called inside a template expression (e.g. `len(visible())`).
fn is_builtin_callee(name: &str) -> bool {
    matches!(
        name,
        "abs"
            | "all"
            | "any"
            | "ascii"
            | "bin"
            | "bool"
            | "bytearray"
            | "bytes"
            | "callable"
            | "chr"
            | "complex"
            | "dict"
            | "divmod"
            | "enumerate"
            | "filter"
            | "float"
            | "format"
            | "frozenset"
            | "getattr"
            | "hasattr"
            | "hash"
            | "hex"
            | "id"
            | "int"
            | "isinstance"
            | "issubclass"
            | "iter"
            | "len"
            | "list"
            | "map"
            | "max"
            | "min"
            | "next"
            | "object"
            | "oct"
            | "ord"
            | "pow"
            | "print"
            | "range"
            | "repr"
            | "reversed"
            | "round"
            | "set"
            | "slice"
            | "sorted"
            | "str"
            | "sum"
            | "tuple"
            | "type"
            | "zip"
            // Common JS builtins
            | "Array"
            | "Boolean"
            | "Date"
            | "JSON"
            | "Math"
            | "Number"
            | "Object"
            | "String"
            | "isFinite"
            | "isNaN"
            | "parseFloat"
            | "parseInt"
    )
}

/// Static metadata computed once at `.sui` compile/mount time from `<script>`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptDepInfo {
    /// For every top-level function defined in `<script>`, the transitive set of non-local
    /// variable names it reads (Svelte-style static call-graph closure).
    pub fn_reads: BTreeMap<String, Vec<String>>,
    /// All top-level state variable names defined in `<script>`.
    pub state_vars: Vec<String>,
}

/// Statically analyzes a Python `<script>` AST to extract:
/// - All top-level state variable names (`state_vars`), and
/// - The transitive call-graph closure of variable reads (`fn_reads`) for every top-level
///   `def` / `async def` so template expressions like `{visible()}` subscribe to every variable
///   `visible` transitively reads — without any source rewriting!
///
/// Reactive mutations in Python UI code are instrumented directly at bytecode compile time via
/// `compiler::Options { ui_pubsub: true, ..Default::default() }`.
#[must_use]
pub fn analyze_python_script_deps(source: &str) -> ScriptDepInfo {
    let Ok(ast) = frontend::parse::parse(source, Mode::Module) else {
        return ScriptDepInfo::default();
    };
    let Mod::Module { body } = ast.root() else {
        return ScriptDepInfo::default();
    };

    let mut state_vars = HashSet::new();
    let mut fn_direct_reads: HashMap<String, HashSet<String>> = HashMap::new();
    let mut fn_calls: HashMap<String, HashSet<String>> = HashMap::new();

    for &stmt_id in &ast[body] {
        match ast[stmt_id] {
            Stmt::Assign { targets, .. } => {
                for &target in &ast[targets] {
                    collect_top_level_target_names(&ast, target, &mut state_vars);
                }
            }
            Stmt::AnnAssign { target, .. } | Stmt::AugAssign { target, .. } => {
                collect_top_level_target_names(&ast, target, &mut state_vars);
            }
            Stmt::FunctionDef {
                name,
                args,
                body: fn_body,
                ..
            }
            | Stmt::AsyncFunctionDef {
                name,
                args,
                body: fn_body,
                ..
            } => {
                let mut locals = HashSet::new();
                let params = &ast[args];
                for arg in ast[params.posonlyargs]
                    .iter()
                    .chain(&ast[params.args])
                    .chain(&ast[params.kwonlyargs])
                {
                    locals.insert(ast[arg.arg].to_owned());
                }
                if let Some(a) = params.vararg {
                    locals.insert(ast[a.arg].to_owned());
                }
                if let Some(a) = params.kwarg {
                    locals.insert(ast[a.arg].to_owned());
                }
                let mut reads = HashSet::new();
                let mut calls = HashSet::new();
                let mut globals_declared = HashSet::new();
                collect_stmt_reads_and_calls(
                    &ast,
                    &ast[fn_body],
                    &mut locals,
                    &mut globals_declared,
                    &mut reads,
                    &mut calls,
                );
                let fn_name = ast[name].to_owned();
                fn_direct_reads.insert(fn_name.clone(), reads);
                fn_calls.insert(fn_name, calls);
            }
            _ => {}
        }
    }

    // Compute transitive closure of `fn_reads` across helper calls inside the component.
    let fn_reads = close_fn_reads(&fn_direct_reads, &fn_calls);
    let mut sv: Vec<String> = state_vars.into_iter().collect();
    sv.sort();
    ScriptDepInfo {
        fn_reads,
        state_vars: sv,
    }
}

/// Alias of [`analyze_python_script_deps`] for callers pairing static read-set analysis with
/// bytecode-level `compiler::Options { ui_pubsub: true, ..Default::default() }`.
#[must_use]
pub fn analyze_python_script(source: &str) -> ScriptDepInfo {
    analyze_python_script_deps(source)
}

/// Thin compatibility helper returning the untouched Python source alongside its static
/// [`ScriptDepInfo`]. Reactive publish calls are emitted at bytecode compile time via
/// `compiler::Options { ui_pubsub: true, ..Default::default() }`.
#[must_use]
pub fn instrument_python_script(source: &str) -> (String, ScriptDepInfo) {
    (source.to_owned(), analyze_python_script_deps(source))
}

fn close_fn_reads(
    direct: &HashMap<String, HashSet<String>>,
    calls: &HashMap<String, HashSet<String>>,
) -> BTreeMap<String, Vec<String>> {
    let mut fn_reads = BTreeMap::new();
    for fname in direct.keys() {
        let mut visited = HashSet::new();
        let mut acc = HashSet::new();
        expand_fn_reads(fname, direct, calls, &mut visited, &mut acc);
        let mut sorted: Vec<String> = acc.into_iter().collect();
        sorted.sort();
        fn_reads.insert(fname.clone(), sorted);
    }
    fn_reads
}

fn collect_top_level_target_names(ast: &Ast, target: ExprId, out: &mut HashSet<String>) {
    match ast[target] {
        Expr::Name { id, .. } => {
            out.insert(ast[id].to_owned());
        }
        Expr::Attribute { value, .. } | Expr::Subscript { value, .. } => {
            if let Some(root) = expr_root_name(ast, value) {
                out.insert(root);
            }
        }
        Expr::Tuple { elts, .. } | Expr::List { elts, .. } => {
            for &elt in &ast[elts] {
                collect_top_level_target_names(ast, elt, out);
            }
        }
        Expr::Starred { value, .. } => collect_top_level_target_names(ast, value, out),
        _ => {}
    }
}

fn expr_root_name(ast: &Ast, mut expr: ExprId) -> Option<String> {
    loop {
        match ast[expr] {
            Expr::Name { id, .. } => return Some(ast[id].to_owned()),
            Expr::Attribute { value, .. } | Expr::Subscript { value, .. } => expr = value,
            _ => return None,
        }
    }
}

fn collect_stmt_reads_and_calls(
    ast: &Ast,
    stmts: &[StmtId],
    locals: &mut HashSet<String>,
    globals_declared: &mut HashSet<String>,
    reads: &mut HashSet<String>,
    calls: &mut HashSet<String>,
) {
    for &stmt_id in stmts {
        match ast[stmt_id] {
            Stmt::Global { names } | Stmt::Nonlocal { names } => {
                for &n in &ast[names] {
                    globals_declared.insert(ast[n].to_owned());
                }
            }
            Stmt::Assign { targets, value } => {
                collect_expr_reads_and_calls(ast, value, locals, globals_declared, reads, calls);
                for &t in &ast[targets] {
                    bind_assign_target(ast, t, locals, globals_declared, reads, calls);
                }
            }
            Stmt::AugAssign { target, value, .. } => {
                collect_expr_reads_and_calls(ast, target, locals, globals_declared, reads, calls);
                collect_expr_reads_and_calls(ast, value, locals, globals_declared, reads, calls);
            }
            Stmt::AnnAssign { target, value, .. } => {
                if let Some(v) = value {
                    collect_expr_reads_and_calls(ast, v, locals, globals_declared, reads, calls);
                }
                bind_assign_target(ast, target, locals, globals_declared, reads, calls);
            }
            Stmt::Return { value: Some(v) } | Stmt::Expr { value: v } => {
                collect_expr_reads_and_calls(ast, v, locals, globals_declared, reads, calls);
            }
            Stmt::Delete { targets } => {
                for &t in &ast[targets] {
                    collect_expr_reads_and_calls(ast, t, locals, globals_declared, reads, calls);
                }
            }
            Stmt::Assert { test, msg } => {
                collect_expr_reads_and_calls(ast, test, locals, globals_declared, reads, calls);
                if let Some(m) = msg {
                    collect_expr_reads_and_calls(ast, m, locals, globals_declared, reads, calls);
                }
            }
            Stmt::Raise { exc, cause } => {
                if let Some(e) = exc {
                    collect_expr_reads_and_calls(ast, e, locals, globals_declared, reads, calls);
                }
                if let Some(c) = cause {
                    collect_expr_reads_and_calls(ast, c, locals, globals_declared, reads, calls);
                }
            }
            Stmt::If { test, body, orelse } | Stmt::While { test, body, orelse } => {
                collect_expr_reads_and_calls(ast, test, locals, globals_declared, reads, calls);
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[body],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[orelse],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
            }
            Stmt::For {
                target,
                iter,
                body,
                orelse,
            }
            | Stmt::AsyncFor {
                target,
                iter,
                body,
                orelse,
            } => {
                collect_expr_reads_and_calls(ast, iter, locals, globals_declared, reads, calls);
                bind_assign_target(ast, target, locals, globals_declared, reads, calls);
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[body],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[orelse],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
            }
            Stmt::With { items, body } | Stmt::AsyncWith { items, body } => {
                for item in &ast[items] {
                    collect_expr_reads_and_calls(
                        ast,
                        item.context_expr,
                        locals,
                        globals_declared,
                        reads,
                        calls,
                    );
                    if let Some(target) = item.optional_vars {
                        bind_assign_target(ast, target, locals, globals_declared, reads, calls);
                    }
                }
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[body],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
            }
            Stmt::Try {
                body,
                handlers,
                orelse,
                finalbody,
            }
            | Stmt::TryStar {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[body],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
                for h in &ast[handlers] {
                    if let Some(ty) = h.type_ {
                        collect_expr_reads_and_calls(
                            ast,
                            ty,
                            locals,
                            globals_declared,
                            reads,
                            calls,
                        );
                    }
                    if let Some(name) = h.name {
                        locals.insert(ast[name].to_owned());
                    }
                    collect_stmt_reads_and_calls(
                        ast,
                        &ast[h.body],
                        locals,
                        globals_declared,
                        reads,
                        calls,
                    );
                }
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[orelse],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[finalbody],
                    locals,
                    globals_declared,
                    reads,
                    calls,
                );
            }
            Stmt::Match { subject, cases } => {
                collect_expr_reads_and_calls(ast, subject, locals, globals_declared, reads, calls);
                for case in &ast[cases] {
                    if let Some(guard) = case.guard {
                        collect_expr_reads_and_calls(
                            ast,
                            guard,
                            locals,
                            globals_declared,
                            reads,
                            calls,
                        );
                    }
                    collect_stmt_reads_and_calls(
                        ast,
                        &ast[case.body],
                        locals,
                        globals_declared,
                        reads,
                        calls,
                    );
                }
            }
            Stmt::FunctionDef {
                name,
                args,
                body,
                decorator_list,
                ..
            }
            | Stmt::AsyncFunctionDef {
                name,
                args,
                body,
                decorator_list,
                ..
            } => {
                for &dec in &ast[decorator_list] {
                    collect_expr_reads_and_calls(ast, dec, locals, globals_declared, reads, calls);
                }
                locals.insert(ast[name].to_owned());
                let mut inner_locals = locals.clone();
                let params = &ast[args];
                for arg in ast[params.posonlyargs]
                    .iter()
                    .chain(&ast[params.args])
                    .chain(&ast[params.kwonlyargs])
                {
                    inner_locals.insert(ast[arg.arg].to_owned());
                }
                if let Some(a) = params.vararg {
                    inner_locals.insert(ast[a.arg].to_owned());
                }
                if let Some(a) = params.kwarg {
                    inner_locals.insert(ast[a.arg].to_owned());
                }
                let mut inner_globals = HashSet::new();
                collect_stmt_reads_and_calls(
                    ast,
                    &ast[body],
                    &mut inner_locals,
                    &mut inner_globals,
                    reads,
                    calls,
                );
            }
            Stmt::ClassDef { name, .. } => {
                locals.insert(ast[name].to_owned());
            }
            _ => {}
        }
    }
}

fn bind_assign_target(
    ast: &Ast,
    target: ExprId,
    locals: &mut HashSet<String>,
    globals_declared: &HashSet<String>,
    reads: &mut HashSet<String>,
    calls: &mut HashSet<String>,
) {
    match ast[target] {
        Expr::Name { id, .. } => {
            let name = &ast[id];
            if !globals_declared.contains(name) {
                locals.insert(name.to_owned());
            }
        }
        Expr::Tuple { elts, .. } | Expr::List { elts, .. } => {
            for &elt in &ast[elts] {
                bind_assign_target(ast, elt, locals, globals_declared, reads, calls);
            }
        }
        Expr::Starred { value, .. } => {
            bind_assign_target(ast, value, locals, globals_declared, reads, calls);
        }
        _ => collect_expr_reads_and_calls(ast, target, locals, globals_declared, reads, calls),
    }
}

fn bind_local_names(ast: &Ast, target: ExprId, locals: &mut HashSet<String>) {
    match ast[target] {
        Expr::Name { id, .. } => {
            locals.insert(ast[id].to_owned());
        }
        Expr::Tuple { elts, .. } | Expr::List { elts, .. } => {
            for &elt in &ast[elts] {
                bind_local_names(ast, elt, locals);
            }
        }
        Expr::Starred { value, .. } => bind_local_names(ast, value, locals),
        _ => {}
    }
}

fn collect_expr_reads_and_calls(
    ast: &Ast,
    expr_id: ExprId,
    locals: &HashSet<String>,
    globals_declared: &HashSet<String>,
    reads: &mut HashSet<String>,
    calls: &mut HashSet<String>,
) {
    match ast[expr_id] {
        Expr::Name { id, .. } => {
            let s = &ast[id];
            if globals_declared.contains(s) || !locals.contains(s) {
                reads.insert(s.to_owned());
            }
        }
        Expr::Attribute { value, .. } => {
            collect_expr_reads_and_calls(ast, value, locals, globals_declared, reads, calls);
        }
        Expr::Subscript { value, slice, .. } => {
            collect_expr_reads_and_calls(ast, value, locals, globals_declared, reads, calls);
            collect_expr_reads_and_calls(ast, slice, locals, globals_declared, reads, calls);
        }
        Expr::Call {
            func,
            args,
            keywords,
        } => {
            if let Expr::Name { id, .. } = ast[func] {
                let name = &ast[id];
                if globals_declared.contains(name) || !locals.contains(name) {
                    calls.insert(name.to_owned());
                }
            } else {
                collect_expr_reads_and_calls(ast, func, locals, globals_declared, reads, calls);
            }
            for &a in &ast[args] {
                collect_expr_reads_and_calls(ast, a, locals, globals_declared, reads, calls);
            }
            for kw in &ast[keywords] {
                collect_expr_reads_and_calls(ast, kw.value, locals, globals_declared, reads, calls);
            }
        }
        Expr::BinOp { left, right, .. } => {
            collect_expr_reads_and_calls(ast, left, locals, globals_declared, reads, calls);
            collect_expr_reads_and_calls(ast, right, locals, globals_declared, reads, calls);
        }
        Expr::UnaryOp { operand, .. }
        | Expr::Starred { value: operand, .. }
        | Expr::Await { value: operand }
        | Expr::YieldFrom { value: operand } => {
            collect_expr_reads_and_calls(ast, operand, locals, globals_declared, reads, calls);
        }
        Expr::Yield { value: Some(v) } => {
            collect_expr_reads_and_calls(ast, v, locals, globals_declared, reads, calls);
        }
        Expr::NamedExpr { value, .. } => {
            collect_expr_reads_and_calls(ast, value, locals, globals_declared, reads, calls);
        }
        Expr::Lambda { args, body } => {
            let mut inner_locals = locals.clone();
            let params = &ast[args];
            for &d in &ast[params.defaults] {
                collect_expr_reads_and_calls(ast, d, locals, globals_declared, reads, calls);
            }
            for d in ast[params.kw_defaults].iter().flatten() {
                collect_expr_reads_and_calls(ast, *d, locals, globals_declared, reads, calls);
            }
            for arg in ast[params.posonlyargs]
                .iter()
                .chain(&ast[params.args])
                .chain(&ast[params.kwonlyargs])
            {
                inner_locals.insert(ast[arg.arg].to_owned());
            }
            if let Some(a) = params.vararg {
                inner_locals.insert(ast[a.arg].to_owned());
            }
            if let Some(a) = params.kwarg {
                inner_locals.insert(ast[a.arg].to_owned());
            }
            collect_expr_reads_and_calls(ast, body, &inner_locals, globals_declared, reads, calls);
        }
        Expr::BoolOp { values, .. }
        | Expr::Tuple { elts: values, .. }
        | Expr::List { elts: values, .. }
        | Expr::Set { elts: values }
        | Expr::JoinedStr { values }
        | Expr::TemplateStr { values } => {
            for &v in &ast[values] {
                collect_expr_reads_and_calls(ast, v, locals, globals_declared, reads, calls);
            }
        }
        Expr::Dict { keys, values } => {
            for k in ast[keys].iter().flatten() {
                collect_expr_reads_and_calls(ast, *k, locals, globals_declared, reads, calls);
            }
            for &v in &ast[values] {
                collect_expr_reads_and_calls(ast, v, locals, globals_declared, reads, calls);
            }
        }
        Expr::Compare {
            left, comparators, ..
        } => {
            collect_expr_reads_and_calls(ast, left, locals, globals_declared, reads, calls);
            for &c in &ast[comparators] {
                collect_expr_reads_and_calls(ast, c, locals, globals_declared, reads, calls);
            }
        }
        Expr::IfExp { test, body, orelse } => {
            collect_expr_reads_and_calls(ast, test, locals, globals_declared, reads, calls);
            collect_expr_reads_and_calls(ast, body, locals, globals_declared, reads, calls);
            collect_expr_reads_and_calls(ast, orelse, locals, globals_declared, reads, calls);
        }
        Expr::ListComp { elt, generators }
        | Expr::SetComp { elt, generators }
        | Expr::GeneratorExp { elt, generators } => {
            let mut inner_locals = locals.clone();
            for g in &ast[generators] {
                collect_expr_reads_and_calls(
                    ast,
                    g.iter,
                    &inner_locals,
                    globals_declared,
                    reads,
                    calls,
                );
                bind_local_names(ast, g.target, &mut inner_locals);
                for &cond in &ast[g.ifs] {
                    collect_expr_reads_and_calls(
                        ast,
                        cond,
                        &inner_locals,
                        globals_declared,
                        reads,
                        calls,
                    );
                }
            }
            collect_expr_reads_and_calls(ast, elt, &inner_locals, globals_declared, reads, calls);
        }
        Expr::DictComp {
            key,
            value,
            generators,
        } => {
            let mut inner_locals = locals.clone();
            for g in &ast[generators] {
                collect_expr_reads_and_calls(
                    ast,
                    g.iter,
                    &inner_locals,
                    globals_declared,
                    reads,
                    calls,
                );
                bind_local_names(ast, g.target, &mut inner_locals);
                for &cond in &ast[g.ifs] {
                    collect_expr_reads_and_calls(
                        ast,
                        cond,
                        &inner_locals,
                        globals_declared,
                        reads,
                        calls,
                    );
                }
            }
            collect_expr_reads_and_calls(ast, key, &inner_locals, globals_declared, reads, calls);
            if let Some(val) = value {
                collect_expr_reads_and_calls(
                    ast,
                    val,
                    &inner_locals,
                    globals_declared,
                    reads,
                    calls,
                );
            }
        }
        Expr::FormattedValue {
            value, format_spec, ..
        }
        | Expr::Interpolation {
            value, format_spec, ..
        } => {
            collect_expr_reads_and_calls(ast, value, locals, globals_declared, reads, calls);
            if let Some(spec) = format_spec {
                collect_expr_reads_and_calls(ast, spec, locals, globals_declared, reads, calls);
            }
        }
        Expr::Slice { lower, upper, step } => {
            for part in [lower, upper, step].into_iter().flatten() {
                collect_expr_reads_and_calls(ast, part, locals, globals_declared, reads, calls);
            }
        }
        Expr::Constant { .. } | Expr::Yield { value: None } => {}
    }
}

fn expand_fn_reads(
    fname: &str,
    direct: &HashMap<String, HashSet<String>>,
    calls: &HashMap<String, HashSet<String>>,
    visited: &mut HashSet<String>,
    acc: &mut HashSet<String>,
) {
    if !visited.insert(fname.to_owned()) {
        return;
    }
    if let Some(r) = direct.get(fname) {
        acc.extend(r.iter().cloned());
    }
    if let Some(cs) = calls.get(fname) {
        for callee in cs {
            expand_fn_reads(callee, direct, calls, visited, acc);
        }
    }
}

/// Extracts all root identifiers read by a template expression (Python or TS), expanding any
/// calls to script-defined functions through `deps.fn_reads`.
#[must_use]
pub fn extract_expr_dep_vars(expr_src: &str, deps: &ScriptDepInfo) -> Vec<String> {
    let mut reads = HashSet::new();
    let mut calls = HashSet::new();
    if let Ok(ast) = frontend::parse::parse(expr_src, Mode::Expression)
        && let Mod::Expression { body } = ast.root()
    {
        let empty = HashSet::new();
        collect_expr_reads_and_calls(&ast, body, &empty, &empty, &mut reads, &mut calls);
    } else {
        // Fallback lexical identifier extraction for JS/TS expressions (e.g. `a ? b : c`, `items.length`).
        scan_js_expr_identifiers(expr_src, &mut reads, &mut calls);
    }
    for callee in calls {
        if let Some(fn_vars) = deps.fn_reads.get(&callee) {
            reads.extend(fn_vars.iter().cloned());
        } else if !is_builtin_callee(&callee) {
            reads.insert(callee);
        }
    }
    let mut out: Vec<String> = reads.into_iter().collect();
    out.sort();
    out
}

/// Instruments a TypeScript/JS `<script lang="ts">` with Svelte-style `__sui_pub__("x", x)`
/// calls on assignments and container mutations, preserves exact line numbers, and extracts
/// transitive static [`ScriptDepInfo`].
#[must_use]
pub fn instrument_ts_script(source: &str) -> (String, ScriptDepInfo) {
    let mut state_vars = HashSet::new();
    let mut fn_direct_reads: HashMap<String, HashSet<String>> = HashMap::new();
    let mut fn_calls: HashMap<String, HashSet<String>> = HashMap::new();
    let mut out = String::with_capacity(source.len() + 128);

    // First pass: collect top-level `export let/const/var` and `let/const/var` declarations.
    let mut brace_depth = 0i32;
    for line in source.lines() {
        let t = line.trim();
        if brace_depth == 0 {
            let rest = t.strip_prefix("export ").unwrap_or(t);
            if let Some(decl) = rest
                .strip_prefix("let ")
                .or_else(|| rest.strip_prefix("const "))
                .or_else(|| rest.strip_prefix("var "))
                && let Some(ident) = leading_ident(decl)
            {
                state_vars.insert(ident.to_owned());
            }
        }
        brace_depth = (brace_depth + brace_delta(t)).max(0);
    }

    // Second pass: track function reads/calls & instrument mutating statements with same-line `__sui_pub__`.
    let mut current_fn: Option<(String, HashSet<String>, HashSet<String>, i32)> = None;
    let lines: Vec<&str> = source.split('\n').collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let leading = &line[..line.len() - trimmed.len()];

        // Convert top-level `export let/const` -> `var` so module globals dict owns live state.
        let mut rewritten = if let Some(rest) = trimmed.strip_prefix("export ") {
            if let Some(r) = rest
                .strip_prefix("let ")
                .or_else(|| rest.strip_prefix("const "))
            {
                format!("{leading}var {r}")
            } else {
                format!("{leading}{rest}")
            }
        } else if current_fn.is_none()
            && let Some(r) = trimmed
                .strip_prefix("let ")
                .or_else(|| trimmed.strip_prefix("const "))
        {
            format!("{leading}var {r}")
        } else {
            (*line).to_owned()
        };

        // Track function bodies for static `fn_reads` + transitive `fn_calls`.
        let fn_check = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let fn_check = fn_check.strip_prefix("async ").unwrap_or(fn_check);
        if current_fn.is_none()
            && let Some(rest) = fn_check.strip_prefix("function ")
            && let Some(fname) = leading_ident(rest)
        {
            let delta = brace_delta(trimmed);
            let mut reads = HashSet::new();
            let mut calls = HashSet::new();
            if let Some(open) = trimmed.find('{') {
                let body_part = &trimmed[open + 1..];
                let mut line_reads = HashSet::new();
                let mut line_calls = HashSet::new();
                scan_js_expr_identifiers(body_part, &mut line_reads, &mut line_calls);
                for r in line_reads {
                    if state_vars.contains(&r) {
                        reads.insert(r);
                    }
                }
                calls.extend(line_calls);
                // Single-line function body `function inc() { count++; }`
                if delta <= 0
                    && let Some(close) = rewritten.rfind('}')
                {
                    let inner = body_part.trim().trim_end_matches('}').trim();
                    if let Some(root) = detect_ts_mutation_root(inner, &state_vars) {
                        let before = rewritten[..close].trim_end();
                        let sep = if before.ends_with(';') { " " } else { "; " };
                        let after = &rewritten[close..];
                        rewritten = format!("{before}{sep}__sui_pub__(\"{root}\", {root}); {after}");
                    }
                    fn_direct_reads.insert(fname.to_owned(), reads);
                    fn_calls.insert(fname.to_owned(), calls);
                } else {
                    current_fn = Some((fname.to_owned(), reads, calls, delta));
                }
            } else {
                current_fn = Some((fname.to_owned(), reads, calls, delta));
            }
        } else if let Some((fname, mut reads, mut calls, mut depth)) = current_fn.take() {
            let code_only = strip_line_comment(trimmed);
            let mut line_reads = HashSet::new();
            let mut line_calls = HashSet::new();
            scan_js_expr_identifiers(code_only, &mut line_reads, &mut line_calls);
            for r in line_reads {
                if state_vars.contains(&r) {
                    reads.insert(r);
                }
            }
            calls.extend(line_calls);

            // Instrument Svelte-style mutations inside function statements.
            if let Some(root) = detect_ts_mutation_root(code_only, &state_vars) {
                rewritten = append_ts_pub(&rewritten, &root);
            }

            depth += brace_delta(code_only);
            if depth <= 0 {
                fn_direct_reads.insert(fname.clone(), reads);
                fn_calls.insert(fname, calls);
            } else {
                current_fn = Some((fname, reads, calls, depth));
            }
        }

        out.push_str(&rewritten);
        if idx + 1 < lines.len() {
            out.push('\n');
        }
    }

    let fn_reads = close_fn_reads(&fn_direct_reads, &fn_calls);
    let mut sv: Vec<String> = state_vars.into_iter().collect();
    sv.sort();
    (
        out,
        ScriptDepInfo {
            fn_reads,
            state_vars: sv,
        },
    )
}

fn append_ts_pub(line: &str, root: &str) -> String {
    let comment_at = find_line_comment(line);
    let (code, comment) = match comment_at {
        Some(pos) => (line[..pos].trim_end(), &line[pos..]),
        None => (line.trim_end(), ""),
    };
    let sep = if code.ends_with(';') { " " } else { "; " };
    if comment.is_empty() {
        format!("{code}{sep}__sui_pub__(\"{root}\", {root});")
    } else {
        format!("{code}{sep}__sui_pub__(\"{root}\", {root}); {comment}")
    }
}

fn strip_line_comment(s: &str) -> &str {
    match find_line_comment(s) {
        Some(pos) => s[..pos].trim_end(),
        None => s,
    }
}

fn find_line_comment(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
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
            b'"' | b'\'' | b'`' => {
                quote = Some(b);
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn leading_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let end = s
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
        .count();
    (end > 0).then_some(&s[..end])
}

fn brace_delta(line: &str) -> i32 {
    let bytes = line.as_bytes();
    let mut d = 0i32;
    let mut i = 0;
    let mut quote: Option<u8> = None;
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
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'{' => d += 1,
            b'}' => d -= 1,
            _ => {}
        }
        i += 1;
    }
    d
}

fn detect_ts_mutation_root(trimmed: &str, state_vars: &HashSet<String>) -> Option<String> {
    let trimmed = trimmed.trim();
    // `const card = todo.shift()!;` / `let x = items.pop();` — detect mutating method on RHS.
    if let Some(decl_rest) = trimmed
        .strip_prefix("const ")
        .or_else(|| trimmed.strip_prefix("let "))
        .or_else(|| trimmed.strip_prefix("var "))
    {
        if let Some(eq) = decl_rest.find('=') {
            let rhs = decl_rest[eq + 1..].trim_start();
            return detect_ts_mutating_call(rhs, state_vars);
        }
        return None;
    }
    // Skip control/declaration keywords.
    for kw in [
        "return ",
        "return;",
        "if ",
        "if(",
        "for ",
        "for(",
        "while ",
        "while(",
        "function ",
        "//",
        "/*",
    ] {
        if trimmed.starts_with(kw) {
            return None;
        }
    }
    // `delete x.y` / `delete x[k]`
    if let Some(rest) = trimmed.strip_prefix("delete ")
        && let Some(id) = leading_ident(rest)
        && state_vars.contains(id)
    {
        return Some(id.to_owned());
    }
    // `++x` or `--x`
    if let Some(rest) = trimmed
        .strip_prefix("++")
        .or_else(|| trimmed.strip_prefix("--"))
        && let Some(id) = leading_ident(rest)
        && state_vars.contains(id)
    {
        return Some(id.to_owned());
    }
    let id = leading_ident(trimmed)?;
    if !state_vars.contains(id) {
        return None;
    }
    let after = trimmed[id.len()..].trim_start();
    // `x++`, `x--`, `x = ...`, `x += ...`, `x.y = ...`, `x[k] = ...`, `x.push(...)`
    if after.starts_with("++") || after.starts_with("--") {
        return Some(id.to_owned());
    }
    if (after.starts_with('=') && !after.starts_with("=="))
        || [
            "+=", "-=", "*=", "/=", "%=", "**=", "|=", "&=", "^=", "<<=", ">>=", "??=", "||=",
            "&&=",
        ]
        .iter()
        .any(|op| after.starts_with(op))
    {
        return Some(id.to_owned());
    }
    if after.starts_with('.') || after.starts_with('[') {
        if has_single_equals(after) {
            return Some(id.to_owned());
        }
        return detect_ts_mutating_call(trimmed, state_vars);
    }
    None
}

fn detect_ts_mutating_call(expr: &str, state_vars: &HashSet<String>) -> Option<String> {
    let expr = expr.trim_start();
    let id = leading_ident(expr)?;
    if !state_vars.contains(id) {
        return None;
    }
    let after = expr[id.len()..].trim_start();
    if !(after.starts_with('.') || after.starts_with('[')) {
        return None;
    }
    // Detect `x.push(...)`, `state.items.splice(...)`, `todo.shift()!`, etc.
    if let Some(paren) = after.find('(') {
        let prefix = after[..paren].trim_end();
        if let Some(dot) = prefix.rfind('.') {
            let method = prefix[dot + 1..].trim();
            if TS_MUTATING_METHODS.contains(&method) {
                return Some(id.to_owned());
            }
        }
    }
    None
}

fn has_single_equals(s: &str) -> bool {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'=' {
            let prev = i.checked_sub(1).and_then(|j| bytes.get(j).copied());
            let next = bytes.get(i + 1).copied();
            if !matches!(prev, Some(b'=' | b'!' | b'<' | b'>'))
                && next != Some(b'=')
                && next != Some(b'>')
            {
                return true;
            }
        }
    }
    false
}

fn scan_js_expr_identifiers(
    src: &str,
    reads: &mut HashSet<String>,
    calls: &mut HashSet<String>,
) {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut prev_dot = false;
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
            b'"' | b'\'' | b'`' => {
                quote = Some(b);
                prev_dot = false;
                i += 1;
            }
            b'.' => {
                prev_dot = true;
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
                {
                    i += 1;
                }
                if !prev_dot {
                    let ident = &src[start..i];
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'(') {
                        calls.insert(ident.to_owned());
                    } else if !matches!(
                        ident,
                        "true"
                            | "false"
                            | "null"
                            | "undefined"
                            | "typeof"
                            | "new"
                            | "in"
                            | "of"
                            | "and"
                            | "or"
                            | "not"
                            | "if"
                            | "else"
                            | "for"
                            | "return"
                            | "const"
                            | "let"
                            | "var"
                            | "function"
                            | "None"
                            | "True"
                            | "False"
                    ) {
                        reads.insert(ident.to_owned());
                    }
                }
                prev_dot = false;
            }
            c if c.is_ascii_whitespace() => {
                i += 1;
            }
            _ => {
                prev_dot = false;
                i += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pubsub_subscribe_publish_drain_and_unsubscribe() {
        let mut bus = UiPubSub::new();
        let s1 = SubscriberId(1);
        let s2 = SubscriberId(2);
        let s3 = SubscriberId(3);

        bus.set_topics(
            s1,
            vec![
                Topic::Var(1, "count".to_owned()),
                Topic::Var(1, "count".to_owned()),
                Topic::Obj(0x1000),
            ],
        );
        bus.subscribe(s2, Topic::Obj(0x1000));
        bus.subscribe(s3, Topic::Var(1, "other".to_owned()));

        assert_eq!(bus.stats().topics, 3);
        assert_eq!(bus.stats().total_subscriptions, 4);
        assert!(!bus.has_dirty());

        // Publishing to `Topic::Obj(0x1000)` marks s1 and s2 once each, never s3.
        assert!(bus.publish_object(0x1000));
        assert!(bus.publish_var(1, "count", None)); // s1 already dirty -> deduplicated
        assert_eq!(bus.stats().pending_dirty, 2);
        assert_eq!(bus.drain_dirty(), vec![s1, s2]);
        assert!(!bus.has_dirty());

        // Unsubscribing cleans up topic table, active mask, and dirty queue.
        assert_eq!(
            bus.active_mask_for(1),
            pub_var_mask("count") | pub_var_mask("other") | PUB_OBJ_BIT
        );
        assert_eq!(bus.active_mask_for(2), PUB_OBJ_BIT);

        bus.mark_dirty(s2);
        bus.unsubscribe(s2);
        assert!(!bus.has_dirty());
        // s1 still subscribes to Topic::Obj(0x1000), so PUB_OBJ_BIT stays set.
        assert_eq!(
            bus.active_mask_for(1),
            pub_var_mask("count") | pub_var_mask("other") | PUB_OBJ_BIT
        );

        bus.unsubscribe(s1);
        // No more Topic::Obj or `count` subscribers -> both bits cleared!
        assert_eq!(bus.active_mask_for(1), pub_var_mask("other"));
        assert_eq!(bus.active_mask_for(2), 0);

        bus.unsubscribe(s3);
        assert_eq!(bus.active_mask_for(1), 0);
        assert!(!bus.publish_object(0x9999));
        assert_eq!(bus.stats().total_subscriptions, 0);
    }

    #[test]
    fn analyzes_python_script_transitive_call_graph_without_rewriting() {
        let src = "\
count = 0
cursor = 0
items = []

def filtered():
    return [x for x in items if x > 0]

def visible():
    return filtered()

def bump():
    global count
    count += 1
";
        let (unchanged, deps) = instrument_python_script(src);
        assert_eq!(unchanged, src);
        assert_eq!(deps, analyze_python_script(src));
        assert_eq!(
            deps.state_vars,
            vec!["count".to_owned(), "cursor".to_owned(), "items".to_owned()]
        );
        // `visible()` transitively depends on `items` via `filtered()`, NOT `cursor` or `count`.
        assert_eq!(deps.fn_reads.get("visible"), Some(&vec!["items".to_owned()]));
        let expr_deps = extract_expr_dep_vars("len(visible())", &deps);
        assert_eq!(expr_deps, vec!["items".to_owned()]);
    }

    #[test]
    fn python_call_graph_handles_mutual_recursion_and_local_shadowing() {
        let src = "\
flag = True
shared = 1

def ping(n):
    tmp = 42
    if n <= 0:
        return tmp + shared
    return pong(n - 1)

def pong(n):
    if flag:
        return ping(n - 1)
    return 0
";
        let deps = analyze_python_script_deps(src);
        assert_eq!(
            deps.fn_reads.get("ping"),
            Some(&vec!["flag".to_owned(), "shared".to_owned()])
        );
        assert_eq!(
            deps.fn_reads.get("pong"),
            Some(&vec!["flag".to_owned(), "shared".to_owned()])
        );
    }

    #[test]
    fn instruments_ts_script_preserving_lines_and_transitive_reads() {
        let src = "\
export let count = 0;
let state = { items: [] };

function readCount() {
    return count;
}

function label() {
    return readCount() > 0 ? 'yes' : 'no';
}

function bump() {
    count++; // increment
    state.items.push(count);
    const removed = state.items.shift()!;
    delete state.tmp;
}

function reset() { count = 0; }
";
        let (inst, deps) = instrument_ts_script(src);
        assert_eq!(src.lines().count(), inst.lines().count());
        assert!(inst.contains("var count = 0;"));
        assert!(inst.contains("count++; __sui_pub__(\"count\", count); // increment"));
        assert!(inst.contains("state.items.push(count); __sui_pub__(\"state\", state);"));
        assert!(inst.contains("const removed = state.items.shift()!; __sui_pub__(\"state\", state);"));
        assert!(inst.contains("delete state.tmp; __sui_pub__(\"state\", state);"));
        assert!(inst.contains("count = 0; __sui_pub__(\"count\", count); }"));
        assert_eq!(deps.fn_reads.get("label"), Some(&vec!["count".to_owned()]));
        assert_eq!(
            extract_expr_dep_vars("label() + ':' + state.items.length", &deps),
            vec!["count".to_owned(), "state".to_owned()]
        );
    }
}
