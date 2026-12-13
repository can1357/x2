//! Per-thread registries keyed by `static` keys: runtime types created after bootstrap
//! ([`TypeKey`]) and per-interpreter values of native modules ([`StateKey`]).
//!
//! Types that are not `objects::BuiltinType`s — the vm's own (`traceback`, `frame`), the
//! handler packages' (`coroutine_wrapper`, the async-generator protocol objects, `Template`,
//! `Interpolation`, …) and other crates' (the builtins crate's iterator, I/O and typing types)
//! — are created once per thread by an install function and then needed again: by native
//! methods to make instances, by handlers for exactness checks. Values a native module keeps
//! per interpreter outside its module object (the current `contextvars` context, …) are the
//! same kind of thing. Each has a key, a `static` declared by the code that owns it:
//!
//! ```ignore
//! pub static COROUTINE_WRAPPER: TypeKey = TypeKey::new("coroutine_wrapper");
//! vm.register_type(&COROUTINE_WRAPPER, ty);                 // install time
//! let ty = vm.registered_type(&COROUTINE_WRAPPER);          // O(1) afterwards
//!
//! pub static CURRENT_CONTEXT: StateKey = StateKey::new("_contextvars.current");
//! vm.set_state(&CURRENT_CONTEXT, context);
//! let context = vm.state(&CURRENT_CONTEXT);                 // UNBOUND until set
//! ```
//!
//! A key gets a process-wide slot number the first time any thread uses it (types and states
//! number separately); every thread stores its own value at that slot (`VmThread`), so
//! lookup is one atomic load and one indexed load, and the key space is open: any crate can
//! declare keys without the vm knowing them. Both tables are GC roots.

use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

/// The next type slot number to hand out, plus one (0 marks an unassigned key).
static NEXT_TYPE_SLOT: AtomicU32 = AtomicU32::new(1);
/// The next state slot number to hand out, plus one.
static NEXT_STATE_SLOT: AtomicU32 = AtomicU32::new(1);
/// The next per-thread state slot number to hand out, plus one.
static NEXT_THREAD_SLOT: AtomicU32 = AtomicU32::new(1);

/// The keys holding the type slots handed out, by slot: their [`KeySlot`]'s address (a
/// static), for heap images (ADR 0213), which record values by key, not by slot number.
static TYPE_KEYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// [`TYPE_KEYS`] for state slots.
static STATE_KEYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// [`TYPE_KEYS`] for per-thread state slots.
static THREAD_KEYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The three slot spaces of the registry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SlotSpace {
    /// [`TypeKey`]s.
    Types,
    /// Per-interpreter [`StateKey`]s.
    States,
    /// Per-thread [`StateKey`]s.
    Threads,
}

impl SlotSpace {
    fn tables(self) -> (&'static AtomicU32, &'static Mutex<Vec<usize>>) {
        match self {
            Self::Types => (&NEXT_TYPE_SLOT, &TYPE_KEYS),
            Self::States => (&NEXT_STATE_SLOT, &STATE_KEYS),
            Self::Threads => (&NEXT_THREAD_SLOT, &THREAD_KEYS),
        }
    }

    /// The address of the key slot that owns `slot`, if one was handed out.
    pub(crate) fn key_of(self, slot: usize) -> Option<usize> {
        let keys = self.tables().1.lock().unwrap_or_else(PoisonError::into_inner);
        keys.get(slot).copied().filter(|&address| address != 0)
    }

    /// The slot of the key slot at `address`, assigning one on first use: how a restored heap
    /// image places a value recorded under a key.
    ///
    /// # Safety
    /// `address` is the address of a key's [`KeySlot`] in this space, a `static` of this
    /// process.
    pub(crate) unsafe fn slot_of(self, address: usize) -> usize {
        // SAFETY: the caller guarantees a live static key slot of this space.
        let slot = unsafe { &*core::ptr::with_exposed_provenance::<KeySlot>(address) };
        slot.assign(self)
    }
}

