//! `collections.OrderedDict` as the C type of `Objects/odictobject.c`: a dict subclass with
//! the C views (`odict_keys`, `odict_values`, `odict_items`), iterator (`odict_iterator`),
//! methods and messages. Its order is the dict's own entry order (ADR 0046): `move_to_end`
//! reorders the table itself, and a mutation counter (`od_state`) lets iterators and
//! comparisons detect changes made while they run.

use super::*;
use objects::typeops::{self, StaticTypeSpec};
use objects::{RichOp, TypeFlags, attrs, compare, list, mro, repr, string};

use crate::stdlib::clinic::{self, Signature};

/// Instance field of an `OrderedDict`: the mutation counter (`od_state`).
const STATE: usize = 0;
/// Instance field of an `OrderedDict`: its `__dict__`.
const DICT_FIELD: u16 = 1;

/// Iterator fields: the ordered dict (`None` once exhausted), the kind bits, the entry
/// cursor, the expected size (-1 once a size change was reported) and the expected state.
const ITER_DICT: usize = 0;
const ITER_KIND: usize = 1;
const ITER_CURSOR: usize = 2;
const ITER_SIZE: usize = 3;
const ITER_STATE: usize = 4;
const ITER_FIELDS: u16 = 5;

/// Iterator kinds (`_odict_ITER_*`).
const REVERSED: i64 = 1;
const KEYS: i64 = 2;
const VALUES: i64 = 4;
const ITEMS: i64 = KEYS | VALUES;

/// Installs `OrderedDict`, its three views and its iterator.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Dict);
    let mut layout = base.layout();
    debug_assert_eq!(layout.fields, 0, "dict instances carry no fields");
    layout.fields = 2;
    layout.dict_field = DICT_FIELD;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "OrderedDict",
            module: "collections",
            doc: Some("Dictionary that remembers insertion order"),
            layout,
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
            methods: METHODS,
        },
        &[base],
    )?;
    vm.register_type(&ORDERED_DICT, ty);
    for (key, name, base) in [
        (&ODICT_KEYS, "odict_keys", BuiltinType::DictKeys),
        (&ODICT_VALUES, "odict_values", BuiltinType::DictValues),
        (&ODICT_ITEMS, "odict_items", BuiltinType::DictItems),
    ] {
        let base = vm.rt.ty(base);
        let view = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "builtins",
                doc: None,
                layout: instance::layout(1),
                flags: TypeFlags::NONE,
                methods: VIEW_METHODS,
            },
            &[base],
        )?;
        vm.register_type(key, view);
    }
    let iterator = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "odict_iterator",
            module: "builtins",
            doc: None,
            layout: instance::layout(ITER_FIELDS),
            flags: TypeFlags::NONE,
            methods: ITERATOR_METHODS,
        },
        &[],
    )?;
    vm.register_type(&ODICT_ITERATOR, iterator);
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "OrderedDict", value)
}

/// The dict table of an `OrderedDict` (its own storage).
fn table(this: Value) -> Gc<dict::Dict> {
    Gc::<dict::Dict>::downcast(this).expect("OrderedDict storage")
}

/// Whether `value` is an `OrderedDict` or a subclass instance (`PyODict_Check`).
fn is_odict(rt: &mut Rt, value: Value) -> bool {
    let ty = registered(rt, &ORDERED_DICT);
    mro::is_subtype(rt.type_of(value), ty)
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("odict counters fit immediate ints")
}

fn counter(rt: &Rt, this: Value, index: usize) -> i64 {
    let value = field(rt, this, index);
    if value.is_unbound() {
        0
    } else {
        int::to_i64(value).expect("odict counter")
    }
}

/// The mutation counter of an ordered dict.
fn state_of(rt: &Rt, this: Value) -> i64 {
    counter(rt, this, STATE)
}

/// Records a change of the ordering (a key added, removed or moved).
fn bump(rt: &Rt, storage: Gc<dict::Dict>) {
    let fields = storage.fields();
    let state = fields.get(STATE);
    let state = if state.is_unbound() {
        0
    } else {
        state.as_int()
    };
    fields.set(rt, STATE, small((state + 1) & 0x3fff_ffff));
}

