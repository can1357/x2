//! Test-only object kinds and a root source shared by the collector tests.

use core::cell::Cell;
use core::hint::black_box;
use core::ptr::{self, NonNull};
use core::slice;

use abi::{GcHeader, Kind, ObjKind, Value};

use crate::arena::ARENA_SIZE;
use crate::heap::{
    CollectionKind, Heap, HeapConfig, HeapStats, Liveness, RootSource, Roots, ValueStack,
};
use crate::kind::KindOps;
use crate::trace::Tracer;

/// Kind of [`Pair`] objects.
pub const PAIR: ObjKind = ObjKind::Tuple;

/// Kind of [`Node`] objects.
pub const NODE: ObjKind = ObjKind::Bytes;

/// Kind of [`Holder`] objects.
pub const HOLDER: ObjKind = ObjKind::List;

/// Slots in the test value stack.
pub const STACK_SLOTS: usize = 16;

/// Mask that hides an address from the conservative scan: the hidden word is neither below
/// `2**47` nor a NaN-boxed heap value.
const HIDE: usize = 0x5555 << 48;

/// An object holding two values.
#[repr(C)]
pub struct Pair {
    /// The object header.
    pub header: GcHeader,
    /// First field.
    pub first: Value,
    /// Second field.
    pub second: Value,
}

/// An object holding one value and owning a byte buffer outside the heap.
#[repr(C)]
pub struct Node {
    /// The object header.
    pub header: GcHeader,
    /// A traced value.
    pub link: Value,
    /// Start of the owned buffer, from a `Box<[u8]>`.
    pub buffer: *mut u8,
    /// Length of the owned buffer.
    pub len: usize,
}

thread_local! {
    /// Nodes whose buffers this thread has released.
    static RELEASED_NODES: Cell<usize> = const { Cell::new(0) };
}

/// Nodes released on the calling thread so far.
pub fn released_nodes() -> usize {
    RELEASED_NODES.get()
}

unsafe fn trace_pair(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: registered for `PAIR` objects only.
    let pair = unsafe { object.cast::<Pair>().as_ref() };
    tracer.value(pair.first);
    tracer.value(pair.second);
}

const unsafe fn size_pair(_: NonNull<GcHeader>) -> usize {
    size_of::<Pair>()
}

unsafe fn trace_node(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: registered for `NODE` objects only.
    tracer.value(unsafe { object.cast::<Node>().as_ref() }.link);
}

const unsafe fn size_node(_: NonNull<GcHeader>) -> usize {
    size_of::<Node>()
}

/// An object keeping `len` values in a heap buffer, as a list does.
#[repr(C)]
pub struct Holder {
    /// The object header.
    pub header: GcHeader,
    /// The buffer, from `Heap::alloc_buffer`, or null.
    pub items: *mut Value,
    /// Values in use at the start of the buffer.
    pub len: usize,
}

unsafe fn trace_holder(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: registered for `HOLDER` objects only.
    let holder = unsafe { object.cast::<Holder>().as_ref() };
    tracer.buffer(holder.items);
    if !holder.items.is_null() {
        // SAFETY: the first `len` values of the buffer are initialised.
        let items = unsafe { slice::from_raw_parts(holder.items, holder.len) };
        tracer.values(&items[tracer.item_range(holder.len)]);
    }
}

const unsafe fn size_holder(_: NonNull<GcHeader>) -> usize {
    size_of::<Holder>()
}

unsafe fn release_node(object: NonNull<GcHeader>) -> usize {
    // SAFETY: registered for `NODE` objects only.
    let node = unsafe { object.cast::<Node>().as_ref() };
    // SAFETY: the buffer came from a `Box<[u8]>` of `len` bytes, and release runs once.
    drop(unsafe { Box::from_raw(ptr::slice_from_raw_parts_mut(node.buffer, node.len)) });
    RELEASED_NODES.set(RELEASED_NODES.get() + 1);
    node.len
}

/// A mutator parked while another one collects: its precise roots (its saved value stack)
/// and the words of its published native-stack range.
#[derive(Default)]
pub struct Parked {
    /// Precise roots.
    pub stack: Vec<Value>,
    /// Words of its native stack, scanned conservatively.
    pub native: Vec<usize>,
}

