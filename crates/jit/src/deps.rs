//! Trace dependencies: invalidation instead of version guards (docs/contracts/jit.md §16,
//! ADR 0085).
//!
//! A recording that relies on a class, a dict's keys or a function staying as they are now
//! registers the object here ([`depend`]) instead of comparing its version in machine code,
//! where an invalidation closes every way into that code ([`Entry`]): from the start of a
//! root trace, a loop's included (an invalidation patches its entry into a jump to exit 0),
//! or of a side trace linked into its parent's exit stub (an invalidation unlinks it), up to
//! the first call that may store or run Python (`CALLS` with those effects, `CALLG`). Past
//! that call, and in side traces entered through a fast exit block's tail, the recorder
//! guards versions as before, and a loop root that recorded such a call guards each version it
//! depends on again at its header (`Recorder::recheck_dependencies`): code the trace called
//! may have changed the object, and nothing but a guard sees that while the trace runs (the
//! next iteration's uses before its first call). Other threads, signals and finalizers act
//! only at polls and exits, which leave the trace; re-entry meets the patched entry.
//!
//! When an object changes, the runtime's dependency hook ([`on_change`], installed as
//! `Rt::set_jit_dep_hook`) reaches the engine, which takes the object's dependents from the
//! table ([`Deps::take_change`]), marks them invalid and closes them: a root trace's anchor
//! is unpatched and its entry jumps to its exit stub 0 (links from other traces leave there
//! for the interpreter), a side trace is unlinked from its parent exit. A recording whose
//! dependency changed is not installed.
//!
//! A load of an entry a dict holds (a global, a module attribute) depends on the dict's
//! *layout* only ([`depend_layout`]): a key appended without moving the other entries (a
//! lazily resolved JavaScript global such as `performance`, with its attributes; a module's
//! new attribute) is reported as [`objects::JitDepChange::EntriesKept`] and invalidates only the dependents that
//! relied on the key set (a name's absence), and a loop root that calls checks such an
//! entry again in place rather than the dict's keys version
//! (`access::guard_entries_in_place`).
//!
//! An object whose changes invalidated traces [`UNSTABLE_AFTER`] times is guarded again by
//! later recordings ([`Deps::usable`]). A flush keeps the table while flushed traces may still
//! run (one of them may link into a trace whose entry must still be patched); it goes with the
//! machine code, when no trace runs ([`Deps::release`]).

use core::cell::RefCell;
use core::ptr::NonNull;
use fast_hash::{FastMap, FastSet};

use abi::{GcHeader, Value};
use objects::dict::{self, Dict};
use objects::layout::object_of;
use objects::{Gc, Rt};
use vm::state::VmThread;

use crate::engine::Engine;
use crate::helpers::ir_ok;
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::{RecResult, Recorder};
use crate::trace::Abort;

/// Why an install is refused when a dependency of its recording (or its parent) changed,
/// and the penalty reason of an invalidated root trace's anchor.
pub const DEP_CHANGED: Abort = Abort("dependency changed");

/// Invalidations caused by one object after which recordings guard it instead.
pub const UNSTABLE_AFTER: u8 = 2;

/// The id the recording in progress registers its dependencies under (trace ids start at 1).
const PENDING: u32 = 0;

/// The tag of a *layout* dependency on a dict, registered under the dict's address with
/// this bit set (heap objects are word-aligned): the trace loads entries that were present
/// at their indices ([`depend_layout`]) and does not rely on any key being absent. A key
/// appended or a key's attributes changed without moving any entry
/// ([`objects::JitDepChange::EntriesKept`]) leaves such dependents valid; every other change
/// of the dict invalidates them too.
const LAYOUT: usize = 1;

/// How a recording's entry is closed when one of its dependencies changes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Entry {
    /// It is not: the recording guards every version (a side trace entered through a fast
    /// exit block's tail).
    #[default]
    Checked,
    /// A root trace (with or without a loop): its entry is patched into a jump to exit 0,
    /// which must be its first instruction's snapshot (nothing ran before it) and restore
    /// nothing.
    Patched,
    /// A side trace linked into its parent's exit stub: it is unlinked.
    Unlinked,
}

/// The dependency table of one engine.
#[derive(Debug)]
pub struct Deps {
    /// The table.
    inner: RefCell<Inner>,
}

/// The mutable part of [`Deps`].
#[derive(Debug, Default)]
struct Inner {
    /// Dependent traces (ids, [`PENDING`] for the recording) by object address.
    dependents: FastMap<usize, Vec<u32>>,
    /// Installed traces invalidated since the last release.
    invalid: FastSet<u32>,
    /// The objects the recording depends on.
    pending_objects: Vec<usize>,
    /// Whether one of the recording's dependencies changed (or a flush came).
    pending_invalid: bool,
    /// How the recording's entry is closed by an invalidation.
    entry: Entry,
    /// Invalidations caused so far, by object address (kept across flushes).
    changes: FastMap<usize, u8>,
}

