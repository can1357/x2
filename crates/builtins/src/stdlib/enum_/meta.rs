//! `enum.EnumType` (also `EnumMeta`): the metaclass that turns a class body into an
//! enumeration, looks members up by value and by name, and protects them.

use objects::compare::RichOp;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{BuiltinType, Exc, descr, set as pyset};
use vm::binding::{Gc, PyResult, Rt, This, Value, native, protocol};

use super::support::{
    ALL_BITS, BOUNDARY, CHECK_FOR_EXISTING_MEMBERS, CREATE, DATACLASS_FIELDS,
    DATACLASS_PARAMS, DELATTR, DICT, DUNDER_FORMAT, DUNDER_NAME, DUNDER_REDUCE_EX,
    DUNDER_REPR, DUNDER_STR, FDEL, FGET, FIND_DATA_REPR, FIND_DATA_TYPE, FIND_NEW, FLAG_MASK,
    FSET, G_DATACLASS_REPR, G_ENUM, G_ENUM_DICT, G_ENUM_TYPE, G_FLAG, G_MAPPING_PROXY_TYPE,
    G_PROPERTY, G_DYNAMIC_CLASS_ATTRIBUTE, G_PROTO_MEMBER, G_REPR_ENUM, GENERATE_NEXT_VALUE,
    GET, GET_METHOD, GET_MIXINS, HASHABLE_VALUES, INIT_SUBCLASS, INVERTED, ITEMS, ITER_MEMBER,
    ITER_MEMBER_BY_DEF, MEMBER, MEMBER_MAP, MEMBER_NAMES, MEMBER_NAMES_PRIVATE, MEMBER_TYPE, MRO,
    NEW, NEW_MEMBER, NEW_MEMBER_DUNDER, NOTES, G_NOT_GIVEN, POP, PRIVATE_DEL, PRIVATE_GET,
    PRIVATE_SET, REPR_FLAG, SETATTR, SETDEFAULT, SET_NAME, SINGLES_MASK, UNHASHABLE_VALUES,
    UNHASHABLE_VALUES_MAP, UPDATE, USE_ARGS, VALUE, VALUE_, VALUE2MEMBER_MAP, VALUE_REPR, ATTR_TYPE,
    CLS_TYPE, append, binary, builtin, builtin_function, call, call_kw, call_method, collect,
    compare_bool, contains, eq, get, get_opt, get_or_none, getitem, global, held, in_pair,
    is_a, is_descriptor, is_single_bit, isinstance, issubclass, item, iter, len, ne,
    new_dict, new_list, new_str, next, own, owns, repr_text, set, set_named, setitem, small,
    sorted, split_names, str_text, truthy, tuple, type_of, unpack,
};

/// `enum.EnumType`.
pub(super) struct EnumType;

#[native(py, open, module = "enum", name = "EnumType", firstlineno = 462, bases = ["builtins.type"],
         doc = "\nMetaclass for Enum\n")]
impl EnumType {
    /// The class body's namespace: an `EnumDict` that inherits `_generate_next_value_`.
    #[native(class, signature = "(metacls, cls, bases, **kwds)")]
    fn __prepare__(this: This, rt: &mut Rt, cls: Value, bases: Value, kwds: Value) -> PyResult<Value> {
        let _ = kwds;
        prepare(rt, this.value(), cls, bases)
    }

    /// Makes the enumeration.
    #[native(signature = "(metacls, cls, bases, classdict, *, boundary=None, _simple=False, **kwds)")]
    fn __new__(
        this: This,
        rt: &mut Rt,
        cls: Value,
        bases: Value,
        classdict: Value,
        boundary: Option<Value>,
        simple: Option<Value>,
        kwds: Value,
    ) -> PyResult<Value> {
        new(rt, this.value(), cls, bases, classdict, boundary.unwrap_or(Value::NONE), simple.unwrap_or(Value::FALSE), kwds)
    }

    /// Classes are true.
    #[native(signature = "(cls)", doc = "\nclasses/types should always be True.\n")]
    const fn __bool__(_this: This) -> bool {
        true
    }

