use abi::Value;

use crate::container;
use crate::dict::iterator_reduction;
use crate::hashing;
use crate::instance;
use crate::int;
use crate::list::{self, List};
use crate::repr;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeops;
use crate::{BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type};

use super::{
    Entry, FrozenSet, Location, SetIter, SetRef, add_hash, allocate, clear_table, clone_table,
    container_hash, contains, frozen_hash, iter_next, iterable_into, iterator, locate, next_key,
    pop_entry, remove_hash, search_key,
};

macro_rules! method_table {
    ($name:ident, $new:ident, [$($extra:expr),* $(,)?]) => {
        /// Methods of one of the two builtin set families.
        pub(super) static $name: &[MethodDef] = &[
            MethodDef::new(NativeFn::Keywords($new)),
            MethodDef::method("__len__", NativeFn::NoArgs(length)),
            MethodDef::method("__contains__", NativeFn::OneArg(has)).as_method_descriptor(),
            MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
            MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
            MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
            MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof_method)),
            MethodDef::method("__eq__", NativeFn::OneArg(equal)),
            MethodDef::method("__ne__", NativeFn::OneArg(not_equal)),
            MethodDef::method("__lt__", NativeFn::OneArg(less)),
            MethodDef::method("__le__", NativeFn::OneArg(less_equal)),
            MethodDef::method("__gt__", NativeFn::OneArg(greater)),
            MethodDef::method("__ge__", NativeFn::OneArg(greater_equal)),
            MethodDef::method("copy", NativeFn::NoArgs(copy)),
            MethodDef::method("union", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: union }),
            MethodDef::method("intersection", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: intersection }),
            MethodDef::method("difference", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: difference }),
            MethodDef::method("symmetric_difference", NativeFn::OneArg(symmetric_difference)),
            MethodDef::method("issubset", NativeFn::OneArg(issubset)),
            MethodDef::method("issuperset", NativeFn::OneArg(issuperset)),
            MethodDef::method("isdisjoint", NativeFn::OneArg(isdisjoint)),
            MethodDef::method("__or__", NativeFn::OneArg(or)),
            MethodDef::method("__ror__", NativeFn::OneArg(ror)),
            MethodDef::method("__and__", NativeFn::OneArg(and)),
            MethodDef::method("__rand__", NativeFn::OneArg(rand)),
            MethodDef::method("__sub__", NativeFn::OneArg(sub)),
            MethodDef::method("__rsub__", NativeFn::OneArg(rsub)),
            MethodDef::method("__xor__", NativeFn::OneArg(xor)),
            MethodDef::method("__rxor__", NativeFn::OneArg(rxor)),
            $($extra,)*
        ];
    };
}

method_table!(
    SET_METHODS,
    set_new,
    [
        MethodDef::none("__hash__"),
        MethodDef::method("__init__", NativeFn::Keywords(set_init)),
        MethodDef::method("add", NativeFn::OneArg(add)),
        MethodDef::method("remove", NativeFn::OneArg(remove)),
        MethodDef::method("discard", NativeFn::OneArg(discard)),
        MethodDef::method("pop", NativeFn::NoArgs(pop)),
        MethodDef::method("clear", NativeFn::NoArgs(clear_method)),
        MethodDef::method(
            "update",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: update
            }
        ),
        MethodDef::method(
            "intersection_update",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: intersection_update
            }
        ),
        MethodDef::method(
            "difference_update",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: difference_update
            }
        ),
        MethodDef::method(
            "symmetric_difference_update",
            NativeFn::OneArg(symmetric_difference_update)
        ),
        MethodDef::method("__ior__", NativeFn::OneArg(ior)),
        MethodDef::method("__iand__", NativeFn::OneArg(iand)),
        MethodDef::method("__isub__", NativeFn::OneArg(isub)),
        MethodDef::method("__ixor__", NativeFn::OneArg(ixor)),
    ]
);

method_table!(
    FROZEN_METHODS,
    frozen_new,
    [MethodDef::method("__hash__", NativeFn::NoArgs(hash))]
);

