//! `enum.EnumDict`: the namespace of an enum class body, which records the member names in
//! order and resolves `auto()` values as the body stores them.

use objects::dict::{self, Dict};
use objects::{BuiltinType, Exc, MethodDef, NativeFn, descr};
use vm::binding::{Gc, PyResult, Rt, This, Value, native, protocol};

use super::basic::is_auto;
use super::support::{
    AUTO_CALLED,  CLS_NAME, FUNC, G_MEMBER, G_NONMEMBER, G_PROPERTY,
    GENERATE_NEXT_VALUE_PRIVATE, IGNORE, INIT, ITEMS, KEYS, LAST_VALUES, MEMBER_NAMES_PRIVATE,
    SETITEM, VALUE, append, call, call_method, contains, eq, get, global, is_a, is_descriptor,
    is_dunder, is_internal_class, is_private, is_sunder, isinstance, iter, key_text, len, new_dict,
    new_list, new_str, next, repr_text, set, setitem, small, split_names, to_list, tuple, unpack,
};

/// The sunder names a class body may define.
const ALLOWED_SUNDERS: [&str; 10] = [
    "_order_",
    "_generate_next_value_",
    "_numeric_repr_",
    "_missing_",
    "_ignore_",
    "_iter_member_",
    "_iter_member_by_value_",
    "_iter_member_by_def_",
    "_add_alias_",
    "_add_value_alias_",
];

/// `enum.EnumDict` (also `enum._EnumDict`).
pub(super) struct EnumDict;

#[native(py, open, module = "enum", name = "EnumDict", firstlineno = 328, bases = ["builtins.dict"],
         fields = ["_auto_called", "_cls_name", "_ignore", "_last_values", "_member_names"],
         doc = "\nTrack enum member order and ensure member names are not reused.\n\nEnumType will use the names found in self._member_names as the\nenumeration member names.\n")]
impl EnumDict {
    /// An empty namespace for the class `cls_name`.
    #[native(signature = "(self, cls_name=None)")]
    fn __init__(this: This, rt: &mut Rt, cls_name: Option<Value>) -> PyResult<()> {
        let this = this.value();
        protocol::super_method(rt, Self::PY, Self::PY___INIT__, this, &INIT)?.call(rt, &[], Value::NONE)?;
        let names = new_dict(rt)?;
        set(rt, this, &MEMBER_NAMES_PRIVATE, names)?;
        let last = new_list(rt)?;
        set(rt, this, &LAST_VALUES, last)?;
        let ignore = new_list(rt)?;
        set(rt, this, &IGNORE, ignore)?;
        set(rt, this, &AUTO_CALLED, Value::FALSE)?;
        set(rt, this, &CLS_NAME, cls_name.unwrap_or(Value::NONE))
    }

    /// Stores `key`, recording a member name or applying a sunder setting.
    #[native(doc = "\nChanges anything not dundered or not a descriptor.\n\nIf an enum member name is used twice, an error is raised; duplicate\nvalues are not checked for.\n\nSingle underscore (sunder) names are reserved.\n")]
    fn __setitem__(this: This, rt: &mut Rt, key: Value, value: Value) -> PyResult<()> {
        set_item(rt, this.value(), key, value)
    }

    /// The member names so far, in order: an `enum.property`.
    #[native(attr)]
    fn member_names(rt: &mut Rt) -> PyResult<Value> {
        let fget = descr::new_native_function(rt, &MEMBER_NAMES_FGET, Value::NONE)?;
        let property = super::support::building_global(rt, &G_PROPERTY)?;
        call(rt, property, &[fget])
    }

    /// Stores every pair of `members` and of the keywords through `__setitem__`.
    #[native(signature = "(self, members, **more_members)")]
    fn update(this: This, rt: &mut Rt, members: Value, more_members: Value) -> PyResult<()> {
        update(rt, this.value(), members, more_members)
    }
}

/// The getter of `EnumDict.member_names`.
static MEMBER_NAMES_FGET: MethodDef = MethodDef::method("member_names", NativeFn::OneArg(member_names));

/// `list(self._member_names)`.
fn member_names(rt: &mut Rt, _module: Value, this: Value) -> PyResult<Value> {
    let names = get(rt, this, &MEMBER_NAMES_PRIVATE)?;
    to_list(rt, names)
}