impl Deps {
    /// An empty dependency table.
    pub fn new() -> Self {
        Self {
            inner: RefCell::new(Inner::default()),
        }
    }

    /// Whether a recording may depend on the object at `object` (not unstable).
    pub fn usable(&self, object: usize) -> bool {
        self.inner
            .borrow()
            .changes
            .get(&object)
            .is_none_or(|&count| count < UNSTABLE_AFTER)
    }

    /// Registers that the recording depends on the object at `object`.
    pub fn add(&self, object: usize) {
        let mut inner = self.inner.borrow_mut();
        if inner.pending_objects.contains(&object) {
            return;
        }
        inner.pending_objects.push(object);
        inner.dependents.entry(object).or_default().push(PENDING);
    }

    /// A recording starts whose entry an invalidation closes as `entry` says: the previous
    /// recording's registrations (never installed) go.
    pub fn begin(&self, entry: Entry) {
        let mut inner = self.inner.borrow_mut();
        inner.entry = entry;
        inner.pending_invalid = false;
        let objects = core::mem::take(&mut inner.pending_objects);
        for object in objects {
            inner.drop_dependent(object, PENDING);
        }
    }

    /// Seeds a replacement with the dependencies of a still-valid installed root.
    ///
    /// False when the original trace was invalidated or the table is busy.
    pub(crate) fn begin_replacement(&self, id: u32) -> bool {
        let Ok(mut inner) = self.inner.try_borrow_mut() else {
            return false;
        };
        if inner.invalid.contains(&id) {
            return false;
        }
        let objects = core::mem::take(&mut inner.pending_objects);
        for object in objects {
            inner.drop_dependent(object, PENDING);
        }
        inner.entry = Entry::Patched;
        inner.pending_invalid = false;
        let Inner { dependents, pending_objects, .. } = &mut *inner;
        for (&object, ids) in dependents.iter_mut() {
            if ids.contains(&id) {
                ids.push(PENDING);
                pending_objects.push(object);
            }
        }
        true
    }

    /// How the recording's entry is closed by an invalidation (see [`Self::begin`]).
    pub fn entry(&self) -> Entry {
        self.inner.borrow().entry
    }

    /// Whether every dependency of the recording is unchanged since it registered it (else
    /// its trace must not be installed).
    pub fn pending_valid(&self) -> bool {
        !self.inner.borrow().pending_invalid
    }

    /// Whether trace `id` is not invalidated.
    pub fn valid(&self, id: u32) -> bool {
        !self.inner.borrow().invalid.contains(&id)
    }

    /// The recording was installed as trace `id`: its registrations become the trace's.
    pub fn adopt(&self, id: u32) {
        let mut inner = self.inner.borrow_mut();
        let objects = core::mem::take(&mut inner.pending_objects);
        for object in objects {
            if let Some(ids) = inner.dependents.get_mut(&object) {
                for dependent in ids.iter_mut().filter(|dependent| **dependent == PENDING) {
                    *dependent = id;
                }
            }
        }
    }

    /// Whether the dependency table can be updated by an introspection flush.
    pub(crate) fn can_flush(&self) -> bool {
        self.inner.try_borrow_mut().is_ok()
    }