    /// A member by value, or a new enumeration (the functional API).
    #[native(signature = "(cls, value, names=_not_given, *values, module=None, qualname=None, type=None, start=1, boundary=None)",
             doc = "\nEither returns an existing member, or creates a new enum class.\n\nThis method is used both when an enum class is given a value to\nmatch to an enumeration member (i.e. Color(3)) and for the\nfunctional API (i.e. Color = Enum('Color', names='RED GREEN BLUE')).\n\nThe value lookup branch is chosen if the enum is final.\n\nWhen used for the functional API:\n\n`value` will be the name of the new class.\n\n`names` should be either a string of white-space/comma delimited\nnames (values will start at `start`), or an iterator/mapping of\nname, value pairs.\n\n`module` should be set to the module this class is being created in;\nif it is not set, an attempt to find that module will be made, but\nif it fails the class will not be picklable.\n\n`qualname` should be set to the actual location this class can be\nfound at in its module; by default it is set to the global scope.\nIf this is not correct, unpickling will fail in some circumstances.\n\n`type`, if set, will be mixed in as the first base class.\n")]
    #[expect(clippy::too_many_arguments, reason = "the upstream signature")]
    fn __call__(
        this: This,
        rt: &mut Rt,
        value: Value,
        names: Option<Value>,
        module: Option<Value>,
        qualname: Option<Value>,
        r#type: Option<Value>,
        start: Option<Value>,
        boundary: Option<Value>,
        values: &[Value],
    ) -> PyResult<Value> {
        let options = [
            module.unwrap_or(Value::NONE),
            qualname.unwrap_or(Value::NONE),
            r#type.unwrap_or(Value::NONE),
            start.unwrap_or_else(|| small(1)),
            boundary.unwrap_or(Value::NONE),
        ];
        enum_call(rt, this.value(), value, names, values, options)
    }

    /// Whether `value` is a member, a member's value or (flags) a pseudo-member.
    #[native(signature = "(cls, value)", doc = "Return True if `value` is in `cls`.\n\n`value` is in `cls` if:\n1) `value` is a member of `cls`, or\n2) `value` is the value of one of the `cls`'s members.\n3) `value` is a pseudo-member (flags)\n")]
    fn __contains__(this: This, rt: &mut Rt, value: Value) -> PyResult<bool> {
        enum_contains(rt, this.value(), value)
    }

    /// Refuses to delete a member.
    #[native(signature = "(cls, attr)")]
    fn __delattr__(this: This, rt: &mut Rt, attr: Value) -> PyResult<()> {
        let cls = this.value();
        let map = get(rt, cls, &MEMBER_MAP)?;
        if contains(rt, map, attr)? {
            let name = get(rt, cls, &DUNDER_NAME)?;
            let name = repr_text(rt, name)?;
            let attr = repr_text(rt, attr)?;
            return Err(rt.raise(Exc::AttributeError, format!("{name} cannot delete member {attr}.")));
        }
        protocol::super_method(rt, Self::PY, Self::PY___DELATTR__, cls, &DELATTR)?.call(rt, &[attr], Value::NONE)?;
        Ok(())
    }

    /// The members and the interesting attributes.
    #[native(signature = "(cls)")]
    fn __dir__(this: This, rt: &mut Rt) -> PyResult<Value> {
        enum_dir(rt, this.value())
    }

    /// The member named `name`.
    #[native(signature = "(cls, name)", doc = "\nReturn the member matching `name`.\n")]
    fn __getitem__(this: This, rt: &mut Rt, name: Value) -> PyResult<Value> {
        let map = get(rt, this.value(), &MEMBER_MAP)?;
        getitem(rt, map, name)
    }

    /// `__iter__` of the members file: a generator over the members in definition order.
    #[native(attr)]
    fn __iter__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &DUNDER_ITER)
    }

    /// The number of members, aliases excluded.
    #[native(signature = "(cls)", doc = "\nReturn the number of members (no aliases)\n")]
    fn __len__(this: This, rt: &mut Rt) -> PyResult<usize> {
        let names = get(rt, this.value(), &MEMBER_NAMES)?;
        len(rt, names)
    }

    /// A read-only view of the member map.
    #[getter]
    #[native(doc = "\nReturns a mapping of member name->value.\n\nThis mapping lists all enum members, including aliases.  Note that\nthis is a read-only view of the internal mapping.\n")]
    fn __members__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let map = get(rt, this.value(), &MEMBER_MAP)?;
        let proxy = global(rt, this.value(), &G_MAPPING_PROXY_TYPE)?;
        call(rt, proxy, &[map])
    }

    /// `<enum 'Name'>` or `<flag 'Name'>`.
    #[native(signature = "(cls)")]
    fn __repr__(this: This, rt: &mut Rt) -> PyResult<String> {
        let cls = this.value();
        let flag = global(rt, this.value(), &G_FLAG)?;
        let kind = if !flag.is_none() && issubclass(rt, cls, flag)? { "flag" } else { "enum" };
        let name = get(rt, cls, &DUNDER_NAME)?;
        Ok(format!("<{kind} {}>", super::support::percent_r(rt, name)?))
    }

    /// `__reversed__` of the members file.
    #[native(attr)]
    fn __reversed__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &DUNDER_REVERSED)
    }

    /// Refuses to rebind a member.
    #[native(signature = "(cls, name, value)", doc = "\nBlock attempts to reassign Enum members.\n\nA simple assignment to the class namespace only changes one of the\nseveral possible ways to get an Enum member from the Enum class,\nresulting in an inconsistent Enumeration.\n")]
    fn __setattr__(this: This, rt: &mut Rt, name: Value, value: Value) -> PyResult<()> {
        let cls = this.value();
        let key = MEMBER_MAP.get(rt)?;
        if let Some(map) = own(rt, cls, key)?
            && contains(rt, map, name)?
        {
            let shown = super::support::percent_r(rt, name)?;
            return Err(rt.raise(Exc::AttributeError, format!("cannot reassign member {shown}")));
        }
        protocol::super_method(rt, Self::PY, Self::PY___SETATTR__, cls, &SETATTR)?.call(rt, &[name, value], Value::NONE)?;
        Ok(())
    }

    /// `_create_` of the members file (the functional API).
    #[native(attr)]
    fn _create_(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &CREATE)
    }

    /// `_convert_` of the members file.
    #[native(attr)]
    fn _convert_(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &CONVERT)
    }

    /// Refuses to extend an enumeration that has members.
    #[native(class, signature = "(mcls, class_name, bases)")]
    fn _check_for_existing_members_(this: This, rt: &mut Rt, class_name: Value, bases: Value) -> PyResult<()> {
        check_for_existing_members(rt, this.value(), class_name, bases)
    }

    /// The member type and the first enumeration of `bases`.
    #[native(class, signature = "(mcls, class_name, bases)", doc = "\nReturns the type for creating enum members, and the first inherited\nenum class.\n\nbases: the tuple of bases that was given to __new__\n")]
    fn _get_mixins_(this: This, rt: &mut Rt, class_name: Value, bases: Value) -> PyResult<Value> {
        get_mixins(rt, this.value(), class_name, bases)
    }

    /// The `__repr__` of the members' values.
    #[native(class, signature = "(mcls, class_name, bases)")]
    fn _find_data_repr_(this: This, rt: &mut Rt, class_name: Value, bases: Value) -> PyResult<Value> {
        let _ = class_name;
        find_data_repr(rt, this.value(), bases)
    }

    /// The data type mixed into `bases`, or `None`.
    #[native(class, signature = "(mcls, class_name, bases)")]
    fn _find_data_type_(this: This, rt: &mut Rt, class_name: Value, bases: Value) -> PyResult<Value> {
        find_data_type(rt, this.value(), class_name, bases)
    }

    /// The `__new__` that makes the members, whether to save it, whether it takes arguments.
    #[native(class, signature = "(mcls, classdict, member_type, first_enum)", doc = "\nReturns the __new__ to be used for creating the enum members.\n\nclassdict: the class dictionary given to __new__\nmember_type: the data type whose __new__ will be used by default\nfirst_enum: enumeration to check for an overriding __new__\n")]
    fn _find_new_(this: This, rt: &mut Rt, classdict: Value, member_type: Value, first_enum: Value) -> PyResult<Value> {
        find_new(rt, this.value(), classdict, member_type, first_enum)
    }

    /// Binds `member` as `name` on the class and in `_member_map_`.
    #[native(signature = "(cls, name, member)")]
    fn _add_member_(this: This, rt: &mut Rt, name: Value, member: Value) -> PyResult<()> {
        add_member(rt, this.value(), name, member)
    }

    /// `__signature__` of the members file, as an `enum.property`.
    #[native(attr)]
    fn __signature__(rt: &mut Rt) -> PyResult<Value> {
        let fget = held(rt, &HOLDER, &SIGNATURE)?;
        let property = super::support::building_global(rt, &G_PROPERTY)?;
        call(rt, property, &[fget])
    }
}

