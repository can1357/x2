//! Finalization: objects registered with [`Heap::register_finalizer`] that a collection
//! finds dead are resurrected for one cycle and queued; the embedder takes them with
//! [`Heap::pop_finalizer`] at its next safe point and runs whatever they need (`__del__`,
//! generator `close()`, warnings, buffer release). The heap never runs them itself.

use core::cmp::Reverse;
use core::hash::{BuildHasherDefault, Hasher};
use core::mem;
use core::ptr::NonNull;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

use abi::{GcFlags, GcHeader, ObjKind};

use super::{Heap, update_flags};
use crate::arena::Scope;
use crate::trace::Tracer;

/// The registered objects and the queue of dead ones.
#[derive(Default)]
pub(super) struct Finalizers {
    /// Registered objects that were young when registered or at the last collection, in
    /// registration order. Minor collections check only these.
    young: Vec<NonNull<GcHeader>>,
    /// Registered old objects, in registration order. Only major collections check these.
    old: Vec<NonNull<GcHeader>>,
    /// Dead objects awaiting finalization, oldest first. They are roots until popped.
    queue: VecDeque<NonNull<GcHeader>>,
}

impl Finalizers {
    /// The queued objects.
    pub(super) fn queued(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.queue.iter().copied()
    }
}

impl Heap {
    /// Asks for `object` to be handed to [`Self::pop_finalizer`] once a collection finds it
    /// dead, before it is freed, normally right after allocation. Idempotent: registering an
    /// object again (its class gained `__del__`, `__class__` assignment) does nothing, and an
    /// object already finalized (`GcFlags::FINALIZED`) is ignored, so every object is queued
    /// at most once (PEP 442).
    ///
    /// # Panics
    /// If `object` is not the start of an allocated object.
    pub fn register_finalizer(&mut self, object: NonNull<GcHeader>) {
        assert!(
            self.is_object_start(object),
            "{object:p} is not the start of an allocated object"
        );
        // SAFETY: the object is allocated, so its header is initialised.
        if unsafe { object.as_ref() }
            .flags()
            .contains(GcFlags::FINALIZED)
        {
            return;
        }
        let addr = object.addr().get();
        let fresh = self
            .arenas
            .register(addr)
            .unwrap_or_else(|| self.large.register(addr));
        if !fresh {
            return;
        }
        if self.is_old(addr) {
            self.finalizers.old.push(object);
        } else {
            self.finalizers.young.push(object);
        }
    }

    /// Rearms inactive native finalizers for this exact type when its `__del__` changes.
    /// Includes unreachable cycles: they must see the new callback at discovery.
    pub fn invalidate_inert_finalizers(&mut self, ty: NonNull<GcHeader>) {
        for &object in self.finalizers.young.iter().chain(&self.finalizers.old) {
            if !self.is_registered(object.addr().get()) {
                continue;
            }
            // SAFETY: the side bit identifies an allocated, registered object.
            let header = unsafe { object.as_ref() };
            if header.ty() == ty.as_ptr().cast()
                && header.flags().contains(GcFlags::INERT_FINALIZER)
            {
                // SAFETY: as above.
                unsafe { Self::clear_finalizer_inert(object) };
            }
        }
    }

    /// Permits elision of a no-op finalizer, but only in an entirely inert dead batch.
    ///
    /// # Safety
    /// `object` is allocated; its finalizer has no effect until the owner clears the hint.
    pub unsafe fn mark_finalizer_inert(object: NonNull<GcHeader>) {
        // SAFETY: the caller guarantees a live object; the collector owns its flags.
        unsafe { update_flags(object, |flags| flags.with(GcFlags::INERT_FINALIZER)) };
    }

    /// Restores normal finalization before the resource or its class changes.
    ///
    /// # Safety
    /// `object` is allocated on the current thread's heap.
    pub unsafe fn clear_finalizer_inert(object: NonNull<GcHeader>) {
        // SAFETY: the caller guarantees a live object; the collector owns its flags.
        unsafe { update_flags(object, |flags| flags.without(GcFlags::INERT_FINALIZER)) };
    }

