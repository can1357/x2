//! Native Rust keyed reconciler (O(n log n) LIS minimal-move diff), cross-parent
//! `key-scope` node transfer, and `<#vlist>` pull-window calculations.

use std::collections::{HashMap, HashSet};

use crate::host::{HostNode, UiHost};

/// Computes the indices of a Longest Increasing Subsequence (LIS) in `seq` in O(n log n).
///
/// Entries with `usize::MAX` (newly inserted items) are ignored. Returned positions are sorted
/// in ascending order and represent items that do **not** need to move during keyed DOM diffing.
#[must_use]
pub fn longest_increasing_subsequence(seq: &[usize]) -> Vec<usize> {
    let n = seq.len();
    if n == 0 {
        return Vec::new();
    }
    // `tails[len]` holds the index in `seq` of the smallest ending value of an IS of length `len + 1`.
    let mut tails: Vec<usize> = Vec::with_capacity(n);
    let mut prev: Vec<usize> = vec![usize::MAX; n];

    for (i, &val) in seq.iter().enumerate() {
        if val == usize::MAX {
            continue;
        }
        let pos = tails.partition_point(|&idx| seq[idx] < val);
        if pos > 0 {
            prev[i] = tails[pos - 1];
        }
        if pos == tails.len() {
            tails.push(i);
        } else {
            tails[pos] = i;
        }
    }

    let mut lis = Vec::with_capacity(tails.len());
    if let Some(&mut last) = tails.last_mut() {
        let mut cur = last;
        while cur != usize::MAX {
            lis.push(cur);
            cur = prev[cur];
        }
        lis.reverse();
    }
    lis
}

/// An active keyed item mounted inside an `{#each}` block or React keyed child list.
#[derive(Clone, Debug)]
pub struct KeyedItem<T> {
    /// Stable stringified key for this item.
    pub key: String,
    /// Anchor host node (first mounted node of this item's fragment) used for `insert_before`.
    pub anchor: HostNode,
    /// All top-level host nodes owned by this item.
    pub nodes: Vec<HostNode>,
    /// Per-item runtime state (e.g. fragment instance or React child state).
    pub payload: T,
}

/// Cross-parent transfer pool for `key-scope="name"` containers (e.g. Kanban boards where a
/// card moves from one lane's `{#each}` to another lane's `{#each}` while keeping the exact
/// same [`HostNode`] identity, focus, and FLIP motion!).
#[derive(Debug, Default)]
pub struct KeyScopePool<T> {
    /// `(scope_name, item_key)` -> detached item awaiting adoption during the current flush.
    detached: HashMap<(String, String), KeyedItem<T>>,
}

impl<T> KeyScopePool<T> {
    /// Creates an empty pool.
    #[must_use]
    pub fn new() -> Self {
        Self {
            detached: HashMap::new(),
        }
    }

    /// Parks a removed item under `(scope, key)` so another sibling `{#each}` in the same
    /// `key-scope` can adopt its live `HostNode` during the same flush pass.
    pub fn park(&mut self, scope: &str, item: KeyedItem<T>) {
        self.detached
            .insert((scope.to_owned(), item.key.clone()), item);
    }

    /// Claims a previously parked item for `(scope, key)` if present.
    pub fn take(&mut self, scope: &str, key: &str) -> Option<KeyedItem<T>> {
        self.detached.remove(&(scope.to_owned(), key.to_owned()))
    }

    /// Removes all unclaimed detached items from `host` at the end of a flush pass and returns
    /// their payloads so callers can unsubscribe/drop them.
    pub fn drain_unclaimed(&mut self, host: &mut dyn UiHost) -> Vec<KeyedItem<T>> {
        let drained: Vec<_> = self.detached.drain().map(|(_, item)| item).collect();
        for item in &drained {
            for &node in &item.nodes {
                host.remove(node);
            }
        }
        drained
    }
}