fn mutated(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::RuntimeError, "OrderedDict mutated during iteration")
}

// ---- construction and update ----

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("expected at most 1 argument, got {positional}"),
        ));
    }
    update(rt, this, args, names)
}

/// `mutablemapping_update`: one optional mapping or iterable of pairs, then the keywords.
fn update(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("update() takes at most 1 positional argument ({positional} given)"),
        ));
    }
    if positional == 1 {
        update_arg(rt, this, args[0])?;
    }
    if let Some(keywords) = keywords {
        for index in 0..count {
            let key = tuple::item(keywords, index);
            container::setitem(rt, this, key, args[positional + index])?;
        }
    }
    Ok(Value::NONE)
}

/// `mutablemapping_update_arg`: an exact dict or frozendict by its items, an object with
/// `keys()` by key, one with `items()` by pair, anything else as an iterable of pairs.
fn update_arg(rt: &mut Rt, this: Value, other: Value) -> PyResult<()> {
    if other.is_dict() || rt.is_exact(other, BuiltinType::FrozenDict) {
        let source = dict::storage(other).expect("dict storage");
        let pairs = list::from_slice(rt, &[])?;
        let pairs_list = Gc::<list::List>::exact(pairs).expect("new list");
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            let pair = tuple::from_slice(rt, &[key, value])?;
            list::append(rt, pairs_list, pair)?;
        }
        return add_pairs(rt, this, pairs);
    }
    let keys_name = intern::intern_static(rt, "keys")?;
    if let Some(keys) = attribute::getattr_opt(rt, other, keys_name)? {
        let keys = call::call(rt, keys, &[], Value::NONE)?;
        let iterator = container::iter(rt, keys)?;
        while let Some(key) = container::next(rt, iterator)? {
            let value = container::getitem(rt, other, key)?;
            container::setitem(rt, this, key, value)?;
        }
        return Ok(());
    }
    let items_name = intern::intern_static(rt, "items")?;
    if let Some(items) = attribute::getattr_opt(rt, other, items_name)? {
        let items = call::call(rt, items, &[], Value::NONE)?;
        return add_pairs(rt, this, items);
    }
    add_pairs(rt, this, other)
}

/// `mutablemapping_add_pairs`: each item of `pairs` unpacks to exactly a key and a value.
fn add_pairs(rt: &mut Rt, this: Value, pairs: Value) -> PyResult<()> {
    let iterator = container::iter(rt, pairs)?;
    while let Some(pair) = container::next(rt, iterator)? {
        let inner = container::iter(rt, pair)?;
        let Some(key) = container::next(rt, inner)? else {
            return Err(rt.raise(Exc::ValueError, "need more than 0 values to unpack"));
        };
        let Some(value) = container::next(rt, inner)? else {
            return Err(rt.raise(Exc::ValueError, "need more than 1 value to unpack"));
        };
        if container::next(rt, inner)?.is_some() {
            return Err(rt.raise(Exc::ValueError, "too many values to unpack (expected 2)"));
        }
        container::setitem(rt, this, key, value)?;
    }
    Ok(())
}

// ---- mapping protocol ----

/// `PyODict_SetItem`: a new key extends the order; the key is hashed like any object (an
/// unhashable key reads `unhashable type: 'T'`, not dict's `cannot use ... as a dict key`).
fn setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let storage = table(this);
    let mut before = dict::len(storage);
    if let Some(result) = dict::set_fast(rt, storage, args[0], args[1]) {
        result?;
    } else {
        let hash = objects::hashing::hash(rt, args[0])?;
        // Hashing may have run Python and changed the number of entries.
        before = dict::len(storage);
        dict::setitem_known_hash(rt, storage, args[0], args[1], hash)?;
    }
    finish_set(rt, storage, before);
    Ok(Value::NONE)
}

fn trace_setitem(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[key, value] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    let storage = table(this);
    if dict::watchers(storage) != 0 {
        return None;
    }
    let before = dict::len(storage);
    Some(dict::set_fast(rt, storage, key, value)?.map(|()| {
        finish_set(rt, storage, before);
        Value::NONE
    }))
}