    /// Withdraws `object` from finalization: the owner found that its state needs no
    /// finalizer any more (a finished coroutine, a future whose exception was retrieved), so a
    /// collection that finds it dead frees it at once instead of keeping it, and what it
    /// reaches, for one more cycle. Cheap: one bit is cleared, and the registration list
    /// drops the entry at the next collection that looks at it. [`Self::register_finalizer`]
    /// may register it again; an object already queued (`FINALIZED`) is not affected.
    ///
    /// # Panics
    /// If `object` is not the start of an allocated object.
    pub fn unregister_finalizer(&mut self, object: NonNull<GcHeader>) {
        assert!(
            self.is_object_start(object),
            "{object:p} is not the start of an allocated object"
        );
        let addr = object.addr().get();
        if !self.arenas.unregister(addr) {
            self.large.unregister(addr);
        }
    }

    /// Whether the object starting at `addr` is still registered for finalization.
    fn is_registered(&self, addr: usize) -> bool {
        self.arenas
            .is_registered(addr)
            .or_else(|| self.large.is_registered(addr))
            .unwrap_or(false)
    }

    /// Whether there is queued work or a registered finalizer outside the caller's exemptions.
    pub fn has_finalizers_except(&self, mut exempt: impl FnMut(NonNull<GcHeader>) -> bool) -> bool {
        !self.finalizers.queue.is_empty()
            || self
                .finalizers
                .young
                .iter()
                .chain(&self.finalizers.old)
                .copied()
                .any(|object| self.is_registered(object.addr().get()) && !exempt(object))
    }

    /// Takes the oldest object queued for finalization. It stays allocated while the caller
    /// holds it (in a native local or a rooted slot); once dropped, it is collected like any
    /// other object.
    pub fn pop_finalizer(&mut self) -> Option<NonNull<GcHeader>> {
        let object = self.finalizers.queue.pop_front();
        self.stats.finalizers_pending = self.finalizers.queue.len();
        object
    }

    /// Objects queued for finalization and not popped yet.
    pub const fn finalizers_pending(&self) -> usize {
        self.finalizers.queue.len()
    }

    /// Moves every young registration to the old list, for when every object became old.
    pub(super) fn promote_finalizers(&mut self) {
        let young = mem::take(&mut self.finalizers.young);
        self.finalizers.old.extend(young);
    }

    /// Queues every registered object that is not finalized yet, alive or not: interpreter
    /// shutdown, after a final [`Self::collect`]. Objects withdrawn with
    /// [`Self::unregister_finalizer`] are skipped.
    ///
    /// The order is referrers first, as for dead objects ([`Self::finalization_order`]) but
    /// over everything the registered objects reach: an object comes before the registered
    /// objects it reaches unless they reach it back, so a text wrapper is closed (and flushes
    /// into its buffered writer, which flushes into its raw file) before the file it writes
    /// to, as CPython's reference counting tears them down. Unrelated objects, and the members
    /// of one cycle, keep registration order. Costs one traversal of what they reach.
    pub fn queue_all_finalizers(&mut self) {
        self.queue_exit_finalizers(&[], &[], &[]);
    }

    /// [`Self::queue_all_finalizers`] for the first stage of interpreter shutdown, as
    /// CPython's `finalize_modules` tears objects down: registered objects in `first`
    /// (module globals in name order) take the place of their registration among unrelated
    /// objects, ahead of all others, and registered objects `roots` reach (through every
    /// reference, types and functions included, never entering an object of `fence`) stay
    /// registered and unqueued: CPython finalizes what `sys` and `builtins` reach only after
    /// it has cleared them. Costs one traversal of what `roots` reach.
    pub fn queue_exit_finalizers(
        &mut self,
        first: &[NonNull<GcHeader>],
        roots: &[NonNull<GcHeader>],
        fence: &[NonNull<GcHeader>],
    ) {
        let old = mem::take(&mut self.finalizers.old);
        let young = mem::take(&mut self.finalizers.young);
        let mut seen = AddrSet::default();
        let mut registered: Vec<NonNull<GcHeader>> = old
            .into_iter()
            .chain(young)
            .filter(|&object| self.is_registered(object.addr().get()) && seen.insert(object))
            .collect();
        if !roots.is_empty() && !registered.is_empty() {
            let reached = self.reached_from(roots, fence);
            let (kept, due): (Vec<_>, Vec<_>) = registered
                .into_iter()
                .partition(|object| reached.contains(object));
            registered = due;
            for object in kept {
                if self.is_old(object.addr().get()) {
                    self.finalizers.old.push(object);
                } else {
                    self.finalizers.young.push(object);
                }
            }
        }
        if !first.is_empty() {
            let mut due: AddrSet = registered.iter().copied().collect();
            let mut ordered = Vec::with_capacity(registered.len());
            ordered.extend(first.iter().copied().filter(|object| due.remove(object)));
            ordered.extend(
                registered
                    .iter()
                    .copied()
                    .filter(|object| due.remove(object)),
            );
            registered = ordered;
        }
        // One object needs no ordering, and most processes hold only a few registered ones.
        let order = if registered.len() < 2 {
            registered
        } else {
            let mut tracer = Tracer::new();
            referrers_first(&registered, |object, out| {
                self.exit_children(object, &mut tracer, out);
            })
        };
        for object in order {
            self.queue_finalizer(object);
        }
    }

