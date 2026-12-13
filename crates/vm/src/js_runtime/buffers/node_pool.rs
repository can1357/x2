//! Node's `Buffer` pool and aligned allocations, as node 26's `lib/buffer.js` makes them
//! (`createPool`, `allocate`, `allocateAligned`, `fromStringFast`, `createUnsafeAlignedBuffer`).
//!
//! The pool is one `ArrayBuffer` of `Buffer.poolSize` bytes plus [`POOL_ALIGNMENT`] bytes of
//! padding, whose usable part starts at the first [`POOL_ALIGNMENT`]-aligned address
//! (`poolBase`). A slice of `n` bytes goes at `poolBase + poolOffset`, and `poolOffset` then
//! advances by `n` rounded up to 8 (`alignPool`); a request that does not fit the rest of
//! the pool makes a new one of the `Buffer.poolSize` read then. The first pool takes the
//! value `node:buffer` set when it installed its natives ([`record_pool_size`]), as node
//! makes its first pool when the module loads; its bytes are only allocated when the first
//! slice is cut. Callers choose what is pooled, as node does: requests of more than none and
//! fewer than [`threshold`] bytes from `Buffer.allocUnsafe`, `Buffer.from` of a string, an
//! array-like or a view, `Buffer.copyBytesFrom` and `Buffer.concat`.
//!
//! Slices are zeroed when the pool is made, and the pool never hands a byte out twice (node's
//! pool is uninitialized). The pool buffer is untransferable, as node marks it.
//!
//! | Function | Result |
//! |---|---|
//! | `bufferPooled(length, alignment?)` | a `Buffer` of `length` bytes sliced from the pool at an offset aligned to `alignment` (at most 64), or `undefined` when the pool size is no whole Number |
//! | `bufferAligned(length, alignment)` | node's `createUnsafeAlignedBuffer`: a `Buffer` of `length` bytes at an `alignment`-aligned address of its own, larger `ArrayBuffer` |

use abi::Value;
use objects::{MethodDef, NativeFn, PyResult, Rt};

use super::codecs::fast_buffer_class;
use super::element::ElemKind;
use super::node_buffer::{buffer_class, whole};
use super::{ViewPlan, alloc_typed_array, alloc_u8_filled, array_buffer, owned_buffer, try_owned_buffer};
use crate::js_runtime::ops_helpers::{get_prop, js_to_number};
use crate::js_runtime::{arg, function_own_slot, int_value, name, state_rt, vm_of};
use crate::registry::StateKey;

/// Node's `kPoolAlignment`: the pool's usable part starts at an address that is a multiple of
/// it, and the pool buffer is this much larger than `Buffer.poolSize`.
const POOL_ALIGNMENT: usize = 64;

/// The current pool's `ArrayBuffer`; unbound until the first slice.
static POOL: StateKey = StateKey::new("js.node:buffer pool");
/// The current pool's usable size (`poolSize` of `lib/buffer.js`): the `Buffer.poolSize` read
/// when it was made, or recorded at installation for the first pool.
static POOL_SIZE: StateKey = StateKey::new("js.node:buffer pool size");
/// Where the current pool's usable part starts in its buffer (`poolBase`), an int.
static POOL_BASE: StateKey = StateKey::new("js.node:buffer pool base");
/// The current pool's next free byte past [`POOL_BASE`] (`poolOffset`), an int.
static POOL_OFFSET: StateKey = StateKey::new("js.node:buffer pool offset");

/// The pool natives `node:buffer` calls.
pub(super) static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("bufferPooled", NativeFn::Positional { min: 1, max: 2, f: buffer_pooled }),
    MethodDef::method("bufferAligned", NativeFn::Positional { min: 2, max: 2, f: buffer_aligned }),
];

