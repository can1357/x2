//! Native CPython 3.14 heap operations, including the public max-heap API.
//!
//! The sifts deliberately swap current list entries after each comparison instead of
//! keeping a hole: comparisons may replace entries or resize the underlying list.

use abi::Value;
use objects::compare::{self, RichOp};
use objects::list::{self, List};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, int, string};
use vm::VmThread;

/// Creates `_heapq`; the Python `heapq` module supplies its compatibility aliases.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_heapq")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for def in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    Ok(module)
}

enum Arity {
    One,
    Two,
}

fn heap(rt: &mut Rt, value: Value, name: &str, arity: Arity) -> PyResult<Gc<List>> {
    Gc::<List>::downcast(value).ok_or_else(|| {
        let argument = match arity {
            Arity::One => "argument",
            Arity::Two => "argument 1",
        };
        let mut actual = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        // Argument Clinic's %.50s precision counts UTF-8 bytes without cutting a
        // code point (including for non-ASCII names of Python-defined classes).
        let mut end = actual.len().min(50);
        while !actual.is_char_boundary(end) {
            end -= 1;
        }
        actual.truncate(end);
        rt.raise(
            Exc::TypeError,
            format!("{name}() {argument} must be list, not {actual}"),
        )
    })
}

fn item(rt: &mut Rt, heap: Gc<List>, pos: usize) -> PyResult<Value> {
    list::item_at(heap, pos).ok_or_else(|| rt.raise(Exc::IndexError, "index out of range"))
}

fn unchanged(rt: &mut Rt, heap: Gc<List>, size: usize) -> PyResult<()> {
    if list::len(heap) != size {
        return Err(rt.raise(Exc::RuntimeError, "list changed size during iteration"));
    }
    Ok(())
}

fn store(rt: &mut Rt, heap: Gc<List>, pos: usize, value: Value) -> PyResult<()> {
    let key = int::from_i64(rt, pos as i64)?;
    list::setitem(rt, heap, key, value)
}

fn swap(rt: &mut Rt, heap: Gc<List>, a: usize, b: usize) -> PyResult<()> {
    let a_key = int::from_i64(rt, a as i64)?;
    let b_key = int::from_i64(rt, b as i64)?;
    let a_value = item(rt, heap, a)?;
    let b_value = item(rt, heap, b)?;
    list::setitem(rt, heap, a_key, b_value)?;
    list::setitem(rt, heap, b_key, a_value)
}

fn siftdown<const MAX: bool>(
    rt: &mut Rt,
    heap: Gc<List>,
    start: usize,
    mut pos: usize,
) -> PyResult<()> {
    let size = list::len(heap);
    let mut newitem = item(rt, heap, pos)?;
    while pos > start {
        let parentpos = (pos - 1) >> 1;
        let parent = item(rt, heap, parentpos)?;
        let less = if MAX {
            compare::compare_bool(rt, parent, newitem, RichOp::Lt)?
        } else {
            compare::compare_bool(rt, newitem, parent, RichOp::Lt)?
        };
        unchanged(rt, heap, size)?;
        if !less {
            break;
        }
        // A successful comparison may have replaced either entry without resizing.
        newitem = item(rt, heap, pos)?;
        swap(rt, heap, parentpos, pos)?;
        pos = parentpos;
    }
    Ok(())
}

fn siftup<const MAX: bool>(rt: &mut Rt, heap: Gc<List>, mut pos: usize) -> PyResult<()> {
    let end = list::len(heap);
    let start = pos;
    item(rt, heap, pos)?;
    let limit = end >> 1;
    while pos < limit {
        let mut child = 2 * pos + 1;
        if child + 1 < end {
            let left = item(rt, heap, child)?;
            let right = item(rt, heap, child + 1)?;
            let less = if MAX {
                compare::compare_bool(rt, right, left, RichOp::Lt)?
            } else {
                compare::compare_bool(rt, left, right, RichOp::Lt)?
            };
            // Equality selects the right child, in both the min and max variants.
            child += usize::from(!less);
            unchanged(rt, heap, end)?;
        }
        swap(rt, heap, child, pos)?;
        pos = child;
    }
    siftdown::<MAX>(rt, heap, start, pos)
}