    /// Every object `roots` reach through all their references (types included), `roots`
    /// themselves too, without entering the objects of `fence`.
    fn reached_from(&self, roots: &[NonNull<GcHeader>], fence: &[NonNull<GcHeader>]) -> AddrSet {
        let fenced: AddrSet = fence.iter().copied().collect();
        let mut reached = AddrSet::default();
        let mut stack: Vec<NonNull<GcHeader>> = roots
            .iter()
            .copied()
            .filter(|&object| self.is_object_start(object) && !fenced.contains(&object))
            .collect();
        let mut tracer = Tracer::new();
        while let Some(object) = stack.pop() {
            if !reached.insert(object) {
                continue;
            }
            self.trace_children(object, &mut tracer);
            for child in tracer.drain() {
                if !reached.contains(&child)
                    && !fenced.contains(&child)
                    && self.is_object_start(child)
                {
                    stack.push(child);
                }
            }
        }
        reached
    }

    /// Marks `object` finalized and appends it to the queue; an object already finalized is
    /// left alone.
    fn queue_finalizer(&mut self, object: NonNull<GcHeader>) {
        // SAFETY: registered objects are allocated until queued and popped.
        if unsafe { object.as_ref() }
            .flags()
            .contains(GcFlags::FINALIZED)
        {
            return;
        }
        // SAFETY: registered objects are allocated until queued and popped.
        unsafe {
            update_flags(object, |flags| flags.with(GcFlags::FINALIZED));
        }
        self.finalizers.queue.push_back(object);
        self.stats.finalizers_queued += 1;
        self.stats.finalizers_pending = self.finalizers.queue.len();
    }

    /// After marking: queues every registered object of `scope` that marking left dead and
    /// reports it to `tracer`, so the caller's next marking pass resurrects it and everything
    /// it reaches. Surviving young registrations move to the old list. Entries of objects
    /// withdrawn with [`Self::unregister_finalizer`] are dropped here, before the sweep can
    /// free their slots.
    pub(super) fn queue_dead_finalizers(&mut self, scope: Scope, tracer: &mut Tracer) {
        let young = mem::take(&mut self.finalizers.young);
        let old = match scope {
            Scope::Young => Vec::new(),
            Scope::Full => mem::take(&mut self.finalizers.old),
        };
        let mut dead = Vec::new();
        for object in old.into_iter().chain(young) {
            let addr = object.addr().get();
            if !self.is_registered(addr) {
                continue;
            }
            if self.survives(addr, scope) {
                self.finalizers.old.push(object);
            } else {
                dead.push(object);
            }
        }
        // When every callback would do nothing, no finalizer can resurrect this dead
        // graph. In a mixed batch even the no-ops participate: a callback may reopen
        // a socket, change its class or publish it and observe gc.is_finalized().
        if dead.iter().all(|object| {
            // SAFETY: discovered objects are allocated until the sweep.
            unsafe { object.as_ref() }
                .flags()
                .contains(GcFlags::INERT_FINALIZER)
        }) {
            return;
        }
        // An object withdrawn and registered again has two entries.
        let mut seen = AddrSet::with_capacity_and_hasher(dead.len(), BuildHasherDefault::default());
        dead.retain(|&object| seen.insert(object));
        let order = if self.isolated(&dead, scope) {
            dead
        } else {
            self.finalization_order(&dead, scope)
        };
        for object in order {
            self.queue_finalizer(object);
            tracer.object(object.as_ptr());
        }
    }

