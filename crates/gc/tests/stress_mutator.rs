//! A randomised mutator (fixed seed) that allocates, links, unlinks and drops objects through
//! value-stack slots and native locals, mostly under stress mode, verifying the heap after
//! every step and checking that everything it still holds reads back what it wrote.

use core::cell::Cell;
use core::ptr::{self, NonNull};
use core::slice;
use std::collections::{HashMap, HashSet};

use abi::{GcHeader, Kind, ObjKind, Value};
use gc::{Heap, HeapConfig, KindOps, Liveness, RootSource, Roots, Stress, Tracer, ValueStack};

/// Kind of [`Obj`] objects.
const OBJ: ObjKind = ObjKind::Tuple;
/// Kind of [`Blob`] objects.
const BLOB: ObjKind = ObjKind::Bytes;
/// Value-stack slots the mutator uses.
const STACK_SLOTS: usize = 48;
/// Native local slots the mutator uses.
const LOCAL_SLOTS: usize = 8;
/// Allocation size of the occasional large `Obj`.
const LARGE_SIZE: usize = 10_000;
/// Steps per phase.
const STEPS: usize = 1500;

/// An object with an id and two links.
#[repr(C)]
struct Obj {
    header: GcHeader,
    id: Value,
    left: Value,
    right: Value,
}

/// An object with an id and a byte buffer owned outside the heap, filled with the id's low
/// byte.
#[repr(C)]
struct Blob {
    header: GcHeader,
    id: Value,
    buffer: *mut u8,
    len: usize,
}

thread_local! {
    static RELEASED_BLOBS: Cell<usize> = const { Cell::new(0) };
}

unsafe fn trace_obj(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: registered for `OBJ` objects only.
    let obj = unsafe { object.cast::<Obj>().as_ref() };
    tracer.values(&[obj.id, obj.left, obj.right]);
}

const unsafe fn size_obj(_: NonNull<GcHeader>) -> usize {
    size_of::<Obj>()
}

const unsafe fn size_blob(_: NonNull<GcHeader>) -> usize {
    size_of::<Blob>()
}

unsafe fn release_blob(object: NonNull<GcHeader>) -> usize {
    // SAFETY: registered for `BLOB` objects only.
    let blob = unsafe { object.cast::<Blob>().as_ref() };
    // SAFETY: the buffer came from a `Box<[u8]>` of `len` bytes, and release runs once.
    drop(unsafe { Box::from_raw(ptr::slice_from_raw_parts_mut(blob.buffer, blob.len)) });
    RELEASED_BLOBS.set(RELEASED_BLOBS.get() + 1);
    blob.len
}

/// The precise roots: a value stack that is live up to its end.
struct StackRoots {
    stack: Vec<Value>,
}

impl RootSource for StackRoots {
    fn report(&mut self, roots: &mut Roots<'_>) {
        let start = self.stack.as_mut_ptr();
        // SAFETY: `start + len` is the end of the stack buffer, which nothing else borrows
        // while the heap runs.
        unsafe {
            let end = start.add(self.stack.len());
            roots.value_stack(ValueStack {
                start,
                top: end,
                high_water: end,
            });
        }
    }

    fn sweep_weak(&mut self, _liveness: &Liveness<'_>) {}
}

/// The mutator's expectation of one object.
#[derive(Clone, Copy)]
enum Shape {
    Obj {
        left: Option<u64>,
        right: Option<u64>,
    },
    Blob {
        len: usize,
    },
}

/// Where the mutator keeps a reference.
#[derive(Clone, Copy)]
enum Slot {
    Stack(usize),
    Local(usize),
}

/// Which link of an `Obj`.
#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

/// xorshift64*: a small deterministic generator.
struct Rng(u64);

impl Rng {
    const fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    const fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }
}

/// The heap under test plus a model of everything the mutator should be able to read back.
struct Mutator {
    heap: Heap,
    roots: NonNull<StackRoots>,
    stack_ids: [Option<u64>; STACK_SLOTS],
    local_ids: [Option<u64>; LOCAL_SLOTS],
    shapes: HashMap<u64, Shape>,
    next_id: u64,
    blobs_allocated: usize,
    rng: Rng,
}

/// The native locals: a plain array in the test's frame, found only by the conservative scan.
type Locals = [Value; LOCAL_SLOTS];

fn int(i: u64) -> Value {
    Value::int(i64::try_from(i).expect("id fits")).expect("small int")
}