static HOLDER: vm::binding::Name = vm::binding::Name::new("EnumType");
static DUNDER_ITER: vm::binding::Name = vm::binding::Name::new("__iter__");
static DUNDER_REVERSED: vm::binding::Name = vm::binding::Name::new("__reversed__");
static CONVERT: vm::binding::Name = vm::binding::Name::new("_convert_");
static SIGNATURE: vm::binding::Name = vm::binding::Name::new("__signature__");
static IGNORE_: vm::binding::Name = vm::binding::Name::new("_ignore_");
static ORDER_: vm::binding::Name = vm::binding::Name::new("_order_");
static INTERESTING: [&str; 10] = [
    "__class__",
    "__contains__",
    "__doc__",
    "__getitem__",
    "__iter__",
    "__len__",
    "__members__",
    "__module__",
    "__name__",
    "__qualname__",
];

/// `EnumType.__prepare__`.
fn prepare(rt: &mut Rt, metacls: Value, cls: Value, bases: Value) -> PyResult<Value> {
    // check that previous enum members do not exist
    call_method(rt, metacls, &CHECK_FOR_EXISTING_MEMBERS, &[cls, bases])?;
    // create the namespace dict
    let enum_dict = global(rt, metacls, &G_ENUM_DICT)?;
    let enum_dict = call(rt, enum_dict, &[cls])?;
    // inherit previous flags and _generate_next_value_ function
    let mixins = call_method(rt, metacls, &GET_MIXINS, &[cls, bases])?;
    let [_member_type, first_enum] = unpack::<2>(rt, mixins)?;
    if !first_enum.is_none() {
        let generate = get_or_none(rt, first_enum, &GENERATE_NEXT_VALUE)?;
        let key = GENERATE_NEXT_VALUE.get(rt)?;
        setitem(rt, enum_dict, key, generate)?;
    }
    Ok(enum_dict)
}