    /// Whether no object of `dead` (newly dead registered objects) reaches another through
    /// the dead subgraph, judged from their own fields: every dead object each refers to is
    /// one that refers to nothing (no trace function) and is not registered. Registration
    /// order is then [`Self::finalization_order`]'s order, which only reachability changes,
    /// and it costs one trace of each object instead of a walk of everything they reach.
    fn isolated(&self, dead: &[NonNull<GcHeader>], scope: Scope) -> bool {
        let mut tracer = Tracer::new();
        let mut children = Vec::new();
        dead.iter().all(|&object| {
            children.clear();
            self.dead_children(object, scope, &mut tracer, &mut children);
            children.iter().all(|&child| {
                // SAFETY: dead children are allocated objects, whose headers are initialised.
                let kind = unsafe { child.as_ref() }.kind();
                self.kinds.get(kind).is_none_or(|ops| ops.trace.is_none())
                    && !self.is_registered(child.addr().get())
            })
        })
    }

    /// `dead`, newly dead registered objects in registration order, reordered so that every
    /// object comes before the objects it reaches through the dead subgraph.
    ///
    /// The strongly connected components of that subgraph are taken in topological order
    /// (referrers first); among components free to go next, the one holding the earliest
    /// registration goes first, and the members of one component go in registration order.
    /// So unrelated objects keep registration order, and only reachability reorders them.
    fn finalization_order(
        &self,
        dead: &[NonNull<GcHeader>],
        scope: Scope,
    ) -> Vec<NonNull<GcHeader>> {
        let mut tracer = Tracer::new();
        referrers_first(dead, |object, out| {
            // A dead child that refers to nothing (no trace function: strings, bytes, a
            // stream's read chunk) and is not registered leads to no registered object: as a
            // node it would only be a component without members or edges, which changes no
            // order. Leaving it out spares it an index, a hash entry and a trace.
            self.trace_children(object, &mut tracer);
            out.extend(tracer.drain().filter(|&child| {
                let addr = child.addr().get();
                if !self.is_object_start(child) || self.survives(addr, scope) {
                    return false;
                }
                // SAFETY: allocated objects start with a header written at allocation.
                let kind = unsafe { child.as_ref() }.kind();
                self.kinds.get(kind).is_some_and(|ops| ops.trace.is_some())
                    || self.is_registered(addr)
            }));
        })
    }

    /// The edges the exit order follows from `object`, appended to `out` (`tracer` is empty
    /// scratch, left empty): the allocated objects its fields refer to, in trace order, except
    /// types, modules and functions, and not its own type; an object that refers to nothing
    /// (no trace function: strings, numbers, bytes) is left out unless it is registered, as it
    /// cannot lead to a registered object.
    ///
    /// Every instance reaches its class, the class its methods and those their module's
    /// globals, which hold most live objects: following those edges would put every global
    /// in one strongly connected component and fall back to registration order (an `outer`
    /// referring to an `inner` would be finalized after it). CPython's teardown clears the
    /// module dictionaries first, which breaks exactly these edges.
    fn exit_children(
        &self,
        object: NonNull<GcHeader>,
        tracer: &mut Tracer,
        out: &mut Vec<NonNull<GcHeader>>,
    ) {
        self.trace_fields(object, tracer);
        out.extend(tracer.drain().filter(|&child| {
            if !self.is_object_start(child) {
                return false;
            }
            // SAFETY: allocated objects start with a header written at allocation.
            let kind = unsafe { child.as_ref() }.kind();
            if matches!(kind, ObjKind::Type | ObjKind::Module | ObjKind::Function) {
                return false;
            }
            let leaf = self.kinds.get(kind).is_none_or(|ops| ops.trace.is_none());
            !leaf || self.is_registered(child.addr().get())
        }));
    }

    /// The objects `object` refers to that do not survive a collection of `scope`, in trace
    /// order, appended to `out` (`tracer` is empty scratch, left empty).
    fn dead_children(
        &self,
        object: NonNull<GcHeader>,
        scope: Scope,
        tracer: &mut Tracer,
        out: &mut Vec<NonNull<GcHeader>>,
    ) {
        self.trace_children(object, tracer);
        out.extend(tracer.drain().filter(|&child| {
            self.is_object_start(child) && !self.survives(child.addr().get(), scope)
        }));
    }
}

