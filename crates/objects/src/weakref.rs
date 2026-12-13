//! Weak references: the storage family [`WeakRef`] behind `weakref.ref`, `weakref.proxy`,
//! `CallableProxyType` and subclasses of `ref`, and the runtime's weak table.
//!
//! **Target as a weak field.** A reference object holds its referent in an untraced word, so
//! [`WeakRef::target`] is one field read. The collector's weak sweep ([`Rt::sweep_weak`])
//! writes `None` into it when the referent dies.
//!
//! **The weak table.** `Rt` keeps, per referent address (objects never move), the live
//! references to it in CPython's order: the basic `ref` (exact `ref`, no callback), then the
//! basic proxy, then every other reference newest first. Registration, [`basic`], [`count`],
//! [`head`] and [`list`] are O(1) or O(references to that referent), never O(all references).
//! The table holds no roots.
//!
//! **Each collection**, minor or major (see [`WeakTable::sweep`]), after marking, before
//! finalizers resurrect anything and before anything is freed:
//! 1. references that are themselves unreachable are dropped from the table and their target
//!    is set to `None` (a finalizer may resurrect the reference object); their callbacks
//!    never run;
//! 2. for every unreachable referent, each surviving reference has its target set to `None`
//!    and its callback moved out of the reference (so `__callback__` reads `None`) into the
//!    callback queue, referents in the order their entries were made (registration order,
//!    never address order: a run's callbacks run in the same order every time);
//! 3. if anything was queued, `Thread::POLL_WEAKREF` is raised.
//!
//! Queued references and their callbacks are roots until [`Rt::service_weakref_callbacks`]
//! runs them, at the vm's next poll or right after `gc.collect()`. A callback receives the
//! reference, never the referent, so a callback cannot resurrect it. The sweep never
//! allocates: registering a reference with a callback reserves its queue slot.
//!
//! **Sweep cost.** In a minor collection every object that existed when the previous
//! collection finished counts as live, so only entries that gained a reference since then
//! can change: the table keeps those referents on a young list, and a minor visits only them
//! (cost O(references registered since the last collection)). A major visits every entry.
//! Every survivor of either kind is old, except a large byte string or str a minor keeps
//! young once (`gc.md`), which stays on the young list for the next minor.
//!
//! Referents with a finalizer (`__del__`) are judged with the liveness before resurrection,
//! as CPython's `handle_weakrefs` does: their weak references are cleared and their callbacks
//! queued even though the object itself survives one more cycle for its finalizer.

use core::cell::Cell;
use core::hash::{BuildHasherDefault, Hasher};
use core::mem;
use core::ptr::NonNull;
use std::collections::{HashMap, TryReserveError, VecDeque};

use abi::{GcHeader, ObjKind, RootRange, Thread, Value};
use gc::{CollectionKind, Liveness, Roots, Tracer};

use crate::call::call;
use crate::error::{ErrArg, Exc, PyResult};
use crate::layout::{Gc, HeapObject, ValueCell, object_of};
use crate::list;
use crate::repr::repr;
use crate::runtime::Rt;
use crate::string::Str;
use crate::typeobj::{InstanceLayout, Type, TypeFlags};

/// The storage of a weak reference object.
///
/// Trailing fields (a subclass's `__dict__`, `__weakref__` and `__slots__` members) follow
/// the struct as for every family ([`crate::layout`]); the class decides them.
#[repr(C)]
pub struct WeakRef {
    header: GcHeader,
    /// The referent, or `None` once cleared. Not traced: the weak sweep clears it.
    target: Cell<Value>,
    /// The callback, or `None`. Traced; moved to the callback queue when the referent dies.
    callback: ValueCell,
    /// CPython's `wr_hash`: the referent's hash once computed, `-1` before.
    pub hash: Cell<i64>,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (target and callback `0.0`,
// which read as immediates); `trace` reports the only traced reference, the callback. The
// target is deliberately untraced (weak).
unsafe impl HeapObject for WeakRef {
    const KIND: ObjKind = ObjKind::WeakRef;

    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.callback.get());
    }
}

impl WeakRef {
    /// The referent while it is alive; `None` once it died.
    #[inline(always)]
    pub fn target(&self) -> Option<Value> {
        let target = self.target.get();
        (!target.is_none()).then_some(target)
    }