/// Records the first pool's size, `Buffer.poolSize` of `class` now (node makes its first pool
/// when `node:buffer` loads).
///
/// # Errors
/// What reading the property throws.
pub(super) fn record_pool_size(rt: &mut Rt, class: Value) -> PyResult<()> {
    let size = pool_size_value(rt, class)?;
    let vm = vm_of(rt);
    vm.set_state(&POOL_SIZE, size);
    vm.set_state(&POOL_OFFSET, int_value(0));
    Ok(())
}

/// `Buffer.poolSize` of `class`, read now.
fn pool_size_value(rt: &mut Rt, class: Value) -> PyResult<Value> {
    let key = name(rt, "poolSize")?;
    if let Some((_, _, value)) = function_own_slot(rt, class, key) {
        return Ok(value);
    }
    get_prop(rt, class, key)
}

/// `Buffer.poolSize >>> 1`, read now: node pools requests of more than none and fewer bytes
/// than this. `None` before `node:buffer` installs its natives.
///
/// # Errors
/// What reading or converting the property throws.
pub(super) fn threshold(rt: &mut Rt) -> PyResult<Option<usize>> {
    let Some(class) = buffer_class(rt) else { return Ok(None) };
    let size = pool_size_value(rt, class)?;
    let number = if size.is_int() {
        size.as_int() as f64
    } else if size.is_float() {
        size.as_f64()
    } else {
        js_to_number(rt, size)?
    };
    // `ToUint32`, then the shift.
    let bits = if number.is_finite() { number.trunc().rem_euclid(4_294_967_296.0) as u32 } else { 0 };
    Ok(Some((bits >> 1) as usize))
}

/// A plan for `length` bytes sliced from the pool, which `fill` writes, after room was made
/// for `reserve` bytes (at least `length`: node's `fromStringFast` reserves its estimate) at
/// an offset rounded up to `alignment` (a power of two of at most [`POOL_ALIGNMENT`]). The
/// caller checked that node pools the request ([`threshold`]). `None` when a pool to make has
/// a `Buffer.poolSize` that is no whole Number or too small for `reserve` (node would throw or
/// misbehave), or when the allocator refuses the pool: the caller then allocates the bytes on
/// their own.
///
/// # Errors
/// What reading `Buffer.poolSize` throws; allocation failures of the pool object.
pub(super) fn pooled_plan(
    rt: &mut Rt,
    length: usize,
    reserve: usize,
    alignment: usize,
    fill: impl FnOnce(&mut [u8]),
) -> PyResult<Option<ViewPlan>> {
    debug_assert!(length <= reserve && alignment.is_power_of_two() && alignment <= POOL_ALIGNMENT);
    let Some(class) = buffer_class(rt) else { return Ok(None) };
    let current = state_rt(rt, &POOL);
    let detached = array_buffer(&current).is_some_and(|buffer| buffer.cell().is_detached());
    let recorded = whole(state_rt(rt, &POOL_SIZE));
    let offset = whole(state_rt(rt, &POOL_OFFSET)).unwrap_or(0).next_multiple_of(alignment);
    let (pool, base, offset) = match recorded {
        Some(size) if !detached && offset <= size && reserve <= size - offset => {
            if current.is_unbound() {
                // The first pool, of the size recorded at installation.
                let Some((pool, base)) = make_pool(rt, size)? else { return Ok(None) };
                (pool, base, offset)
            } else {
                (current, whole(state_rt(rt, &POOL_BASE)).unwrap_or(0), offset)
            }
        }
        _ => {
            let size = pool_size_value(rt, class)?;
            let Some(size) = whole(size).filter(|&size| reserve <= size) else { return Ok(None) };
            let Some((pool, base)) = make_pool(rt, size)? else { return Ok(None) };
            vm_of(rt).set_state(&POOL_SIZE, int_value(size as i64));
            (pool, base, 0)
        }
    };
    let buffer = array_buffer(&pool).expect("the pool is an ArrayBuffer");
    let cell = buffer.cell();
    let start = base + offset;
    // SAFETY: `start..start + length` lies inside the pool's usable bytes, past every slice cut
    // before; no guest code runs while `fill` writes.
    fill(unsafe { core::slice::from_raw_parts_mut(cell.data().add(start), length) });
    let next = (offset + length).next_multiple_of(8);
    vm_of(rt).set_state(&POOL_OFFSET, int_value(next as i64));
    Ok(Some(ViewPlan {
        buffer: pool,
        cell,
        byte_offset: start,
        length: Some(length),
        readonly: false,
    }))
}