/// `EnumType.__new__`.
#[expect(clippy::too_many_arguments, reason = "the upstream signature")]
#[expect(clippy::too_many_lines, reason = "one upstream function, followed step by step")]
fn new(
    rt: &mut Rt,
    metacls: Value,
    cls: Value,
    bases: Value,
    classdict: Value,
    boundary: Value,
    simple: Value,
    kwds: Value,
) -> PyResult<Value> {
    // an Enum class is final once enumeration items have been defined; it
    // cannot be mixed with other types (int, float, etc.) if it has an
    // inherited __new__ unless a new __new__ is defined (or the resulting
    // class will fail).
    if truthy(rt, simple)? {
        return type_new(rt, metacls, cls, bases, classdict, kwds);
    }
    // remove any keys listed in _ignore_
    let key = IGNORE_.get(rt)?;
    let empty = new_list(rt)?;
    let ignore = call_method(rt, classdict, &SETDEFAULT, &[key, empty])?;
    append(rt, ignore, key)?;
    let ignore = getitem(rt, classdict, key)?;
    let keys = iter(rt, ignore)?;
    while let Some(name) = next(rt, keys)? {
        call_method(rt, classdict, &POP, &[name, Value::NONE])?;
    }
    // grab member names
    let member_names = get(rt, classdict, &MEMBER_NAMES_PRIVATE)?;
    // check for illegal enum names (any others?)
    let mut invalid = Vec::new();
    for bad in ["mro", ""] {
        let candidate = new_str(rt, bad)?;
        if contains(rt, member_names, candidate)? {
            invalid.push(format!("'{bad}'"));
        }
    }
    if !invalid.is_empty() {
        return Err(rt.raise(Exc::ValueError, format!("invalid enum member name(s) {}", invalid.join(","))));
    }
    // adjust the sunders
    let order_key = ORDER_.get(rt)?;
    let mut order = call_method(rt, classdict, &POP, &[order_key, Value::NONE])?;
    let gnv_key = GENERATE_NEXT_VALUE.get(rt)?;
    let mut gnv = call_method(rt, classdict, &GET_METHOD, &[gnv_key])?;
    if !gnv.is_none() && !rt.is_exact(gnv, BuiltinType::StaticMethod) {
        let static_method = builtin(rt, BuiltinType::StaticMethod);
        gnv = call(rt, static_method, &[gnv])?;
    }
    // convert to normal dict
    let classdict = plain_dict(rt, classdict)?;
    let body = Gc::<Dict>::exact(classdict).expect("a new dict");
    if !gnv.is_none() {
        dict::setitem(rt, body, gnv_key, gnv)?;
    }
    // data type of member and the controlling Enum class
    let mixins = call_method(rt, metacls, &GET_MIXINS, &[cls, bases])?;
    let [member_type, first_enum] = unpack::<2>(rt, mixins)?;
    let found = call_method(rt, metacls, &FIND_NEW, &[classdict, member_type, first_enum])?;
    let [new_member, save_new, use_args] = unpack::<3>(rt, found)?;
    put(rt, body, &NEW_MEMBER, new_member)?;
    put(rt, body, &USE_ARGS, use_args)?;
    // convert future enum members into temporary _proto_members
    let proto = global(rt, metacls, &G_PROTO_MEMBER)?;
    let names = iter(rt, member_names)?;
    while let Some(name) = next(rt, names)? {
        let value = getitem(rt, classdict, name)?;
        let made = call(rt, proto, &[value])?;
        dict::setitem(rt, body, name, made)?;
    }
    // house-keeping structures
    let list_value = new_list(rt)?;
    put(rt, body, &MEMBER_NAMES, list_value)?;
    let map = new_dict(rt)?;
    put(rt, body, &MEMBER_MAP, map)?;
    let map = new_dict(rt)?;
    put(rt, body, &VALUE2MEMBER_MAP, map)?;
    let list_value = new_list(rt)?;
    put(rt, body, &HASHABLE_VALUES, list_value)?;
    let list_value = new_list(rt)?;
    put(rt, body, &UNHASHABLE_VALUES, list_value)?;
    let map = new_dict(rt)?;
    put(rt, body, &UNHASHABLE_VALUES_MAP, map)?;
    put(rt, body, &MEMBER_TYPE, member_type)?;
    // now set the __repr__ for the value
    let value_repr = call_method(rt, metacls, &FIND_DATA_REPR, &[cls, bases])?;
    put(rt, body, &VALUE_REPR, value_repr)?;
    // Flag structures (will be removed if final class is not a Flag)
    let boundary = if truthy(rt, boundary)? { boundary } else { get_or_none(rt, first_enum, &BOUNDARY)? };
    put(rt, body, &BOUNDARY, boundary)?;
    put(rt, body, &FLAG_MASK, small(0))?;
    put(rt, body, &SINGLES_MASK, small(0))?;
    put(rt, body, &ALL_BITS, small(0))?;
    put(rt, body, &INVERTED, Value::NONE)?;
    // check for negative flag values and invert if found (using _proto_members)
    let flag = global(rt, metacls, &G_FLAG)?;
    if !flag.is_none() && truthy(rt, bases)? {
        let last = getitem(rt, bases, small(-1))?;
        if issubclass(rt, last, flag)? {
            invert_negative_flags(rt, classdict, member_names)?;
        }
    }
    let progress = format!("_{}__in_progress", str_text(rt, cls)?);
    let progress = new_str(rt, &progress)?;
    dict::setitem(rt, body, progress, Value::TRUE)?;
    let enum_class = match type_new(rt, metacls, cls, bases, classdict, kwds) {
        Ok(made) => made,
        Err(_) => {
            // since 3.12 the note "Error calling __set_name__ on '_proto_member' instance ..."
            // is tacked on to the error instead of raising a RuntimeError, so discard it
            let error = rt.take_exception();
            if get_opt(rt, error, &NOTES)?.is_some() {
                super::support::del(rt, error, &NOTES)?;
            }
            return Err(rt.raise_value(error));
        }
    };
    dict::setitem(rt, body, progress, Value::FALSE)?;
    objects::attribute::delattr(rt, enum_class, progress)?;
    // update classdict with any changes made by __init_subclass__
    let namespace = get(rt, enum_class, &DICT)?;
    call_method(rt, classdict, &UPDATE, &[namespace])?;
    // double check that repr and friends are not the mixin's or various
    // things break (such as pickle)
    // however, if the method is defined in the Enum itself, don't replace
    // it
    //
    // Also, special handling for ReprEnum
    let repr_enum = global(rt, metacls, &G_REPR_ENUM)?;
    let object = builtin(rt, BuiltinType::Object);
    if !repr_enum.is_none() && contains(rt, bases, repr_enum)? {
        if member_type == object {
            return Err(rt.raise(
                Exc::TypeError,
                "ReprEnum subclasses must be mixed with a data type (i.e. int, str, float, etc.)",
            ));
        }
        let format_key = DUNDER_FORMAT.get(rt)?;
        if !dict::contains(rt, body, format_key)? {
            let method = get(rt, member_type, &DUNDER_FORMAT)?;
            set(rt, enum_class, &DUNDER_FORMAT, method)?;
            let method = get(rt, enum_class, &DUNDER_FORMAT)?;
            dict::setitem(rt, body, format_key, method)?;
        }
        let str_key = DUNDER_STR.get(rt)?;
        if !dict::contains(rt, body, str_key)? {
            let mut method = get(rt, member_type, &DUNDER_STR)?;
            let object_str = get(rt, object, &DUNDER_STR)?;
            if method == object_str {
                // if member_type does not define __str__, object.__str__ will use
                // its __repr__ instead, so we'll also use its __repr__
                method = get(rt, member_type, &DUNDER_REPR)?;
            }
            set(rt, enum_class, &DUNDER_STR, method)?;
            let method = get(rt, enum_class, &DUNDER_STR)?;
            dict::setitem(rt, body, str_key, method)?;
        }
    }
    for name in [&DUNDER_REPR, &DUNDER_STR, &DUNDER_FORMAT, &DUNDER_REDUCE_EX] {
        let key = name.get(rt)?;
        if !dict::contains(rt, body, key)? {
            // check for mixin overrides before replacing
            let enum_method = get(rt, first_enum, name)?;
            let found_method = get(rt, enum_class, name)?;
            let object_method = get(rt, object, name)?;
            let data_type_method = get(rt, member_type, name)?;
            if in_pair(rt, found_method, data_type_method, object_method)? {
                set(rt, enum_class, name, enum_method)?;
            }
        }
    }
    // for Flag, add __or__, __and__, __xor__, and __invert__
    let flag = global(rt, metacls, &G_FLAG)?;
    let is_flag = !flag.is_none() && issubclass(rt, enum_class, flag)?;
    if is_flag {
        for name in FLAG_OPERATORS {
            let key = new_str(rt, name)?;
            if !dict::contains(rt, body, key)? {
                let enum_method = objects::attribute::getattr(rt, flag, key)?;
                set_named(rt, enum_class, key, enum_method)?;
                dict::setitem(rt, body, key, enum_method)?;
            }
        }
    }
    // replace any other __new__ with our own (as long as Enum is not None,
    // anyway) -- again, this is to support pickle
    let enum_base = global(rt, metacls, &G_ENUM)?;
    if !enum_base.is_none() {
        // if the user defined their own __new__, save it before it gets
        // clobbered in case they subclass later
        if truthy(rt, save_new)? {
            set(rt, enum_class, &NEW_MEMBER_DUNDER, new_member)?;
        }
        let enum_new = get(rt, enum_base, &NEW)?;
        set(rt, enum_class, &NEW, enum_new)?;
    }
    // py3 support for definition order (helps keep py2/py3 code in sync)
    //
    // _order_ checking is spread out into three/four steps
    // - if enum_class is a Flag:
    //   - remove any non-single-bit flags from _order_
    // - remove any aliases from _order_
    // - check that _order_ and _member_names_ match
    //
    // step 1: ensure we have a list
    if !order.is_none() && is_a(rt, order, BuiltinType::Str) {
        order = split_names(rt, order)?;
    }
    // remove Flag structures if final class is not a Flag
    let flag_named = eq_text(rt, cls, "Flag")?;
    if (flag.is_none() && !flag_named) || (!flag.is_none() && !is_flag) {
        for name in [&BOUNDARY, &FLAG_MASK, &SINGLES_MASK, &ALL_BITS, &INVERTED] {
            super::support::del(rt, enum_class, name)?;
        }
    } else if !flag.is_none() && is_flag {
        // set correct __iter__
        let members = collect(rt, enum_class)?;
        let values = new_list(rt)?;
        for index in 0..list::len(members) {
            let value = get(rt, item(members, index), &VALUE_)?;
            append(rt, values, value)?;
        }
        let ordered = sorted(rt, values)?;
        if ne(rt, values, ordered.value(rt))? {
            let by_def = get(rt, enum_class, &ITER_MEMBER_BY_DEF)?;
            set(rt, enum_class, &ITER_MEMBER, by_def)?;
        }
        if truthy(rt, order)? {
            // _order_ step 2: remove any items from _order_ that are not single-bit
            let kept = new_list(rt)?;
            let names = iter(rt, order)?;
            while let Some(name) = next(rt, names)? {
                let map = get(rt, enum_class, &MEMBER_MAP)?;
                let keep = if contains(rt, map, name)? {
                    let member = getitem(rt, enum_class, name)?;
                    let value = get(rt, member, &VALUE_)?;
                    is_single_bit(rt, value)?
                } else {
                    true
                };
                if keep {
                    append(rt, kept, name)?;
                }
            }
            order = kept;
        }
    }
    if truthy(rt, order)? {
        // _order_ step 3: remove aliases from _order_
        let kept = new_list(rt)?;
        let names = iter(rt, order)?;
        while let Some(name) = next(rt, names)? {
            let map = get(rt, enum_class, &MEMBER_MAP)?;
            let keep = if contains(rt, map, name)? {
                let member_names = get(rt, enum_class, &MEMBER_NAMES)?;
                contains(rt, member_names, name)?
            } else {
                true
            };
            if keep {
                append(rt, kept, name)?;
            }
        }
        order = kept;
        // _order_ step 4: verify that _order_ and _member_names_ match
        let member_names = get(rt, enum_class, &MEMBER_NAMES)?;
        if ne(rt, order, member_names)? {
            let shown = repr_text(rt, member_names)?;
            let order = repr_text(rt, order)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("member order does not match _order_:\n  {shown}\n  {order}"),
            ));
        }
    }
    Ok(enum_class)
}