impl Mutator {
    fn new() -> Self {
        let mut heap = Heap::new(HeapConfig {
            reserve_bytes: 1 << 30,
            ..HeapConfig::default()
        })
        .expect("heap");
        heap.register_kind(
            OBJ,
            KindOps {
                trace: Some(trace_obj),
                size: size_obj,
                release: None,
            },
        );
        let blob_ops = KindOps {
            trace: None,
            size: size_blob,
            release: Some(release_blob),
        };
        heap.register_kind(BLOB, blob_ops);
        let roots = Box::into_raw(Box::new(StackRoots {
            stack: vec![Value::NONE; STACK_SLOTS],
        }));
        // SAFETY: `Box::into_raw` never returns null.
        let roots = unsafe { NonNull::new_unchecked(roots) };
        let source: NonNull<dyn RootSource> = roots;
        // SAFETY: the mutator owns the roots until it drops, removing the source first, and
        // touches them only between heap calls.
        unsafe {
            heap.set_root_source(Some(source));
        }
        Self {
            heap,
            roots,
            stack_ids: [None; STACK_SLOTS],
            local_ids: [None; LOCAL_SLOTS],
            shapes: HashMap::new(),
            next_id: 1,
            blobs_allocated: 0,
            rng: Rng(0x9e37_79b9_7f4a_7c15),
        }
    }

    const fn stack(&mut self) -> &mut Vec<Value> {
        // SAFETY: the heap only uses the roots inside heap calls, which cannot overlap this.
        unsafe { &mut self.roots.as_mut().stack }
    }

    const fn random_slot(&mut self) -> Slot {
        let index = self.rng.below(STACK_SLOTS + LOCAL_SLOTS);
        if index < STACK_SLOTS {
            Slot::Stack(index)
        } else {
            Slot::Local(index - STACK_SLOTS)
        }
    }

    fn read(&mut self, locals: &Locals, slot: Slot) -> (Value, Option<u64>) {
        match slot {
            Slot::Stack(index) => (self.stack()[index], self.stack_ids[index]),
            Slot::Local(index) => (locals[index], self.local_ids[index]),
        }
    }

    fn write(&mut self, locals: &mut Locals, slot: Slot, value: Value, id: Option<u64>) {
        match slot {
            Slot::Stack(index) => {
                self.stack()[index] = value;
                self.stack_ids[index] = id;
            }
            Slot::Local(index) => {
                locals[index] = value;
                self.local_ids[index] = id;
            }
        }
    }

    const fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn alloc_obj(&mut self, locals: &mut Locals) {
        let id = self.fresh_id();
        let size = if self.rng.below(50) == 0 {
            LARGE_SIZE
        } else {
            size_of::<Obj>()
        };
        let obj = self
            .heap
            .alloc(OBJ, ptr::null_mut(), size)
            .expect("obj")
            .cast::<Obj>();
        // SAFETY: the object was just allocated and nothing else refers to it.
        unsafe {
            (*obj.as_ptr()).id = int(id);
            (*obj.as_ptr()).left = Value::NONE;
            (*obj.as_ptr()).right = Value::NONE;
        }
        self.shapes.insert(
            id,
            Shape::Obj {
                left: None,
                right: None,
            },
        );
        let slot = self.random_slot();
        self.write(locals, slot, Value::heap(Kind::Obj, obj.as_ptr()), Some(id));
    }

    fn alloc_blob(&mut self, locals: &mut Locals) {
        let id = self.fresh_id();
        let len = 1 + self.rng.below(200);
        let blob = self
            .heap
            .alloc(BLOB, ptr::null_mut(), size_of::<Blob>())
            .expect("blob");
        let blob = blob.cast::<Blob>();
        let buffer = Box::into_raw(vec![id as u8; len].into_boxed_slice()).cast::<u8>();
        // SAFETY: the object was just allocated and nothing else refers to it.
        unsafe {
            (*blob.as_ptr()).id = int(id);
            (*blob.as_ptr()).buffer = buffer;
            (*blob.as_ptr()).len = len;
        }
        self.heap.note_external_alloc(len);
        self.blobs_allocated += 1;
        self.shapes.insert(id, Shape::Blob { len });
        let slot = self.random_slot();
        self.write(
            locals,
            slot,
            Value::heap(Kind::Obj, blob.as_ptr()),
            Some(id),
        );
    }

    /// Stores `target` (or `None`) into a link of a random `Obj` the mutator holds.
    fn set_link(&mut self, locals: &Locals, target: Option<(Value, Option<u64>)>) {
        let owner_slot = self.random_slot();
        let (owner, owner_id) = self.read(locals, owner_slot);
        let Some(owner_id) = owner_id else { return };
        let Some(Shape::Obj { left, right }) = self.shapes.get_mut(&owner_id) else {
            return;
        };
        let side = if self.rng.below(2) == 0 {
            Side::Left
        } else {
            Side::Right
        };
        let (value, id) = target.unwrap_or((Value::NONE, None));
        let obj = owner.as_ptr::<Obj>();
        // SAFETY: the model says the slot holds a live `Obj`.
        unsafe {
            match side {
                Side::Left => (*obj).left = value,
                Side::Right => (*obj).right = value,
            }
        }
        match side {
            Side::Left => *left = id,
            Side::Right => *right = id,
        }
        self.heap
            .barrier(NonNull::new(obj.cast::<GcHeader>()).expect("heap object"));
    }