fn finish_set(rt: &Rt, storage: Gc<dict::Dict>, before: usize) {
    if dict::len(storage) != before {
        bump(rt, storage);
    }
}

/// `PyODict_DelItem`: `KeyError` for a missing key.
fn delitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let hash = objects::hashing::hash(rt, key)?;
    let storage = table(this);
    if dict::pop_known_hash(rt, storage, key, hash)?.is_none() {
        return Err(rt.raise(Exc::KeyError, key));
    }
    bump(rt, storage);
    Ok(Value::NONE)
}

fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, KEYS)
}

fn reversed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, KEYS | REVERSED)
}

// ---- methods ----

/// `odict_repr`: `Name()` when empty, else `Name({...})` over a dict copy; `...` when
/// recursive.
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = type_name(rt, this);
    if dict::len(table(this)) == 0 {
        let mut output = repr_start(name, 1);
        output.push(u32::from(')'));
        return string::from_code_points(rt, &output);
    }
    let rendered = rt.repr_guard(this, |rt| {
        // `PyDict_Copy`: a subclass with its own iteration goes through `keys()`.
        let copy = if rt.type_of(this) == registered(rt, &ORDERED_DICT) {
            dict::copy(rt, table(this))?
        } else {
            let copy = dict::new(rt)?;
            dict::update_mapping(rt, Gc::<dict::Dict>::exact(copy).expect("new dict"), this)?;
            copy
        };
        repr::repr(rt, copy)
    })?;
    let Some(contents) = rendered else {
        return string::from_str(rt, "...");
    };
    let contents = Gc::<string::Str>::downcast(contents).expect("repr string");
    let mut output = repr_start(name, string::len(contents) + 1);
    append_text(&mut output, contents);
    output.push(u32::from(')'));
    string::from_code_points(rt, &output)
}

/// `OrderedDict.__reduce__`: `(type, (), state, None, iter(items()))`.
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = state(rt, this)?;
    let class = rt.type_of(this).value(rt);
    let name = intern::intern_static(rt, "items")?;
    let items = attribute::getattr(rt, this, name)?;
    let items = call::call(rt, items, &[], Value::NONE)?;
    let iterator = container::iter(rt, items)?;
    let empty = rt.shared().consts.empty_tuple;
    tuple::from_slice(rt, &[class, empty, state, Value::NONE, iterator])
}

/// `OrderedDict.__sizeof__`: the dict's size plus the two instance fields.
fn sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::Dict).value(rt);
    let name = intern::intern_static(rt, "__sizeof__")?;
    let method = attribute::getattr(rt, class, name)?;
    let size = call::call_with_self(rt, method, this, &[], Value::NONE)?;
    let fields = small(2 * size_of::<Value>() as i64);
    number::binary_op(rt, objects::BinOp::Add, size, fields)
}