/// The operators a Flag class gets from `Flag`, in upstream order.
const FLAG_OPERATORS: [&str; 7] = ["__or__", "__and__", "__xor__", "__ror__", "__rand__", "__rxor__", "__invert__"];

/// `classdict[name] = value` for one of the port's names.
fn put(rt: &mut Rt, body: Gc<Dict>, name: &'static vm::binding::Name, value: Value) -> PyResult<()> {
    let key = name.get(rt)?;
    dict::setitem(rt, body, key, value)
}

/// `value == text` for a str `text`.
fn eq_text(rt: &mut Rt, value: Value, text: &str) -> PyResult<bool> {
    let text = new_str(rt, text)?;
    eq(rt, value, text)
}

/// `dict(classdict.items())`: the storage of an exact `EnumDict` copied in order, the
/// mapping's own `items()` otherwise.
fn plain_dict(rt: &mut Rt, classdict: Value) -> PyResult<Value> {
    let exact = super::dict::EnumDict::PY.install(super::support::vm(rt))?;
    if type_of(rt, classdict) == exact {
        let source = Gc::<Dict>::downcast(classdict).expect("an EnumDict is a dict");
        let copy = new_dict(rt)?;
        let target = Gc::<Dict>::exact(copy).expect("a new dict");
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            dict::setitem(rt, target, key, value)?;
        }
        return Ok(copy);
    }
    let items = call_method(rt, classdict, &ITEMS, &[])?;
    let dict_class = builtin(rt, BuiltinType::Dict);
    call(rt, dict_class, &[items])
}

/// `super().__new__(metacls, cls, bases, classdict, **kwds)`.
fn type_new(rt: &mut Rt, metacls: Value, cls: Value, bases: Value, classdict: Value, kwds: Value) -> PyResult<Value> {
    let found = protocol::super_method(rt, EnumType::PY, EnumType::PY___NEW__, metacls, &NEW)?;
    let mut args = vec![metacls, cls, bases, classdict];
    let kwnames = crate::stdlib::port::spread_keywords(rt, &mut args, kwds)?;
    found.call(rt, &args, kwnames)
}