fn push<const MAX: bool>(rt: &mut Rt, heap: Gc<List>, value: Value) -> PyResult<Value> {
    list::append(rt, heap, value)?;
    siftdown::<MAX>(rt, heap, 0, list::len(heap) - 1)?;
    Ok(Value::NONE)
}

fn pop<const MAX: bool>(rt: &mut Rt, heap: Gc<List>) -> PyResult<Value> {
    let size = list::len(heap);
    if size == 0 {
        return Err(rt.raise(Exc::IndexError, "index out of range"));
    }
    let last = item(rt, heap, size - 1)?;
    // Direct deletion bypasses an overridden list-subclass pop or __delitem__.
    list::delitem(rt, heap, Value::int(-1).expect("immediate index"))?;
    if size == 1 {
        return Ok(last);
    }
    let result = item(rt, heap, 0)?;
    store(rt, heap, 0, last)?;
    siftup::<MAX>(rt, heap, 0)?;
    Ok(result)
}

fn replace<const MAX: bool>(rt: &mut Rt, heap: Gc<List>, value: Value) -> PyResult<Value> {
    let result = item(rt, heap, 0)?;
    store(rt, heap, 0, value)?;
    siftup::<MAX>(rt, heap, 0)?;
    Ok(result)
}

fn pushpop<const MAX: bool>(rt: &mut Rt, heap: Gc<List>, value: Value) -> PyResult<Value> {
    if list::len(heap) == 0 {
        return Ok(value);
    }
    let top = item(rt, heap, 0)?;
    let less = if MAX {
        compare::compare_bool(rt, value, top, RichOp::Lt)?
    } else {
        compare::compare_bool(rt, top, value, RichOp::Lt)?
    };
    // Unlike the sifts, this initial comparison accepts any nonempty size change;
    // a false result even accepts an emptied list. The current top is returned.
    if !less {
        return Ok(value);
    }
    replace::<MAX>(rt, heap, value)
}

fn heapify<const MAX: bool>(rt: &mut Rt, heap: Gc<List>) -> PyResult<Value> {
    let size = list::len(heap);
    let m = size >> 1;
    if size <= 2500 {
        for pos in (0..m).rev() {
            siftup::<MAX>(rt, heap, pos)?;
        }
    } else {
        // CPython switches traversal above 2500 entries, preserving the order of
        // observable comparisons, not merely their number and final heap layout.
        let leftmost = (1usize << (m + 1).ilog2()) - 1;
        let mhalf = m >> 1;
        for pos in (mhalf..leftmost).rev().chain((leftmost..m).rev()) {
            let mut current = pos;
            loop {
                siftup::<MAX>(rt, heap, current)?;
                if current & 1 == 0 {
                    break;
                }
                current >>= 1;
            }
        }
    }
    Ok(Value::NONE)
}

fn heappush(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let heap = heap(rt, args[0], "heappush", Arity::Two)?;
    push::<false>(rt, heap, args[1])
}

fn heappush_max(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let heap = heap(rt, args[0], "heappush_max", Arity::Two)?;
    push::<true>(rt, heap, args[1])
}

fn heappop(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let heap = heap(rt, value, "heappop", Arity::One)?;
    pop::<false>(rt, heap)
}

fn heappop_max(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let heap = heap(rt, value, "heappop_max", Arity::One)?;
    pop::<true>(rt, heap)
}

fn heapreplace(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let heap = heap(rt, args[0], "heapreplace", Arity::Two)?;
    replace::<false>(rt, heap, args[1])
}

fn heapreplace_max(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let heap = heap(rt, args[0], "heapreplace_max", Arity::Two)?;
    replace::<true>(rt, heap, args[1])
}

fn heappushpop(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let heap = heap(rt, args[0], "heappushpop", Arity::Two)?;
    pushpop::<false>(rt, heap, args[1])
}

fn heappushpop_max(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let heap = heap(rt, args[0], "heappushpop_max", Arity::Two)?;
    pushpop::<true>(rt, heap, args[1])
}

