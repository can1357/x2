//! Automatic read-set memoization (`MemoNode`) backed by [`crate::reactive::UiPubSub`].
//!
//! When a `.sui` template expression calls a user function (e.g. `{len(visible())}` or
//! `{#each visible() as lane}`), [`MemoStore`] wraps it in a [`MemoNode`] subscribed to its
//! statically-analyzed transitive read roots (`ScriptDepInfo` + live object identities):
//! - Calling the same expression from multiple slots in the same component shares the cached
//!   `Value` within the same epoch.
//! - Re-evaluation runs **only** when one of the memo's subscribed topics publishes dirty!
//! - If the recomputed `Value` equals the previous cached `Value` (structural/value equality),
//!   downstream DOM slots are skipped completely!

use std::cell::RefCell;
use std::collections::HashMap;

use abi::Value;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::Gc;
use vm::VmThread;

use crate::reactive::{SubscriberId, Topic, UiPubSub};

/// Diagnostic counters for automatic memoization (exposed via `x2.ui.inspect()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoStats {
    /// Total number of live `MemoNode` entries.
    pub count: usize,
    /// Total times a memo body was actually executed.
    pub evaluations: u64,
    /// Total times a cached memo value was served without re-executing.
    pub hits: u64,
    /// Total times a recomputed memo produced an equal value and skipped downstream patches.
    pub unchanged_skips: u64,
}

/// One automatic memo node identified by `(instance_id, expr_key)`.
#[derive(Clone, Debug)]
pub struct MemoNode {
    /// Unique reactive subscriber ID owned by this memo in [`UiPubSub`].
    pub subscriber: SubscriberId,
    /// Slot index inside the runtime's GC-rooted `Value` slab holding the cached return value.
    pub root_slot: usize,
    /// True until first evaluation or after any subscribed topic publishes dirty.
    pub dirty: bool,
    /// Downstream subscriber IDs (`PatchSlot`s / `ControlBlock`s) that read this memo.
    pub dependents: Vec<SubscriberId>,
    /// Cumulative number of times this memo was evaluated.
    pub eval_count: u64,
    /// Cumulative cache hits.
    pub hit_count: u64,
    /// Cumulative unchanged-value skips.
    pub skip_count: u64,
}

/// Registry of [`MemoNode`]s keyed by `(instance_id, expr_source)` and reverse-indexed by
/// [`SubscriberId`].
#[derive(Debug, Default)]
pub struct MemoStore {
    by_key: HashMap<(u32, String), usize>,
    by_sub: HashMap<SubscriberId, usize>,
    nodes: Vec<Option<MemoNode>>,
    total_evals: u64,
    total_hits: u64,
    total_skips: u64,
}

impl MemoStore {
    /// Creates an empty memo store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up or allocates a memo node for `(instance_id, expr_source)`.
    pub fn get_or_create(
        &mut self,
        instance_id: u32,
        expr_source: &str,
        alloc_sub: impl FnOnce() -> SubscriberId,
        alloc_root: impl FnOnce() -> usize,
    ) -> usize {
        let key = (instance_id, expr_source.to_owned());
        if let Some(&idx) = self.by_key.get(&key) {
            return idx;
        }
        let sub = alloc_sub();
        let root_slot = alloc_root();
        let idx = self.nodes.len();
        self.nodes.push(Some(MemoNode {
            subscriber: sub,
            root_slot,
            dirty: true,
            dependents: Vec::new(),
            eval_count: 0,
            hit_count: 0,
            skip_count: 0,
        }));
        self.by_key.insert(key, idx);
        self.by_sub.insert(sub, idx);
        idx
    }

    /// Returns the memo index if `sub` belongs to a [`MemoNode`].
    #[must_use]
    pub fn lookup_subscriber(&self, sub: SubscriberId) -> Option<usize> {
        self.by_sub.get(&sub).copied()
    }

    /// Gets a shared reference to memo `idx`.
    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&MemoNode> {
        self.nodes.get(idx).and_then(Option::as_ref)
    }

    /// Gets a mutable reference to memo `idx`.
    pub fn get_mut(&mut self, idx: usize) -> Option<&mut MemoNode> {
        self.nodes.get_mut(idx).and_then(Option::as_mut)
    }

