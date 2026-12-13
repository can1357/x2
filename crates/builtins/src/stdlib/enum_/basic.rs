//! The small classes of `enum.py`: `nonmember`, `member`, the `_not_given` and `_auto_null`
//! sentinels, `auto`, `enum.property` and `_proto_member`, whose `__set_name__` turns each
//! value of an enum class body into a member.

use objects::number::BinOp;
use objects::{BuiltinType, Exc};
use vm::binding::{PyResult, Rt, This, Value, native};

use super::support::{
    ALL_BITS, ATTR_TYPE,  CLSNAME, CLS_TYPE, DUNDER_NAME, FDEL, FGET, FLAG_MASK,
    G_FLAG, HASHABLE_VALUES, INIT, ITEMS, MEMBER, MEMBER_MAP, MEMBER_NAMES, MEMBER_TYPE, NAME,
    NAME_, NEW_MEMBER, OBJCLASS, SINGLES_MASK, SORT_ORDER, UNHASHABLE_VALUES,
    UNHASHABLE_VALUES_MAP, USE_ARGS, VALUE, VALUE_, VALUE2MEMBER_MAP, ADD_MEMBER, append,
    binary, bit_length, builtin, call, call_method, chain, contains, eq, exception, get, global,
    has, is_a, is_single_bit, isinstance, issubclass, iter, lookup, new_list, next, ones,
    percent_r, repr_text, set, setdefault, tuple, unpack,
};

/// `enum.nonmember`.
pub(super) struct NonMember;

#[native(py, open, module = "enum", name = "nonmember", firstlineno = 23, fields = ["value"],
         doc = "\nProtects item from becoming an Enum member during class creation.\n")]
impl NonMember {
    /// Keeps `value`.
    fn __init__(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        set(rt, this.value(), &VALUE, value)
    }
}

/// `enum.member`.
pub(super) struct Member;

#[native(py, open, module = "enum", name = "member", firstlineno = 30, fields = ["value"],
         doc = "\nForces item to become an Enum member during class creation.\n")]
impl Member {
    /// Keeps `value`.
    fn __init__(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        set(rt, this.value(), &VALUE, value)
    }
}

/// The class of the `_not_given` sentinel.
pub(super) struct NotGiven;

#[native(py, open, module = "enum", name = "_not_given", firstlineno = 155)]
impl NotGiven {
    /// `<not given>`.
    const fn __repr__(_this: This) -> &'static str {
        "<not given>"
    }
}

/// The class of the `_auto_null` sentinel.
pub(super) struct AutoNull;

#[native(py, open, module = "enum", name = "_auto_null", firstlineno = 160)]
impl AutoNull {
    /// `_auto_null`.
    const fn __repr__(_this: This) -> &'static str {
        "_auto_null"
    }
}

/// `enum.auto`.
pub(super) struct Auto;

#[native(py, open, module = "enum", name = "auto", firstlineno = 165, fields = ["value"],
         doc = "\nInstances are replaced with an appropriate value in Enum class suites.\n")]
impl Auto {
    /// Keeps `value` (`_auto_null` when not given).
    #[native(signature = "(self, value=_auto_null)")]
    fn __init__(this: This, rt: &mut Rt, value: Option<Value>) -> PyResult<()> {
        let value = match value {
            Some(value) => value,
            // The source binds the default at definition time; the module's `_auto_null`
            // is never rebound, so reading it now gives the same object.
            None => global(rt, this.value(), &super::support::G_AUTO_NULL)?,
        };
        set(rt, this.value(), &VALUE, value)
    }

    /// `auto(<repr of value>)`.
    fn __repr__(this: This, rt: &mut Rt) -> PyResult<String> {
        let value = get(rt, this.value(), &VALUE)?;
        Ok(format!("auto({})", percent_r(rt, value)?))
    }
}

/// `enum.property`, a `types.DynamicClassAttribute`.
pub(super) struct Property;

#[native(py, open, module = "enum", name = "property", firstlineno = 175,
         bases = ["types.DynamicClassAttribute"], fields = ["clsname", "name"],
         doc = "\nThis is a descriptor, used to define attributes that act differently\nwhen accessed through an enum member and through an enum class.\nInstance access is the same as property(), but access to an attribute\nthrough the enum class will instead look in the class' _member_map_ for\na corresponding enum member.\n")]