fn heapify_min(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let heap = heap(rt, value, "heapify", Arity::One)?;
    heapify::<false>(rt, heap)
}

fn heapify_max(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let heap = heap(rt, value, "heapify_max", Arity::One)?;
    heapify::<true>(rt, heap)
}

const MODULE_DOC: &str = r"Heap queue algorithm (a.k.a. priority queue).

Heaps are arrays for which a[k] <= a[2*k+1] and a[k] <= a[2*k+2] for
all k, counting elements from 0.  For the sake of comparison,
non-existing elements are considered to be infinite.  The interesting
property of a heap is that a[0] is always its smallest element.

Usage:

heap = []            # creates an empty heap
heappush(heap, item) # pushes a new item on the heap
item = heappop(heap) # pops the smallest item from the heap
item = heap[0]       # smallest item on the heap without popping it
heapify(x)           # transforms list into a heap, in-place, in linear time
item = heapreplace(heap, item) # pops and returns smallest item, and adds
                               # new item; the heap size is unchanged

Our API differs from textbook heap algorithms as follows:

- We use 0-based indexing.  This makes the relationship between the
  index for a node and the indexes for its children slightly less
  obvious, but is more suitable since Python uses 0-based indexing.

- Our heappop() method returns the smallest item, not the largest.

These two make it possible to view the heap as a regular Python list
without surprises: heap[0] is the smallest item, and heap.sort()
maintains the heap invariant!
";
static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("heappush", NativeFn::Positional { min: 2, max: 2, f: heappush })
        .with_doc("heappush($module, heap, item, /)\n--\n\nPush item onto heap, maintaining the heap invariant."),
    MethodDef::method("heappushpop", NativeFn::Positional { min: 2, max: 2, f: heappushpop })
        .with_doc("heappushpop($module, heap, item, /)\n--\n\nPush item on the heap, then pop and return the smallest item from the heap.\n\nThe combined action runs more efficiently than heappush() followed by\na separate call to heappop()."),
    MethodDef::method("heappop", NativeFn::OneArg(heappop))
        .with_doc("heappop($module, heap, /)\n--\n\nPop the smallest item off the heap, maintaining the heap invariant."),
    MethodDef::method("heapreplace", NativeFn::Positional { min: 2, max: 2, f: heapreplace })
        .with_doc("heapreplace($module, heap, item, /)\n--\n\nPop and return the current smallest value, and add the new item.\n\nThis is more efficient than heappop() followed by heappush(), and can be\nmore appropriate when using a fixed-size heap.  Note that the value\nreturned may be larger than item!  That constrains reasonable uses of\nthis routine unless written as part of a conditional replacement:\n\n    if item > heap[0]:\n        item = heapreplace(heap, item)"),
    MethodDef::method("heapify", NativeFn::OneArg(heapify_min))
        .with_doc("heapify($module, heap, /)\n--\n\nTransform list into a heap, in-place, in O(len(heap)) time."),
    MethodDef::method("heappush_max", NativeFn::Positional { min: 2, max: 2, f: heappush_max })
        .with_doc("heappush_max($module, heap, item, /)\n--\n\nPush item onto max heap, maintaining the heap invariant."),
    MethodDef::method("heappushpop_max", NativeFn::Positional { min: 2, max: 2, f: heappushpop_max })
        .with_doc("heappushpop_max($module, heap, item, /)\n--\n\nMaxheap variant of heappushpop.\n\nThe combined action runs more efficiently than heappush_max()\nfollowed by a separate call to heappop_max()."),
    MethodDef::method("heappop_max", NativeFn::OneArg(heappop_max))
        .with_doc("heappop_max($module, heap, /)\n--\n\nMaxheap variant of heappop."),
    MethodDef::method("heapreplace_max", NativeFn::Positional { min: 2, max: 2, f: heapreplace_max })
        .with_doc("heapreplace_max($module, heap, item, /)\n--\n\nMaxheap variant of heapreplace."),
    MethodDef::method("heapify_max", NativeFn::OneArg(heapify_max))
        .with_doc("heapify_max($module, heap, /)\n--\n\nMaxheap variant of heapify."),
];
