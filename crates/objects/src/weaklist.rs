//! Weak intrusive lists of instances: a registry that costs two fields in each member and
//! nothing else (CPython's per-thread task lists, `_asynciomodule.c`).
//!
//! A member is an `Instance`-family object; two of its trailing fields, fixed per list, hold
//! its neighbours' addresses as immediate ints (`address >> 4`), `None` at either end and
//! `UNBOUND` while it is not linked. Immediates create no heap edge: the list keeps no member
//! alive, needs no write barrier, and the collector never sees the links.
//!
//! **Collections.** A dead member must leave its list before it is freed:
//! [`WeakLists::sweep`] runs in the runtime's weak sweep (after marking, before anything is
//! freed, dead objects intact) and unlinks every member [`Liveness`] reports dead, the ones a
//! finalizer will resurrect included, as weak references are cleared for them. Members are
//! only ever linked at the head, so every member linked since the previous collection lies in
//! the first `young` positions, `young` counting the links since then (an unlink only removes
//! members, so the bound holds); a minor collection, in which every older object is live,
//! walks those positions only, a major one the whole list.

use abi::{Kind, Value};
use gc::{CollectionKind, Liveness};

use crate::instance::Instance;
use crate::layout::Gc;
use crate::runtime::Rt;

/// A list made by [`Rt::weak_list_new`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WeakListId(usize);

impl WeakListId {
    /// The id as an immediate-sized number (to keep it in interpreter state).
    pub const fn index(self) -> usize {
        self.0
    }

    /// The id `index` returned.
    pub const fn from_index(index: usize) -> Self {
        Self(index)
    }
}

/// One list's head and link fields.
#[derive(Debug)]
struct List {
    /// The first member's link word (`None`: empty).
    head: Value,
    /// Links made since the previous collection.
    young: usize,
    /// The field holding the next member's link word.
    next: usize,
    /// The field holding the previous member's link word.
    prev: usize,
}

/// The runtime's weak intrusive lists.
#[derive(Debug, Default)]
pub(crate) struct WeakLists {
    lists: Vec<List>,
}

/// The link word of `node` (a heap value).
fn link_word(node: Value) -> Value {
    // (Heap addresses lie below 2**47 and are 16-byte aligned: the shifted one is an immediate.)
    i64::try_from(node.addr() >> 4)
        .ok()
        .and_then(Value::int)
        .unwrap_or(Value::NONE)
}

/// The member a link word names, `None` at an end.
fn member(word: Value) -> Option<Value> {
    if !word.is_int() {
        return None;
    }
    let address = usize::try_from(word.as_int()).ok()? << 4;
    Some(Value::heap(
        Kind::Obj,
        core::ptr::with_exposed_provenance_mut::<u8>(address),
    ))
}

/// The address of trailing field `field` of the instance `node`, when it has one.
fn slot(node: Value, field: usize) -> Option<*mut Value> {
    let instance = Gc::<Instance>::downcast(node)?;
    (field < usize::from(instance.ty().layout().fields))
        // SAFETY: the instance has `layout.fields` fields after its inline slots.
        .then(|| unsafe { instance.fields_ptr().add(field) })
}

/// Field `field` of the member `node` (`UNBOUND` when it has none).
fn read(node: Value, field: usize) -> Value {
    // SAFETY: a field of a live (or dead but intact) instance.
    slot(node, field).map_or(Value::UNBOUND, |at| unsafe { at.read() })
}

/// Stores the immediate `word` into field `field` of the member `node` (no barrier: no heap
/// edge).
fn write(node: Value, field: usize, word: Value) {
    if let Some(at) = slot(node, field) {
        // SAFETY: a field of an intact instance; an immediate needs no barrier.
        unsafe { at.write(word) };
    }
}

impl List {
    fn unlink(&mut self, node: Value) {
        let next = read(node, self.next);
        let prev = read(node, self.prev);
        match member(prev) {
            Some(prev) => write(prev, self.next, next),
            None => self.head = next,
        }
        if let Some(next) = member(next) {
            write(next, self.prev, prev);
        }
        write(node, self.next, Value::UNBOUND);
        write(node, self.prev, Value::UNBOUND);
    }
}