impl Property {
    /// The member a class lookup returns.
    #[native(attr)]
    const fn member() -> Value {
        Value::NONE
    }

    /// What an earlier attribute of the name was: `'enum'`, `'desc'` or `'attr'`.
    #[native(attr)]
    const fn _attr_type() -> Value {
        Value::NONE
    }

    /// The class holding that earlier attribute.
    #[native(attr)]
    const fn _cls_type() -> Value {
        Value::NONE
    }

    /// The member through the class, else the `fget`, the earlier attribute or the member of
    /// the name.
    #[native(signature = "(self, instance, ownerclass=None)")]
    fn __get__(this: This, rt: &mut Rt, instance: Value, ownerclass: Option<Value>) -> PyResult<Value> {
        property_get(rt, this.value(), instance, ownerclass.unwrap_or(Value::NONE))
    }

    /// `fset`, else `AttributeError`.
    fn __set__(this: This, rt: &mut Rt, instance: Value, value: Value) -> PyResult<Value> {
        let fset = get(rt, this.value(), &super::support::FSET)?;
        if !fset.is_none() {
            return call(rt, fset, &[instance, value]);
        }
        Err(cannot(rt, this.value(), "set"))
    }

    /// `fdel`, else `AttributeError`.
    fn __delete__(this: This, rt: &mut Rt, instance: Value) -> PyResult<Value> {
        let fdel = get(rt, this.value(), &FDEL)?;
        if !fdel.is_none() {
            return call(rt, fdel, &[instance]);
        }
        Err(cannot(rt, this.value(), "delete"))
    }

    /// Records the attribute's name and its class's name.
    fn __set_name__(this: This, rt: &mut Rt, ownerclass: Value, name: Value) -> PyResult<()> {
        set(rt, this.value(), &NAME, name)?;
        let class_name = get(rt, ownerclass, &DUNDER_NAME)?;
        set(rt, this.value(), &CLSNAME, class_name)
    }
}

/// `enum.property.__get__`.
fn property_get(rt: &mut Rt, this: Value, instance: Value, ownerclass: Value) -> PyResult<Value> {
    if instance.is_none() {
        let member = get(rt, this, &MEMBER)?;
        if !member.is_none() {
            return Ok(member);
        }
        return Err(no_attribute(rt, this, ownerclass));
    }
    let fget = get(rt, this, &FGET)?;
    if !fget.is_none() {
        if let Some(read) = super::enums::member_field(fget) {
            return get(rt, instance, read);
        }
        return call(rt, fget, &[instance]);
    }
    let attr_type = get(rt, this, &ATTR_TYPE)?;
    let name = get(rt, this, &NAME)?;
    if attr_type_is(rt, attr_type, "attr")? {
        let class = get(rt, this, &CLS_TYPE)?;
        return objects::attribute::getattr(rt, class, name);
    }
    if attr_type_is(rt, attr_type, "desc")? {
        let value = get(rt, instance, &VALUE_)?;
        return objects::attribute::getattr(rt, value, name);
    }
    let map = get(rt, ownerclass, &MEMBER_MAP)?;
    match lookup(rt, map, name)? {
        Some(member) => Ok(member),
        None => {
            // `except KeyError: raise AttributeError(...) from None`
            let key_error = builtin(rt, Exc::KeyError.builtin());
            let key_error = call(rt, key_error, &[name])?;
            let _ = no_attribute(rt, this, ownerclass);
            let error = rt.take_exception();
            chain(rt, error, objects::Name::Context, key_error);
            chain(rt, error, objects::Name::Cause, Value::NONE);
            Err(rt.raise_value(error))
        }
    }
}

/// `attr_type == text`.
fn attr_type_is(rt: &mut Rt, attr_type: Value, text: &str) -> PyResult<bool> {
    if attr_type.is_none() {
        return Ok(false);
    }
    let text = super::support::new_str(rt, text)?;
    eq(rt, attr_type, text)
}

/// `AttributeError('%r has no attribute %r' % (ownerclass, self.name))`.
fn no_attribute(rt: &mut Rt, this: Value, ownerclass: Value) -> objects::Raised {
    let message = (|| -> PyResult<String> {
        let owner = repr_text(rt, ownerclass)?;
        let name = get(rt, this, &NAME)?;
        let name = repr_text(rt, name)?;
        Ok(format!("{owner} has no attribute {name}"))
    })();
    match message {
        Ok(message) => rt.raise(Exc::AttributeError, message),
        Err(raised) => raised,
    }
}