    /// The callback (`__callback__`); `None` when there is none or once the referent died.
    #[inline]
    pub fn callback(&self) -> Option<Value> {
        let callback = self.callback.get();
        (!callback.is_none()).then_some(callback)
    }
}

/// Where a new reference goes in its referent's list (CPython's canonical references).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum WeakKind {
    /// The basic `ref`: exact `weakref.ref`, no callback; `ref(obj)` reuses it.
    BasicRef,
    /// The basic proxy: exact `ProxyType` or `CallableProxyType`, no callback; `proxy(obj)`
    /// reuses it.
    BasicProxy,
    /// Any other reference: with a callback, or of a subclass. Never reused.
    Other,
}

/// Counters of the weak table, for tests and diagnostics.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct WeakStats {
    /// Referents with at least one registered reference.
    pub referents: usize,
    /// Registered references (not yet cleared or dropped).
    pub references: usize,
    /// Cleared references whose callback has not run yet.
    pub queued: usize,
    /// Reference entries examined by [`basic`], [`count`], [`head`] and [`list`] since the
    /// runtime started: the measure of lookup cost.
    pub probes: u64,
    /// Referent entries visited by weak sweeps since the runtime started: the measure of
    /// sweep cost (a minor collection visits only entries touched since the last collection).
    pub swept: u64,
}

/// Runs one weak-reference callback: `callback(reference)`. Installed by `_weakref`, which
/// reports an exception as unraisable; the hook must return with no exception pending.
pub type WeakrefCallbackHook = fn(&mut Rt, Value, Value);

/// The instance layout of `ref`, `ProxyType` and `CallableProxyType`: the [`WeakRef`] family
/// with no trailing fields. Subclasses extend it like any class.
pub const fn layout() -> InstanceLayout {
    InstanceLayout {
        kind: Some(ObjKind::WeakRef),
        fields: 0,
        dict_field: InstanceLayout::NO_FIELD,
        basic_size: size_of::<WeakRef>() as u32,
    }
}

/// Registers the [`WeakRef`] family; part of bootstrap.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<WeakRef>();
    Ok(())
}

/// Checks whether a value supports weak references.
///
/// True when `value` can be weakly referenced (CPython's nonzero `__weakrefoffset__`): its
/// type has [`TypeFlags::SUPPORTS_WEAKREF`]. The builtins type, set, frozenset, function,
/// builtin function, method, code, module, generator, coroutine and async generator have it;
/// native types opt in through `StaticTypeSpec::flags`; class creation sets it when a class
/// gains a `__weakref__` slot; and it is inherited.
pub fn supports(rt: &Rt, value: Value) -> bool {
    value.is_heap() && rt.type_of(value).has_flags(TypeFlags::SUPPORTS_WEAKREF)
}

/// Allocates a weak reference of class `class` (`ref`, a proxy type or a subclass of `ref`;
/// its layout family must be [`ObjKind::WeakRef`]) to `target`, with `callback` (`None` for
/// none), and registers it.
///
/// Raises `TypeError: cannot create weak reference to 'X' object` when `target` does not
/// support weak references. `kind` places it in the target's list; for the basic kinds the
/// caller has checked with [`basic`] that none exists and passes no callback. Reusing the
/// basic reference (`ref(obj)` returning the existing one) is the caller's decision.
pub fn allocate(
    rt: &mut Rt,
    class: Gc<Type>,
    target: Value,
    callback: Value,
    kind: WeakKind,
) -> PyResult<Gc<WeakRef>> {
    let Some(referent) = object_of(target).filter(|_| supports(rt, target)) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot create weak reference to '{}' object",
                rt.type_name(target)
            ),
        ));
    };
    debug_assert!(
        kind == WeakKind::Other || (callback.is_none() && basic(rt, target, kind).is_none()),
        "a basic reference has no callback and is unique"
    );
    let has_callback = !callback.is_none();
    if has_callback && rt.shared.get_mut().weak.reserve_callback().is_err() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let reference = rt.alloc::<WeakRef>(class, size_of::<WeakRef>())?;
    reference.target.set(target);
    reference.callback.set(rt, reference, callback);
    reference.hash.set(-1);
    rt.shared
        .get_mut()
        .weak
        .insert(referent, reference, kind, has_callback);
    Ok(reference)
}