impl WeakLists {
    /// The link fields `(next, prev)` of every list, for a heap image (ADR 0213); `None` when
    /// a list has members (their links are addresses, which an image cannot move).
    pub(crate) fn image_lists(&self) -> Option<Vec<(usize, usize)>> {
        self.lists
            .iter()
            .map(|list| list.head.is_none().then_some((list.next, list.prev)))
            .collect()
    }

    /// Recreates the empty lists [`Self::image_lists`] captured, under the same ids.
    pub(crate) fn image_restore(&mut self, lists: &[(usize, usize)]) {
        self.lists = lists
            .iter()
            .map(|&(next, prev)| List {
                head: Value::NONE,
                young: 0,
                next,
                prev,
            })
            .collect();
    }

    /// Unlinks the members that die in this collection (see the module docs).
    pub(crate) fn sweep(&mut self, liveness: &Liveness<'_>) {
        for list in &mut self.lists {
            let limit = match liveness.kind() {
                CollectionKind::Minor => list.young,
                CollectionKind::Major => usize::MAX,
            };
            let mut node = member(list.head);
            let mut walked = 0;
            while let Some(current) = node
                && walked < limit
            {
                node = member(read(current, list.next));
                if !liveness.is_live(current) {
                    list.unlink(current);
                }
                walked += 1;
            }
            list.young = 0;
        }
    }
}

impl Rt {
    /// A new empty weak intrusive list whose members keep their links in their trailing
    /// fields `next` and `prev` (see [`crate::weaklist`]).
    pub fn weak_list_new(&mut self, next: usize, prev: usize) -> WeakListId {
        self.shared.get_mut().weak_lists.lists.push(List {
            head: Value::NONE,
            young: 0,
            next,
            prev,
        });
        WeakListId(self.shared.get_mut().weak_lists.lists.len() - 1)
    }

    /// Links `node` at the head of `list`. False, with nothing done, when `node` is not an
    /// instance with both link fields or is linked already.
    pub fn weak_list_link(&mut self, list: WeakListId, node: Value) -> bool {
        let Some(list) = self.shared.get_mut().weak_lists.lists.get_mut(list.0) else {
            return false;
        };
        if node.kind() != Kind::Obj
            || slot(node, list.next).is_none()
            || slot(node, list.prev).is_none()
            || !read(node, list.next).is_unbound()
        {
            return false;
        }
        let word = link_word(node);
        if let Some(first) = member(list.head) {
            write(first, list.prev, word);
        }
        write(node, list.next, list.head);
        write(node, list.prev, Value::NONE);
        list.head = word;
        list.young += 1;
        true
    }

    /// Unlinks `node` from `list`; nothing when it is not linked.
    pub fn weak_list_unlink(&mut self, list: WeakListId, node: Value) {
        if let Some(list) = self.shared.get_mut().weak_lists.lists.get_mut(list.0)
            && !read(node, list.next).is_unbound()
        {
            list.unlink(node);
        }
    }

    /// Whether `node` is linked in `list`.
    pub fn weak_list_contains(&self, list: WeakListId, node: Value) -> bool {
        self.shared
            .get()
            .weak_lists
            .lists
            .get(list.0)
            .is_some_and(|list| !read(node, list.next).is_unbound())
    }

    /// The first member of `list`.
    pub fn weak_list_first(&self, list: WeakListId) -> Option<Value> {
        self.shared().weak_list_first(list)
    }

    /// The member after `node` in `list` (`node` linked in it).
    pub fn weak_list_next(&self, list: WeakListId, node: Value) -> Option<Value> {
        self.shared().weak_list_next(list, node)
    }
}

impl crate::runtime::RtShared {
    /// The first member of `list`.
    pub fn weak_list_first(&self, list: WeakListId) -> Option<Value> {
        member(self.weak_lists.lists.get(list.0)?.head)
    }

    /// The member after `node` in `list` (`node` linked in it).
    pub fn weak_list_next(&self, list: WeakListId, node: Value) -> Option<Value> {
        member(read(node, self.weak_lists.lists.get(list.0)?.next))
    }
}