static SETDEFAULT: Signature = Signature {
    name: "setdefault",
    qualified: "OrderedDict.setdefault",
    params: &["key", "default"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `OrderedDict.setdefault`: never calls `__missing__`; subclasses go through the
/// mapping protocols.
fn setdefault(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, default] = clinic::bind(rt, &SETDEFAULT, args, names)?;
    let default = if default.is_missing() {
        Value::NONE
    } else {
        default
    };
    if rt.type_of(this) == registered(rt, &ORDERED_DICT) {
        if let Some(value) = dict::lookup(rt, table(this), key)? {
            return Ok(value);
        }
        setitem(rt, this, &[key, default])?;
        return Ok(default);
    }
    if container::contains(rt, this, key)? {
        return container::getitem(rt, this, key);
    }
    container::setitem(rt, this, key, default)?;
    Ok(default)
}

static POP: Signature = Signature {
    name: "pop",
    qualified: "OrderedDict.pop",
    params: &["key", "default"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `OrderedDict.pop`: never calls `__missing__`.
fn pop(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, default] = clinic::bind(rt, &POP, args, names)?;
    let hash = objects::hashing::hash(rt, key)?;
    let storage = table(this);
    match dict::pop_known_hash(rt, storage, key, hash)? {
        Some(value) => {
            bump(rt, storage);
            Ok(value)
        }
        None if !default.is_missing() => Ok(default),
        None => Err(rt.raise(Exc::KeyError, key)),
    }
}

static POPITEM: Signature = Signature {
    name: "popitem",
    qualified: "OrderedDict.popitem",
    params: &["last"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

/// These two methods end in the same optional `last` parameter. A single keyword in
/// its natural position needs no argument shuffle; Clinic handles all other spellings,
/// keyword orders, subclasses and error messages.
#[inline]
fn bind_end<const N: usize>(
    rt: &mut Rt,
    signature: &Signature,
    args: &[Value],
    names: Value,
) -> PyResult<[Value; N]> {
    if let Ok(all) = <&[Value; N]>::try_from(args)
        && (names.is_none() || Gc::<tuple::Tuple>::downcast(names).is_some_and(|names| {
            tuple::len(names) == 1
                && Gc::<string::Str>::exact(tuple::item(names, 0)).is_some_and(|name| {
                    string::narrow_units(&name) == Some(b"last".as_slice())
                })
        }))
    {
        return Ok(*all);
    }
    clinic::bind(rt, signature, args, names)
}

/// `OrderedDict.popitem`: LIFO when `last`, FIFO otherwise.
fn popitem(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [last] = bind_end(rt, &POPITEM, args, names)?;
    let last = clinic::flag(rt, last, true)?;
    let storage = table(this);
    let Some((key, value)) = dict::pop_ordered_end(rt, storage, last)? else {
        return Err(rt.raise(Exc::KeyError, "dictionary is empty"));
    };
    finish_pop(rt, storage, key, value)
}

fn trace_popitem(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let [last] = match bind_end(rt, &POPITEM, args, names) {
        Ok(args) => args,
        Err(err) => return Some(Err(err)),
    };
    let storage = table(this);
    let (key, value) = dict::pop_ordered_end_fast(rt, storage, trace_last(last)?)?;
    Some(finish_pop(rt, storage, key, value))
}

fn finish_pop(rt: &mut Rt, storage: Gc<dict::Dict>, key: Value, value: Value) -> PyResult<Value> {
    bump(rt, storage);
    tuple::from_slice(rt, &[key, value])
}

static MOVE_TO_END: Signature = Signature {
    name: "move_to_end",
    qualified: "OrderedDict.move_to_end",
    params: &["key", "last"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `OrderedDict.move_to_end`: `KeyError` for a missing key; the key already at that end
/// (the same object) stays put.
fn move_to_end(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, last] = bind_end(rt, &MOVE_TO_END, args, names)?;
    let last = clinic::flag(rt, last, true)?;
    let storage = table(this);
    let moved = dict::move_ordered_key(rt, storage, key, last)?;
    Ok(finish_move(rt, storage, moved))
}

fn trace_move_to_end(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let [key, last] = match bind_end(rt, &MOVE_TO_END, args, names) {
        Ok(args) => args,
        Err(err) => return Some(Err(err)),
    };
    let storage = table(this);
    Some(
        dict::move_ordered_key_fast(rt, storage, key, trace_last(last)?)?
            .map(|moved| finish_move(rt, storage, moved)),
    )
}

const fn trace_last(last: Value) -> Option<bool> {
    match last {
        Value::MISSING | Value::TRUE => Some(true),
        Value::FALSE => Some(false),
        _ => None,
    }
}

fn finish_move(rt: &Rt, storage: Gc<dict::Dict>, moved: bool) -> Value {
    if moved {
        bump(rt, storage);
    }
    Value::NONE
}

fn clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let storage = table(this);
    dict::clear(rt, storage);
    bump(rt, storage);
    Ok(Value::NONE)
}

/// `OrderedDict.copy`: an exact copy reads the table, a subclass goes through
/// `type(od)()` and the mapping protocols; a change of order while copying is an error.
fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let exact = rt.type_of(this) == registered(rt, &ORDERED_DICT);
    let result = call::call(rt, class, &[], Value::NONE)?;
    let state = state_of(rt, this);
    let mut cursor = 0;
    loop {
        let Some((key, value)) = dict::next_item(table(this), &mut cursor) else {
            return Ok(result);
        };
        if exact {
            setitem(rt, result, &[key, value])?;
        } else {
            let value = container::getitem(rt, this, key)?;
            container::setitem(rt, result, key, value)?;
        }
        if state_of(rt, this) != state {
            return Err(mutated(rt));
        }
    }
}

static FROMKEYS: Signature = Signature {
    name: "fromkeys",
    qualified: "OrderedDict.fromkeys",
    params: &["iterable", "value"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `OrderedDict.fromkeys` (`_PyDict_FromKeys`): `cls()`, then one item assignment per key.
fn fromkeys(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [iterable, value] = clinic::bind(rt, &FROMKEYS, args, names)?;
    let value = if value.is_missing() {
        Value::NONE
    } else {
        value
    };
    let result = call::call(rt, class, &[], Value::NONE)?;
    let iterator = container::iter(rt, iterable)?;
    while let Some(key) = container::next(rt, iterator)? {
        container::setitem(rt, result, key, value)?;
    }
    Ok(result)
}

fn keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    view(rt, this, &ODICT_KEYS)
}

fn values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    view(rt, this, &ODICT_VALUES)
}

fn items(rt: &mut Rt, this: Value) -> PyResult<Value> {
    view(rt, this, &ODICT_ITEMS)
}

fn view(rt: &mut Rt, this: Value, key: &'static TypeKey) -> PyResult<Value> {
    let ty = registered(rt, key);
    dict::new_view(rt, table(this), ty)
}

// ---- comparison and union ----

/// Whether the two ordered dicts list equal keys in the same order (`_odict_keys_equal`).
fn keys_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let (state_a, state_b) = (state_of(rt, a), state_of(rt, b));
    let (mut cursor_a, mut cursor_b) = (0, 0);
    loop {
        let next_a = dict::next_item(table(a), &mut cursor_a);
        let next_b = dict::next_item(table(b), &mut cursor_b);
        let (Some((key_a, _)), Some((key_b, _))) = (next_a, next_b) else {
            return Ok(next_a.is_none() && next_b.is_none());
        };
        let equal = compare::eq(rt, key_a, key_b)?;
        if state_of(rt, a) != state_a || state_of(rt, b) != state_b {
            return Err(mutated(rt));
        }
        if !equal {
            return Ok(false);
        }
    }
}

/// `odict_richcompare`: equality is the dict's, and between two ordered dicts the order of
/// the keys too; orderings are not supported.
fn richcompare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !is_odict(rt, this) || dict::storage(other).is_none() {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if !matches!(op, RichOp::Eq | RichOp::Ne) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let a = table(this);
    let b = dict::storage(other).expect("dict storage");
    let equal = dict::eq(rt, a, b)?;
    if !is_odict(rt, other) || !equal {
        return Ok(Value::from_bool(equal == (op == RichOp::Eq)));
    }
    let same_order = keys_equal(rt, this, other)?;
    Ok(Value::from_bool(same_order == (op == RichOp::Eq)))
}

fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Eq)
}
fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Ne)
}
fn lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Lt)
}
fn le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Le)
}
fn gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Gt)
}
fn ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Ge)
}