/// Methods of the builtin set iterator.
pub(super) static ITER_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(next)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(length_hint)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iter_reduce)),
];

fn receiver(value: Value) -> SetRef {
    SetRef::downcast(value).expect("set descriptor checked receiver")
}

fn check_args(rt: &mut Rt, name: &'static str, args: &[Value], names: Value) -> PyResult<()> {
    let nkw = Gc::<Tuple>::downcast(names).map_or(0, tuple::len);
    if nkw != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes no keyword arguments"),
        ));
    }
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at most 1 argument, got {}", args.len()),
        ));
    }
    Ok(())
}

fn set_new(rt: &mut Rt, cls: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("__new__ receiver class");
    Ok(allocate(rt, ty)?.value(rt))
}

fn frozen_new(rt: &mut Rt, cls: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("__new__ receiver class");
    let nkw = Gc::<Tuple>::downcast(names).map_or(0, tuple::len);
    let args = &args[..args.len() - nkw];
    // `frozenset_new`: keywords are refused unless a subclass defines its own `__init__`
    // (`type->tp_init == PyFrozenSet_Type.tp_init`).
    let frozenset = rt.ty(BuiltinType::FrozenSet);
    let init = Gc::<Str>::downcast(rt.name(crate::names::Name::Init)).expect("interned name");
    let checked_names =
        if ty == frozenset || crate::mro::lookup(ty, init) == crate::mro::lookup(frozenset, init) {
            names
        } else {
            Value::NONE
        };
    check_args(rt, "frozenset", args, checked_names)?;
    if ty == rt.ty(BuiltinType::FrozenSet)
        && args.len() == 1
        && rt.is_exact(args[0], BuiltinType::FrozenSet)
    {
        return Ok(args[0]);
    }
    let result = allocate(rt, ty)?;
    if let Some(source) = args.first() {
        iterable_into(rt, result, *source)?;
    }
    Ok(result.value(rt))
}

fn set_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    check_args(rt, "set", args, names)?;
    let set = receiver(this);
    clear_table(set);
    if let Some(source) = args.first() {
        iterable_into(rt, set, *source)?;
    }
    Ok(Value::NONE)
}

fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = list::from_slice(rt, &[])?;
    list::extend(
        rt,
        Gc::<List>::downcast(items).expect("reduction list"),
        this,
    )?;
    let args = tuple::from_slice(rt, &[items])?;
    let state = instance::getstate(rt, this)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, args, state])
}

fn sizeof_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let set = receiver(this);
    let size = typeops::allocation_size(rt, this) + set.table().cap.get() * size_of::<Entry>();
    int::from_i128(rt, size as i128)
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, receiver(this).table().used.get() as i64)
}
fn has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    Ok(Value::from_bool(contains(rt, receiver(this), key)?))
}
fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iterator(rt, receiver(this))
}
fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(
        rt,
        frozen_hash(Gc::<FrozenSet>::downcast(this).expect("frozenset receiver")),
    )
}

fn add(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let hash = container_hash(rt, key, "set element")?;
    add_hash(rt, receiver(this), key, hash)?;
    Ok(Value::NONE)
}

fn discard(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let (key, hash) = search_key(rt, key)?;
    remove_hash(rt, receiver(this), key, hash)?;
    Ok(Value::NONE)
}

fn remove(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let (search, hash) = search_key(rt, key)?;
    if !remove_hash(rt, receiver(this), search, hash)? {
        return Err(rt.raise(Exc::KeyError, key));
    }
    Ok(Value::NONE)
}

fn pop(rt: &mut Rt, this: Value) -> PyResult<Value> {
    pop_entry(rt, receiver(this))
}

fn clear_method(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear_table(receiver(this));
    Ok(Value::NONE)
}

const fn base_type(set: SetRef) -> BuiltinType {
    match set {
        SetRef::Mutable(_) => BuiltinType::Set,
        SetRef::Frozen(_) => BuiltinType::FrozenSet,
    }
}