/// `objects`, registered objects in registration order, reordered so that every object comes
/// before the objects of `objects` it reaches through the graph `children` spans
/// (`children(object, out)` appends the objects `object` refers to, in trace order).
///
/// The strongly connected components of that graph are taken in topological order (referrers
/// first); among components free to go next, the one holding the earliest registration goes
/// first, and the members of one component go in registration order. Components without a
/// member of `objects` (objects in between) only carry edges and go as soon as they are free,
/// so they never hold back the objects they lead to.
///
/// Every object of the graph gets a dense index and its children are traced once
/// ([`Tarjan`]); the components and their edges are flat arrays of indices. Everything is
/// released on return.
fn referrers_first(
    objects: &[NonNull<GcHeader>],
    mut children: impl FnMut(NonNull<GcHeader>, &mut Vec<NonNull<GcHeader>>),
) -> Vec<NonNull<GcHeader>> {
    let mut tarjan = Tarjan::default();
    for &root in objects {
        tarjan.visit(root, &mut children);
    }
    let Tarjan {
        ids,
        component,
        mut edge_start,
        edges,
        members,
        component_start,
        ..
    } = tarjan;
    edge_start.push(edges.len());
    // Each object of `objects` by its index: its registration rank (the last, for a repeat).
    let mut rank = vec![UNRANKED; component.len()];
    for (position, object) in objects.iter().enumerate() {
        if let Some(&node) = ids.get(object) {
            rank[node as usize] = dense(position);
        }
    }
    drop(ids);
    let count = component_start.len() - 1;
    let members_of = |c: usize| &members[component_start[c]..component_start[c + 1]];
    let edges_of = |node: u32| &edges[edge_start[node as usize]..edge_start[node as usize + 1]];
    let first_rank: Vec<u32> = (0..count)
        .map(|c| {
            members_of(c)
                .iter()
                .map(|&member| rank[member as usize])
                .min()
                .filter(|&position| position != UNRANKED)
                .unwrap_or(0)
        })
        .collect();
    let mut predecessors = vec![0_usize; count];
    for (node, &from) in component.iter().enumerate() {
        for &to in edges_of(dense(node)) {
            let target = component[to as usize];
            if target != from {
                predecessors[target as usize] += 1;
            }
        }
    }
    let mut ready: BinaryHeap<Reverse<(u32, u32)>> = (0..count)
        .filter(|&c| predecessors[c] == 0)
        .map(|c| Reverse((first_rank[c], dense(c))))
        .collect();
    let mut order = Vec::with_capacity(objects.len());
    let mut ranks = Vec::new();
    while let Some(Reverse((_, c))) = ready.pop() {
        ranks.clear();
        ranks.extend(
            members_of(c as usize)
                .iter()
                .map(|&member| rank[member as usize])
                .filter(|&position| position != UNRANKED),
        );
        ranks.sort_unstable();
        order.extend(ranks.iter().map(|&position| objects[position as usize]));
        for &member in members_of(c as usize) {
            for &to in edges_of(member) {
                let target = component[to as usize];
                if target != c {
                    predecessors[target as usize] -= 1;
                    if predecessors[target as usize] == 0 {
                        ready.push(Reverse((first_rank[target as usize], target)));
                    }
                }
            }
        }
    }
    order
}

/// The rank of an object that is not one of [`referrers_first`]'s `objects`, and the
/// component of an object still on [`Tarjan::stack`]: never a dense index ([`dense`]).
const UNRANKED: u32 = u32::MAX;

/// See [`UNRANKED`].
const OPEN: u32 = u32::MAX;

/// `n` as a dense object, component or rank index.
///
/// # Panics
/// When a finalizer graph has `u32::MAX` objects or more (at least 64 GiB of heap).
fn dense(n: usize) -> u32 {
    u32::try_from(n)
        .ok()
        .filter(|&n| n != u32::MAX)
        .expect("a finalizer graph has fewer than 2**32 - 1 objects")
}

/// Hashes object addresses for the finalizer graph walks with one multiplication: objects are
/// 16-byte aligned, so the low four bits carry nothing, and hash tables use the top bits.
#[derive(Default)]
struct AddrHasher(u64);

impl Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(byte)).wrapping_mul(ADDR_MULTIPLIER);
        }
    }

    fn write_usize(&mut self, value: usize) {
        self.0 = (self.0 ^ (value as u64 >> 4)).wrapping_mul(ADDR_MULTIPLIER);
    }
}

/// The golden-ratio multiplier of Fibonacci hashing.
const ADDR_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// A map keyed by object, hashed by address.
type AddrMap<V> = HashMap<NonNull<GcHeader>, V, BuildHasherDefault<AddrHasher>>;
/// A set of objects, hashed by address.
type AddrSet = HashSet<NonNull<GcHeader>, BuildHasherDefault<AddrHasher>>;