/// `odict_or`: `type(od)(left)` updated with `right`, when the other operand is a dict or
/// frozendict.
fn union(rt: &mut Rt, left: Value, right: Value, odict: Value, other: Value) -> PyResult<Value> {
    if dict::storage(other).is_none() {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let class = rt.type_of(odict).value(rt);
    let result = call::call(rt, class, &[left], Value::NONE)?;
    update_arg(rt, result, right)?;
    Ok(result)
}

fn or(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    union(rt, this, other, this, other)
}

fn ror(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    union(rt, other, this, this, other)
}

fn ior(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    update_arg(rt, this, other)?;
    Ok(this)
}

// ---- views ----

/// The ordered dict a view belongs to.
fn view_odict(rt: &Rt, this: Value) -> Value {
    field(rt, this, 0)
}

/// The iterator kind of a view type.
fn view_kind(rt: &mut Rt, this: Value) -> i64 {
    let ty = rt.type_of(this);
    if mro::is_subtype(ty, registered(rt, &ODICT_VALUES)) {
        VALUES
    } else if mro::is_subtype(ty, registered(rt, &ODICT_ITEMS)) {
        ITEMS
    } else {
        KEYS
    }
}

fn view_iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let kind = view_kind(rt, this);
    let odict = view_odict(rt, this);
    new_iterator(rt, odict, kind)
}