fn empty_like(rt: &mut Rt, set: SetRef) -> PyResult<SetRef> {
    {
        let mapping_arg_0 = rt.ty(base_type(set));
        allocate(rt, mapping_arg_0)
    }
}

fn copy_set(rt: &mut Rt, set: SetRef) -> PyResult<SetRef> {
    let copy = empty_like(rt, set)?;
    let table = set.table();
    if table.used.get() != 0 {
        clone_table(rt, copy, table)?;
    }
    Ok(copy)
}

fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if rt.is_exact(this, BuiltinType::FrozenSet) {
        return Ok(this);
    }
    Ok(copy_set(rt, receiver(this))?.value(rt))
}

fn coerce(rt: &mut Rt, source: Value) -> PyResult<SetRef> {
    if let Some(set) = SetRef::downcast(source) {
        return Ok(set);
    }
    let set = {
        let mapping_arg_0 = rt.ty(BuiltinType::Set);
        allocate(rt, mapping_arg_0)
    }?;
    iterable_into(rt, set, source)?;
    Ok(set)
}

fn for_entries(
    rt: &mut Rt,
    set: SetRef,
    mut body: impl FnMut(&mut Rt, Entry) -> PyResult<()>,
) -> PyResult<()> {
    let mut index = 0;
    while index < set.table().cap.get() {
        let entry = set.table().entry(index);
        index += 1;
        if entry.key.is_unbound() || entry.key.is_missing() {
            continue;
        }
        body(rt, entry)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Operation {
    Union,
    Intersection,
    Difference,
    SymmetricDifference,
}

fn combine(rt: &mut Rt, a: SetRef, b: SetRef, operation: Operation) -> PyResult<SetRef> {
    if a.value(rt) == b.value(rt) {
        return match operation {
            Operation::Union | Operation::Intersection => copy_set(rt, a),
            Operation::Difference | Operation::SymmetricDifference => empty_like(rt, a),
        };
    }
    let result = empty_like(rt, a)?;
    if matches!(operation, Operation::Union) {
        {
            let mapping_arg_0 = result;
            let mapping_arg_1 = a.value(rt);
            iterable_into(rt, mapping_arg_0, mapping_arg_1)
        }?;
        {
            let mapping_arg_0 = result;
            let mapping_arg_1 = b.value(rt);
            iterable_into(rt, mapping_arg_0, mapping_arg_1)
        }?;
        return Ok(result);
    }
    // Intersection retains keys from the smaller operand, the right one on ties,
    // just as CPython does for equal but non-identical keys (e.g. True and 1).
    let intersection = matches!(operation, Operation::Intersection);
    let (scan, probe) = if intersection && b.table().used.get() <= a.table().used.get() {
        (b, a)
    } else {
        (a, b)
    };
    for_entries(rt, scan, |rt, entry| {
        let found = matches!(
            locate(rt, probe, entry.key, entry.hash)?,
            Location::Found(_)
        );
        let keep = if intersection { found } else { !found };
        if keep {
            add_hash(rt, result, entry.key, entry.hash)?;
        }
        Ok(())
    })?;
    if matches!(operation, Operation::SymmetricDifference) {
        for_entries(rt, b, |rt, entry| {
            if !matches!(locate(rt, a, entry.key, entry.hash)?, Location::Found(_)) {
                add_hash(rt, result, entry.key, entry.hash)?;
            }
            Ok(())
        })?;
    }
    Ok(result)
}

fn intersect_iterable(rt: &mut Rt, a: SetRef, source: Value) -> PyResult<SetRef> {
    if let Some(b) = SetRef::downcast(source) {
        return combine(rt, a, b, Operation::Intersection);
    }
    let result = empty_like(rt, a)?;
    let iterator = container::iter(rt, source)?;
    while let Some(key) = container::next(rt, iterator)? {
        let hash = hashing::hash(rt, key)?;
        if matches!(locate(rt, a, key, hash)?, Location::Found(_)) {
            add_hash(rt, result, key, hash)?;
            if result.table().used.get() >= a.table().used.get() {
                break;
            }
        }
    }
    Ok(result)
}

fn subtract_iterable(rt: &mut Rt, target: SetRef, source: Value) -> PyResult<()> {
    if source == target.value(rt) {
        clear_table(target);
        return Ok(());
    }
    if let Some(source) = SetRef::downcast(source) {
        return for_entries(rt, source, |rt, entry| {
            remove_hash(rt, target, entry.key, entry.hash)?;
            Ok(())
        });
    }
    let iterator = container::iter(rt, source)?;
    while let Some(key) = container::next(rt, iterator)? {
        let hash = container_hash(rt, key, "set element")?;
        remove_hash(rt, target, key, hash)?;
    }
    Ok(())
}

fn multi(rt: &mut Rt, this: Value, others: &[Value], operation: Operation) -> PyResult<Value> {
    let mut result =
        if matches!(operation, Operation::Union | Operation::Difference) || others.is_empty() {
            copy_set(rt, receiver(this))?
        } else {
            receiver(this)
        };
    for other in others {
        match operation {
            Operation::Union => iterable_into(rt, result, *other)?,
            Operation::Intersection => result = intersect_iterable(rt, result, *other)?,
            // `set_difference`: an exact dict not much smaller than the set is probed with
            // stored hashes, so its keys are not rehashed (`difference_update` rehashes them).
            Operation::Difference if core::ptr::eq(other, &others[0]) => {
                if let Some(source) = Gc::<crate::dict::Dict>::exact(*other)
                    && result.table().used.get() >> 2 <= crate::dict::len(source)
                {
                    let mut cursor = 0;
                    while let Some((key, hash)) =
                        crate::dict::next_key_hash(rt, source, &mut cursor)
                    {
                        remove_hash(rt, result, key, hash)?;
                    }
                } else {
                    subtract_iterable(rt, result, *other)?;
                }
            }
            Operation::Difference => subtract_iterable(rt, result, *other)?,
            Operation::SymmetricDifference => {
                let other = coerce(rt, *other)?;
                result = combine(rt, result, other, operation)?;
            }
        }
    }
    Ok(result.value(rt))
}

fn union(rt: &mut Rt, this: Value, others: &[Value]) -> PyResult<Value> {
    multi(rt, this, others, Operation::Union)
}
fn intersection(rt: &mut Rt, this: Value, others: &[Value]) -> PyResult<Value> {
    multi(rt, this, others, Operation::Intersection)
}
fn difference(rt: &mut Rt, this: Value, others: &[Value]) -> PyResult<Value> {
    multi(rt, this, others, Operation::Difference)
}
fn symmetric_difference(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    multi(rt, this, &[other], Operation::SymmetricDifference)
}

fn operator(rt: &mut Rt, this: Value, other: Value, operation: Operation) -> PyResult<Value> {
    let Some(other) = SetRef::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    Ok(combine(rt, receiver(this), other, operation)?.value(rt))
}
fn or(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    operator(rt, this, other, Operation::Union)
}
fn and(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    operator(rt, this, other, Operation::Intersection)
}
fn sub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    operator(rt, this, other, Operation::Difference)
}
fn xor(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    operator(rt, this, other, Operation::SymmetricDifference)
}
fn reflected_operator(
    rt: &mut Rt,
    this: Value,
    other: Value,
    operation: Operation,
) -> PyResult<Value> {
    let Some(other) = SetRef::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    Ok(combine(rt, other, receiver(this), operation)?.value(rt))
}
fn ror(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    reflected_operator(rt, this, other, Operation::Union)
}
fn rand(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    reflected_operator(rt, this, other, Operation::Intersection)
}
fn rsub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    reflected_operator(rt, this, other, Operation::Difference)
}
fn rxor(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    reflected_operator(rt, this, other, Operation::SymmetricDifference)
}