/// Roots of a test: a value stack, extra roots and a weak table of pairs.
#[derive(Default)]
pub struct TestRoots {
    /// The value stack; `STACK_SLOTS` long and never resized.
    pub stack: Vec<Value>,
    /// One past the last live stack slot.
    pub top: usize,
    /// One past the highest used stack slot.
    pub high_water: usize,
    /// Extra precise roots.
    pub extra: Vec<Value>,
    /// Words reported as a conservative range (another thread's parked native stack).
    pub conservative: Vec<usize>,
    /// Other mutators parked away from the heap, each reported as a thread state is.
    pub parked: Vec<Parked>,
    /// Weak references to pairs.
    pub weak: Vec<Value>,
    /// Every weak entry the hook saw: its address, whether it was live, and its first field.
    pub weak_seen: Vec<(usize, bool, Value)>,
    /// The kind of every collection whose weak sweep ran, in order.
    pub sweep_kinds: Vec<CollectionKind>,
    /// `(collections, objects_collected)` as reported to every `collection_finished` call.
    pub finished: Vec<(u64, u64)>,
}

impl RootSource for TestRoots {
    fn report(&mut self, roots: &mut Roots<'_>) {
        assert!(self.top <= self.high_water && self.high_water <= self.stack.len());
        let start = self.stack.as_mut_ptr();
        // SAFETY: `top <= high_water <= len`, so all three pointers lie in the stack buffer,
        // which nothing else borrows during the collection.
        unsafe {
            let top = start.add(self.top);
            let high_water = start.add(self.high_water);
            roots.value_stack(ValueStack {
                start,
                top,
                high_water,
            });
        }
        roots.values(&self.extra);
        let words = self.conservative.as_ptr_range();
        // SAFETY: the words are a live vector nothing writes during the collection.
        unsafe { roots.conservative(words.start.addr()..words.end.addr()) };
        for parked in &self.parked {
            roots.values(&parked.stack);
            let words = parked.native.as_ptr_range();
            // SAFETY: as above.
            unsafe { roots.conservative(words.start.addr()..words.end.addr()) };
        }
    }

    fn sweep_weak(&mut self, liveness: &Liveness<'_>) {
        self.sweep_kinds.push(liveness.kind());
        for &value in &self.weak {
            // SAFETY: weak entries are pairs, still allocated while the hook runs.
            let first = unsafe { (*value.as_ptr::<Pair>()).first };
            self.weak_seen
                .push((value.addr(), liveness.is_live(value), first));
        }
        self.weak.retain(|&value| liveness.is_live(value));
    }

    fn collection_finished(&mut self, stats: &HeapStats) {
        self.finished
            .push((stats.collections, stats.objects_collected));
    }
}

/// A heap with the test kinds registered and a [`TestRoots`] installed.
pub struct Fixture {
    /// The heap under test.
    pub heap: Heap,
    /// Owned root source, from `Box::into_raw`; reached only through this pointer.
    roots: NonNull<TestRoots>,
}

impl Fixture {
    /// A fixture whose heap uses `config`.
    pub fn new(config: HeapConfig) -> Self {
        let mut heap = Heap::new(config).expect("heap");
        let pair_ops = KindOps {
            trace: Some(trace_pair),
            size: size_pair,
            release: None,
        };
        heap.register_kind(PAIR, pair_ops);
        let node_ops = KindOps {
            trace: Some(trace_node),
            size: size_node,
            release: Some(release_node),
        };
        heap.register_kind(NODE, node_ops);
        let holder_ops = KindOps {
            trace: Some(trace_holder),
            size: size_holder,
            release: None,
        };
        heap.register_kind(HOLDER, holder_ops);
        let roots = TestRoots {
            stack: vec![Value::NONE; STACK_SLOTS],
            ..TestRoots::default()
        };
        let roots = Box::into_raw(Box::new(roots));
        // SAFETY: `Box::into_raw` never returns null.
        let roots = unsafe { NonNull::new_unchecked(roots) };
        let source: NonNull<dyn RootSource> = roots;
        // SAFETY: the fixture owns the roots until it drops, removing the source first, and
        // tests reach them only through `Fixture::roots` between heap calls.
        unsafe {
            heap.set_root_source(Some(source));
        }
        Self { heap, roots }
    }

