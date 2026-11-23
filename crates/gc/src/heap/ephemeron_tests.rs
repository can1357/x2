//! Weak-key tables ([`EphemeronOps`]): a value is reachable through its table only while its
//! key is live by another path, in minor, major and incremental collections.

use core::ptr::{self, NonNull};

use abi::{GcHeader, ObjKind, Value};

use crate::heap::Liveness;
use crate::kind::KindOps;
use crate::test_fixture::{Fixture, PAIR, Pair, hide, int, scrub_stack, unhide, value};
use crate::trace::{EphemeronOps, Tracer};

/// Kind of [`Table`] objects (unused by the shared fixture).
const TABLE: ObjKind = ObjKind::Dict;

/// Entries in a [`Table`].
const SLOTS: usize = 4;

/// A weak-key table with a fixed number of entries; `None` keys are empty slots.
#[repr(C)]
struct Table {
    header: GcHeader,
    keys: [Value; SLOTS],
    values: [Value; SLOTS],
}

unsafe fn trace_table(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    tracer.ephemerons(object, &TABLE_OPS);
}

const unsafe fn size_table(_: NonNull<GcHeader>) -> usize {
    size_of::<Table>()
}

unsafe fn trace_live_entries(object: NonNull<GcHeader>, liveness: &Liveness<'_>, tracer: &mut Tracer) {
    // SAFETY: registered for `TABLE` objects only.
    let table = unsafe { object.cast::<Table>().as_ref() };
    for (&key, &value) in table.keys.iter().zip(&table.values) {
        if key.is_heap() && liveness.is_live(key) && !liveness.is_live(value) {
            tracer.value(value);
        }
    }
}

unsafe fn sweep_dead_entries(object: NonNull<GcHeader>, liveness: &Liveness<'_>) {
    let table = object.cast::<Table>().as_ptr();
    for slot in 0..SLOTS {
        // SAFETY: registered for `TABLE` objects only; the collector owns the heap.
        unsafe {
            if (*table).keys[slot].is_heap() && !liveness.is_live((*table).keys[slot]) {
                (*table).keys[slot] = Value::NONE;
                (*table).values[slot] = Value::NONE;
            }
        }
    }
}

static TABLE_OPS: EphemeronOps = EphemeronOps {
    trace: trace_live_entries,
    sweep: sweep_dead_entries,
};

/// A small fixture with the table kind registered.
fn fixture() -> Fixture {
    let mut fixture = Fixture::small();
    fixture.heap.register_kind(
        TABLE,
        KindOps {
            trace: Some(trace_table),
            size: size_table,
            release: None,
        },
    );
    fixture
}

/// The allocated object hidden as `hidden`.
#[inline(never)]
fn object(fixture: &Fixture, hidden: usize) -> NonNull<GcHeader> {
    let object = fixture
        .heap
        .object_containing(unhide(hidden))
        .expect("allocated");
    assert_eq!(object.addr().get(), unhide(hidden), "the start of an object");
    object
}

/// Whether an object still starts at the address hidden as `hidden`.
#[inline(never)]
fn alive(fixture: &Fixture, hidden: usize) -> bool {
    fixture
        .heap
        .object_containing(unhide(hidden))
        .is_some_and(|object| object.addr().get() == unhide(hidden))
}

/// Allocates an empty table rooted in the extra roots; returns it hidden.
#[inline(never)]
fn new_table(fixture: &mut Fixture) -> usize {
    let table = fixture
        .heap
        .alloc(TABLE, ptr::null_mut(), size_of::<Table>())
        .expect("table")
        .cast::<Table>();
    // SAFETY: the table was just allocated and nothing else refers to it.
    unsafe {
        (*table.as_ptr()).keys = [Value::NONE; SLOTS];
        (*table.as_ptr()).values = [Value::NONE; SLOTS];
    }
    fixture.roots().extra.push(value(table));
    hide(table.addr().get())
}

/// Allocates a pair `(first, next)`, `next` being the object hidden as `next` or `None`;
/// returns it hidden.
#[inline(never)]
fn pair(fixture: &mut Fixture, first: i64, next: Option<usize>) -> usize {
    let second = next.map_or(Value::NONE, |next| value(object(fixture, next)));
    let pair = fixture.pair(int(first), second);
    hide(pair.addr().get())
}

/// Stores `key → value` (both hidden) in slot `slot` of the table hidden as `table`, with
/// the barrier a store requires.
#[inline(never)]
fn put(fixture: &mut Fixture, table: usize, slot: usize, key: usize, entry: usize) {
    let owner = object(fixture, table);
    let key = value(object(fixture, key));
    let entry = value(object(fixture, entry));
    // SAFETY: the owner is an allocated table and nothing else refers to its fields.
    unsafe {
        (*owner.cast::<Table>().as_ptr()).keys[slot] = key;
        (*owner.cast::<Table>().as_ptr()).values[slot] = entry;
    }
    fixture.heap.barrier(owner);
}