/// Reconciles `old_items` against `new_keys` under `parent` before optional `after_anchor`,
/// using O(n log n) LIS to perform the minimum number of `insert_before` / `append` moves.
///
/// - Items present in `old_items` and `new_keys` are updated via `on_update`.
/// - Missing items are first checked in `scope_pool` (when `key_scope.is_some()`) to enable
///   zero-recreation cross-parent moves; otherwise created via `on_create`.
/// - Removed items are parked into `scope_pool` when `key_scope.is_some()` (so another lane
///   can claim them in the same flush!), or removed immediately from `host` and passed to
///   `on_remove`.
pub fn reconcile_keyed<T>(
    host: &mut dyn UiHost,
    parent: HostNode,
    after_anchor: Option<HostNode>,
    key_scope: Option<&str>,
    scope_pool: &mut KeyScopePool<T>,
    old_items: &mut Vec<KeyedItem<T>>,
    new_keys: &[String],
    mut on_create: impl FnMut(&mut dyn UiHost, usize, &str) -> KeyedItem<T>,
    mut on_update: impl FnMut(&mut dyn UiHost, usize, &mut KeyedItem<T>),
    mut on_remove: impl FnMut(&mut dyn UiHost, KeyedItem<T>),
) {
    // 1. Index old items by key.
    let mut old_by_key: HashMap<String, (usize, Option<KeyedItem<T>>)> =
        HashMap::with_capacity(old_items.len());
    for (idx, item) in old_items.drain(..).enumerate() {
        old_by_key.insert(item.key.clone(), (idx, Some(item)));
    }

    // 2. Build new item list and record old index mapping for LIS.
    let new_len = new_keys.len();
    let mut next_items: Vec<Option<KeyedItem<T>>> = Vec::with_capacity(new_len);
    let mut old_indices: Vec<usize> = Vec::with_capacity(new_len);
    let mut transferred: Vec<bool> = Vec::with_capacity(new_len);

    for (new_idx, key) in new_keys.iter().enumerate() {
        if let Some((old_idx, slot)) = old_by_key.get_mut(key)
            && let Some(mut item) = slot.take()
        {
            on_update(host, new_idx, &mut item);
            next_items.push(Some(item));
            old_indices.push(*old_idx);
            transferred.push(false);
        } else if let Some(scope) = key_scope
            && let Some(mut item) = scope_pool.take(scope, key)
        {
            // Cross-parent adoption: keep exact HostNode identity!
            on_update(host, new_idx, &mut item);
            next_items.push(Some(item));
            old_indices.push(usize::MAX);
            transferred.push(true);
        } else {
            let item = on_create(host, new_idx, key);
            next_items.push(Some(item));
            old_indices.push(usize::MAX);
            transferred.push(true);
        }
    }

    // 3. Dispose or park removed old items.
    for (_, (_, slot)) in old_by_key {
        if let Some(item) = slot {
            if let Some(scope) = key_scope {
                scope_pool.park(scope, item);
            } else {
                for &node in &item.nodes {
                    host.remove(node);
                }
                on_remove(host, item);
            }
        }
    }

    // 4. Compute LIS of surviving same-parent items so they never move.
    let lis = longest_increasing_subsequence(&old_indices);
    let stable: HashSet<usize> = lis.into_iter().collect();

    // 5. Walk backwards so each moved/created/transferred item is inserted right before the
    //    known anchor of the following item (or `after_anchor` at the tail).
    let mut next_anchor = after_anchor;
    for i in (0..new_len).rev() {
        let item = next_items[i].as_ref().expect("populated");
        let must_place = transferred[i] || !stable.contains(&i);
        if must_place {
            for &node in &item.nodes {
                if let Some(before) = next_anchor {
                    host.insert_before(parent, node, before);
                } else {
                    host.append(parent, node);
                }
            }
        }
        if let Some(&first) = item.nodes.first() {
            next_anchor = Some(first);
        }
    }

    *old_items = next_items.into_iter().flatten().collect();
}