/// `AttributeError("<enum %r> cannot <verb> attribute %r" % (self.clsname, self.name))`.
fn cannot(rt: &mut Rt, this: Value, verb: &str) -> objects::Raised {
    let message = (|| -> PyResult<String> {
        let class_name = get(rt, this, &CLSNAME)?;
        let class_name = repr_text(rt, class_name)?;
        let name = get(rt, this, &NAME)?;
        let name = repr_text(rt, name)?;
        Ok(format!("<enum {class_name}> cannot {verb} attribute {name}"))
    })();
    match message {
        Ok(message) => rt.raise(Exc::AttributeError, message),
        Err(raised) => raised,
    }
}

/// `enum._proto_member`.
pub(super) struct ProtoMember;

#[native(py, open, module = "enum", name = "_proto_member", firstlineno = 232, fields = ["value"],
         doc = "\nintermediate step for enum members between class execution and final creation\n")]
impl ProtoMember {
    /// Keeps the value of the class body.
    fn __init__(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        set(rt, this.value(), &VALUE, value)
    }

    /// Makes the member `member_name` of `enum_class`.
    #[native(doc = "\nconvert each quasi-member into an instance of the new enum class\n")]
    fn __set_name__(this: This, rt: &mut Rt, enum_class: Value, member_name: Value) -> PyResult<()> {
        set_name(rt, this.value(), enum_class, member_name)
    }
}