    /// The object at `object` changed as `change` says: marks the dependents that change
    /// affects (and the recording) invalid, counts the change and returns the ids of the
    /// installed ones. A change of a dict that keeps its entries (`EntriesKept`) affects only its
    /// key-set dependents; any other change also its layout dependents ([`LAYOUT`]).
    pub fn take_change(&self, object: usize, change: objects::JitDepChange) -> Vec<u32> {
        let mut ids = self.take(object);
        if change == objects::JitDepChange::Changed {
            for id in self.take(object | LAYOUT) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// The registrations under `key` (an object's address, [`LAYOUT`]-tagged or not) are
    /// out of date: marks them (and the recording) invalid, counts the change against the
    /// object and returns the ids of the installed dependents.
    pub fn take(&self, key: usize) -> Vec<u32> {
        let mut inner = self.inner.borrow_mut();
        if inner.dependents.is_empty() {
            return Vec::new();
        }
        let Some(ids) = inner.dependents.remove(&key) else {
            return Vec::new();
        };
        let count = inner.changes.entry(key & !LAYOUT).or_insert(0);
        *count = count.saturating_add(1);
        let mut installed = Vec::with_capacity(ids.len());
        for id in ids {
            if id == PENDING {
                inner.pending_invalid = true;
            } else if inner.invalid.insert(id) {
                installed.push(id);
            }
        }
        installed
    }

    /// Every trace goes (a flush): a recording that registered dependencies is not
    /// installed (one with none, or no recording at all, is not affected). The table stays
    /// until [`Self::release`]: a flushed trace still on the native stack may link into
    /// another one, whose changes must still close its entry.
    pub fn flush(&self) {
        let mut inner = self.inner.borrow_mut();
        if !inner.pending_objects.is_empty() {
            inner.pending_invalid = true;
        }
    }

    /// Forgets the installed traces (their machine code is freed: none runs).
    pub fn release(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.invalid.clear();
        inner.dependents.retain(|_, ids| {
            ids.retain(|&id| id == PENDING);
            !ids.is_empty()
        });
    }

    /// Objects with at least one dependent (the recording included).
    pub fn watched(&self) -> usize {
        self.inner.borrow().dependents.len()
    }
}

impl Inner {
    /// Removes one registration of `id` on `object`.
    fn drop_dependent(&mut self, object: usize, id: u32) {
        if let Some(ids) = self.dependents.get_mut(&object) {
            ids.retain(|&dependent| dependent != id);
            if ids.is_empty() {
                self.dependents.remove(&object);
            }
        }
    }
}

/// Makes the recording depend on the heap object `object` staying as it is now.
///
/// The object is a class, a dict's keys, a function or an initialized `const` binding's
/// cell (stores from outside the bytecode report it, `vm::cell::set_external`). That happens when the engine allows
/// it and an invalidation closes
/// every way into the code being recorded (module docs): roots and registers the object and
/// marks a dict for keys reports. False when the caller must guard the version instead. The
/// caller has checked that the version it would guard is current.
///
/// # Errors
/// As [`Recorder::kobj`].
pub fn depend(rec: &mut Recorder, object: Value) -> RecResult<bool> {
    depend_as(rec, object, 0)
}

/// [`depend`] on the dict `dict` (a dict value) for loads of entries that are present only: the trace
/// reads them at their current indices and relies on no key being absent (a global the
/// frame's own globals hold). An appended key leaves such a trace valid ([`LAYOUT`]).
///
/// # Errors
/// As [`Recorder::kobj`].
pub fn depend_layout(rec: &mut Recorder, dict: Value) -> RecResult<bool> {
    depend_as(rec, dict, LAYOUT)
}

/// [`depend`], registered under the object's address with `tag`.
fn depend_as(rec: &mut Recorder, object: Value, tag: usize) -> RecResult<bool> {
    if !rec.allows_dependencies() {
        return Ok(false);
    }
    let Some(header) = object_of(object) else {
        return Ok(false);
    };
    // SAFETY: the recording's thread is live and has its engine registered for the
    // recording's life; only the engine reference is used.
    let Some(engine) = (unsafe { Engine::of(VmThread::from_thread(rec.st().th)) }) else {
        return Ok(false);
    };
    let deps = engine.deps();
    let address = header.as_ptr().addr();
    let ir = rec.ir();
    let called = ir.chain(IrOp::CALLG).0 != 0 || ir.chain(IrOp::CALLS).0 != 0;
    let closed = match deps.entry() {
        Entry::Checked => false,
        Entry::Unlinked => true,
        Entry::Patched => ir
            .snaps()
            .first()
            .is_some_and(|exit0| exit0.ins == IrRef::FIRST && exit0.depth == 0 && exit0.nent == 0),
    };
    if called || !closed || !deps.usable(address) {
        return Ok(false);
    }
    rec.kobj(object)?;
    if let Some(dict) = Gc::<Dict>::downcast(object) {
        dict::watch_keys_for_jit(dict);
    }
    deps.add(address | tag);
    Ok(true)
}

/// Guards that the constant heap object `object` still has version `version`.
///
/// `constant` is its constant; the version field `field` (`type.version`,
/// `func.version`) reads `current` now. Nothing when the trace may depend on the object ([`depend`]), else
/// `FLOAD field == K32`.
///
/// # Errors
/// As [`Recorder::emit`].
pub fn guard_version(
    rec: &mut Recorder,
    object: Value,
    constant: IrRef,
    field: Field,
    version: u32,
    current: u32,
) -> RecResult<()> {
    if version != 0 && current == version && depend(rec, object)? {
        rec.note_dependency(constant, field, version);
        return Ok(());
    }
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, constant.0, field as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U32, version))?;
    rec.guard(IrOp::EQ, loaded, expected)
}