/// Computes the visible `[start, end)` row window for `<#vlist>` given scroll position,
/// viewport height, row stride, overscan count, total item count, and optional pinned index.
#[must_use]
pub fn compute_vlist_window(
    total: usize,
    scroll_top: f64,
    viewport_height: f64,
    stride: f64,
    overscan: usize,
    pin: Option<usize>,
) -> Vec<usize> {
    if total == 0 {
        return Vec::new();
    }
    let safe_stride = if stride > 0.0 { stride } else { 24.0 };
    let first_vis = (scroll_top.max(0.0) / safe_stride).floor() as usize;
    let vis_count = (viewport_height.max(safe_stride) / safe_stride).ceil() as usize + 1;
    let start = first_vis.saturating_sub(overscan).min(total);
    let end = (first_vis + vis_count + overscan).min(total);

    let mut indices: Vec<usize> = (start..end).collect();
    if let Some(p) = pin
        && p < total
        && !indices.contains(&p)
    {
        indices.push(p);
        indices.sort_unstable();
    }
    indices
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::memory::TestHost;

    #[test]
    fn lis_finds_minimal_moves() {
        assert_eq!(longest_increasing_subsequence(&[2, 0, 1, 3]), vec![1, 2, 3]);
        assert_eq!(
            longest_increasing_subsequence(&[usize::MAX, 1, 0, 2, usize::MAX]),
            vec![1, 3]
        );
    }

    #[test]
    fn keyed_diff_preserves_stable_nodes_and_moves_minimally() {
        let mut host = TestHost::new();
        let root = host.root();
        let mut pool: KeyScopePool<()> = KeyScopePool::new();
        let mut items: Vec<KeyedItem<()>> = Vec::new();

        let keys1: Vec<String> = ["a", "b", "c", "d"].into_iter().map(str::to_owned).collect();
        reconcile_keyed(
            &mut host,
            root,
            None,
            None,
            &mut pool,
            &mut items,
            &keys1,
            |h, _, k| {
                let n = h.create_element("li");
                h.set_attr(n, "data-k", Some(k));
                KeyedItem {
                    key: k.to_owned(),
                    anchor: n,
                    nodes: vec![n],
                    payload: (),
                }
            },
            |_, _, _| {},
            |_, _| {},
        );
        let orig_nodes: Vec<HostNode> = items.iter().map(|i| i.anchor).collect();
        host.reset_counters();

        // Move "d" to the front -> LIS is [a, b, c] so ONLY 1 move (`insert_before`) should run!
        let keys2: Vec<String> = ["d", "a", "b", "c"].into_iter().map(str::to_owned).collect();
        reconcile_keyed(
            &mut host,
            root,
            None,
            None,
            &mut pool,
            &mut items,
            &keys2,
            |_, _, _| panic!("should not create"),
            |_, _, _| {},
            |_, _| panic!("should not remove"),
        );
        assert_eq!(host.counters().creates, 0);
        assert_eq!(host.counters().moves, 1);
        assert_eq!(
            items.iter().map(|i| i.anchor).collect::<Vec<_>>(),
            vec![orig_nodes[3], orig_nodes[0], orig_nodes[1], orig_nodes[2]]
        );
    }

    #[test]
    fn key_scope_transfers_exact_host_node_across_parents() {
        let mut host = TestHost::new();
        let lane_a = host.create_element("section");
        let lane_b = host.create_element("section");
        host.append(host.root(), lane_a);
        host.append(host.root(), lane_b);

        let mut pool: KeyScopePool<()> = KeyScopePool::new();
        let mut items_a = Vec::new();
        let mut items_b = Vec::new();

        // Mount card-1 and card-2 in lane A.
        reconcile_keyed(
            &mut host,
            lane_a,
            None,
            Some("board"),
            &mut pool,
            &mut items_a,
            &["card-1".to_owned(), "card-2".to_owned()],
            |h, _, k| {
                let n = h.create_element("div");
                h.set_attr(n, "id", Some(k));
                KeyedItem {
                    key: k.to_owned(),
                    anchor: n,
                    nodes: vec![n],
                    payload: (),
                }
            },
            |_, _, _| {},
            |_, _| {},
        );
        let card2_node = items_a[1].anchor;
        host.reset_counters();

        // Remove card-2 from lane A (parks into "board" scope) and add to lane B (adopts it!).
        reconcile_keyed(
            &mut host,
            lane_a,
            None,
            Some("board"),
            &mut pool,
            &mut items_a,
            &["card-1".to_owned()],
            |_, _, _| panic!("unexpected create"),
            |_, _, _| {},
            |_, _| {},
        );
        reconcile_keyed(
            &mut host,
            lane_b,
            None,
            Some("board"),
            &mut pool,
            &mut items_b,
            &["card-2".to_owned()],
            |_, _, _| panic!("card-2 must be transferred, not recreated!"),
            |_, _, _| {},
            |_, _| {},
        );
        let unclaimed = pool.drain_unclaimed(&mut host);
        assert!(unclaimed.is_empty());
        assert_eq!(items_b[0].anchor, card2_node);
        assert_eq!(host.counters().creates, 0);
        assert_eq!(host.counters().removes, 0);
    }

    #[test]
    fn vlist_window_clamps_and_includes_pin() {
        let win = compute_vlist_window(10_000, 500.0, 200.0, 25.0, 2, Some(5));
        assert!(win.contains(&5));
        assert!(win.contains(&20));
        assert!(win.contains(&28));
        assert!(win.len() <= 20);
    }
}
