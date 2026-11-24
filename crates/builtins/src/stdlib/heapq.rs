//! Native CPython 3.14 heap operations, including the public max-heap API.
//!
//! The sifts deliberately swap current list entries after each comparison instead of
//! keeping a hole: comparisons may replace entries or resize the underlying list.

use abi::Value;
use objects::compare::{self, RichOp};
use objects::list::{self, List};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, int, numeric, string, tuple};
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

/// Scalar ordering never runs Python. Tuple priorities commonly start with an exact
/// integer distance: one unequal integer pair settles both the tuple's equality probe and
/// its subsequent less-than, without touching the payload that follows it.
#[inline]
fn less(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    if let Some(order) = int::exact_order(a, b) {
        return Ok(order.is_lt());
    }
    if a.is_float() && b.is_float() {
        return Ok(a.as_f64() < b.as_f64());
    }
    if let (Some(x), Some(y)) = (Gc::<tuple::Tuple>::exact(a), Gc::<tuple::Tuple>::exact(b)) {
        if let (Some(&x), Some(&y)) = (tuple::as_slice(&x).first(), tuple::as_slice(&y).first())
            && let Some(order) = int::exact_order(x, y)
            && !order.is_eq()
        {
            rt.check_native_stack(" in comparison")?;
            return Ok(order.is_lt());
        }
    } else if let (Some(x), Some(y)) = (Gc::<string::Str>::exact(a), Gc::<string::Str>::exact(b)) {
        return Ok(string::compare(x, y).is_lt());
    } else if a.is_obj() && b.is_obj()
        && let Some(value) = bytes::compare_exact(rt, a, b, RichOp::Lt)
    {
        return Ok(value);
    } else if (a.is_bigint() || a.is_int()) && (b.is_bigint() || b.is_int()) {
        return Ok(numeric::compare(a, b, RichOp::Lt));
    }
    compare::compare_bool(rt, a, b, RichOp::Lt)
}

fn swap(rt: &mut Rt, heap: Gc<List>, a: usize, b: usize) -> PyResult<Value> {
    let a_value = item(rt, heap, a)?;
    let b_value = item(rt, heap, b)?;
    // SAFETY: both current indices were checked after any comparison. Neither store calls Python.
    unsafe {
        list::set_item_unchecked(rt, heap, a, b_value);
        list::set_item_unchecked(rt, heap, b, a_value);
    }
    Ok(a_value)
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
            less(rt, parent, newitem)?
        } else {
            less(rt, newitem, parent)?
        };
        unchanged(rt, heap, size)?;
        if !less {
            break;
        }
        // A successful comparison may have replaced either entry without resizing.
        newitem = swap(rt, heap, pos, parentpos)?;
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
                less(rt, right, left)?
            } else {
                less(rt, left, right)?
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
    list::truncate(heap, size - 1);
    if size == 1 {
        return Ok(last);
    }
    let result = item(rt, heap, 0)?;
    // SAFETY: the root was read above; no callback intervenes.
    unsafe { list::set_item_unchecked(rt, heap, 0, last) };
    siftup::<MAX>(rt, heap, 0)?;
    Ok(result)
}

fn replace<const MAX: bool>(rt: &mut Rt, heap: Gc<List>, value: Value) -> PyResult<Value> {
    let result = item(rt, heap, 0)?;
    // SAFETY: the root was read above; no callback intervenes.
    unsafe { list::set_item_unchecked(rt, heap, 0, value) };
    siftup::<MAX>(rt, heap, 0)?;
    Ok(result)
}

fn pushpop<const MAX: bool>(rt: &mut Rt, heap: Gc<List>, value: Value) -> PyResult<Value> {
    if list::len(heap) == 0 {
        return Ok(value);
    }
    let top = item(rt, heap, 0)?;
    let less = if MAX {
        less(rt, value, top)?
    } else {
        less(rt, top, value)?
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
    MethodDef::method(
        "heappush",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: heappush,
        },
    ),
    MethodDef::method(
        "heappushpop",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: heappushpop,
        },
    ),
    MethodDef::method("heappop", NativeFn::OneArg(heappop)),
    MethodDef::method(
        "heapreplace",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: heapreplace,
        },
    ),
    MethodDef::method("heapify", NativeFn::OneArg(heapify_min)),
    MethodDef::method(
        "heappush_max",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: heappush_max,
        },
    ),
    MethodDef::method(
        "heappushpop_max",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: heappushpop_max,
        },
    ),
    MethodDef::method("heappop_max", NativeFn::OneArg(heappop_max)),
    MethodDef::method(
        "heapreplace_max",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: heapreplace_max,
        },
    ),
    MethodDef::method("heapify_max", NativeFn::OneArg(heapify_max)),
];