/// The strongly connected components of the graph a `children` function spans from the
/// objects [`Self::visit`] is given, by Tarjan's algorithm without recursion, over dense
/// object indices (visiting order). Roots are visited in order and children in the order
/// given, so the result is deterministic. Each object's children are listed once, when it is
/// first visited; the lists of the open depth-first frames share one stack.
struct Tarjan {
    /// The index of every visited object.
    ids: AddrMap<u32>,
    /// Per object: the smallest index reachable through its subtree and back edges.
    low: Vec<u32>,
    /// Per object: its component, or [`OPEN`] while it is on [`Self::stack`].
    component: Vec<u32>,
    /// Per object: where its children's indices start in [`Self::edges`] (the end is the next
    /// object's start, or the length).
    edge_start: Vec<usize>,
    /// The children's indices, object after object, each in trace order.
    edges: Vec<u32>,
    /// The visited objects not in a component yet.
    stack: Vec<u32>,
    /// The open depth-first frames, innermost last.
    frames: Vec<Frame>,
    /// The children of the open frames, the innermost frame's last.
    pending: Vec<NonNull<GcHeader>>,
    /// The members of the components, component after component, in completion order (a
    /// component completes after every component it reaches).
    members: Vec<u32>,
    /// Per component, and one past the last: where its members start in [`Self::members`].
    component_start: Vec<usize>,
}

/// One open depth-first frame of [`Tarjan`].
#[derive(Clone, Copy)]
struct Frame {
    /// The object's index.
    node: u32,
    /// Where its children start in [`Tarjan::pending`].
    first: usize,
    /// How many of them were followed.
    next: usize,
    /// How many there are.
    count: usize,
}

impl Default for Tarjan {
    fn default() -> Self {
        Self {
            ids: AddrMap::default(),
            low: Vec::new(),
            component: Vec::new(),
            edge_start: Vec::new(),
            edges: Vec::new(),
            stack: Vec::new(),
            frames: Vec::new(),
            pending: Vec::new(),
            members: Vec::new(),
            component_start: vec![0],
        }
    }
}

impl Tarjan {
    /// Visits `root` and everything it reaches that was not visited yet, completing their
    /// components.
    fn visit(
        &mut self,
        root: NonNull<GcHeader>,
        children: &mut impl FnMut(NonNull<GcHeader>, &mut Vec<NonNull<GcHeader>>),
    ) {
        if self.ids.contains_key(&root) {
            return;
        }
        self.open(root, children);
        while let Some(&frame) = self.frames.last() {
            if frame.next < frame.count {
                let top = self.frames.len() - 1;
                self.frames[top].next += 1;
                let successor = self.pending[frame.first + frame.next];
                let edge = self.edge_start[frame.node as usize] + frame.next;
                let known = self.ids.get(&successor).copied();
                let child = match known {
                    Some(child) => {
                        if self.component[child as usize] == OPEN {
                            let low = &mut self.low[frame.node as usize];
                            *low = (*low).min(child);
                        }
                        child
                    }
                    None => self.open(successor, children),
                };
                self.edges[edge] = child;
                continue;
            }
            self.frames.pop();
            self.pending.truncate(frame.first);
            let low = self.low[frame.node as usize];
            if let Some(parent) = self.frames.last() {
                let parent_low = &mut self.low[parent.node as usize];
                *parent_low = (*parent_low).min(low);
            }
            if low == frame.node {
                let id = dense(self.component_start.len() - 1);
                while let Some(member) = self.stack.pop() {
                    self.component[member as usize] = id;
                    self.members.push(member);
                    if member == frame.node {
                        break;
                    }
                }
                self.component_start.push(self.members.len());
            }
        }
    }

    /// Gives `object` the next index, lists its children and opens its frame; returns the
    /// index.
    fn open(
        &mut self,
        object: NonNull<GcHeader>,
        children: &mut impl FnMut(NonNull<GcHeader>, &mut Vec<NonNull<GcHeader>>),
    ) -> u32 {
        let node = dense(self.low.len());
        self.ids.insert(object, node);
        self.low.push(node);
        self.component.push(OPEN);
        self.stack.push(node);
        let first = self.pending.len();
        children(object, &mut self.pending);
        let count = self.pending.len() - first;
        self.edge_start.push(self.edges.len());
        self.edges.resize(self.edges.len() + count, OPEN);
        self.frames.push(Frame {
            node,
            first,
            next: 0,
            count,
        });
        node
    }
}

#[cfg(test)]
mod tests {
    use core::cmp::Reverse;
    use core::ptr::NonNull;
    use std::collections::BinaryHeap;

    use abi::GcHeader;