/// The state keys whose values belong to each thread rather than to the interpreter
/// (docs/design/threads.md §3.3): the current `contextvars` context and the C API's saved
/// ones, the frame objects of the thread's live frames, the lazy-import placeholders the
/// thread is resolving, the Python and JavaScript event loops, the JavaScript construct
/// registers (`js_runtime::new_target`), and the trace layer's per-thread state. Named here
/// so the declaring files stay as they are.
const PER_THREAD: [&str; 12] = [
    "contextvars.context",
    "contextvars.capi_previous",
    "traceback.live_frames",
    "traceback.cont_frame_objects",
    "import.lazy_resolving",
    "asyncio.running_loop",
    "asyncio.running_task",
    "js.host",
    "js.asyncio_loop",
    "js.new_target.callee",
    "js.new_target.target",
    "trace.roots",
];

/// Whether `a` and `b` are the same text (usable in `const` declarations).
const fn same_text(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut index = 0;
    while index < a.len() {
        if a[index] != b[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether the key named `name` is per thread ([`PER_THREAD`]).
const fn per_thread(name: &str) -> bool {
    let mut index = 0;
    while index < PER_THREAD.len() {
        if same_text(PER_THREAD[index], name) {
            return true;
        }
        index += 1;
    }
    false
}

/// A key's process-wide slot number, assigned on first use.
#[derive(Debug)]
struct KeySlot(AtomicU32);

impl KeySlot {
    /// Unassigned.
    const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// The slot, if assigned.
    #[inline(always)]
    fn get(&self) -> Option<usize> {
        match self.0.load(Ordering::Acquire) {
            0 => None,
            assigned => Some(assigned as usize - 1),
        }
    }

    /// The slot, taking the next number of `space` on first use (a lost race wastes a
    /// number, harmlessly) and recording which key owns it.
    fn assign(&self, space: SlotSpace) -> usize {
        if let Some(slot) = self.get() {
            return slot;
        }
        let (next, keys) = space.tables();
        let fresh = next.fetch_add(1, Ordering::Relaxed);
        match self
            .0
            .compare_exchange(0, fresh, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                let slot = fresh as usize - 1;
                let mut keys = keys.lock().unwrap_or_else(PoisonError::into_inner);
                if keys.len() <= slot {
                    keys.resize(slot + 1, 0);
                }
                keys[slot] = core::ptr::from_ref(self).expose_provenance();
                slot
            }
            Err(assigned) => assigned as usize - 1,
        }
    }
}

/// Names a type registered with `VmThread::register_type`; declare one `static` per type,
/// next to the code that creates it.
#[derive(Debug)]
pub struct TypeKey {
    /// For diagnostics: the type's `__qualname__` by convention.
    name: &'static str,
    /// The process-wide slot.
    slot: KeySlot,
}

impl TypeKey {
    /// A key with no slot yet.
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            slot: KeySlot::new(),
        }
    }

    /// The name given at declaration.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The key's slot, if any thread registered it.
    #[inline(always)]
    pub(crate) fn slot(&self) -> Option<usize> {
        self.slot.get()
    }

    /// The key's slot, assigning the next free one on first use.
    pub(crate) fn assign_slot(&self) -> usize {
        self.slot.assign(SlotSpace::Types)
    }
}

/// Names a per-interpreter value of a native module (`VmThread::state`/`set_state`); declare
/// one `static` per value, next to the code that owns it.
///
/// A few keys hold one value per
/// thread instead ([`Self::is_per_thread`]).
#[derive(Debug)]
pub struct StateKey {
    /// For diagnostics: `module.purpose` by convention.
    name: &'static str,
    /// The process-wide slot.
    slot: KeySlot,
    /// Whether each thread keeps its own value.
    per_thread: bool,
}

impl StateKey {
    /// A key with no slot yet.
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            slot: KeySlot::new(),
            per_thread: per_thread(name),
        }
    }

    /// Whether each thread keeps its own value under this key (the interpreter's table holds
    /// the others).
    #[inline(always)]
    pub const fn is_per_thread(&self) -> bool {
        self.per_thread
    }

    /// The name given at declaration.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The key's slot, if any thread set it.
    #[inline(always)]
    pub(crate) fn slot(&self) -> Option<usize> {
        self.slot.get()
    }

    /// The key's slot, assigning the next free one on first use.
    pub(crate) fn assign_slot(&self) -> usize {
        if self.per_thread {
            self.slot.assign(SlotSpace::Threads)
        } else {
            self.slot.assign(SlotSpace::States)
        }
    }
}