/// Whether slot `slot` of the table hidden as `table` holds an entry.
#[inline(never)]
fn has_entry(fixture: &Fixture, table: usize, slot: usize) -> bool {
    let table = object(fixture, table);
    // SAFETY: an allocated table.
    unsafe { table.cast::<Table>().as_ref() }.keys[slot].is_heap()
}

/// The first field of the pair hidden as `hidden`.
#[inline(never)]
fn first_of(fixture: &Fixture, hidden: usize) -> Value {
    let pair = object(fixture, hidden);
    // SAFETY: an allocated pair.
    let pair = unsafe { pair.cast::<Pair>().as_ref() };
    assert_eq!(pair.header.kind(), PAIR);
    pair.first
}

/// Roots the object hidden as `hidden` in the extra roots.
#[inline(never)]
fn root(fixture: &mut Fixture, hidden: usize) {
    let object = value(object(fixture, hidden));
    fixture.roots().extra.push(object);
}

/// Removes the object hidden as `hidden` from the extra roots.
#[inline(never)]
fn unroot(fixture: &mut Fixture, hidden: usize) {
    fixture.roots().extra.retain(|root| hide(root.addr()) != hidden);
}

#[inline(never)]
fn collect(fixture: &mut Fixture) {
    scrub_stack();
    fixture.heap.collect();
}

#[inline(never)]
fn collect_young(fixture: &mut Fixture) {
    scrub_stack();
    fixture.heap.collect_young();
}

/// Starts a major cycle and marks it to completion in one-object slices.
#[inline(never)]
fn mark_to_completion(fixture: &mut Fixture) {
    fixture.heap.release_cursor_slots();
    scrub_stack();
    fixture.heap.start_major();
    while !fixture.heap.mark_slice(1) {}
}

#[inline(never)]
fn finish_cycle(fixture: &mut Fixture) {
    scrub_stack();
    fixture.heap.finish_cycle();
}

#[test]
fn a_value_that_refers_to_its_key_keeps_neither_alive() {
    for minor in [false, true] {
        let mut fixture = fixture();
        let table = new_table(&mut fixture);
        let key = pair(&mut fixture, 1, None);
        let entry = pair(&mut fixture, 2, Some(key));
        put(&mut fixture, table, 0, key, entry);
        if minor {
            collect_young(&mut fixture);
        } else {
            collect(&mut fixture);
        }
        assert!(!alive(&fixture, key), "minor {minor}: the key died");
        assert!(!alive(&fixture, entry), "minor {minor}: the value died");
        assert!(!has_entry(&fixture, table, 0), "minor {minor}: the entry went");
        assert_eq!(fixture.heap.verify(), Ok(()));
    }
}

#[test]
fn a_live_key_keeps_its_value_until_it_dies() {
    let mut fixture = fixture();
    let table = new_table(&mut fixture);
    let key = pair(&mut fixture, 1, None);
    let entry = pair(&mut fixture, 2, Some(key));
    put(&mut fixture, table, 0, key, entry);
    root(&mut fixture, key);
    collect(&mut fixture);
    assert!(has_entry(&fixture, table, 0));
    assert_eq!(first_of(&fixture, entry), int(2));
    unroot(&mut fixture, key);
    collect(&mut fixture);
    assert!(!alive(&fixture, key) && !alive(&fixture, entry));
    assert!(!has_entry(&fixture, table, 0));
}