fn view_reversed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let kind = view_kind(rt, this) | REVERSED;
    let odict = view_odict(rt, this);
    new_iterator(rt, odict, kind)
}

// ---- iterator ----

/// `odictiter_new`: positioned before the first (or after the last) entry.
fn new_iterator(rt: &mut Rt, odict: Value, kind: i64) -> PyResult<Value> {
    let ty = registered(rt, &ODICT_ITERATOR);
    let iterator = instance::new(rt, ty)?;
    let storage = table(odict);
    let size = dict::len(storage);
    let cursor = if kind & REVERSED != 0 {
        dict::entries_end(storage)
    } else {
        0
    };
    // An empty dict gives an iterator that is already exhausted.
    set(
        rt,
        iterator,
        ITER_DICT,
        if size == 0 { Value::NONE } else { odict },
    );
    set(rt, iterator, ITER_KIND, small(kind));
    set(rt, iterator, ITER_CURSOR, small(cursor as i64));
    set(rt, iterator, ITER_SIZE, small(size as i64));
    let state = state_of(rt, odict);
    set(rt, iterator, ITER_STATE, small(state));
    Ok(iterator)
}

/// The next key and value of an iterator, after CPython's change checks; `None` once
/// exhausted. The iterator is exhausted as soon as its last item is returned.
fn advance(rt: &mut Rt, iterator: Value) -> PyResult<Option<(Value, Value)>> {
    let odict = field(rt, iterator, ITER_DICT);
    if odict.is_none() {
        return Ok(None);
    }
    if state_of(rt, odict) != counter(rt, iterator, ITER_STATE) {
        set(rt, iterator, ITER_DICT, Value::NONE);
        return Err(mutated(rt));
    }
    let storage = table(odict);
    if counter(rt, iterator, ITER_SIZE) != dict::len(storage) as i64 {
        // The error repeats on every later call.
        set(rt, iterator, ITER_SIZE, small(-1));
        return Err(rt.raise(
            Exc::RuntimeError,
            "OrderedDict changed size during iteration",
        ));
    }
    let reversed = counter(rt, iterator, ITER_KIND) & REVERSED != 0;
    let mut cursor = counter(rt, iterator, ITER_CURSOR) as usize;
    let step = |storage, cursor: &mut usize| {
        if reversed {
            dict::prev_item(storage, cursor)
        } else {
            dict::next_item(storage, cursor)
        }
    };
    let Some(item) = step(storage, &mut cursor) else {
        set(rt, iterator, ITER_DICT, Value::NONE);
        return Ok(None);
    };
    set(rt, iterator, ITER_CURSOR, small(cursor as i64));
    let mut probe = cursor;
    if step(storage, &mut probe).is_none() {
        set(rt, iterator, ITER_DICT, Value::NONE);
    }
    Ok(Some(item))
}

/// The value an iterator of `kind` yields for one entry.
fn produce(rt: &mut Rt, kind: i64, (key, value): (Value, Value)) -> PyResult<Value> {
    match kind & ITEMS {
        KEYS => Ok(key),
        VALUES => Ok(value),
        _ => tuple::from_slice(rt, &[key, value]),
    }
}

const fn iterator_self(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let kind = counter(rt, this, ITER_KIND);
    match advance(rt, this)? {
        Some(item) => produce(rt, kind, item),
        None => Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty)),
    }
}