/// The basic reference of `kind` (`BasicRef` or `BasicProxy`) to `target`, if one is alive.
pub fn basic(rt: &Rt, target: Value, kind: WeakKind) -> Option<Gc<WeakRef>> {
    let entry = rt.shared.get().weak.entry(target)?;
    rt.shared.get().weak.probe(1);
    match kind {
        WeakKind::BasicRef => entry.basic_ref,
        WeakKind::BasicProxy => entry.basic_proxy,
        WeakKind::Other => None,
    }
}

/// Cleared weak references and callbacks held strongly by the runtime until its next
/// service point. A heap snapshot needs these roots even when the sweep just queued them.
pub fn pending_callbacks(rt: &Rt) -> impl Iterator<Item = (Gc<WeakRef>, Value)> + '_ {
    rt.shared.get().weak.queue.iter().copied()
}

/// `weakref.getweakrefcount(target)`: live references to `target`.
pub fn count(rt: &Rt, target: Value) -> usize {
    rt.shared.get().weak.entry(target).map_or(0, Referent::len)
}

/// `target.__weakref__`: the first reference in CPython's order (the basic `ref`, else the
/// basic proxy, else the newest other reference), or `None`.
pub fn head(rt: &Rt, target: Value) -> Option<Gc<WeakRef>> {
    let entry = rt.shared.get().weak.entry(target)?;
    rt.shared.get().weak.probe(1);
    entry.iter().next()
}