    fn step(&mut self, locals: &mut Locals) {
        match self.rng.below(100) {
            0..35 => self.alloc_obj(locals),
            35..45 => self.alloc_blob(locals),
            45..65 => {
                let source = self.random_slot();
                let target = self.read(locals, source);
                self.set_link(locals, Some(target));
            }
            65..75 => self.set_link(locals, None),
            75..90 => {
                let slot = self.random_slot();
                self.write(locals, slot, Value::NONE, None);
            }
            _ => {
                let (from, to) = (self.random_slot(), self.random_slot());
                let (value, id) = self.read(locals, from);
                self.write(locals, to, value, id);
            }
        }
    }

    /// Walks everything reachable from the mutator's slots and compares it with the model.
    fn check(&mut self, locals: &Locals) {
        let stack = self.stack().clone();
        let mut pending: Vec<(Value, Option<u64>)> = stack
            .into_iter()
            .zip(self.stack_ids)
            .chain(locals.iter().copied().zip(self.local_ids))
            .collect();
        let mut seen = HashSet::new();
        while let Some((value, id)) = pending.pop() {
            let Some(id) = id else {
                assert_eq!(value, Value::NONE, "an empty slot or link holds a value");
                continue;
            };
            assert!(value.is_heap(), "object {id} is not a heap value");
            let object = value.as_ptr::<GcHeader>();
            assert_eq!(
                self.heap.object_containing(value.addr()),
                NonNull::new(object)
            );
            if !seen.insert(id) {
                continue;
            }
            match self.shapes[&id] {
                Shape::Obj { left, right } => {
                    // SAFETY: the object is allocated (checked above) and is an `Obj`.
                    let obj = unsafe { &*object.cast::<Obj>() };
                    assert_eq!((obj.header.kind(), obj.id), (OBJ, int(id)));
                    pending.push((obj.left, left));
                    pending.push((obj.right, right));
                }
                Shape::Blob { len } => {
                    // SAFETY: the object is allocated (checked above) and is a `Blob`.
                    let blob = unsafe { &*object.cast::<Blob>() };
                    assert_eq!(
                        (blob.header.kind(), blob.id, blob.len),
                        (BLOB, int(id), len)
                    );
                    // SAFETY: a live blob owns `len` bytes at `buffer`.
                    let bytes = unsafe { slice::from_raw_parts(blob.buffer, blob.len) };
                    let intact = bytes.iter().all(|&byte| byte == id as u8);
                    assert!(intact, "blob {id} was overwritten");
                }
            }
        }
    }

    fn run(&mut self, locals: &mut Locals, steps: usize) {
        for step in 0..steps {
            self.step(locals);
            if let Err(error) = self.heap.verify() {
                panic!("heap corrupt after step {step}: {error}");
            }
            if step % 8 == 0 {
                self.check(locals);
            }
        }
        self.check(locals);
    }
}

impl Drop for Mutator {
    fn drop(&mut self) {
        // SAFETY: removing the source before it is freed.
        unsafe {
            self.heap.set_root_source(None);
        }
        // SAFETY: `roots` came from `Box::into_raw` in `new`, and the heap no longer sees it.
        drop(unsafe { Box::from_raw(self.roots.as_ptr()) });
    }
}

#[test]
fn randomised_mutator_under_stress_reads_back_what_it_wrote() {
    let released_before = RELEASED_BLOBS.get();
    let mut mutator = Mutator::new();
    let mut locals: Locals = [Value::NONE; LOCAL_SLOTS];

    mutator.heap.set_stress(Stress::On);
    mutator.heap.set_verify(true);
    let before = *mutator.heap.stats();
    mutator.run(&mut locals, STEPS);
    let stats = *mutator.heap.stats();
    assert_eq!(
        (stats.minor_collections + stats.mark_slices)
            - (before.minor_collections + before.mark_slices),
        stats.objects_allocated - before.objects_allocated,
        "stress mode runs a collection step at every allocation"
    );
    assert!(
        stats.major_collections > before.major_collections,
        "stress mode runs incremental major cycles"
    );

    mutator.heap.set_stress(Stress::Off);
    mutator.run(&mut locals, STEPS);

    mutator.heap.set_stress(Stress::On);
    mutator.run(&mut locals, STEPS);

    for slot in 0..STACK_SLOTS {
        mutator.write(&mut locals, Slot::Stack(slot), Value::NONE, None);
    }
    for slot in 0..LOCAL_SLOTS {
        mutator.write(&mut locals, Slot::Local(slot), Value::NONE, None);
    }
    mutator.heap.collect();
    mutator
        .heap
        .verify()
        .expect("heap is consistent after clearing every root");
    let blobs = mutator.blobs_allocated;
    assert!(blobs > 0 && mutator.heap.stats().collections > 100);
    drop(mutator);
    let released = RELEASED_BLOBS.get() - released_before;
    assert_eq!(released, blobs, "every blob is released exactly once");
}