/// `_proto_member.__set_name__`.
fn set_name(rt: &mut Rt, this: Value, enum_class: Value, member_name: Value) -> PyResult<()> {
    // first step: remove ourself from enum_class
    objects::attribute::delattr(rt, enum_class, member_name)?;
    // second step: create member based on enum_class
    let value = get(rt, this, &VALUE)?;
    let mut args = if is_a(rt, value, BuiltinType::Tuple) {
        value
    } else {
        tuple(rt, &[value])?
    };
    let member_type = get(rt, enum_class, &MEMBER_TYPE)?;
    if member_type == builtin(rt, BuiltinType::Tuple) {
        args = tuple(rt, &[args])?;
    }
    // The arguments are borrowed from `args`, which the borrow keeps alive: `args` may be a tuple
    // made here, which a copy of its items in a Rust `Vec` would not keep across the calls below
    // (docs/contracts/gc.md, rule G1).
    let args = objects::Gc::<objects::tuple::Tuple>::downcast(args).expect("a tuple");
    let arguments = objects::tuple::as_slice(&args);
    let use_args = get(rt, enum_class, &USE_ARGS)?;
    let new_member = get(rt, enum_class, &NEW_MEMBER)?;
    let enum_member = if !super::support::truthy(rt, use_args)? {
        call(rt, new_member, &[enum_class])?
    } else {
        let mut call_args = Vec::with_capacity(arguments.len() + 1);
        call_args.push(enum_class);
        call_args.extend_from_slice(arguments);
        call(rt, new_member, &call_args)?
    };
    if !has(rt, enum_member, &VALUE_)? {
        let member_type = get(rt, enum_class, &MEMBER_TYPE)?;
        if member_type == builtin(rt, BuiltinType::Object) {
            set(rt, enum_member, &VALUE_, value)?;
        } else {
            match call(rt, member_type, arguments) {
                Ok(made) => set(rt, enum_member, &VALUE_, made)?,
                Err(_) if rt.pending_matches(Exc::Exception) => {
                    let cause = rt.take_exception();
                    let error = exception(rt, Exc::TypeError, "_value_ not set in __new__, unable to create it");
                    chain(rt, error, objects::Name::Cause, cause);
                    chain(rt, error, objects::Name::Context, cause);
                    return Err(rt.raise_value(error));
                }
                Err(raised) => return Err(raised),
            }
        }
    }
    let value = get(rt, enum_member, &VALUE_)?;
    set(rt, enum_member, &NAME_, member_name)?;
    set(rt, enum_member, &OBJCLASS, enum_class)?;
    call_method(rt, enum_member, &INIT, arguments)?;
    let names = get(rt, enum_class, &MEMBER_NAMES)?;
    let count = super::support::len(rt, names)?;
    set(rt, enum_member, &SORT_ORDER, super::support::small(count as i64))?;

    let flag = global(rt, this, &G_FLAG)?;
    let is_flag = !flag.is_none() && issubclass(rt, enum_class, flag)?;
    if is_flag {
        if is_a(rt, value, BuiltinType::Int) {
            let mask = get(rt, enum_class, &FLAG_MASK)?;
            let mask = binary(rt, BinOp::Or, mask, value)?;
            set(rt, enum_class, &FLAG_MASK, mask)?;
            if is_single_bit(rt, value)? {
                let singles = get(rt, enum_class, &SINGLES_MASK)?;
                let singles = binary(rt, BinOp::Or, singles, value)?;
                set(rt, enum_class, &SINGLES_MASK, singles)?;
            }
        }
        let mask = get(rt, enum_class, &FLAG_MASK)?;
        let bits = bit_length(rt, mask)?;
        let all_bits = ones(rt, bits)?;
        set(rt, enum_class, &ALL_BITS, all_bits)?;
    }

    // If another member with the same value was already defined, the
    // new member becomes an alias to the existing one.
    let mut enum_member = enum_member;
    let existing = existing_member(rt, enum_class, value)?;
    match existing {
        Some(found) => enum_member = found,
        None => {
            let record = if !is_flag {
                true
            } else {
                is_a(rt, value, BuiltinType::Int) && is_single_bit(rt, value)?
            };
            if record {
                let names = get(rt, enum_class, &MEMBER_NAMES)?;
                append(rt, names, member_name)?;
            }
        }
    }

    call_method(rt, enum_class, &ADD_MEMBER, &[member_name, enum_member])?;
    let recorded = (|| -> PyResult<()> {
        let map = get(rt, enum_class, &VALUE2MEMBER_MAP)?;
        setdefault(rt, map, value, enum_member)?;
        let hashable = get(rt, enum_class, &HASHABLE_VALUES)?;
        if !contains(rt, hashable, value)? {
            append(rt, hashable, value)?;
        }
        Ok(())
    })();
    match recorded {
        Ok(()) => Ok(()),
        Err(_) if rt.catch(Exc::TypeError) => {
            let unhashable = get(rt, enum_class, &UNHASHABLE_VALUES)?;
            append(rt, unhashable, value)?;
            let map = get(rt, enum_class, &UNHASHABLE_VALUES_MAP)?;
            let empty = new_list(rt)?;
            let values = setdefault(rt, map, member_name, empty)?;
            append(rt, values, value)
        }
        Err(raised) => Err(raised),
    }
}

/// The member of `enum_class` whose value is `value`: `_value2member_map_[value]`, or for an
/// unhashable value the first member of `_member_map_` equal to it; `None` when none is.
fn existing_member(rt: &mut Rt, enum_class: Value, value: Value) -> PyResult<Option<Value>> {
    let map = get(rt, enum_class, &VALUE2MEMBER_MAP)?;
    match lookup(rt, map, value) {
        Ok(found) => Ok(found),
        Err(_) if rt.catch(Exc::TypeError) => {
            let members = get(rt, enum_class, &MEMBER_MAP)?;
            let items = call_method(rt, members, &ITEMS, &[])?;
            let items = iter(rt, items)?;
            while let Some(entry) = next(rt, items)? {
                let [_, canonical] = unpack::<2>(rt, entry)?;
                let canonical_value = get(rt, canonical, &VALUE_)?;
                if eq(rt, canonical_value, value)? {
                    return Ok(Some(canonical));
                }
            }
            Ok(None)
        }
        Err(raised) => Err(raised),
    }
}

/// `auto()` of the module being built, for class bodies built in Rust.
pub(super) fn new_auto(rt: &mut Rt) -> PyResult<Value> {
    let auto = super::support::building_global(rt, &super::support::G_AUTO)?;
    call(rt, auto, &[])
}

/// `isinstance(value, auto)`.
pub(super) fn is_auto(rt: &mut Rt, owner: Value, value: Value) -> PyResult<bool> {
    let auto = global(rt, owner, &super::support::G_AUTO)?;
    isinstance(rt, value, auto)
}