/// `weakref.getweakrefs(target)`: a new list of the live references in CPython's order.
pub fn list(rt: &mut Rt, target: Value) -> PyResult<Value> {
    let references: Vec<Value> = match rt.shared().weak.entry(target) {
        Some(entry) => entry.iter().map(|reference| reference.value(rt)).collect(),
        None => Vec::new(),
    };
    rt.shared().weak.probe(references.len());
    // The references are only weakly held by the table: root the copies while the list is
    // allocated (G1).
    let mut roots = RootRange::new(references.as_ptr(), references.len());
    // SAFETY: `roots` stays on this frame until unlinked, and `references` is not resized.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = list::from_slice(rt, &references);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

/// Whether a registered reference has a callback that `quiet` does not recognize: one that
/// runs code a collection's caller may observe.
pub fn has_callbacks_except(rt: &Rt, mut quiet: impl FnMut(Value) -> bool) -> bool {
    let weak = &rt.shared.get().weak;
    weak.with_callback != 0
        && weak
            .referents
            .values()
            .flat_map(|entry| &entry.others)
            .filter_map(|reference| reference.callback())
            .any(|callback| !quiet(callback))
}

/// The weak table's counters.
pub fn stats(rt: &Rt) -> WeakStats {
    WeakStats {
        referents: rt.shared.get().weak.referents.len(),
        references: rt.shared.get().weak.references,
        queued: rt.shared.get().weak.queue.len(),
        probes: rt.shared.get().weak.probes.get(),
        swept: rt.shared.get().weak.swept,
    }
}

impl Rt {
    /// Installs the hook that runs weak-reference callbacks. Without one, callbacks are called
    /// through [`call`] and an exception they raise is reported with
    /// [`Rt::report_unraisable`].
    pub const fn set_weakref_callback(&mut self, hook: WeakrefCallbackHook) {
        self.shared.get_mut().weak.hook = Some(hook);
    }

    /// Runs every queued weak-reference callback, oldest queued first, including callbacks
    /// queued by collections the callbacks themselves trigger.
    ///
    /// Called by the vm's poll service when `Thread::POLL_WEAKREF` is set, and by
    /// `gc.collect()` after collecting. A nested call (from Python code a callback runs)
    /// returns at once; the outer call drains the queue. Must be called with no exception
    /// pending.
    pub fn service_weakref_callbacks(&mut self) {
        if self.shared.get_mut().weak.servicing {
            return;
        }
        debug_assert!(
            !self.is_pending(),
            "weak callbacks run with an exception pending"
        );
        self.th.clear_poll(Thread::POLL_WEAKREF);
        self.shared.get_mut().weak.servicing = true;
        // The callbacks run on behalf of collected referents, interrupting whatever code runs.
        let previous = self.enter_finalizer();
        while let Some((reference, callback)) = self.shared.get_mut().weak.queue.pop_front() {
            let reference = reference.value(self);
            match self.shared.get_mut().weak.hook {
                Some(hook) => hook(self, reference, callback),
                None => {
                    if call(self, callback, &[reference], Value::NONE).is_err() {
                        report_callback_error(self, callback);
                    }
                }
            }
        }
        self.leave_finalizer(previous);
        self.shared.get_mut().weak.servicing = false;
    }
}

/// Reports the pending exception of a failed callback as unraisable, with CPython 3.14's
/// message `Exception ignored while calling weakref callback <repr>` and no object.
fn report_callback_error(rt: &mut Rt, callback: Value) {
    let exception = rt.take_exception();
    let shown = if let Ok(text) = repr(rt, callback) {
        Gc::<Str>::downcast(text).map_or_else(String::new, |text| text.to_string())
    } else {
        rt.clear_exception();
        String::from("<object repr() failed>")
    };
    let message = format!("Exception ignored while calling weakref callback {shown}");
    rt.report_unraisable(exception, Value::NONE, &message);
}

/// A weak table as a heap image holds it ([`WeakTable::image_entries`]).
pub(crate) struct WeakImage {
    /// The entries, oldest first.
    pub(crate) entries: Vec<WeakEntry>,
    /// Registered references.
    pub(crate) references: usize,
    /// Registered references with a callback.
    pub(crate) with_callback: usize,
    /// The `seq` of the next entry.
    pub(crate) next_seq: u64,
}

/// One referent of a [`WeakImage`] and its references.
pub(crate) struct WeakEntry {
    /// The referent.
    pub(crate) referent: NonNull<GcHeader>,
    /// When the entry was made.
    pub(crate) seq: u64,
    /// Its basic `weakref.ref`, if any.
    pub(crate) basic_ref: Option<Gc<WeakRef>>,
    /// Its basic proxy, if any.
    pub(crate) basic_proxy: Option<Gc<WeakRef>>,
    /// Every other reference, oldest first.
    pub(crate) others: Vec<Gc<WeakRef>>,
}

/// The references to one referent, in the pieces CPython's order is built from.
#[derive(Default)]
struct Referent {
    basic_ref: Option<Gc<WeakRef>>,
    basic_proxy: Option<Gc<WeakRef>>,
    /// Every other reference, oldest first (iterated newest first).
    others: Vec<Gc<WeakRef>>,
    /// In [`WeakTable::young`]: a reference was registered since the last collection.
    young: bool,
    /// When the entry was made: its place in [`WeakTable::order`].
    seq: u64,
}

impl Referent {
    /// Live references in CPython's order.
    fn iter(&self) -> impl Iterator<Item = Gc<WeakRef>> + '_ {
        self.basic_ref
            .into_iter()
            .chain(self.basic_proxy)
            .chain(self.others.iter().rev().copied())
    }

    fn len(&self) -> usize {
        usize::from(self.basic_ref.is_some())
            + usize::from(self.basic_proxy.is_some())
            + self.others.len()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Hashes object addresses: deterministic (callback order must not change between runs) and
/// cheap. Addresses are 16-byte aligned, so the low bits carry nothing.
#[derive(Default)]
struct AddressHasher(u64);

impl Hasher for AddressHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_usize(&mut self, address: usize) {
        let mixed = ((address as u64) >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        // Fold the well-mixed high bits down: the table indexes buckets with the low bits.
        self.0 = mixed ^ (mixed >> 29);
    }
}

/// The runtime's weak table and callback queue; see the module docs.
pub(crate) struct WeakTable {
    referents: HashMap<NonNull<GcHeader>, Referent, BuildHasherDefault<AddressHasher>>,
    /// Registered references.
    references: usize,
    /// Registered references that have a callback: each owns one reserved queue slot.
    with_callback: usize,
    /// Cleared references and their callbacks, oldest first. Roots.
    queue: VecDeque<(Gc<WeakRef>, Value)>,
    /// Referents that gained a reference since the last collection: the only entries in which
    /// a minor collection can find anything dead (module docs).
    young: Vec<NonNull<GcHeader>>,
    /// Every entry by its `seq`, in the order the entries were made, plus entries a minor
    /// sweep dropped since the last major (a stale `seq` or no entry): a major sweep visits
    /// the table in this order, so callbacks queue in registration order whatever the
    /// addresses.
    order: Vec<(NonNull<GcHeader>, u64)>,
    /// The `seq` of the next entry.
    next_seq: u64,
    hook: Option<WeakrefCallbackHook>,
    servicing: bool,
    probes: Cell<u64>,
    /// Entries visited by sweeps.
    swept: u64,
}

impl WeakTable {
    /// An empty table; allocates nothing.
    pub(crate) fn new() -> Self {
        Self {
            referents: HashMap::default(),
            references: 0,
            with_callback: 0,
            queue: VecDeque::new(),
            young: Vec::new(),
            order: Vec::new(),
            next_seq: 0,
            hook: None,
            servicing: false,
            probes: Cell::new(0),
            swept: 0,
        }
    }

    /// The table for a heap image (ADR 0213): its entries in the order they were made, and its
    /// counters; `None` while callbacks are queued or being run.
    pub(crate) fn image_entries(&self) -> Option<WeakImage> {
        if !self.queue.is_empty() || self.servicing {
            return None;
        }
        let mut entries: Vec<WeakEntry> = self
            .referents
            .iter()
            .map(|(&referent, entry)| WeakEntry {
                referent,
                seq: entry.seq,
                basic_ref: entry.basic_ref,
                basic_proxy: entry.basic_proxy,
                others: entry.others.clone(),
            })
            .collect();
        entries.sort_unstable_by_key(|entry| entry.seq);
        Some(WeakImage {
            entries,
            references: self.references,
            with_callback: self.with_callback,
            next_seq: self.next_seq,
        })
    }

    /// Fills an empty table with what [`Self::image_entries`] captured, moved to the restored
    /// heap. No entry is young: the capture followed a full collection.
    pub(crate) fn image_restore(&mut self, image: WeakImage) {
        let WeakImage {
            entries,
            references,
            with_callback,
            next_seq,
        } = image;
        self.referents.reserve(entries.len());
        self.order.reserve(entries.len());
        for entry in entries {
            self.order.push((entry.referent, entry.seq));
            self.referents.insert(
                entry.referent,
                Referent {
                    basic_ref: entry.basic_ref,
                    basic_proxy: entry.basic_proxy,
                    others: entry.others,
                    young: false,
                    seq: entry.seq,
                },
            );
        }
        self.references = references;
        self.with_callback = with_callback;
        self.next_seq = next_seq;
    }

    /// The callback hook, for a heap image.
    pub(crate) const fn hook(&self) -> Option<WeakrefCallbackHook> {
        self.hook
    }

    /// Restores the callback hook of a heap image.
    pub(crate) const fn set_hook(&mut self, hook: Option<WeakrefCallbackHook>) {
        self.hook = hook;
    }

    /// The entry of `target`, if it has references.
    fn entry(&self, target: Value) -> Option<&Referent> {
        self.referents.get(&object_of(target)?)
    }

    fn probe(&self, entries: usize) {
        self.probes.set(self.probes.get() + entries as u64);
    }

    /// Reserves the queue slot of one more reference with a callback.
    fn reserve_callback(&mut self) -> Result<(), TryReserveError> {
        self.queue.try_reserve(self.with_callback + 1)
    }

    /// Records a new reference.
    fn insert(
        &mut self,
        referent: NonNull<GcHeader>,
        reference: Gc<WeakRef>,
        kind: WeakKind,
        has_callback: bool,
    ) {
        let (order, next_seq) = (&mut self.order, &mut self.next_seq);
        let entry = self.referents.entry(referent).or_insert_with(|| {
            let seq = *next_seq;
            *next_seq += 1;
            order.push((referent, seq));
            Referent {
                seq,
                ..Referent::default()
            }
        });
        if !entry.young {
            entry.young = true;
            self.young.push(referent);
        }
        match kind {
            WeakKind::BasicRef => entry.basic_ref = Some(reference),
            WeakKind::BasicProxy => entry.basic_proxy = Some(reference),
            WeakKind::Other => entry.others.push(reference),
        }
        self.references += 1;
        self.with_callback += usize::from(has_callback);
    }

    /// Reports the queued references and callbacks as roots.
    pub(crate) fn report(&self, roots: &mut Roots<'_>) {
        for &(reference, callback) in &self.queue {
            roots.object(reference.as_ptr());
            roots.value(callback);
        }
    }

    /// The weak sweep (module docs, steps 1–3). A minor collection visits only the entries
    /// in [`Self::young`]; a major visits all. Allocates nothing; raises
    /// `Thread::POLL_WEAKREF` on `th` when callbacks were queued.
    pub(crate) fn sweep(&mut self, liveness: &Liveness<'_>, th: &Thread) {
        let queued_before = self.queue.len();
        let mut young = mem::take(&mut self.young);
        let mut sweep = Sweep {
            liveness,
            references: &mut self.references,
            with_callback: &mut self.with_callback,
            queue: &mut self.queue,
            visited: 0,
        };
        if liveness.kind() == CollectionKind::Minor {
            young.retain(|referent| {
                let Some(entry) = self.referents.get_mut(referent) else {
                    return false;
                };
                entry.young = false;
                if !sweep.settle(*referent, entry) {
                    self.referents.remove(referent);
                    return false;
                }
                // A large byte string or str a minor keeps young once is visited again.
                entry.young = liveness.is_object_young(*referent);
                entry.young
            });
        } else {
            young.clear();
            let referents = &mut self.referents;
            self.order.retain(|&(referent, seq)| {
                let Some(entry) = referents.get_mut(&referent) else {
                    return false;
                };
                if entry.seq != seq {
                    return false;
                }
                entry.young = false;
                let keep = sweep.settle(referent, entry);
                if !keep {
                    referents.remove(&referent);
                }
                keep
            });
        }
        self.swept += sweep.visited;
        // Entries minor sweeps dropped stay in `order` until a major; keep it within twice
        // the table.
        if self.order.len() > 2 * self.referents.len() + 64 {
            let referents = &self.referents;
            self.order.retain(|(referent, seq)| {
                referents
                    .get(referent)
                    .is_some_and(|entry| entry.seq == *seq)
            });
        }
        // Every other survivor of a collection is old, so only those entries stay young; the
        // list keeps its allocation.
        self.young = young;
        if self.queue.len() > queued_before {
            th.request_poll(Thread::POLL_WEAKREF);
        }
    }
}

/// The state one weak sweep updates while it settles entries.
struct Sweep<'a, 'l> {
    liveness: &'a Liveness<'l>,
    references: &'a mut usize,
    with_callback: &'a mut usize,
    queue: &'a mut VecDeque<(Gc<WeakRef>, Value)>,
    visited: u64,
}

impl Sweep<'_, '_> {
    /// Settles the entry of `referent` (module docs, steps 1 and 2); returns whether the
    /// entry stays in the table.
    fn settle(&mut self, referent: NonNull<GcHeader>, entry: &mut Referent) -> bool {
        self.visited += 1;
        let liveness = self.liveness;
        let (references, with_callback) = (&mut *self.references, &mut *self.with_callback);
        let mut forget = |reference: Gc<WeakRef>| {
            let live = liveness.is_object_live(reference.header_ptr());
            if !live {
                *references -= 1;
                *with_callback -= usize::from(reference.callback().is_some());
                // A finalizer may resurrect this reference object (gc.md (d)): it must not
                // keep a word pointing at a referent the table no longer tracks.
                reference.target.set(Value::NONE);
            }
            live
        };
        entry.basic_ref = entry.basic_ref.filter(|&reference| forget(reference));
        entry.basic_proxy = entry.basic_proxy.filter(|&reference| forget(reference));
        entry.others.retain(|&reference| forget(reference));
        if liveness.is_object_live(referent) {
            return !entry.is_empty();
        }
        for reference in entry.iter() {
            reference.target.set(Value::NONE);
            *self.references -= 1;
            if let Some(callback) = reference.callback() {
                reference.callback.set_immediate(Value::NONE);
                *self.with_callback -= 1;
                debug_assert!(
                    self.queue.len() < self.queue.capacity(),
                    "queue slot was reserved"
                );
                self.queue.push_back((reference, callback));
            }
        }
        false
    }
}