    use super::{AddrMap, referrers_first};

    /// The ordering as it was before the flat arrays (x2-w25: hash maps, one vector per
    /// component and per frame, children traced twice), kept to check that the order is the
    /// same.
    fn old_referrers_first(
        objects: &[NonNull<GcHeader>],
        children: impl Fn(NonNull<GcHeader>) -> Vec<NonNull<GcHeader>>,
    ) -> Vec<NonNull<GcHeader>> {
        let rank: AddrMap<usize> = objects
            .iter()
            .enumerate()
            .map(|(rank, &object)| (object, rank))
            .collect();
        let components = old_strongly_connected(objects, &children);
        let mut component_of = AddrMap::default();
        for (component, members) in components.iter().enumerate() {
            for &member in members {
                component_of.insert(member, component);
            }
        }
        let mut successors = vec![Vec::new(); components.len()];
        let mut predecessors = vec![0_usize; components.len()];
        for (component, members) in components.iter().enumerate() {
            for &member in members {
                for child in children(member) {
                    let target = component_of[&child];
                    if target != component {
                        successors[component].push(target);
                        predecessors[target] += 1;
                    }
                }
            }
        }
        let first_rank = |component: usize| {
            components[component]
                .iter()
                .filter_map(|member| rank.get(member).copied())
                .min()
                .unwrap_or(0)
        };
        let mut ready: BinaryHeap<Reverse<(usize, usize)>> = (0..components.len())
            .filter(|&component| predecessors[component] == 0)
            .map(|component| Reverse((first_rank(component), component)))
            .collect();
        let mut order = Vec::with_capacity(objects.len());
        while let Some(Reverse((_, component))) = ready.pop() {
            let mut members: Vec<(usize, NonNull<GcHeader>)> = components[component]
                .iter()
                .filter_map(|&member| rank.get(&member).map(|&rank| (rank, member)))
                .collect();
            members.sort_unstable_by_key(|&(rank, _)| rank);
            order.extend(members.into_iter().map(|(_, member)| member));
            for &target in &successors[component] {
                predecessors[target] -= 1;
                if predecessors[target] == 0 {
                    ready.push(Reverse((first_rank(target), target)));
                }
            }
        }
        order
    }

    /// Tarjan's bookkeeping for one visited object (old version).
    struct OldVisit {
        index: usize,
        low: usize,
        on_stack: bool,
    }

    /// One depth-first frame (old version).
    struct OldFrame {
        object: NonNull<GcHeader>,
        successors: Vec<NonNull<GcHeader>>,
        next: usize,
    }

    /// The strongly connected components (old version).
    fn old_strongly_connected(
        roots: &[NonNull<GcHeader>],
        mut successors: impl FnMut(NonNull<GcHeader>) -> Vec<NonNull<GcHeader>>,
    ) -> Vec<Vec<NonNull<GcHeader>>> {
        let mut visits: AddrMap<OldVisit> = AddrMap::default();
        let mut stack = Vec::new();
        let mut frames: Vec<OldFrame> = Vec::new();
        let mut components = Vec::new();
        let mut open = |object: NonNull<GcHeader>,
                        visits: &mut AddrMap<OldVisit>,
                        stack: &mut Vec<NonNull<GcHeader>>,
                        frames: &mut Vec<OldFrame>| {
            let index = visits.len();
            visits.insert(
                object,
                OldVisit {
                    index,
                    low: index,
                    on_stack: true,
                },
            );
            stack.push(object);
            frames.push(OldFrame {
                object,
                successors: successors(object),
                next: 0,
            });
        };
        for &root in roots {
            if visits.contains_key(&root) {
                continue;
            }
            open(root, &mut visits, &mut stack, &mut frames);
            while let Some(frame) = frames.last_mut() {
                if let Some(&successor) = frame.successors.get(frame.next) {
                    frame.next += 1;
                    let object = frame.object;
                    match visits.get(&successor) {
                        None => open(successor, &mut visits, &mut stack, &mut frames),
                        Some(visit) if visit.on_stack => {
                            let index = visit.index;
                            let current =
                                visits.get_mut(&object).expect("open objects are visited");
                            current.low = current.low.min(index);
                        }
                        Some(_) => {}
                    }
                    continue;
                }
                let object = frame.object;
                frames.pop();
                let (index, low) = {
                    let visit = &visits[&object];
                    (visit.index, visit.low)
                };
                if let Some(parent) = frames.last() {
                    let parent = visits
                        .get_mut(&parent.object)
                        .expect("open objects are visited");
                    parent.low = parent.low.min(low);
                }
                if low == index {
                    let mut component = Vec::new();
                    while let Some(member) = stack.pop() {
                        visits
                            .get_mut(&member)
                            .expect("stacked objects are visited")
                            .on_stack = false;
                        component.push(member);
                        if member == object {
                            break;
                        }
                    }
                    components.push(component);
                }
            }
        }
        components
    }