fn update(rt: &mut Rt, this: Value, others: &[Value]) -> PyResult<Value> {
    for other in others {
        iterable_into(rt, receiver(this), *other)?;
    }
    Ok(Value::NONE)
}

fn replace(rt: &Rt, target: SetRef, source: SetRef) {
    if target.value(rt) == source.value(rt) {
        return;
    }
    let a = target.table();
    let b = source.table();
    a.entries.swap(&b.entries);
    a.cap.swap(&b.cap);
    a.used.swap(&b.used);
    a.filled.swap(&b.filled);
    a.finger.swap(&b.finger);
    a.mutations.set(a.mutations.get().wrapping_add(1));
    b.mutations.set(b.mutations.get().wrapping_add(1));
    target.barrier(rt);
    source.barrier(rt);
}

fn intersection_update(rt: &mut Rt, this: Value, others: &[Value]) -> PyResult<Value> {
    let result = intersection(rt, this, others)?;
    replace(rt, receiver(this), receiver(result));
    Ok(Value::NONE)
}

fn difference_update(rt: &mut Rt, this: Value, others: &[Value]) -> PyResult<Value> {
    for other in others {
        subtract_iterable(rt, receiver(this), *other)?;
    }
    Ok(Value::NONE)
}

fn symmetric_difference_update(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = symmetric_difference(rt, this, other)?;
    replace(rt, receiver(this), receiver(result));
    Ok(Value::NONE)
}

