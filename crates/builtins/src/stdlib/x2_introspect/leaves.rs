//! `_x2.leaf_*` and `_x2.LeafBox`: test natives for leaf declarations (`MethodDef::as_leaf`)
//! and for native special methods with typed entries called from traces (ADR 0223), driven
//! by `crates/cli/tests/jit_native_leaves.rs` in every tier.
//!
//! - `leaf_check(x)`: `x + 1` of a non-negative int, `ValueError` for a negative one and
//!   `TypeError` for anything else (a leaf that raises).
//! - `leaf_pair(a, b)`: a fresh `(a, b)` (a leaf that allocates).
//! - `LeafBox(n)`: an object holding the int `n`, subclassable. `+` with another box or an
//!   int (either side) makes a new exact `LeafBox`; `==` and `<` compare boxes; `len()` is
//!   `abs(n)`; `box[k]` is `n + k`; `box.get()` is `n` (a leaf method). Its special methods
//!   return `NotImplemented` for other operands before doing anything, as a typed special
//!   method must.

use abi::{Thread, Value};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects,
    SigRet, Type, TypeFlags, instance, mro, to_abi, tuple,
};
use vm::VmThread;
use vm::registry::TypeKey;

/// The registered `LeafBox` type.
static BOX: TypeKey = TypeKey::new("_x2.LeafBox");

/// The trailing field of a box that holds its int.
const VALUE: u32 = 0;

/// The `VmThread` around `rt`.
fn vm_of(rt: &Rt) -> &VmThread {
    // SAFETY: every runtime handed to a native is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt_ref(rt) }
}

/// The int a box holds, or `None` when `value` is no box.
fn held(rt: &Rt, value: Value) -> Option<i64> {
    let ty = vm_of(rt).registered_type(&BOX)?;
    if !mro::is_subtype(rt.type_of(value), ty) {
        return None;
    }
    let n = instance::field(rt, value, VALUE);
    n.is_int().then(|| n.as_int())
}

/// An immediate int of `n`, `OverflowError` outside the immediate range.
fn small(rt: &mut Rt, n: i64) -> PyResult<Value> {
    Value::int(n).ok_or_else(|| rt.raise(Exc::OverflowError, "the box's int is too large"))
}

/// A new box of class `class` holding `n`.
fn make(rt: &mut Rt, class: Gc<Type>, n: i64) -> PyResult<Value> {
    let n = small(rt, n)?;
    let object = instance::new(rt, class)?;
    instance::set_field(rt, object, VALUE, n);
    Ok(object)
}

/// A new exact `LeafBox` holding `n`.
fn exact(rt: &mut Rt, n: i64) -> PyResult<Value> {
    let class = vm_of(rt).registered_type(&BOX).expect("LeafBox is installed with _x2");
    make(rt, class, n)
}

/// `LeafBox.__new__(cls, n)`.
fn box_new(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    let [n] = *args else { unreachable!("checked arity") };
    let Some(class) = Gc::<Type>::downcast(class) else {
        return Err(rt.raise(Exc::TypeError, "LeafBox.__new__ needs a class"));
    };
    if !n.is_int() {
        return Err(rt.raise(Exc::TypeError, "LeafBox takes an int"));
    }
    make(rt, class, n.as_int())
}

/// `a + b` with `a` a box: a box or an int `b`.
fn add(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    let (Some(x), Some(y)) = (held(rt, a), held(rt, b).or_else(|| b.is_int().then(|| b.as_int()))) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    exact(rt, x + y)
}

/// `b + a` with `a` a box and `b` an int.
fn radd(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    match (held(rt, a), b.is_int()) {
        (Some(x), true) => exact(rt, b.as_int() + x),
        _ => Ok(Value::NOT_IMPLEMENTED),
    }
}

/// `a == b` of two boxes.
fn eq(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    Ok(match (held(rt, a), held(rt, b)) {
        (Some(x), Some(y)) => Value::from_bool(x == y),
        _ => Value::NOT_IMPLEMENTED,
    })
}

/// `a < b` of two boxes.
fn lt(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    Ok(match (held(rt, a), held(rt, b)) {
        (Some(x), Some(y)) => Value::from_bool(x < y),
        _ => Value::NOT_IMPLEMENTED,
    })
}

/// `box[k]`: `n + k` for an int `k`.
fn getitem(rt: &mut Rt, a: Value, k: Value) -> PyResult<Value> {
    let Some(x) = held(rt, a) else {
        return Err(rt.raise(Exc::TypeError, "not a LeafBox"));
    };
    if !k.is_int() {
        return Err(rt.raise(Exc::TypeError, "LeafBox indices must be ints"));
    }
    small(rt, x + k.as_int())
}

/// `abs(n)` of a box (a box always holds an immediate int, whose magnitude fits).
fn length(rt: &Rt, a: Value) -> i64 {
    held(rt, a).map_or(0, i64::abs)
}

/// A typed entry of a binary special method: thread, two values, a value.
macro_rules! binary_entry {
    ($entry:ident, $body:ident) => {
        /// The typed entry of the special method.
        ///
        /// # Safety
        /// `th` is the running thread, the caller's instruction published when the effects
        /// say so.
        unsafe extern "C" fn $entry(th: *mut Thread, a: Value, b: Value) -> u64 {
            // SAFETY: caller contract.
            let rt = unsafe { Rt::from_thread(th) };
            to_abi($body(rt, a, b))
        }
    };
}