#[test]
fn chains_through_several_tables_settle_to_a_fixed_point() {
    let mut fixture = fixture();
    let first = new_table(&mut fixture);
    let second = new_table(&mut fixture);
    // k1 (rooted) → v1 → k2 → v2 → k3 → v3 → k4 → v4, alternating between the tables, so
    // whichever table settles first, the chain needs several rounds.
    let k4 = pair(&mut fixture, 4, None);
    let v4 = pair(&mut fixture, 40, None);
    let k3 = pair(&mut fixture, 3, None);
    let v3 = pair(&mut fixture, 30, Some(k4));
    let k2 = pair(&mut fixture, 2, None);
    let v2 = pair(&mut fixture, 20, Some(k3));
    let k1 = pair(&mut fixture, 1, None);
    let v1 = pair(&mut fixture, 10, Some(k2));
    put(&mut fixture, first, 0, k1, v1);
    put(&mut fixture, second, 0, k2, v2);
    put(&mut fixture, first, 1, k3, v3);
    put(&mut fixture, second, 1, k4, v4);
    // A cycle of dead keys through both tables: d1 → w1 → d2 → w2 → d1.
    let d1 = pair(&mut fixture, 5, None);
    let d2 = pair(&mut fixture, 6, None);
    let w2 = pair(&mut fixture, 60, Some(d1));
    let w1 = pair(&mut fixture, 50, Some(d2));
    put(&mut fixture, second, 2, d1, w1);
    put(&mut fixture, first, 2, d2, w2);
    root(&mut fixture, k1);
    collect(&mut fixture);
    for (hidden, tag) in [(v1, 10), (v2, 20), (v3, 30), (v4, 40), (k4, 4)] {
        assert_eq!(first_of(&fixture, hidden), int(tag));
    }
    for hidden in [d1, d2, w1, w2] {
        assert!(!alive(&fixture, hidden));
    }
    assert!(has_entry(&fixture, first, 1) && has_entry(&fixture, second, 1));
    assert!(!has_entry(&fixture, first, 2) && !has_entry(&fixture, second, 2));
    assert_eq!(fixture.heap.verify(), Ok(()));
}

#[test]
fn an_old_table_settles_the_young_entries_stored_into_it() {
    let mut fixture = fixture();
    let table = new_table(&mut fixture);
    collect_young(&mut fixture);
    assert!(fixture.heap.is_old(unhide(table)));
    // A young key and value stored into the old table: the barrier remembers the table.
    let key = pair(&mut fixture, 1, None);
    let entry = pair(&mut fixture, 2, Some(key));
    put(&mut fixture, table, 0, key, entry);
    root(&mut fixture, key);
    collect_young(&mut fixture);
    assert_eq!(first_of(&fixture, entry), int(2));
    assert!(fixture.heap.is_old(unhide(entry)));
    // A young value under the now tenured key: old keys are live in a minor.
    let replaced = pair(&mut fixture, 3, Some(key));
    put(&mut fixture, table, 0, key, replaced);
    unroot(&mut fixture, key);
    collect_young(&mut fixture);
    assert_eq!(first_of(&fixture, replaced), int(3));
    assert!(has_entry(&fixture, table, 0));
    // A young key nothing else refers to dies in the next minor, with its value.
    let young_key = pair(&mut fixture, 4, None);
    let young_value = pair(&mut fixture, 5, Some(young_key));
    put(&mut fixture, table, 1, young_key, young_value);
    collect_young(&mut fixture);
    assert!(!alive(&fixture, young_key) && !alive(&fixture, young_value));
    assert!(!has_entry(&fixture, table, 1));
    // The tenured key is unreachable now: the major frees it and its value.
    collect(&mut fixture);
    assert!(!alive(&fixture, key) && !alive(&fixture, replaced));
    assert!(!has_entry(&fixture, table, 0));
    assert_eq!(fixture.heap.verify(), Ok(()));
}

#[test]
fn entries_stored_during_marking_slices_settle_in_the_final_phase() {
    let mut fixture = fixture();
    let table = new_table(&mut fixture);
    collect(&mut fixture);
    mark_to_completion(&mut fixture);
    assert!(fixture.heap.marking);
    assert!(fixture.heap.tracer.ephemeron_table(0).is_some(), "the slices traced the table");
    let key = pair(&mut fixture, 1, None);
    let entry = pair(&mut fixture, 2, Some(key));
    put(&mut fixture, table, 0, key, entry);
    root(&mut fixture, key);
    let dead_key = pair(&mut fixture, 3, None);
    let dead_value = pair(&mut fixture, 4, Some(dead_key));
    put(&mut fixture, table, 1, dead_key, dead_value);
    finish_cycle(&mut fixture);
    assert!(!fixture.heap.marking);
    assert_eq!(first_of(&fixture, entry), int(2));
    assert!(!alive(&fixture, dead_key) && !alive(&fixture, dead_value));
    assert!(!has_entry(&fixture, table, 1));
    assert!(fixture.heap.tracer.ephemeron_table(0).is_none(), "no table outlives its collection");
    assert_eq!(fixture.heap.verify(), Ok(()));
}

#[test]
fn an_abandoned_cycle_forgets_its_tables() {
    let mut fixture = fixture();
    new_table(&mut fixture);
    mark_to_completion(&mut fixture);
    assert!(fixture.heap.tracer.ephemeron_table(0).is_some());
    fixture.heap.abandon_major();
    assert!(fixture.heap.tracer.ephemeron_table(0).is_none());
    fixture.roots().extra.clear();
    collect(&mut fixture);
    assert!(fixture.heap.tracer.ephemeron_table(0).is_none());
}
