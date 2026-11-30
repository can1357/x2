//! Shared pieces of the `enum` port: where the natives find the module's globals, the names
//! they look up, the private predicates of `enum.py`, and small helpers that spell Python's
//! operations through the attribute and call protocols.

use objects::compare::RichOp;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::number::BinOp;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Raised, attribute, compare, container, mro, number, repr, string, typeops,
};
use vm::binding::{Gc, Name, PyResult, Rt, Value, protocol};
use vm::{StateKey, VmThread};

/// The namespace of the `enum` module the port last executed in this interpreter: where the
/// natives read the globals the source reads at call time (`Flag`, `EJECT`, `auto`, ...).
pub(super) static NAMESPACE: StateKey = StateKey::new("enum.namespace");

/// The `_auto_null` sentinel, `auto.__init__`'s default (bound when the class is made, as the
/// source's default is).
pub(super) static AUTO_NULL: StateKey = StateKey::new("enum._auto_null");

/// The `_not_given` sentinel, `EnumType.__call__`'s default for `names`.
pub(super) static NOT_GIVEN: StateKey = StateKey::new("enum._not_given");

/// The classes of the members file that hold Python methods of Rust classes (`EnumType`,
/// `Flag`) and the class `_simple_enum` converts into `EnumCheck`, by name.
pub(super) static HOLDERS: StateKey = StateKey::new("enum.holders");

/// Declares the `Name`s the port looks up.
macro_rules! names {
    ($($id:ident = $text:literal;)*) => {
        $(
            #[doc = concat!("`", $text, "`.")]
            pub(super) static $id: Name = Name::new($text);
        )*
    };
}

names! {
    VALUE = "value";
    NAME = "name";
    CLSNAME = "clsname";
    MEMBER = "member";
    ATTR_TYPE = "_attr_type";
    CLS_TYPE = "_cls_type";
    FGET = "fget";
    FSET = "fset";
    FDEL = "fdel";
    GET = "__get__";
    SET = "__set__";
    DELETE = "__delete__";
    PRIVATE_GET = "_get";
    PRIVATE_SET = "_set";
    PRIVATE_DEL = "_del";
    SET_NAME = "__set_name__";
    DUNDER_NAME = "__name__";
    QUALNAME = "__qualname__";
    CLASS = "__class__";
    DICT = "__dict__";
    MRO = "__mro__";
    MRO_METHOD = "mro";
    NEW = "__new__";
    INIT = "__init__";
    INIT_SUBCLASS = "__init_subclass__";
    SETATTR = "__setattr__";
    DELATTR = "__delattr__";
    SETITEM = "__setitem__";
    FUNC = "__func__";
    NOTES = "__notes__";
    VALUE_ = "_value_";
    NAME_ = "_name_";
    OBJCLASS = "__objclass__";
    SORT_ORDER = "_sort_order_";
    MEMBER_TYPE = "_member_type_";
    USE_ARGS = "_use_args_";
    NEW_MEMBER = "_new_member_";
    NEW_MEMBER_DUNDER = "__new_member__";
    MEMBER_NAMES = "_member_names_";
    MEMBER_MAP = "_member_map_";
    VALUE2MEMBER_MAP = "_value2member_map_";
    HASHABLE_VALUES = "_hashable_values_";
    UNHASHABLE_VALUES = "_unhashable_values_";
    UNHASHABLE_VALUES_MAP = "_unhashable_values_map_";
    VALUE_REPR = "_value_repr_";
    BOUNDARY = "_boundary_";
    FLAG_MASK = "_flag_mask_";
    SINGLES_MASK = "_singles_mask_";
    ALL_BITS = "_all_bits_";
    INVERTED = "_inverted_";
    ITER_MEMBER = "_iter_member_";
    ITER_MEMBER_BY_DEF = "_iter_member_by_def_";
    NUMERIC_REPR = "_numeric_repr_";
    GENERATE_NEXT_VALUE = "_generate_next_value_";
    MISSING = "_missing_";
    ADD_MEMBER = "_add_member_";
    ADD_ALIAS = "_add_alias_";
    GET_VALUE = "_get_value";
    CHECK_FOR_EXISTING_MEMBERS = "_check_for_existing_members_";
    GET_MIXINS = "_get_mixins_";
    FIND_DATA_REPR = "_find_data_repr_";
    FIND_DATA_TYPE = "_find_data_type_";
    FIND_NEW = "_find_new_";
    CREATE = "_create_";
    MEMBER_NAMES_PRIVATE = "_member_names";
    LAST_VALUES = "_last_values";
    IGNORE = "_ignore";
    AUTO_CALLED = "_auto_called";
    CLS_NAME = "_cls_name";
    GENERATE_NEXT_VALUE_PRIVATE = "_generate_next_value";
    APPEND = "append";
    SETDEFAULT = "setdefault";
    POP = "pop";
    GET_METHOD = "get";
    ITEMS = "items";
    VALUES = "values";
    KEYS = "keys";
    UPDATE = "update";
    REPLACE = "replace";
    SPLIT = "split";
    LOWER = "lower";
    BIT_LENGTH = "bit_length";
    BIT_COUNT = "bit_count";
    DATACLASS_FIELDS = "__dataclass_fields__";
    DATACLASS_PARAMS = "__dataclass_params__";
    REPR_FLAG = "repr";
    DUNDER_REPR = "__repr__";
    DUNDER_STR = "__str__";
    DUNDER_FORMAT = "__format__";
    DUNDER_REDUCE_EX = "__reduce_ex__";
    DUNDER_DIR = "__dir__";
    // Module globals.
    G_ENUM = "Enum";
    G_FLAG = "Flag";
    G_REPR_ENUM = "ReprEnum";
    G_ENUM_TYPE = "EnumType";
    G_ENUM_DICT = "EnumDict";
    G_PROTO_MEMBER = "_proto_member";
    G_AUTO = "auto";
    G_NONMEMBER = "nonmember";
    G_MEMBER = "member";
    G_PROPERTY = "property";
    G_DYNAMIC_CLASS_ATTRIBUTE = "DynamicClassAttribute";
    G_MAPPING_PROXY_TYPE = "MappingProxyType";
    G_DATACLASS_REPR = "_dataclass_repr";
    G_STRICT = "STRICT";
    G_CONFORM = "CONFORM";
    G_EJECT = "EJECT";
    G_KEEP = "KEEP";
    G_BIN = "bin";
    G_AUTO_NULL = "_auto_null";
}