fn inplace(rt: &mut Rt, this: Value, other: Value, operation: Operation) -> PyResult<Value> {
    if SetRef::downcast(other).is_none() {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    match operation {
        Operation::Union => {
            update(rt, this, &[other])?;
        }
        Operation::Intersection => {
            intersection_update(rt, this, &[other])?;
        }
        Operation::Difference => {
            difference_update(rt, this, &[other])?;
        }
        Operation::SymmetricDifference => {
            symmetric_difference_update(rt, this, other)?;
        }
    }
    Ok(this)
}
fn ior(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    inplace(rt, this, other, Operation::Union)
}
fn iand(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    inplace(rt, this, other, Operation::Intersection)
}
fn isub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    inplace(rt, this, other, Operation::Difference)
}
fn ixor(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    inplace(rt, this, other, Operation::SymmetricDifference)
}

fn subset(rt: &mut Rt, a: SetRef, b: SetRef) -> PyResult<bool> {
    if a.table().used.get() > b.table().used.get() {
        return Ok(false);
    }
    let mut found = true;
    for_entries(rt, a, |rt, entry| {
        if found {
            found = matches!(locate(rt, b, entry.key, entry.hash)?, Location::Found(_));
        }
        Ok(())
    })?;
    Ok(found)
}

fn issubset(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let set = receiver(this);
    if let Some(other) = SetRef::downcast(other) {
        return Ok(Value::from_bool(subset(rt, set, other)?));
    }
    let intersection = intersect_iterable(rt, set, other)?;
    Ok(Value::from_bool(
        intersection.table().used.get() == set.table().used.get(),
    ))
}
fn issuperset(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let set = receiver(this);
    if let Some(other) = SetRef::downcast(other) {
        return Ok(Value::from_bool(subset(rt, other, set)?));
    }
    let iterator = container::iter(rt, other)?;
    while let Some(key) = container::next(rt, iterator)? {
        let hash = container_hash(rt, key, "set element")?;
        if !matches!(locate(rt, set, key, hash)?, Location::Found(_)) {
            return Ok(Value::FALSE);
        }
    }
    Ok(Value::TRUE)
}
fn isdisjoint(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let set = receiver(this);
    if let Some(other) = SetRef::downcast(other) {
        let mut disjoint = true;
        for_entries(rt, other, |rt, entry| {
            if disjoint {
                disjoint = !matches!(locate(rt, set, entry.key, entry.hash)?, Location::Found(_));
            }
            Ok(())
        })?;
        return Ok(Value::from_bool(disjoint));
    }
    let iterator = container::iter(rt, other)?;
    while let Some(key) = container::next(rt, iterator)? {
        let hash = container_hash(rt, key, "set element")?;
        if matches!(locate(rt, set, key, hash)?, Location::Found(_)) {
            return Ok(Value::FALSE);
        }
    }
    Ok(Value::TRUE)
}