/// The negative flag values of the class body, made positive within the defined bits.
fn invert_negative_flags(rt: &mut Rt, classdict: Value, member_names: Value) -> PyResult<()> {
    let mut bits = small(0);
    let inverted = new_list(rt)?;
    let names = iter(rt, member_names)?;
    while let Some(name) = next(rt, names)? {
        let proto = getitem(rt, classdict, name)?;
        let value = get(rt, proto, &VALUE)?;
        if is_a(rt, value, BuiltinType::Int) {
            if compare_bool(rt, value, small(0), RichOp::Lt)? {
                append(rt, inverted, proto)?;
            } else {
                bits = binary(rt, objects::number::BinOp::Or, bits, value)?;
            }
        } else if value.is_none() {
        } else if is_a(rt, value, BuiltinType::Tuple) && truthy(rt, value)? {
            let first = getitem(rt, value, small(0))?;
            if is_a(rt, first, BuiltinType::Int) {
                if compare_bool(rt, first, small(0), RichOp::Lt)? {
                    append(rt, inverted, proto)?;
                } else {
                    bits = binary(rt, objects::number::BinOp::Or, bits, first)?;
                }
            }
        }
    }
    let inverted = Gc::<List>::exact(inverted).expect("a new list");
    for index in 0..list::len(inverted) {
        let proto = item(inverted, index);
        let value = get(rt, proto, &VALUE)?;
        if is_a(rt, value, BuiltinType::Int) {
            let masked = binary(rt, objects::number::BinOp::And, bits, value)?;
            set(rt, proto, &VALUE, masked)?;
        } else {
            let first = getitem(rt, value, small(0))?;
            let masked = binary(rt, objects::number::BinOp::And, bits, first)?;
            let head = tuple(rt, &[masked])?;
            let rest = objects::slice::new(rt, small(1), Value::NONE, Value::NONE)?;
            let rest = getitem(rt, value, rest)?;
            let joined = binary(rt, objects::number::BinOp::Add, head, rest)?;
            set(rt, proto, &VALUE, joined)?;
        }
    }
    Ok(())
}

/// `EnumType.__call__`.
fn enum_call(
    rt: &mut Rt,
    cls: Value,
    value: Value,
    names: Option<Value>,
    values: &[Value],
    options: [Value; 5],
) -> PyResult<Value> {
    // The source binds the default at definition time; the module's `_not_given` is never
    // rebound, so reading it now gives the same object.
    let not_given = global(rt, cls, &G_NOT_GIVEN)?;
    let names = names.filter(|names| *names != not_given);
    let map = get(rt, cls, &MEMBER_MAP)?;
    if truthy(rt, map)? {
        // simple value lookup if members exist
        let value = match names {
            Some(names) => {
                let mut items = vec![value, names];
                items.extend_from_slice(values);
                tuple(rt, &items)?
            }
            None => value,
        };
        let new = get(rt, cls, &NEW)?;
        if descr::native_def(new).is_some_and(|def| core::ptr::eq(def, super::enums::Enum::PY___NEW__)) {
            return super::enums::enum_new(rt, cls, value);
        }
        return call(rt, new, &[cls, value]);
    }
    // otherwise, functional API: we're creating a new Enum type
    let [module, qualname, kind, start, boundary] = options;
    if names.is_none() && kind.is_none() {
        // no body? no data-type? possibly wrong usage
        let shown = str_text(rt, cls)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("{shown} has no members; specify `names=()` if you meant to create a new, empty, enum"),
        ));
    }
    // The source's `_create_` names the module with `sys._getframemodulename(2)`: the frame
    // that called `EnumType.__call__`. This native adds no frame of its own, so that caller is
    // the innermost Python frame now; its module is passed on (a caller frame without a
    // module name leaves `_create_` to look one frame further, as the only difference).
    let module = if module.is_none() {
        // SAFETY: natives run in the VmThread whose runtime they receive.
        let vm = unsafe { vm::VmThread::from_rt(rt) };
        vm.python_frames()
            .next()
            .map_or(Value::NONE, |frame| {
                vm::function::field_value(&vm.rt, frame.function, vm::function::FunctionField::Module)
            })
    } else {
        module
    };
    let create = get(rt, cls, &CREATE)?;
    call_kw(
        rt,
        create,
        &[value, names.unwrap_or(Value::NONE), module, qualname, kind, start, boundary],
        &[&CLASS_NAME_KW, &NAMES_KW, &MODULE_KW, &QUALNAME_KW, &TYPE_KW, &START_KW, &BOUNDARY_KW],
    )
}

static CLASS_NAME_KW: vm::binding::Name = vm::binding::Name::new("class_name");
static NAMES_KW: vm::binding::Name = vm::binding::Name::new("names");
static MODULE_KW: vm::binding::Name = vm::binding::Name::new("module");
static QUALNAME_KW: vm::binding::Name = vm::binding::Name::new("qualname");
static TYPE_KW: vm::binding::Name = vm::binding::Name::new("type");
static START_KW: vm::binding::Name = vm::binding::Name::new("start");
static BOUNDARY_KW: vm::binding::Name = vm::binding::Name::new("boundary");

/// `EnumType.__contains__`.
fn enum_contains(rt: &mut Rt, cls: Value, value: Value) -> PyResult<bool> {
    if isinstance(rt, value, cls)? {
        return Ok(true);
    }
    let flag = global(rt, cls, &G_FLAG)?;
    if issubclass(rt, cls, flag)? {
        match call_method(rt, cls, &super::support::MISSING, &[value]) {
            Ok(result) => return isinstance(rt, result, cls),
            Err(_) if rt.catch(Exc::ValueError) => {}
            Err(raised) => return Err(raised),
        }
    }
    let unhashable = get(rt, cls, &UNHASHABLE_VALUES)?;
    if contains(rt, unhashable, value)? {
        return Ok(true);
    }
    let hashable = get(rt, cls, &HASHABLE_VALUES)?;
    contains(rt, hashable, value)
}