    /// `SplitMix64`: the graphs are the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        /// A number below `n` (which is not zero).
        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).expect("below n")
        }
    }

    /// The stand-in address of graph node `index`: aligned like an object, never read.
    fn node(index: usize) -> NonNull<GcHeader> {
        NonNull::new(core::ptr::without_provenance_mut((index + 1) * 16)).expect("not null")
    }

    /// The graph node of a stand-in address.
    fn index_of(object: NonNull<GcHeader>) -> usize {
        object.addr().get() / 16 - 1
    }

    /// The old and the new order of `roots` over the graph whose node `i` refers to
    /// `edges[i]`, in that order.
    fn both_orders(edges: &[Vec<usize>], roots: &[usize]) -> (Vec<usize>, Vec<usize>) {
        let objects: Vec<NonNull<GcHeader>> = roots.iter().map(|&root| node(root)).collect();
        let old = old_referrers_first(&objects, |object| {
            edges[index_of(object)]
                .iter()
                .map(|&child| node(child))
                .collect()
        });
        let new = referrers_first(&objects, |object, out| {
            out.extend(edges[index_of(object)].iter().map(|&child| node(child)));
        });
        (
            old.into_iter().map(index_of).collect(),
            new.into_iter().map(index_of).collect(),
        )
    }

    #[test]
    fn random_graphs_keep_the_old_order() {
        let mut rng = Rng(0x5eed_f1a1_2e00_0001);
        for round in 0..3000 {
            let n = 1 + if round % 50 == 0 {
                rng.below(400)
            } else {
                rng.below(40)
            };
            let mut edges = vec![Vec::new(); n];
            for (from, list) in edges.iter_mut().enumerate() {
                for _ in 0..rng.below(5) {
                    let rare = rng.below(4) == 0;
                    let to = match round % 5 {
                        // Anything: cycles and self-loops.
                        0 => rng.below(n),
                        // Forward edges only (and self-loops): a DAG of shared children.
                        1 => from + rng.below(n - from),
                        // A chain with back edges.
                        2 if rare => rng.below(from + 1),
                        2 => (from + 1) % n,
                        // Few popular children.
                        3 => rng.below(1 + n / 8),
                        // Self-loops often.
                        _ if rare => from,
                        _ => rng.below(n),
                    };
                    list.push(to);
                    if rng.below(6) == 0 {
                        // The same child twice.
                        list.push(to);
                    }
                }
            }
            let mut roots: Vec<usize> = (0..n).filter(|_| rng.below(3) != 0).collect();
            for i in (1..roots.len()).rev() {
                let j = rng.below(i + 1);
                roots.swap(i, j);
            }
            if roots.is_empty() {
                roots.push(rng.below(n));
            }
            let (old, new) = both_orders(&edges, &roots);
            assert_eq!(old, new, "round {round}: edges {edges:?}, roots {roots:?}");
            assert_eq!(new.len(), roots.len());
        }
    }

    #[test]
    fn objects_in_between_do_not_delay_what_they_lead_to() {
        // 0 refers to 2 through 1 (not one of the objects), 3 is unrelated: 2 is free once 0
        // went and comes before 3, which was registered after it.
        let edges = vec![vec![1], vec![2], Vec::new(), Vec::new()];
        let (old, new) = both_orders(&edges, &[0, 2, 3]);
        assert_eq!(new, [0, 2, 3]);
        assert_eq!(old, new);
    }

    #[test]
    fn deep_chains_keep_the_old_order() {
        let n = 20_000;
        for closed in [false, true] {
            let mut edges: Vec<Vec<usize>> = (0..n)
                .map(|i| if i + 1 < n { vec![i + 1] } else { Vec::new() })
                .collect();
            if closed {
                edges[n - 1].push(0);
            }
            let roots: Vec<usize> = (0..n).step_by(7).rev().collect();
            let (old, new) = both_orders(&edges, &roots);
            assert_eq!(old, new, "closed {closed}");
            assert_eq!(new.len(), roots.len());
        }
    }
}