    /// Marks memo `idx` dirty (called when [`UiPubSub`] notifies its subscriber).
    pub fn mark_dirty(&mut self, idx: usize) {
        if let Some(node) = self.get_mut(idx) {
            node.dirty = true;
        }
    }

    /// Registers `dependent` as a downstream reader of memo `idx`.
    pub fn add_dependent(&mut self, idx: usize, dependent: SubscriberId) {
        if let Some(node) = self.get_mut(idx)
            && !node.dependents.contains(&dependent)
        {
            node.dependents.push(dependent);
        }
    }

    /// Evaluates memo `idx` if dirty (subscribing its topics in `bus`), returning
    /// `(value, changed)` where `changed` is `false` on cache hit or equal recompute!
    ///
    /// Takes `bus: &RefCell<UiPubSub>` rather than `&mut UiPubSub` so the borrow is NOT held
    /// while `eval_fn` executes guest Python/JS code (which may itself publish mutations).
    pub fn eval_or_cached<E>(
        &mut self,
        vm: &mut VmThread,
        bus: &RefCell<UiPubSub>,
        idx: usize,
        prev_val: Value,
        topics: Vec<Topic>,
        eval_fn: impl FnOnce(&mut VmThread) -> Result<Value, E>,
    ) -> Result<(Value, bool), E> {
        let (sub, dirty, had_prev) = {
            let node = self.get(idx).expect("live memo");
            (node.subscriber, node.dirty, node.eval_count > 0)
        };
        if !dirty {
            if let Some(node) = self.get_mut(idx) {
                node.hit_count += 1;
            }
            self.total_hits += 1;
            return Ok((prev_val, false));
        }

        let new_val = eval_fn(vm)?;
        {
            let mut b = bus.borrow_mut();
            b.set_topics(sub, topics);
            b.clear_dirty(sub);
        }

        let unchanged = had_prev && values_structurally_equal(prev_val, new_val);
        if let Some(node) = self.get_mut(idx) {
            node.dirty = false;
            node.eval_count += 1;
            if unchanged {
                node.skip_count += 1;
            }
        }
        self.total_evals += 1;
        if unchanged {
            self.total_skips += 1;
        }
        Ok((new_val, !unchanged))
    }

    /// Removes all memos owned by `instance_id`, unsubscribing them from `bus`.
    pub fn remove_instance(&mut self, bus: &mut UiPubSub, instance_id: u32) {
        let keys: Vec<_> = self
            .by_key
            .keys()
            .filter(|(id, _)| *id == instance_id)
            .cloned()
            .collect();
        for key in keys {
            if let Some(idx) = self.by_key.remove(&key)
                && let Some(node) = self.nodes[idx].take()
            {
                self.by_sub.remove(&node.subscriber);
                bus.unsubscribe(node.subscriber);
            }
        }
    }

    /// Diagnostic memo statistics.
    #[must_use]
    pub fn stats(&self) -> MemoStats {
        MemoStats {
            count: self.by_key.len(),
            evaluations: self.total_evals,
            hits: self.total_hits,
            unchanged_skips: self.total_skips,
        }
    }
}

/// Fast non-Python structural/value equality check used by [`MemoNode`] and React `Object.is`
/// / `{#memo}` barriers to skip downstream DOM patching when recomputed values did not change.
#[must_use]
pub fn values_structurally_equal(a: Value, b: Value) -> bool {
    if a == b {
        return true;
    }
    if a.is_float() && b.is_float() {
        let fa = a.as_f64();
        let fb = b.as_f64();
        return (fa.is_nan() && fb.is_nan())
            || (fa == fb && fa.is_sign_positive() == fb.is_sign_positive());
    }
    if let (Some(sa), Some(sb)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        return string::eq(sa, sb);
    }
    if let (Some(ta), Some(tb)) = (Gc::<Tuple>::exact(a), Gc::<Tuple>::exact(b)) {
        let sa = tuple::as_slice(&ta);
        let sb = tuple::as_slice(&tb);
        if sa.len() != sb.len() {
            return false;
        }
        return sa
            .iter()
            .zip(sb.iter())
            .all(|(&x, &y)| values_structurally_equal(x, y));
    }
    false
}