/// `EnumDict.update`.
fn update(rt: &mut Rt, this: Value, members: Value, more_members: Value) -> PyResult<()> {
    let by_keys = (|| -> PyResult<()> {
        let keys = call_method(rt, members, &KEYS, &[])?;
        let keys = iter(rt, keys)?;
        while let Some(name) = next(rt, keys)? {
            let value = super::support::getitem(rt, members, name)?;
            setitem(rt, this, name, value)?;
        }
        Ok(())
    })();
    match by_keys {
        Ok(()) => {}
        Err(_) if rt.catch(Exc::AttributeError) => {
            let pairs = iter(rt, members)?;
            while let Some(pair) = next(rt, pairs)? {
                let [name, value] = unpack::<2>(rt, pair)?;
                setitem(rt, this, name, value)?;
            }
        }
        Err(raised) => return Err(raised),
    }
    let items = call_method(rt, more_members, &ITEMS, &[])?;
    let items = iter(rt, items)?;
    while let Some(pair) = next(rt, items)? {
        let [name, value] = unpack::<2>(rt, pair)?;
        setitem(rt, this, name, value)?;
    }
    Ok(())
}

/// `EnumDict.__setitem__`.
fn set_item(rt: &mut Rt, this: Value, mut key: Value, mut value: Value) -> PyResult<()> {
    let class_name = get(rt, this, &CLS_NAME)?;
    let class_name = (!class_name.is_none()).then(|| super::support::text(class_name));
    let text = key_text(rt, key)?;
    if class_name.as_deref().is_some_and(|class_name| is_private(class_name, &text)) {
        // do nothing, name will be a normal attribute
        return store(rt, this, key, value);
    }
    if is_sunder(&text) {
        set_sunder(rt, this, key, &text, &mut value)?;
        return store(rt, this, key, value);
    }
    if is_dunder(&text) {
        if text == "__order__" {
            key = new_str(rt, "_order_")?;
        }
        return store(rt, this, key, value);
    }
    let names = get(rt, this, &MEMBER_NAMES_PRIVATE)?;
    if contains(rt, names, key)? {
        // descriptor overwriting an enum?
        return Err(already_defined(rt, this, key));
    }
    let ignore = get(rt, this, &IGNORE)?;
    if contains(rt, ignore, key)? {
        return store(rt, this, key, value);
    }
    let nonmember = global(rt, this, &G_NONMEMBER)?;
    if isinstance(rt, value, nonmember)? {
        // unwrap value here; it won't be processed by the below `else`
        value = get(rt, value, &VALUE)?;
        return store(rt, this, key, value);
    }
    if is_descriptor(rt, value)? {
        return store(rt, this, key, value);
    }
    if let Some(class_name) = class_name.as_deref()
        && is_internal_class(rt, class_name, value)?
    {
        // do nothing, name will be a normal attribute
        return store(rt, this, key, value);
    }
    value = new_member(rt, this, key, value)?;
    store(rt, this, key, value)
}

/// The sunder branch of `EnumDict.__setitem__`: refuses reserved names and applies
/// `_generate_next_value_` and `_ignore_` (whose value becomes the list stored).
fn set_sunder(rt: &mut Rt, this: Value, key: Value, text: &str, value: &mut Value) -> PyResult<()> {
    if !ALLOWED_SUNDERS.contains(&text) && !text.starts_with("_repr_") {
        let shown = repr_text(rt, key)?;
        return Err(rt.raise(
            Exc::ValueError,
            format!("_sunder_ names, such as {shown}, are reserved for future Enum use"),
        ));
    }
    if text == "_generate_next_value_" {
        // check if members already defined as auto()
        let called = get(rt, this, &AUTO_CALLED)?;
        if super::support::truthy(rt, called)? {
            return Err(rt.raise(Exc::TypeError, "_generate_next_value_ must be defined before members"));
        }
        let generate = if is_a(rt, *value, BuiltinType::StaticMethod) {
            get(rt, *value, &FUNC)?
        } else {
            *value
        };
        set(rt, this, &GENERATE_NEXT_VALUE_PRIVATE, generate)?;
    } else if text == "_ignore_" {
        *value = if is_a(rt, *value, BuiltinType::Str) {
            split_names(rt, *value)?
        } else {
            to_list(rt, *value)?
        };
        set(rt, this, &IGNORE, *value)?;
        let names = get(rt, this, &MEMBER_NAMES_PRIVATE)?;
        let already = intersection(rt, *value, names)?;
        if super::support::truthy(rt, already)? {
            let shown = repr_text(rt, already)?;
            return Err(rt.raise(
                Exc::ValueError,
                format!("_ignore_ cannot specify already set names: {shown}"),
            ));
        }
    }
    Ok(())
}