/// `odictiter_reduce`: `(iter, (list of the remaining items,))`, consuming a copy.
fn iterator_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = rt.type_of(this);
    let copy = instance::new(rt, ty)?;
    for index in 0..usize::from(ITER_FIELDS) {
        let value = field(rt, this, index);
        set(rt, copy, index, value);
    }
    let kind = counter(rt, this, ITER_KIND);
    let remaining = list::from_slice(rt, &[])?;
    let remaining_list = Gc::<list::List>::exact(remaining).expect("new list");
    while let Some(item) = advance(rt, copy)? {
        let value = produce(rt, kind, item)?;
        list::append(rt, remaining_list, value)?;
    }
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    let builtins = unsafe { VmThread::from_rt(rt) }.builtins();
    let builtins = Gc::<dict::Dict>::exact(builtins).expect("builtins dict");
    let name = intern::intern_static(rt, "iter")?;
    let Some(iter) = dict::lookup(rt, builtins, name)? else {
        return Err(rt.raise(Exc::RuntimeError, "lost builtins.iter"));
    };
    let arguments = tuple::from_slice(rt, &[remaining])?;
    tuple::from_slice(rt, &[iter, arguments])
}

// ---- tables ----

static METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: setitem,
        },
    )
    .with_trace(trace_setitem)
    // Only an insertion bumps the order state (`finish_set`); an overwrite is dict's.
    .with_dict_overwrite(),
    MethodDef::method("__delitem__", NativeFn::OneArg(delitem)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
    MethodDef::none("__hash__"),
    MethodDef::method("__or__", NativeFn::OneArg(or)),
    MethodDef::method("__ror__", NativeFn::OneArg(ror)),
    MethodDef::method("__ior__", NativeFn::OneArg(ior)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::class_method("fromkeys", NativeFn::Keywords(fromkeys)).with_doc(
        "fromkeys($type, /, iterable, value=None)\n--\n\nCreate a new ordered dictionary with keys from iterable and values set to value.",
    ),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof))
        .with_doc("__sizeof__($self, /)\n--\n\n"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce))
        .with_doc("__reduce__($self, /)\n--\n\nReturn state information for pickling"),
    MethodDef::method("setdefault", NativeFn::Keywords(setdefault)).with_doc(
        "setdefault($self, /, key, default=None)\n--\n\nInsert key with a value of default if key is not in the dictionary.\n\nReturn the value for key if key is in the dictionary, else default.",
    ),
    MethodDef::method("pop", NativeFn::Keywords(pop)).with_doc(
        "pop($self, /, key, default=<unrepresentable>)\n--\n\nod.pop(key[,default]) -> v, remove specified key and return the corresponding value.\n\nIf the key is not found, return the default if given; otherwise,\nraise a KeyError.",
    ),
    MethodDef::method("popitem", NativeFn::Keywords(popitem)).with_trace(trace_popitem).with_doc(
        "popitem($self, /, last=True)\n--\n\nRemove and return a (key, value) pair from the dictionary.\n\nPairs are returned in LIFO order if last is true or FIFO order if\nfalse.",
    ),
    MethodDef::method("keys", NativeFn::NoArgs(keys)),
    MethodDef::method("values", NativeFn::NoArgs(values)),
    MethodDef::method("items", NativeFn::NoArgs(items)),
    MethodDef::method("update", NativeFn::Keywords(update)),
    MethodDef::method("clear", NativeFn::NoArgs(clear))
        .with_doc("clear($self, /)\n--\n\nRemove all items from ordered dict."),
    MethodDef::method("copy", NativeFn::NoArgs(copy))
        .with_doc("copy($self, /)\n--\n\nA shallow copy of ordered dict."),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reversed)).with_doc(
        "__reversed__($self, /)\n--\n\nod.__reversed__() <==> reversed(od)",
    ),
    MethodDef::method("move_to_end", NativeFn::Keywords(move_to_end)).with_trace(trace_move_to_end).with_doc(
        "move_to_end($self, /, key, last=True)\n--\n\nMove an existing element to the end (or beginning if last is false).\n\nRaise KeyError if the element does not exist.",
    ),
];

static VIEW_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(view_iterate)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(view_reversed)),
];

static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_next)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iterator_reduce))
        .with_doc("Return state information for pickling"),
];