fn comparison(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    rt.check_native_stack(" in comparison")?;
    let Some(b) = SetRef::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let a = receiver(this);
    let alen = a.table().used.get();
    let blen = b.table().used.get();
    let result = match op {
        RichOp::Eq | RichOp::Ne => {
            let equal = alen == blen && subset(rt, a, b)?;
            equal == (op == RichOp::Eq)
        }
        RichOp::Lt => alen < blen && subset(rt, a, b)?,
        RichOp::Le => subset(rt, a, b)?,
        RichOp::Gt => alen > blen && subset(rt, b, a)?,
        RichOp::Ge => subset(rt, b, a)?,
    };
    Ok(Value::from_bool(result))
}
fn equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Eq)
}
fn not_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Ne)
}
fn less(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Lt)
}
fn less_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Le)
}
fn greater(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Gt)
}
fn greater_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Ge)
}

fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = rt.repr_guard(this, |rt| {
        let set = receiver(this);
        let exact_set = rt.is_exact(this, BuiltinType::Set);
        let wrapped = !exact_set || set.table().used.get() == 0;
        let mut text: Vec<u32> = if wrapped {
            format!("{}(", rt.type_name(this))
                .chars()
                .map(u32::from)
                .collect()
        } else {
            Vec::new()
        };
        if set.table().used.get() != 0 {
            text.push(u32::from('{'));
            // CPython snapshots the elements before invoking any of their repr callbacks.
            let snapshot = list::from_slice(rt, &[])?;
            let snapshot = Gc::<List>::downcast(snapshot).expect("new repr snapshot");
            for index in 0..set.table().cap.get() {
                let key = set.table().entry(index).key;
                if !key.is_unbound() && !key.is_missing() {
                    list::append(rt, snapshot, key)?;
                }
            }
            let snapshot_value = snapshot.value(rt);
            let rendered = repr::repr(rt, snapshot_value)?;
            let rendered = Gc::<Str>::downcast(rendered).expect("repr string");
            text.extend(
                string::code_points(rendered)
                    .skip(1)
                    .take(string::len(rendered) - 2),
            );
            text.push(u32::from('}'));
        }
        if wrapped {
            text.push(u32::from(')'));
        }
        string::from_code_points(rt, &text)
    })?;
    if let Some(value) = result {
        Ok(value)
    } else {
        let mapping_arg_0 = &format!("{}(...)", rt.type_name(this));
        string::from_str(rt, mapping_arg_0)
    }
}

const fn iter_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iter_next(
        rt,
        Gc::<SetIter>::downcast(this).expect("set iterator receiver"),
    )?
    .ok_or_else(|| rt.raise(Exc::StopIteration, ErrArg::Empty))
}
fn iter_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let it = Gc::<SetIter>::downcast(this).expect("set iterator receiver");
    let items = list::from_slice(rt, &[])?;
    let output = Gc::<List>::downcast(items).expect("reduction list");
    if let Some(set) = SetRef::downcast(it.set.get()) {
        if it.failed.get() || set.table().used.get() != it.size.get() {
            return Err(rt.raise(Exc::RuntimeError, "Set changed size during iteration"));
        }
        if it.remaining.get() < 0 {
            return Err(container::negative_length_hint(rt, this));
        }
        let mut cursor = it.cursor.get();
        while let Some(key) = next_key(set, &mut cursor) {
            list::append(rt, output, key)?;
        }
    }
    iterator_reduction(rt, items)
}

fn length_hint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let it = Gc::<SetIter>::downcast(this).expect("set iterator receiver");
    let count = SetRef::downcast(it.set.get())
        .filter(|s| s.table().used.get() == it.size.get() && !it.failed.get())
        .map_or(0, |_| it.remaining.get());
    int::from_i64(rt, count as i64)
}