/// `EnumType.__dir__`.
fn enum_dir(rt: &mut Rt, cls: Value) -> PyResult<Value> {
    let flag = global(rt, cls, &G_FLAG)?;
    let members = if issubclass(rt, cls, flag)? {
        let map = get(rt, cls, &MEMBER_MAP)?;
        let keys = call_method(rt, map, &super::support::KEYS, &[])?;
        super::support::to_list(rt, keys)?
    } else {
        get(rt, cls, &MEMBER_NAMES)?
    };
    let interesting = pyset::new(rt)?;
    let entries = Gc::<pyset::Set>::downcast(interesting).expect("a new set");
    for name in INTERESTING {
        let name = new_str(rt, name)?;
        pyset::add(rt, entries, name)?;
    }
    let members = iter(rt, members)?;
    while let Some(name) = next(rt, members)? {
        pyset::add(rt, entries, name)?;
    }
    let object = builtin(rt, BuiltinType::Object);
    let new_member = get(rt, cls, &NEW_MEMBER)?;
    let object_new = get(rt, object, &NEW)?;
    if new_member != object_new {
        let name = new_str(rt, "__new__")?;
        pyset::add(rt, entries, name)?;
    }
    let own_init_subclass = get(rt, cls, &INIT_SUBCLASS)?;
    let object_init_subclass = get(rt, object, &INIT_SUBCLASS)?;
    if own_init_subclass != object_init_subclass {
        let name = new_str(rt, "__init_subclass__")?;
        pyset::add(rt, entries, name)?;
    }
    let member_type = get(rt, cls, &MEMBER_TYPE)?;
    if member_type != object {
        let dir = builtin_function(rt, &DUNDER_DIR_BUILTIN)?;
        let names = call(rt, dir, &[member_type])?;
        let names = iter(rt, names)?;
        while let Some(name) = next(rt, names)? {
            pyset::add(rt, entries, name)?;
        }
    }
    Ok(sorted(rt, interesting)?.value(rt))
}

static DUNDER_DIR_BUILTIN: vm::binding::Name = vm::binding::Name::new("dir");

/// `EnumType._check_for_existing_members_`.
fn check_for_existing_members(rt: &mut Rt, owner: Value, class_name: Value, bases: Value) -> PyResult<()> {
    let enum_type = global(rt, owner, &G_ENUM_TYPE)?;
    let chains = iter(rt, bases)?;
    while let Some(chain) = next(rt, chains)? {
        let mro = get(rt, chain, &MRO)?;
        let mro = iter(rt, mro)?;
        while let Some(base) = next(rt, mro)? {
            if !isinstance(rt, base, enum_type)? {
                continue;
            }
            let names = get(rt, base, &MEMBER_NAMES)?;
            if truthy(rt, names)? {
                let class_name = repr_text(rt, class_name)?;
                let base = repr_text(rt, base)?;
                return Err(rt.raise(Exc::TypeError, format!("<enum {class_name}> cannot extend {base}")));
            }
        }
    }
    Ok(())
}

/// `EnumType._get_mixins_`.
fn get_mixins(rt: &mut Rt, mcls: Value, class_name: Value, bases: Value) -> PyResult<Value> {
    let object = builtin(rt, BuiltinType::Object);
    if !truthy(rt, bases)? {
        let enum_base = global(rt, mcls, &G_ENUM)?;
        return tuple(rt, &[object, enum_base]);
    }
    // ensure final parent class is an Enum derivative, find any concrete
    // data type, and check that Enum has no members
    let first_enum = getitem(rt, bases, small(-1))?;
    let enum_type = global(rt, mcls, &G_ENUM_TYPE)?;
    if !isinstance(rt, first_enum, enum_type)? {
        return Err(rt.raise(
            Exc::TypeError,
            "new enumerations should be created as `EnumName([mixin_type, ...] [data_type,] enum_type)`",
        ));
    }
    let member_type = call_method(rt, mcls, &FIND_DATA_TYPE, &[class_name, bases])?;
    let member_type = if truthy(rt, member_type)? { member_type } else { object };
    tuple(rt, &[member_type, first_enum])
}

/// `EnumType._find_data_repr_`.
fn find_data_repr(rt: &mut Rt, owner: Value, bases: Value) -> PyResult<Value> {
    let enum_type = global(rt, owner, &G_ENUM_TYPE)?;
    let object = builtin(rt, BuiltinType::Object);
    let repr_key = DUNDER_REPR.get(rt)?;
    let chains = iter(rt, bases)?;
    while let Some(chain) = next(rt, chains)? {
        let mro = get(rt, chain, &MRO)?;
        let mro = iter(rt, mro)?;
        while let Some(base) = next(rt, mro)? {
            if base == object {
                continue;
            }
            if isinstance(rt, base, enum_type)? {
                // if we hit an Enum, use it's _value_repr_
                return get(rt, base, &VALUE_REPR);
            }
            if let Some(repr) = own(rt, base, repr_key)? {
                // this is our data repr
                // double-check if a dataclass with a default __repr__
                if owns(rt, base, &DATACLASS_FIELDS)? && owns(rt, base, &DATACLASS_PARAMS)? {
                    let params_key = DATACLASS_PARAMS.get(rt)?;
                    let params = own(rt, base, params_key)?.unwrap_or(Value::NONE);
                    let shows = get(rt, params, &REPR_FLAG)?;
                    if truthy(rt, shows)? {
                        return global(rt, owner, &G_DATACLASS_REPR);
                    }
                }
                return Ok(repr);
            }
        }
    }
    Ok(Value::NONE)
}