/// The interpreter of `rt`.
pub(super) fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: the port's natives run in the VmThread whose runtime they receive.
    unsafe { VmThread::from_rt(rt) }
}

/// Per-interpreter state of the port under `key`.
pub(super) fn state(rt: &mut Rt, key: &'static StateKey) -> Value {
    vm(rt).state(key)
}

/// The module namespace the natives read globals from.
pub(super) fn namespace(rt: &mut Rt) -> PyResult<Gc<Dict>> {
    let held = state(rt, &NAMESPACE);
    Gc::<Dict>::downcast(held).ok_or_else(|| rt.raise(Exc::SystemError, "enum is not initialized"))
}

/// The module global `name`, read at call time as the source reads it; `NameError` when the
/// module has no such name.
pub(super) fn global(rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
    let namespace = namespace(rt)?;
    let key = name.get(rt)?;
    let key = Gc::<Str>::exact(key).expect("names are exact strings");
    dict::get_str(namespace, key).ok_or_else(|| {
        rt.raise(Exc::NameError, format!("name '{}' is not defined", name.text()))
    })
}

/// The holder class `name` of the members file.
pub(super) fn holder(rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
    let holders = Gc::<Dict>::downcast(state(rt, &HOLDERS))
        .ok_or_else(|| rt.raise(Exc::SystemError, "enum members are not instantiated"))?;
    let key = name.get(rt)?;
    dict::lookup(rt, holders, key)?
        .ok_or_else(|| rt.raise(Exc::SystemError, format!("enum members lack {}", name.text())))
}

/// The function `name` defined in the holder class `class` of the members file, as its
/// `__dict__` holds it (a function, `classmethod` or `staticmethod`).
pub(super) fn held(rt: &mut Rt, class: &'static Name, name: &'static Name) -> PyResult<Value> {
    let holder = holder(rt, class)?;
    let key = name.get(rt)?;
    let ty = Gc::<objects::Type>::downcast(holder).expect("holders are classes");
    let key = Gc::<Str>::exact(key).expect("names are exact strings");
    mro::own_attribute(ty, key)
        .ok_or_else(|| rt.raise(Exc::SystemError, format!("enum members lack {}", name.text())))
}

// ── protocol helpers ────────────────────────────────────────────────────────────────────