/// The `else` branch of `EnumDict.__setitem__`: records the member `key` and returns the
/// value to store, with `member()` unwrapped and `auto()` values resolved.
fn new_member(rt: &mut Rt, this: Value, key: Value, mut value: Value) -> PyResult<Value> {
    if contains(rt, this, key)? {
        // enum overwriting a descriptor?
        return Err(already_defined(rt, this, key));
    }
    let member = global(rt, this, &G_MEMBER)?;
    if isinstance(rt, value, member)? {
        // unwrap value here -- it will become a member
        value = get(rt, value, &VALUE)?;
    }
    let mut non_auto_store = true;
    let mut single = false;
    if is_auto(rt, this, value)? {
        single = true;
        value = tuple(rt, &[value])?;
    }
    if is_a(rt, value, BuiltinType::Tuple) {
        let items = objects::Gc::<objects::tuple::Tuple>::downcast(value).expect("a tuple");
        let items = objects::tuple::as_slice(&items);
        let mut any_auto = false;
        for &item in items {
            if is_auto(rt, this, item)? {
                any_auto = true;
                break;
            }
        }
        if any_auto {
            // insist on an actual tuple, no subclasses, in keeping with only supporting
            // top-level auto() usage (not contained in any other data structure)
            let auto_valued = new_list(rt)?;
            let kind = super::support::type_of(rt, value);
            for &item in items {
                let mut item = item;
                if is_auto(rt, this, item)? {
                    non_auto_store = false;
                    let current = get(rt, item, &VALUE)?;
                    let auto_null = global(rt, this, &super::support::G_AUTO_NULL)?;
                    if eq(rt, current, auto_null)? {
                        let generate = get(rt, this, &GENERATE_NEXT_VALUE_PRIVATE)?;
                        let names = get(rt, this, &MEMBER_NAMES_PRIVATE)?;
                        let count = len(rt, names)?;
                        let last = get(rt, this, &LAST_VALUES)?;
                        let last = copy_list(rt, last)?;
                        let generated = call(rt, generate, &[key, small(1), small(count as i64), last])?;
                        set(rt, item, &VALUE, generated)?;
                        set(rt, this, &AUTO_CALLED, Value::TRUE)?;
                    }
                    item = get(rt, item, &VALUE)?;
                    let last = get(rt, this, &LAST_VALUES)?;
                    append(rt, last, item)?;
                }
                append(rt, auto_valued, item)?;
            }
            if single {
                value = super::support::getitem(rt, auto_valued, small(0))?;
            } else {
                // accepts iterable as multiple arguments?
                value = match call(rt, kind, &[auto_valued]) {
                    Ok(made) => made,
                    Err(_) if rt.catch(Exc::TypeError) => {
                        // then pass them in singly
                        let items = super::support::collect(rt, auto_valued)?;
                        let values: Vec<Value> = (0..objects::list::len(items))
                            .map(|index| super::support::item(items, index))
                            .collect();
                        call(rt, kind, &values)?
                    }
                    Err(raised) => return Err(raised),
                };
            }
        }
    }
    let names = get(rt, this, &MEMBER_NAMES_PRIVATE)?;
    setitem(rt, names, key, Value::NONE)?;
    if non_auto_store {
        let last = get(rt, this, &LAST_VALUES)?;
        append(rt, last, value)?;
    }
    Ok(value)
}

/// `self._last_values[:]`.
fn copy_list(rt: &mut Rt, items: Value) -> PyResult<Value> {
    if let Some(list) = Gc::<objects::list::List>::exact(items) {
        return objects::list::copy_range(rt, list, 0, objects::list::len(list));
    }
    let whole = objects::slice::new(rt, Value::NONE, Value::NONE, Value::NONE)?;
    super::support::getitem(rt, items, whole)
}

/// `set(value) & set(names)`.
fn intersection(rt: &mut Rt, value: Value, names: Value) -> PyResult<Value> {
    let set_class = super::support::builtin(rt, BuiltinType::Set);
    let left = call(rt, set_class, &[value])?;
    let right = call(rt, set_class, &[names])?;
    super::support::binary(rt, objects::number::BinOp::And, left, right)
}

/// `TypeError('%r already defined as %r' % (key, self[key]))`.
fn already_defined(rt: &mut Rt, this: Value, key: Value) -> objects::Raised {
    let message = (|| -> PyResult<String> {
        let shown = repr_text(rt, key)?;
        let current = super::support::getitem(rt, this, key)?;
        let current = repr_text(rt, current)?;
        Ok(format!("{shown} already defined as {current}"))
    })();
    match message {
        Ok(message) => rt.raise(Exc::TypeError, message),
        Err(raised) => raised,
    }
}

/// `super().__setitem__(key, value)`: the dict's own store when `this` is an exact
/// `EnumDict`, the next class of its MRO otherwise.
fn store(rt: &mut Rt, this: Value, key: Value, value: Value) -> PyResult<()> {
    let exact = EnumDict::PY.install(super::support::vm(rt))?;
    if super::support::type_of(rt, this) == exact {
        let entries = Gc::<Dict>::downcast(this).expect("an EnumDict is a dict");
        return dict::setitem(rt, entries, key, value);
    }
    protocol::super_method(rt, EnumDict::PY, EnumDict::PY___SETITEM__, this, &SETITEM)?
        .call(rt, &[key, value], Value::NONE)
        .map(drop)
}