/// `EnumType._find_data_type_`.
fn find_data_type(rt: &mut Rt, owner: Value, class_name: Value, bases: Value) -> PyResult<Value> {
    let enum_type = global(rt, owner, &G_ENUM_TYPE)?;
    let object = builtin(rt, BuiltinType::Object);
    let data_types = pyset::new(rt)?;
    let found = Gc::<pyset::Set>::downcast(data_types).expect("a new set");
    let new_key = NEW.get(rt)?;
    let chains = iter(rt, bases)?;
    while let Some(chain) = next(rt, chains)? {
        let mut candidate = Value::NONE;
        let mro = get(rt, chain, &MRO)?;
        let mro = iter(rt, mro)?;
        while let Some(base) = next(rt, mro)? {
            if base == object {
                continue;
            }
            if isinstance(rt, base, enum_type)? {
                let member_type = get(rt, base, &MEMBER_TYPE)?;
                if member_type != object {
                    pyset::add(rt, found, member_type)?;
                    break;
                }
            } else if own(rt, base, new_key)?.is_some() || owns(rt, base, &DATACLASS_FIELDS)? {
                let chosen = if truthy(rt, candidate)? { candidate } else { base };
                pyset::add(rt, found, chosen)?;
                break;
            } else if !truthy(rt, candidate)? {
                candidate = base;
            }
        }
    }
    let count = len(rt, data_types)?;
    if count > 1 {
        let class_name = repr_text(rt, class_name)?;
        let shown = repr_text(rt, data_types)?;
        return Err(rt.raise(Exc::TypeError, format!("too many data types for {class_name}: {shown}")));
    }
    if count == 1 {
        return pyset::pop(rt, found);
    }
    Ok(Value::NONE)
}

/// `EnumType._find_new_`.
fn find_new(rt: &mut Rt, owner: Value, classdict: Value, member_type: Value, first_enum: Value) -> PyResult<Value> {
    // now find the correct __new__, checking to see of one was defined
    // by the user; also check earlier enum classes in case a __new__ was
    // saved as __new_member__
    let new_key = NEW.get(rt)?;
    let mut new = call_method(rt, classdict, &GET_METHOD, &[new_key, Value::NONE])?;
    // should __new__ be saved as __new_member__ later?
    let save_new = !first_enum.is_none() && !new.is_none();
    let object = builtin(rt, BuiltinType::Object);
    let enum_base = global(rt, owner, &G_ENUM)?;
    let object_new = get(rt, object, &NEW)?;
    let enum_new = get(rt, enum_base, &NEW)?;
    if new.is_none() {
        // check all possibles for __new_member__ before falling back to
        // __new__
        let none_new = get(rt, Value::NONE, &NEW)?;
        let excluded = pyset::new(rt)?;
        let set_entries = Gc::<pyset::Set>::downcast(excluded).expect("a new set");
        for value in [Value::NONE, none_new, object_new, enum_new] {
            pyset::add(rt, set_entries, value)?;
        }
        'search: for method in [&NEW_MEMBER_DUNDER, &NEW] {
            for possible in [member_type, first_enum] {
                let target = get_or_none(rt, possible, method)?;
                if !pyset::contains_any(rt, excluded, target)? {
                    new = target;
                    break 'search;
                }
            }
        }
        if new.is_none() {
            new = object_new;
        }
    }
    // if a non-object.__new__ is used then whatever value/tuple was
    // assigned to the enum member name will be passed to __new__ and to the
    // new enum member's __init__
    let use_args = !(first_enum.is_none() || in_pair(rt, new, enum_new, object_new)?);
    tuple(rt, &[new, Value::from_bool(save_new), Value::from_bool(use_args)])
}

/// `EnumType._add_member_`.
fn add_member(rt: &mut Rt, cls: Value, name: Value, member: Value) -> PyResult<()> {
    // _value_ structures are not updated
    let map = get(rt, cls, &MEMBER_MAP)?;
    if contains(rt, map, name)? {
        let bound = getitem(rt, map, name)?;
        if bound != member {
            let shown = repr_text(rt, name)?;
            let bound = repr_text(rt, bound)?;
            return Err(rt.raise(Exc::NameError, format!("{shown} is already bound: {bound}")));
        }
        return Ok(());
    }
    // if necessary, get redirect in place and then add it to _member_map_
    let mut found_descriptor = Value::NONE;
    let mut descriptor_type: Option<&'static str> = None;
    let mut class_type = Value::NONE;
    let property = global(rt, cls, &G_PROPERTY)?;
    let dynamic = global(rt, cls, &G_DYNAMIC_CLASS_ATTRIBUTE)?;
    let kinds = tuple(rt, &[property, dynamic])?;
    let mro = get(rt, cls, &MRO)?;
    let mro = collect(rt, mro)?;
    for index in 1..list::len(mro) {
        let base = item(mro, index);
        let Some(attr) = own(rt, base, name)? else { continue };
        if attr.is_none() {
            continue;
        }
        if isinstance(rt, attr, kinds)? {
            found_descriptor = attr;
            class_type = base;
            descriptor_type = Some("enum");
            break;
        }
        if is_descriptor(rt, attr)? {
            found_descriptor = attr;
            descriptor_type = descriptor_type.or(Some("desc"));
            if class_type.is_none() {
                class_type = base;
            }
            continue;
        }
        descriptor_type = Some("attr");
        class_type = base;
    }
    if truthy(rt, found_descriptor)? {
        let redirect = call(rt, property, &[])?;
        set(rt, redirect, &MEMBER, member)?;
        call_method(rt, redirect, &SET_NAME, &[cls, name])?;
        if matches!(descriptor_type, Some("enum" | "desc")) {
            // earlier descriptor found; copy fget, fset, fdel to this one.
            for (source, target) in [
                (&FGET, &FGET),
                (&GET, &PRIVATE_GET),
                (&FSET, &FSET),
                (&super::support::SET, &PRIVATE_SET),
                (&FDEL, &FDEL),
                (&super::support::DELETE, &PRIVATE_DEL),
            ] {
                let value = get_or_none(rt, found_descriptor, source)?;
                set(rt, redirect, target, value)?;
            }
        }
        let kind = match descriptor_type {
            Some(kind) => new_str(rt, kind)?,
            None => Value::NONE,
        };
        set(rt, redirect, &ATTR_TYPE, kind)?;
        set(rt, redirect, &CLS_TYPE, class_type)?;
        set_named(rt, cls, name, redirect)?;
    } else {
        set_named(rt, cls, name, member)?;
    }
    // now add to _member_map_ (even aliases)
    let map = get(rt, cls, &MEMBER_MAP)?;
    setitem(rt, map, name, member)
}