/// `obj.name`.
pub(super) fn get(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Value> {
    protocol::getattr(rt, obj, name)
}

/// `getattr(obj, name, None)` as a Rust option: `None` on `AttributeError`.
pub(super) fn get_opt(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Option<Value>> {
    let key = name.get(rt)?;
    attribute::getattr_opt(rt, obj, key)
}

/// `getattr(obj, name, None)`.
pub(super) fn get_or_none(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Value> {
    Ok(get_opt(rt, obj, name)?.unwrap_or(Value::NONE))
}

/// `obj.name = value`.
pub(super) fn set(rt: &mut Rt, obj: Value, name: &'static Name, value: Value) -> PyResult<()> {
    protocol::setattr(rt, obj, name, value)
}

/// `setattr(obj, name, value)` with a name value.
pub(super) fn set_named(rt: &mut Rt, obj: Value, name: Value, value: Value) -> PyResult<()> {
    attribute::setattr(rt, obj, name, value)
}

/// `del obj.name`.
pub(super) fn del(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<()> {
    let key = name.get(rt)?;
    attribute::delattr(rt, obj, key)
}

/// `hasattr(obj, name)`.
pub(super) fn has(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<bool> {
    Ok(get_opt(rt, obj, name)?.is_some())
}

/// `f(*args)`.
pub(super) fn call(rt: &mut Rt, function: Value, args: &[Value]) -> PyResult<Value> {
    objects::call::call(rt, function, args, Value::NONE)
}

/// `f(*args, **{names: values})`: `args` holds the positional values, then one value per
/// keyword name.
pub(super) fn call_kw(
    rt: &mut Rt,
    function: Value,
    args: &[Value],
    names: &[&'static Name],
) -> PyResult<Value> {
    let kwnames = keyword_names(rt, names)?;
    objects::call::call(rt, function, args, kwnames)
}

/// The keyword-name tuple of `names`.
pub(super) fn keyword_names(rt: &mut Rt, names: &[&'static Name]) -> PyResult<Value> {
    let mut keys = [Value::NONE; 8];
    for (slot, name) in keys.iter_mut().zip(names) {
        *slot = name.get(rt)?;
    }
    tuple::from_slice(rt, &keys[..names.len()])
}

/// `obj.name(*args)`.
pub(super) fn call_method(rt: &mut Rt, obj: Value, name: &'static Name, args: &[Value]) -> PyResult<Value> {
    protocol::call_method(rt, obj, name, args, Value::NONE)
}

/// `isinstance(value, class)`.
pub(super) fn isinstance(rt: &mut Rt, value: Value, class: Value) -> PyResult<bool> {
    typeops::isinstance(rt, value, class)
}

/// `issubclass(class, base)`.
pub(super) fn issubclass(rt: &mut Rt, class: Value, base: Value) -> PyResult<bool> {
    typeops::issubclass(rt, class, base)
}

/// Whether `value`'s type is `builtin` or a subclass of it (`isinstance` against a builtin,
/// which no `__instancecheck__` overrides).
pub(super) fn is_a(rt: &Rt, value: Value, builtin: BuiltinType) -> bool {
    mro::is_subtype(rt.type_of(value), rt.ty(builtin))
}

/// `type(value)`.
pub(super) fn type_of(rt: &Rt, value: Value) -> Value {
    rt.type_of(value).value(rt)
}

/// The builtin class `builtin`.
pub(super) fn builtin(rt: &Rt, builtin: BuiltinType) -> Value {
    rt.ty(builtin).value(rt)
}

/// `bool(value)`.
pub(super) fn truthy(rt: &mut Rt, value: Value) -> PyResult<bool> {
    number::truthy(rt, value)
}

/// `a == b`.
pub(super) fn eq(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    compare::eq(rt, a, b)
}

/// `a != b` (its result's truth).
pub(super) fn ne(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    compare::compare_bool(rt, a, b, RichOp::Ne)
}

/// `a <op> b` (its result's truth).
pub(super) fn compare_bool(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<bool> {
    compare::compare_bool(rt, a, b, op)
}

/// `a <op> b` for a binary operator.
pub(super) fn binary(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    number::binary_op(rt, op, a, b)
}

/// `item in container`.
pub(super) fn contains(rt: &mut Rt, container: Value, item: Value) -> PyResult<bool> {
    container::contains(rt, container, item)
}

/// `item in (a, b)`: identity, then `==`, as a tuple compares.
pub(super) fn in_pair(rt: &mut Rt, item: Value, a: Value, b: Value) -> PyResult<bool> {
    Ok(item == a || item == b || eq(rt, a, item)? || eq(rt, b, item)?)
}

/// `obj[key]`.
pub(super) fn getitem(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    container::getitem(rt, obj, key)
}

/// `obj[key] = value`.
pub(super) fn setitem(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    container::setitem(rt, obj, key, value)
}

/// `len(obj)`.
pub(super) fn len(rt: &mut Rt, obj: Value) -> PyResult<usize> {
    container::len(rt, obj)
}

/// `iter(obj)`.
pub(super) fn iter(rt: &mut Rt, obj: Value) -> PyResult<Value> {
    container::iter(rt, obj)
}

/// `next(iterator)`, `None` when exhausted.
pub(super) fn next(rt: &mut Rt, iterator: Value) -> PyResult<Option<Value>> {
    container::next(rt, iterator)
}

/// `list(iterable)`.
pub(super) fn to_list(rt: &mut Rt, iterable: Value) -> PyResult<Value> {
    let class = builtin(rt, BuiltinType::List);
    call(rt, class, &[iterable])
}

/// A new empty list.
pub(super) fn new_list(rt: &mut Rt) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

/// A new empty dict.
pub(super) fn new_dict(rt: &mut Rt) -> PyResult<Value> {
    dict::new(rt)
}

/// `container.append(item)`: the list's own method on an exact list.
pub(super) fn append(rt: &mut Rt, container: Value, item: Value) -> PyResult<()> {
    if let Some(items) = Gc::<List>::exact(container) {
        return list::append(rt, items, item);
    }
    call_method(rt, container, &APPEND, &[item]).map(drop)
}

/// `mapping.setdefault(key, default)`: the dict's own method on an exact dict.
pub(super) fn setdefault(rt: &mut Rt, mapping: Value, key: Value, default: Value) -> PyResult<Value> {
    if let Some(entries) = Gc::<Dict>::exact(mapping) {
        return dict::setdefault(rt, entries, key, default);
    }
    call_method(rt, mapping, &SETDEFAULT, &[key, default])
}

/// `mapping[key]` for an exact dict, `None` when missing (a dict's own lookup, which raises
/// `TypeError` for an unhashable key); the subscription protocol otherwise, with `KeyError`
/// as `None`.
pub(super) fn lookup(rt: &mut Rt, mapping: Value, key: Value) -> PyResult<Option<Value>> {
    if let Some(entries) = Gc::<Dict>::exact(mapping) {
        return dict::lookup(rt, entries, key);
    }
    match getitem(rt, mapping, key) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `(a, b, ...)`.
pub(super) fn tuple(rt: &mut Rt, items: &[Value]) -> PyResult<Value> {
    tuple::from_slice(rt, items)
}

/// The items of a tuple (or a tuple subclass instance).
pub(super) fn tuple_items(value: Value) -> Option<Vec<Value>> {
    let items = Gc::<Tuple>::downcast(value)?;
    Some((0..tuple::len(items)).map(|index| tuple::item(items, index)).collect())
}

/// The values `iterable` yields, in a new list (the list keeps them alive).
pub(super) fn collect(rt: &mut Rt, iterable: Value) -> PyResult<Gc<List>> {
    let items = to_list(rt, iterable)?;
    Ok(Gc::<List>::exact(items).expect("list() makes a list"))
}

/// The item `index` of a list.
pub(super) fn item(items: Gc<List>, index: usize) -> Value {
    list::item_at(items, index).expect("index in range")
}

/// Unpacks exactly `N` values from `value` (`a, b = value`).
pub(super) fn unpack<const N: usize>(rt: &mut Rt, value: Value) -> PyResult<[Value; N]> {
    let items = collect(rt, value)?;
    let count = list::len(items);
    if count != N {
        let message = if count > N {
            format!("too many values to unpack (expected {N}, got {count})")
        } else {
            format!("not enough values to unpack (expected {N}, got {count})")
        };
        return Err(rt.raise(Exc::ValueError, message));
    }
    Ok(core::array::from_fn(|index| item(items, index)))
}

// ── text ────────────────────────────────────────────────────────────────────────────────

/// The text of a str value (empty for anything else).
pub(super) fn text(value: Value) -> String {
    Gc::<Str>::downcast(value).map(|text| text.to_string()).unwrap_or_default()
}

/// A new str.
pub(super) fn new_str(rt: &mut Rt, text: &str) -> PyResult<Value> {
    string::from_str(rt, text)
}

/// `repr(value)` as text (`%r`).
pub(super) fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::repr(rt, value)?;
    Ok(text(shown))
}

/// `str(value)` as text (`%s`).
pub(super) fn str_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::to_str(rt, value)?;
    Ok(text(shown))
}

/// `format % value` for a format with one `%r`, where `value` is not wrapped in a tuple:
/// a tuple is the argument list, as `%` takes it.
pub(super) fn percent_r(rt: &mut Rt, value: Value) -> PyResult<String> {
    if let Some(items) = tuple_items(value) {
        return match items.as_slice() {
            [single] => repr_text(rt, *single),
            [] => Err(rt.raise(Exc::TypeError, "not enough arguments for format string")),
            _ => Err(rt.raise(Exc::TypeError, "not all arguments converted during string formatting")),
        };
    }
    repr_text(rt, value)
}

/// `format % value` for a format with one `%s`, as [`percent_r`].
pub(super) fn percent_s(rt: &mut Rt, value: Value) -> PyResult<String> {
    if let Some(items) = tuple_items(value) {
        return match items.as_slice() {
            [single] => str_text(rt, *single),
            [] => Err(rt.raise(Exc::TypeError, "not enough arguments for format string")),
            _ => Err(rt.raise(Exc::TypeError, "not all arguments converted during string formatting")),
        };
    }
    str_text(rt, value)
}

/// The text of a key that must be a str, or the `TypeError` `len(key)` raises for others.
pub(super) fn key_text(rt: &mut Rt, key: Value) -> PyResult<String> {
    match Gc::<Str>::downcast(key) {
        Some(text) => Ok(text.to_string()),
        None => Err(rt.raise(
            Exc::TypeError,
            format!("object of type '{}' has no len()", rt.type_name(key)),
        )),
    }
}

// ── exceptions ──────────────────────────────────────────────────────────────────────────

/// An exception instance of `exc` with `message`, not raised.
pub(super) fn exception(rt: &mut Rt, exc: Exc, message: impl Into<String>) -> Value {
    let _ = rt.raise(exc, message.into());
    rt.take_exception()
}

/// `raise exc(message) from None` inside the handler of `handled`.
pub(super) fn raise_from_none(rt: &mut Rt, exc: Exc, message: impl Into<String>, handled: Value) -> Raised {
    let error = exception(rt, exc, message);
    chain(rt, error, objects::Name::Context, handled);
    chain(rt, error, objects::Name::Cause, Value::NONE);
    rt.raise_value(error)
}

/// Sets a chaining field (`__cause__`, `__context__`) of the exception `error`.
pub(super) fn chain(rt: &mut Rt, error: Value, field: objects::Name, value: Value) {
    if let Some(Err(_)) = objects::exceptions::set_chain_field(rt, error, field, value) {
        rt.clear_exception();
    }
}

// ── the predicates of enum.py ───────────────────────────────────────────────────────────

/// `_is_descriptor(obj)`: `obj` has `__get__`, `__set__` or `__delete__`.
pub(super) fn is_descriptor(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    Ok(has(rt, obj, &GET)? || has(rt, obj, &SET)? || has(rt, obj, &DELETE)?)
}

/// `_is_dunder(name)`.
pub(super) fn is_dunder(name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    chars.len() > 4
        && chars[..2] == ['_', '_']
        && chars[chars.len() - 2..] == ['_', '_']
        && chars[2] != '_'
        && chars[chars.len() - 3] != '_'
}

/// `_is_sunder(name)`.
pub(super) fn is_sunder(name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    chars.len() > 2
        && chars[0] == '_'
        && chars[chars.len() - 1] == '_'
        && chars[1] != '_'
        && chars[chars.len() - 2] != '_'
}

/// `_is_private(cls_name, name)`.
pub(super) fn is_private(class_name: &str, name: &str) -> bool {
    let pattern = format!("_{class_name}__");
    let chars: Vec<char> = name.chars().collect();
    chars.len() > pattern.chars().count()
        && name.starts_with(&pattern)
        && (chars[chars.len() - 1] != '_' || chars[chars.len() - 2] != '_')
}

/// `_is_internal_class(cls_name, obj)`.
pub(super) fn is_internal_class(rt: &mut Rt, class_name: &str, obj: Value) -> PyResult<bool> {
    if !is_a(rt, obj, BuiltinType::Type) {
        return Ok(false);
    }
    let qualname = get_opt(rt, obj, &QUALNAME)?;
    let qualname = match qualname {
        Some(value) => value,
        None => new_str(rt, "")?,
    };
    let name = get_opt(rt, obj, &DUNDER_NAME)?;
    let name = match name {
        Some(value) => str_concat_text(rt, value)?,
        None => String::new(),
    };
    let s_pattern = format!("{class_name}.{name}");
    let e_pattern = format!(".{s_pattern}");
    let qualname = str_concat_text(rt, qualname)?;
    Ok(qualname == s_pattern || qualname.ends_with(&e_pattern))
}

/// The text of a value used in str concatenation or comparison, which must be a str.
fn str_concat_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    match Gc::<Str>::downcast(value) {
        Some(text) => Ok(text.to_string()),
        None => Err(rt.raise(
            Exc::TypeError,
            format!("can only concatenate str (not \"{}\") to str", rt.type_name(value)),
        )),
    }
}

/// `_is_single_bit(num)`.
pub(super) fn is_single_bit(rt: &mut Rt, num: Value) -> PyResult<bool> {
    if num.is_int() {
        let n = num.as_int();
        return Ok(n != 0 && n & (n - 1) == 0);
    }
    let zero = small(0);
    if eq(rt, num, zero)? {
        return Ok(false);
    }
    let less = binary(rt, BinOp::Sub, num, small(1))?;
    let masked = binary(rt, BinOp::And, num, less)?;
    eq(rt, masked, zero)
}

/// `num.bit_length()`.
pub(super) fn bit_length(rt: &mut Rt, num: Value) -> PyResult<Value> {
    if num.is_int() {
        let n = num.as_int().unsigned_abs();
        return Ok(small(i64::from(64 - n.leading_zeros())));
    }
    call_method(rt, num, &BIT_LENGTH, &[])
}

/// `2 ** bits - 1` for an int `bits`.
pub(super) fn ones(rt: &mut Rt, bits: Value) -> PyResult<Value> {
    if bits.is_int() && (0..62).contains(&bits.as_int()) {
        return Ok(small((1_i64 << bits.as_int()) - 1));
    }
    let power = number::power(rt, small(2), bits, Value::NONE)?;
    binary(rt, BinOp::Sub, power, small(1))
}

/// A small int.
pub(super) fn small(value: i64) -> Value {
    Value::int(value).expect("a small int")
}

/// `str.replace(',', ' ').split()` of a str value, through its own methods.
pub(super) fn split_names(rt: &mut Rt, text: Value) -> PyResult<Value> {
    let comma = new_str(rt, ",")?;
    let space = new_str(rt, " ")?;
    let replaced = call_method(rt, text, &REPLACE, &[comma, space])?;
    call_method(rt, replaced, &SPLIT, &[])
}

/// `sorted(iterable)`, as a list.
pub(super) fn sorted(rt: &mut Rt, iterable: Value) -> PyResult<Gc<List>> {
    let items = collect(rt, iterable)?;
    list::sort(rt, items, Value::NONE, false)?;
    Ok(items)
}

/// The builtin function `name` of the interpreter's `builtins`.
pub(super) fn builtin_function(rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
    let builtins = vm(rt).builtins();
    let builtins = match Gc::<Dict>::downcast(builtins) {
        Some(entries) => entries,
        None => {
            let module = Gc::<vm::module::Module>::downcast(builtins).expect("builtins is a module or dict");
            vm::module::namespace(module)
        }
    };
    let key = name.get(rt)?;
    dict::lookup(rt, builtins, key)?
        .ok_or_else(|| rt.raise(Exc::NameError, format!("name '{}' is not defined", name.text())))
}

/// The own namespace entry `name` of the class `class` (`class.__dict__.get(name)`).
pub(super) fn own(rt: &mut Rt, class: Value, name: Value) -> PyResult<Option<Value>> {
    match (Gc::<objects::Type>::downcast(class), Gc::<Str>::exact(name)) {
        (Some(ty), Some(key)) => Ok(mro::own_attribute(ty, key)),
        _ => {
            let namespace = get(rt, class, &DICT)?;
            let found = call_method(rt, namespace, &GET_METHOD, &[name])?;
            Ok((!found.is_none()).then_some(found))
        }
    }
}

/// `name in class.__dict__`.
pub(super) fn owns(rt: &mut Rt, class: Value, name: &'static Name) -> PyResult<bool> {
    let key = name.get(rt)?;
    if let (Some(ty), Some(text)) = (Gc::<objects::Type>::downcast(class), Gc::<Str>::exact(key)) {
        return Ok(mro::own_attribute(ty, text).is_some());
    }
    let namespace = get(rt, class, &DICT)?;
    contains(rt, namespace, key)
}