/// The runtime's dependency hook (`Rt::set_jit_dep_hook`): `object` changed as `change`
/// says, so the traces that relied on what changed are invalidated.
pub fn on_change(rt: &Rt, object: NonNull<GcHeader>, change: objects::JitDepChange) {
    // SAFETY: the hook is installed on VM-backed runtimes, holds the interpreter's GIL,
    // and uses the context only to reach the shared engine.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    // SAFETY: a registered engine is a live box owned by the interpreter.
    if let Some(engine) = unsafe { Engine::of(vm) } {
        engine.invalidate(object.as_ptr().addr(), change);
    }
}

#[cfg(test)]
mod tests {
    use super::{Deps, Entry, LAYOUT, UNSTABLE_AFTER};
    use objects::JitDepChange;

    #[test]
    fn installed_dependents_are_invalidated_once() {
        let deps = Deps::new();
        deps.begin(Entry::Unlinked);
        deps.add(0x1000);
        deps.add(0x2000);
        deps.add(0x1000);
        assert!(deps.pending_valid());
        deps.adopt(7);
        assert!(deps.valid(7));
        assert_eq!(deps.take(0x1000), vec![7]);
        assert!(!deps.valid(7));
        assert!(
            deps.take(0x1000).is_empty(),
            "the object has no dependents left"
        );
        assert!(
            deps.take(0x2000).is_empty(),
            "the trace is invalidated already"
        );
    }

    #[test]
    fn a_change_during_recording_refuses_the_install() {
        let deps = Deps::new();
        deps.begin(Entry::Patched);
        deps.add(0x1000);
        assert!(
            deps.take(0x1000).is_empty(),
            "the recording is not an installed trace"
        );
        assert!(!deps.pending_valid());
        deps.begin(Entry::Checked);
        assert!(deps.pending_valid());
        assert_eq!(deps.entry(), Entry::Checked);
    }

    #[test]
    fn aborted_recordings_leave_no_registrations() {
        let deps = Deps::new();
        deps.begin(Entry::Unlinked);
        deps.add(0x1000);
        deps.begin(Entry::Unlinked);
        assert_eq!(deps.watched(), 0);
    }

    #[test]
    fn objects_that_keep_changing_become_unstable() {
        let deps = Deps::new();
        for round in 0..u32::from(UNSTABLE_AFTER) {
            assert!(deps.usable(0x1000));
            deps.begin(Entry::Unlinked);
            deps.add(0x1000);
            deps.adopt(round + 1);
            assert_eq!(deps.take(0x1000), vec![round + 1]);
        }
        assert!(!deps.usable(0x1000));
        assert!(deps.usable(0x2000));
    }

    #[test]
    fn a_flush_without_registrations_refuses_nothing() {
        let deps = Deps::new();
        deps.flush();
        assert!(deps.pending_valid(), "no recording has begun");
        deps.begin(Entry::Checked);
        deps.flush();
        assert!(deps.pending_valid(), "the recording registered nothing");
    }

    #[test]
    fn flush_keeps_the_table_until_release() {
        let deps = Deps::new();
        deps.begin(Entry::Unlinked);
        deps.add(0x1000);
        deps.adopt(1);
        deps.begin(Entry::Unlinked);
        deps.add(0x2000);
        deps.flush();
        assert!(
            !deps.pending_valid(),
            "a recording across a flush is not installed"
        );
        assert_eq!(deps.take(0x1000), vec![1], "flushed traces may still run");
        deps.release();
        assert!(deps.valid(1));
        deps.begin(Entry::Patched);
        assert_eq!(deps.entry(), Entry::Patched);
        assert!(deps.pending_valid());
        assert_eq!(deps.watched(), 0);
    }

    #[test]
    fn an_append_keeps_layout_dependents() {
        let deps = Deps::new();
        deps.begin(Entry::Unlinked);
        deps.add(0x1000 | LAYOUT);
        deps.adopt(7);
        deps.begin(Entry::Unlinked);
        deps.add(0x1000);
        deps.adopt(8);
        assert_eq!(deps.take_change(0x1000, JitDepChange::EntriesKept), vec![8]);
        assert!(deps.valid(7), "an entry load survives an appended key");
        assert_eq!(deps.take_change(0x1000, JitDepChange::EntriesKept), Vec::<u32>::new());
        assert!(deps.usable(0x1000), "an append that invalidated nothing more is not counted");
        assert_eq!(deps.take_change(0x1000, JitDepChange::Changed), vec![7]);
        assert!(!deps.valid(7));
        assert!(!deps.usable(0x1000), "changes count against the object, whatever their kind");
    }
}