/// A new, untransferable pool of `size` usable bytes, made current with its base; `None` when
/// the allocator refuses it.
fn make_pool(rt: &mut Rt, size: usize) -> PyResult<Option<(Value, usize)>> {
    let Some(total) = size.checked_add(POOL_ALIGNMENT) else { return Ok(None) };
    let Some((pool, cell)) = try_owned_buffer(rt, false, total, None)? else { return Ok(None) };
    array_buffer(&pool).expect("a fresh ArrayBuffer").mark_untransferable();
    let base = aligned_offset(cell.data(), POOL_ALIGNMENT);
    let vm = vm_of(rt);
    vm.set_state(&POOL, pool);
    vm.set_state(&POOL_BASE, int_value(base as i64));
    vm.set_state(&POOL_OFFSET, int_value(0));
    Ok(Some((pool, base)))
}

/// How far past `data` the first `alignment`-aligned address is (node's
/// `arrayBufferAlignedOffset`).
fn aligned_offset(data: *mut u8, alignment: usize) -> usize {
    (data as usize).wrapping_neg() & (alignment - 1)
}

/// `bufferPooled(length, alignment?)`: a `Buffer` of `length` (a whole Number below
/// [`threshold`]) bytes from the pool, at an offset aligned to `alignment` (a power of two of
/// at most 64; 1 when absent), or `undefined` when [`pooled_plan`] declines.
fn buffer_pooled(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let alignment = if arg(args, 1).is_undefined() { Some(1) } else { whole(arg(args, 1)) };
    let (Some(length), Some(alignment), Some(class)) = (whole(arg(args, 0)), alignment, fast_buffer_class(rt)) else {
        return Ok(Value::UNDEFINED);
    };
    if length == 0 || !alignment.is_power_of_two() || alignment > POOL_ALIGNMENT {
        return Ok(Value::UNDEFINED);
    }
    match pooled_plan(rt, length, length, alignment, |_| {})? {
        Some(plan) => alloc_typed_array(rt, class, ElemKind::U8, plan),
        None => Ok(Value::UNDEFINED),
    }
}

/// `bufferAligned(length, alignment)`: node's `createUnsafeAlignedBuffer`, a `Buffer` of
/// `length` bytes starting at an `alignment`-aligned address (a power of two), in an
/// `ArrayBuffer` of `length` plus `max(alignment, 8)` bytes; an empty `Buffer` of its own for
/// no bytes. `undefined` for other arguments.
///
/// # Errors
/// A `RangeError` when the allocator refuses the bytes.
fn buffer_aligned(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(length), Some(alignment), Some(class)) = (whole(arg(args, 0)), whole(arg(args, 1)), fast_buffer_class(rt))
    else {
        return Ok(Value::UNDEFINED);
    };
    if !alignment.is_power_of_two() {
        return Ok(Value::UNDEFINED);
    }
    if length == 0 {
        return Ok(alloc_u8_filled(rt, class, 0, |_| {})?.expect("an empty buffer"));
    }
    let Some(total) = length.checked_add(alignment.max(8)) else { return Ok(Value::UNDEFINED) };
    let (buffer, cell) = owned_buffer(rt, false, total, None)?;
    let start = aligned_offset(cell.data(), alignment);
    let plan = ViewPlan {
        buffer,
        cell,
        byte_offset: start,
        length: Some(length),
        readonly: false,
    };
    alloc_typed_array(rt, class, ElemKind::U8, plan)
}