binary_entry!(add_entry, add);
binary_entry!(radd_entry, radd);
binary_entry!(eq_entry, eq);
binary_entry!(lt_entry, lt);
binary_entry!(getitem_entry, getitem);

/// `__add__`/`__radd__`: allocate a box, raise `OverflowError` or `MemoryError`.
static ADD_SIG: NativeSig = NativeSig {
    entry: add_entry as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::ALLOCATES.union(SigEffects::THROWS),
};
static RADD_SIG: NativeSig = NativeSig { entry: radd_entry as *const (), ..ADD_SIG };
/// `__eq__`/`__lt__`: read the boxes' ints, which never change.
static EQ_SIG: NativeSig = NativeSig {
    entry: eq_entry as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::PURE,
};
static LT_SIG: NativeSig = NativeSig { entry: lt_entry as *const (), ..EQ_SIG };
/// `__getitem__`: may raise for a non-int key.
static GETITEM_SIG: NativeSig = NativeSig {
    entry: getitem_entry as *const (),
    effects: SigEffects::ALLOCATES.union(SigEffects::THROWS),
    ..EQ_SIG
};

/// The typed entry of `__len__`.
///
/// # Safety
/// `th` is the running thread.
unsafe extern "C" fn len_entry(th: *mut Thread, a: Value) -> i64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread_ref(th) };
    length(rt, a)
}

static LEN_SIG: NativeSig = NativeSig {
    entry: len_entry as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::I64,
    effects: SigEffects::PURE,
};

fn box_len(rt: &mut Rt, a: Value) -> PyResult<Value> {
    small(rt, length(rt, a))
}

/// `box.get()`: the int, a pure leaf.
fn box_get(rt: &mut Rt, a: Value) -> PyResult<Value> {
    match held(rt, a) {
        Some(x) => small(rt, x),
        None => Err(rt.raise(Exc::TypeError, "not a LeafBox")),
    }
}

/// A binary special method with its typed entry.
const fn special(name: &'static str, f: fn(&mut Rt, Value, Value) -> PyResult<Value>, sig: &'static NativeSig) -> MethodDef {
    MethodDef::method(name, NativeFn::OneArg(f)).with_sig(sig)
}

static BOX_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 1, max: 1, f: box_new }),
    special("__add__", add, &ADD_SIG),
    special("__radd__", radd, &RADD_SIG),
    special("__eq__", eq, &EQ_SIG),
    special("__lt__", lt, &LT_SIG),
    special("__getitem__", getitem, &GETITEM_SIG),
    MethodDef::method("__len__", NativeFn::NoArgs(box_len)).with_sig(&LEN_SIG),
    MethodDef::method("get", NativeFn::NoArgs(box_get)).as_leaf(SigEffects::ALLOCATES.union(SigEffects::THROWS)),
];

/// `leaf_check(x)`.
fn leaf_check(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    if !x.is_int() || x.is_bool() {
        return Err(rt.raise(Exc::TypeError, "leaf_check takes an int"));
    }
    let x = x.as_int();
    if x < 0 {
        return Err(rt.raise(Exc::ValueError, "negative"));
    }
    small(rt, x + 1)
}

/// `leaf_pair(a, b)`.
fn leaf_pair(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    tuple::from_slice(rt, args)
}

/// The `_x2.leaf_*` functions.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::method("leaf_check", NativeFn::OneArg(leaf_check))
        .as_leaf(SigEffects::ALLOCATES.union(SigEffects::THROWS))
        .with_doc("leaf_check($module, x, /)\n--\n\nx + 1 for a non-negative int: a test leaf that raises."),
    MethodDef::method("leaf_pair", NativeFn::Positional { min: 2, max: 2, f: leaf_pair })
        .as_leaf(SigEffects::ALLOCATES.union(SigEffects::THROWS))
        .with_doc("leaf_pair($module, a, b, /)\n--\n\nA new (a, b): a test leaf that allocates."),
];

/// Creates `LeafBox` (once per interpreter) and returns it.
///
/// # Errors
/// Allocation failures.
pub(super) fn install(vm: &mut VmThread) -> PyResult<Value> {
    if let Some(ty) = vm.registered_type(&BOX) {
        return Ok(ty.value(&vm.rt));
    }
    let object = vm.rt.ty(BuiltinType::Object);
    let mut layout = object.layout();
    debug_assert_eq!(u32::from(layout.fields), VALUE, "the int follows object's fields");
    layout.fields += 1;
    let spec = StaticTypeSpec {
        name: "LeafBox",
        module: "_x2",
        doc: Some("LeafBox(n)\n--\n\nA test object with typed special methods (ADR 0223)."),
        layout,
        flags: TypeFlags::BASE_TYPE,
        methods: BOX_METHODS,
    };
    let ty = typeops::new_static_type(&mut vm.rt, &spec, &[object])?;
    vm.register_type(&BOX, ty);
    Ok(ty.value(&vm.rt))
}