    /// A fixture with 256 arenas of room and default budgets.
    pub fn small() -> Self {
        Self::new(HeapConfig {
            reserve_bytes: 256 * ARENA_SIZE,
            ..HeapConfig::default()
        })
    }

    /// The installed roots.
    pub const fn roots(&mut self) -> &mut TestRoots {
        // SAFETY: the pointer is valid until drop, and the heap uses it only inside heap
        // calls, which cannot overlap this borrow.
        unsafe { self.roots.as_mut() }
    }

    /// Allocates a pair.
    pub fn pair(&mut self, first: Value, second: Value) -> NonNull<Pair> {
        let pair = self
            .heap
            .alloc(PAIR, ptr::null_mut(), size_of::<Pair>())
            .expect("pair");
        self.heap.barrier(pair);
        let pair = pair.cast::<Pair>();
        // SAFETY: the pair was just allocated and nothing else refers to it.
        unsafe {
            (*pair.as_ptr()).first = first;
            (*pair.as_ptr()).second = second;
        }
        pair
    }

    /// Allocates a holder whose buffer holds `values`.
    pub fn holder(&mut self, values: &[Value]) -> NonNull<Holder> {
        let holder = self
            .heap
            .alloc(HOLDER, ptr::null_mut(), size_of::<Holder>())
            .expect("holder")
            .cast::<Holder>();
        let bytes = size_of_val(values);
        let items = self
            .heap
            .alloc_buffer(bytes)
            .expect("buffer")
            .cast::<Value>();
        // SAFETY: the buffer has room for `values`; the holder was allocated before the buffer,
        // so it may be old by now: the barrier below records the stores.
        unsafe {
            items
                .as_ptr()
                .copy_from_nonoverlapping(values.as_ptr(), values.len());
            (*holder.as_ptr()).items = items.as_ptr();
            (*holder.as_ptr()).len = values.len();
        }
        self.heap.barrier(holder.cast());
        holder
    }

    /// Allocates a node owning a `len`-byte buffer.
    pub fn node(&mut self, link: Value, len: usize) -> NonNull<Node> {
        let node = self
            .heap
            .alloc(NODE, ptr::null_mut(), size_of::<Node>())
            .expect("node");
        let node = node.cast::<Node>();
        let buffer = Box::into_raw(vec![0xab_u8; len].into_boxed_slice()).cast::<u8>();
        // SAFETY: the node was just allocated and nothing else refers to it.
        unsafe {
            (*node.as_ptr()).link = link;
            (*node.as_ptr()).buffer = buffer;
            (*node.as_ptr()).len = len;
        }
        self.heap.note_external_alloc(len);
        node
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: removing the source before it is freed.
        unsafe {
            self.heap.set_root_source(None);
        }
        // SAFETY: `roots` came from `Box::into_raw` in `new`, and the heap no longer sees it.
        drop(unsafe { Box::from_raw(self.roots.as_ptr()) });
    }
}

/// `object` as a heap value.
pub fn value<T>(object: NonNull<T>) -> Value {
    Value::heap(Kind::Obj, object.as_ptr())
}

/// An immediate int.
pub const fn int(i: i64) -> Value {
    Value::int(i).expect("small int")
}

/// `addr` in a form the conservative scan cannot mistake for a root.
pub const fn hide(addr: usize) -> usize {
    addr ^ HIDE
}

/// The address [`hide`] hid.
pub const fn unhide(hidden: usize) -> usize {
    hidden ^ HIDE
}

/// Overwrites the dead stack below the caller, so stale words left by earlier calls cannot
/// act as roots in the next collection.
#[inline(never)]
#[expect(
    clippy::large_stack_arrays,
    reason = "the buffer must cover the dead frames it overwrites"
)]
pub fn scrub_stack() {
    let mut buffer = [0_usize; 4096];
    black_box(&mut buffer);
}
