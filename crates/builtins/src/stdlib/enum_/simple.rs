//! `enum._simple_enum`: the class decorator the standard library uses to make its own
//! enumerations quickly (`re.RegexFlag`, `http.HTTPStatus`, `EnumCheck`), without the
//! metaclass's checks.

use objects::list::{self, List};
use objects::number::BinOp;
use objects::{BuiltinType, Exc, MethodDef, NativeFn, descr};
use vm::binding::{Gc, Name, PyResult, Rt, Signature, Value, bind};

use super::support::{
    ALL_BITS, BOUNDARY, DICT, DUNDER_FORMAT, DUNDER_NAME, DUNDER_REDUCE_EX, DUNDER_REPR,
    DUNDER_STR, FLAG_MASK, FUNC, G_AUTO, G_AUTO_NULL, G_ENUM, G_FLAG, GENERATE_NEXT_VALUE,
    HASHABLE_VALUES, INIT, INVERTED, ITEMS, ITER_MEMBER, ITER_MEMBER_BY_DEF, MEMBER_MAP,
    MEMBER_NAMES, MEMBER_TYPE, NAME_, NEW, NEW_MEMBER, NEW_MEMBER_DUNDER, OBJCLASS, ADD_ALIAS,
    ADD_MEMBER, SINGLES_MASK, SORT_ORDER, UNHASHABLE_VALUES, UNHASHABLE_VALUES_MAP, USE_ARGS,
    VALUE, VALUE2MEMBER_MAP, VALUE_, VALUE_REPR, append, binary, bit_length, builtin, call,
    call_kw, call_method, collect, contains, eq, get, get_opt, global, in_pair, is_a,
    is_descriptor, is_dunder, is_private, is_single_bit, is_sunder, isinstance, issubclass, item,
    iter, len, lookup, ne, new_dict, new_list, new_str, next, ones, set, set_named, setdefault,
    setitem, small, sorted, text, tuple, unpack,
};

/// `enum._simple_enum`.
pub(super) static SIMPLE_ENUM: MethodDef = MethodDef::method("_simple_enum", NativeFn::Keywords(simple_enum))
    .with_doc("_simple_enum(etype=Enum, *, boundary=None, use_args=None)\n--\n\n\nClass decorator that converts a normal class into an :class:`Enum`.  No\nsafety checks are done, and some advanced behavior (such as\n:func:`__init_subclass__`) is not available.  Enum creation can be faster\nusing :func:`_simple_enum`.\n\n    >>> from enum import Enum, _simple_enum\n    >>> @_simple_enum(Enum)\n    ... class Color:\n    ...     RED = auto()\n    ...     GREEN = auto()\n    ...     BLUE = auto()\n    >>> Color\n    <enum 'Color'>\n");

/// The decorator `_simple_enum` returns; its receiver is `[etype, boundary, use_args]`,
/// whose `use_args` the first call fills (the source's `nonlocal`).
static CONVERT_CLASS: MethodDef = MethodDef::method("convert_class", NativeFn::OneArg(convert_class));

static SIGNATURE: Signature = Signature {
    qualname: "_simple_enum",
    receiver: false,
    params: &["etype", "boundary", "use_args"],
    positional_only: 0,
    positional: 1,
    defaults: 0b111,
    var_positional: false,
    var_keyword: false,
};

static BOUNDARY_KW: Name = Name::new("boundary");
static SIMPLE_KW: Name = Name::new("_simple");
static DUNDER_DICT: Name = Name::new("__dict__");
static DUNDER_WEAKREF: Name = Name::new("__weakref__");
static DUNDER_DOC: Name = Name::new("__doc__");

/// `_simple_enum(etype=Enum, *, boundary=None, use_args=None)`.
fn simple_enum(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let bound = bind::<3>(rt, &SIGNATURE, Value::NONE, args, kwnames)?;
    let given = |value: Value| (!value.is_missing()).then_some(value);
    let etype = match given(bound.params[0]) {
        Some(etype) => etype,
        None => global(rt, module, &G_ENUM)?,
    };
    let boundary = given(bound.params[1]).unwrap_or(Value::NONE);
    let use_args = given(bound.params[2]).unwrap_or(Value::NONE);
    let closure = list::from_slice(rt, &[etype, boundary, use_args, module])?;
    let decorator = descr::new_native_function(rt, &CONVERT_CLASS, closure)?;
    let namespace = super::support::namespace(rt, module)?.value(rt);
    if let Some(name) = get_opt(rt, namespace, &DUNDER_NAME)? {
        descr::set_native_module(rt, decorator, name);
    }
    Ok(decorator)
}

/// `convert_class(cls)`.
#[expect(clippy::too_many_lines, reason = "one upstream function, followed step by step")]
fn convert_class(rt: &mut Rt, closure: Value, cls: Value) -> PyResult<Value> {
    let closure = Gc::<List>::exact(closure).expect("the decorator's state");
    let etype = item(closure, 0);
    let boundary = item(closure, 1);
    let class_name = get(rt, cls, &DUNDER_NAME)?;
    let class_text = text(class_name);
    let mut use_args = item(closure, 2);
    // The module `_simple_enum` was called from: the globals the decorator reads.
    let module = item(closure, 3);
    if use_args.is_none() {
        use_args = get(rt, etype, &USE_ARGS)?;
        list::setitem(rt, closure, small(2), use_args)?;
    }
    let namespace = get(rt, cls, &DICT)?;
    let new_key = NEW.get(rt)?;
    let own_new = call_method(rt, namespace, &super::support::GET_METHOD, &[new_key])?;
    let new_member = if own_new.is_none() {
        let member_type = get(rt, etype, &MEMBER_TYPE)?;
        get(rt, member_type, &NEW)?
    } else {
        get(rt, own_new, &FUNC)?
    };
    let attrs = new_dict(rt)?;
    let body = new_dict(rt)?;
    if !own_new.is_none() {
        put(rt, body, &NEW_MEMBER_DUNDER, new_member)?;
    }
    put(rt, body, &NEW_MEMBER, new_member)?;
    put(rt, body, &USE_ARGS, use_args)?;
    let gnv = get(rt, etype, &GENERATE_NEXT_VALUE)?;
    put(rt, body, &GENERATE_NEXT_VALUE, gnv)?;
    let member_names = new_list(rt)?;
    put(rt, body, &MEMBER_NAMES, member_names)?;
    let member_map = new_dict(rt)?;
    put(rt, body, &MEMBER_MAP, member_map)?;
    let value2member_map = new_dict(rt)?;
    put(rt, body, &VALUE2MEMBER_MAP, value2member_map)?;
    let hashable_values = new_list(rt)?;
    put(rt, body, &HASHABLE_VALUES, hashable_values)?;
    let unhashable_values = new_list(rt)?;
    put(rt, body, &UNHASHABLE_VALUES, unhashable_values)?;
    let unhashable_map = new_dict(rt)?;
    put(rt, body, &UNHASHABLE_VALUES_MAP, unhashable_map)?;
    let member_type = get(rt, etype, &MEMBER_TYPE)?;
    put(rt, body, &MEMBER_TYPE, member_type)?;
    let value_repr = get(rt, etype, &VALUE_REPR)?;
    put(rt, body, &VALUE_REPR, value_repr)?;
    let flag = global(rt, module, &G_FLAG)?;
    if issubclass(rt, etype, flag)? {
        let chosen = if super::support::truthy(rt, boundary)? { boundary } else { get(rt, etype, &BOUNDARY)? };
        put(rt, body, &BOUNDARY, chosen)?;
        put(rt, body, &FLAG_MASK, Value::NONE)?;
        put(rt, body, &ALL_BITS, Value::NONE)?;
        put(rt, body, &SINGLES_MASK, Value::NONE)?;
        put(rt, body, &INVERTED, Value::NONE)?;
        for name in ["__or__", "__xor__", "__and__", "__ror__", "__rxor__", "__rand__", "__invert__"] {
            let key = new_str(rt, name)?;
            let method = objects::attribute::getattr(rt, flag, key)?;
            setitem(rt, body, key, method)?;
        }
    }
    let skip_dict = DUNDER_DICT.get(rt)?;
    let skip_weakref = DUNDER_WEAKREF.get(rt)?;
    let entries = call_method(rt, namespace, &ITEMS, &[])?;
    let entries = iter(rt, entries)?;
    while let Some(entry) = next(rt, entries)? {
        let [name, obj] = unpack::<2>(rt, entry)?;
        if in_pair(rt, name, skip_dict, skip_weakref)? {
            continue;
        }
        let name_text = super::support::key_text(rt, name)?;
        if is_dunder(&name_text) || is_private(&class_text, &name_text) || is_sunder(&name_text) || is_descriptor(rt, obj)? {
            setitem(rt, body, name, obj)?;
        } else {
            setitem(rt, attrs, name, obj)?;
        }
    }
    let doc_key = DUNDER_DOC.get(rt)?;
    let doc = call_method(rt, namespace, &super::support::GET_METHOD, &[doc_key])?;
    if doc.is_none() {
        let default = new_str(rt, "An enumeration.")?;
        setitem(rt, body, doc_key, default)?;
    }
    // double check that repr and friends are not the mixin's or various
    // things break (such as pickle)
    // however, if the method is defined in the Enum itself, don't replace
    // it
    let bases = tuple(rt, &[etype])?;
    let type_class = builtin(rt, BuiltinType::Type);
    let enum_class = call_kw(
        rt,
        type_class,
        &[class_name, bases, body, boundary, Value::TRUE],
        &[&BOUNDARY_KW, &SIMPLE_KW],
    )?;
    let object = builtin(rt, BuiltinType::Object);
    for name in [&DUNDER_REPR, &DUNDER_STR, &DUNDER_FORMAT, &DUNDER_REDUCE_EX] {
        let key = name.get(rt)?;
        if !contains(rt, body, key)? {
            // check for mixin overrides before replacing
            let enum_method = get(rt, etype, name)?;
            let found_method = get(rt, enum_class, name)?;
            let object_method = get(rt, object, name)?;
            let data_type_method = get(rt, member_type, name)?;
            if in_pair(rt, found_method, data_type_method, object_method)? {
                set(rt, enum_class, name, enum_method)?;
            }
        }
    }
    let last_values = new_list(rt)?;
    let members = Members {
        enum_class,
        new_member,
        own_new: !own_new.is_none(),
        use_args: super::support::truthy(rt, use_args)?,
        member_names,
        member_map,
        value2member_map,
        hashable_values,
        unhashable_values,
    };
    if issubclass(rt, enum_class, flag)? {
        // Flag / IntFlag
        let mut single_bits = small(0);
        let mut multi_bits = small(0);
        let entries = call_method(rt, attrs, &ITEMS, &[])?;
        let entries = iter(rt, entries)?;
        while let Some(entry) = next(rt, entries)? {
            let [name, mut value] = unpack::<2>(rt, entry)?;
            let auto = global(rt, module, &G_AUTO)?;
            if isinstance(rt, value, auto)? {
                // The source reads `auto.value` here: the class has no such attribute.
                let class_value = get(rt, auto, &VALUE)?;
                let auto_null = global(rt, module, &G_AUTO_NULL)?;
                if class_value == auto_null {
                    let count = len(rt, member_names)?;
                    value = call(rt, gnv, &[name, small(1), small(count as i64), last_values])?;
                }
            }
            let (member, value) = members.make(rt, value)?;
            if let Some(contained) = members.contained(rt, member, true)? {
                // an alias to an existing member
                call_method(rt, contained, &ADD_ALIAS, &[name])?;
                continue;
            }
            members.finish(rt, name, member, value)?;
            setitem(rt, value2member_map, value, member)?;
            append(rt, hashable_values, value)?;
            if is_single_bit(rt, value)? {
                // not a multi-bit alias, record in _member_names_ and _flag_mask_
                append(rt, member_names, name)?;
                single_bits = binary(rt, BinOp::Or, single_bits, value)?;
            } else {
                multi_bits = binary(rt, BinOp::Or, multi_bits, value)?;
            }
            append(rt, last_values, value)?;
        }
        let mask = binary(rt, BinOp::Or, single_bits, multi_bits)?;
        set(rt, enum_class, &FLAG_MASK, mask)?;
        set(rt, enum_class, &SINGLES_MASK, single_bits)?;
        let bits = bit_length(rt, mask)?;
        let all_bits = ones(rt, bits)?;
        set(rt, enum_class, &ALL_BITS, all_bits)?;
        // set correct __iter__
        let all = collect(rt, enum_class)?;
        let values = new_list(rt)?;
        for index in 0..list::len(all) {
            let value = get(rt, item(all, index), &VALUE_)?;
            append(rt, values, value)?;
        }
        let ordered = sorted(rt, values)?;
        if ne(rt, values, ordered.value(rt))? {
            let by_def = get(rt, enum_class, &ITER_MEMBER_BY_DEF)?;
            set(rt, enum_class, &ITER_MEMBER, by_def)?;
        }
    } else {
        // Enum / IntEnum / StrEnum
        let entries = call_method(rt, attrs, &ITEMS, &[])?;
        let entries = iter(rt, entries)?;
        while let Some(entry) = next(rt, entries)? {
            let [name, mut value] = unpack::<2>(rt, entry)?;
            let auto = global(rt, module, &G_AUTO)?;
            if isinstance(rt, value, auto)? {
                let current = get(rt, value, &VALUE)?;
                let auto_null = global(rt, module, &G_AUTO_NULL)?;
                if current == auto_null {
                    let count = len(rt, member_names)?;
                    let generated = call(rt, gnv, &[name, small(1), small(count as i64), last_values])?;
                    set(rt, value, &VALUE, generated)?;
                }
                value = get(rt, value, &VALUE)?;
            }
            let (member, value) = members.make(rt, value)?;
            if let Some(contained) = members.contained(rt, member, false)? {
                // an alias to an existing member
                call_method(rt, contained, &ADD_ALIAS, &[name])?;
                continue;
            }
            members.finish(rt, name, member, value)?;
            append(rt, member_names, name)?;
            append(rt, last_values, value)?;
            let recorded = (|| -> PyResult<()> {
                let map = get(rt, enum_class, &VALUE2MEMBER_MAP)?;
                setdefault(rt, map, value, member)?;
                if !contains(rt, hashable_values, value)? {
                    append(rt, hashable_values, value)?;
                }
                Ok(())
            })();
            match recorded {
                Ok(()) => {}
                Err(_) if rt.catch(Exc::TypeError) => {
                    // keep track of the value in a list so containment checks are quick
                    let unhashable = get(rt, enum_class, &UNHASHABLE_VALUES)?;
                    append(rt, unhashable, value)?;
                    let map = get(rt, enum_class, &UNHASHABLE_VALUES_MAP)?;
                    let empty = new_list(rt)?;
                    let values = setdefault(rt, map, name, empty)?;
                    append(rt, values, value)?;
                }
                Err(raised) => return Err(raised),
            }
        }
    }
    if contains(rt, body, new_key)? {
        let current = get(rt, enum_class, &NEW)?;
        set(rt, enum_class, &NEW_MEMBER_DUNDER, current)?;
    }
    let enum_base = global(rt, module, &G_ENUM)?;
    let enum_new = get(rt, enum_base, &NEW)?;
    set(rt, enum_class, &NEW, enum_new)?;
    Ok(enum_class)
}

/// What the loops of `convert_class` share.
struct Members {
    enum_class: Value,
    new_member: Value,
    /// The class defined its own `__new__`.
    own_new: bool,
    use_args: bool,
    member_names: Value,
    member_map: Value,
    value2member_map: Value,
    hashable_values: Value,
    unhashable_values: Value,
}

impl Members {
    /// Creates the basic member of `value` (isolating the value for the alias check);
    /// returns it and the value.
    fn make(&self, rt: &mut Rt, value: Value) -> PyResult<(Value, Value)> {
        let mut value = value;
        let member = if self.use_args {
            if !is_a(rt, value, BuiltinType::Tuple) {
                value = tuple(rt, &[value])?;
            }
            let items = Gc::<objects::tuple::Tuple>::downcast(value).expect("a tuple");
            let items = objects::tuple::as_slice(&items);
            let mut args = Vec::with_capacity(items.len() + 1);
            args.push(self.enum_class);
            args.extend_from_slice(items);
            let member = call(rt, self.new_member, &args)?;
            value = super::support::getitem(rt, value, small(0))?;
            member
        } else {
            call(rt, self.new_member, &[self.enum_class])?
        };
        if !self.own_new {
            set(rt, member, &VALUE_, value)?;
        }
        Ok((member, value))
    }

    /// The member `member` aliases, if any (`flag`: the Flag branch, which checks
    /// `member.value` against the hashable values).
    fn contained(&self, rt: &mut Rt, member: Value, flag: bool) -> PyResult<Option<Value>> {
        let member_value = get(rt, member, &VALUE_)?;
        match lookup(rt, self.value2member_map, member_value) {
            Ok(found) => Ok(found.filter(|found| !found.is_none())),
            Err(_) if rt.catch(Exc::TypeError) => {
                let in_unhashable = contains(rt, self.unhashable_values, member_value)?;
                let in_hashable = if in_unhashable {
                    false
                } else if flag {
                    let shown = get(rt, member, &VALUE)?;
                    contains(rt, self.hashable_values, shown)?
                } else {
                    contains(rt, self.hashable_values, member_value)?
                };
                if in_unhashable || in_hashable {
                    let all = collect(rt, self.enum_class)?;
                    for index in 0..list::len(all) {
                        let existing = item(all, index);
                        let existing_value = get(rt, existing, &VALUE_)?;
                        if eq(rt, existing_value, member_value)? {
                            return Ok(Some(existing));
                        }
                    }
                }
                Ok(None)
            }
            Err(raised) => Err(raised),
        }
    }

    /// Finishes creating the member `name` and binds it on the class.
    fn finish(&self, rt: &mut Rt, name: Value, member: Value, value: Value) -> PyResult<()> {
        set(rt, member, &NAME_, name)?;
        set(rt, member, &OBJCLASS, self.enum_class)?;
        call_method(rt, member, &INIT, &[value])?;
        let count = len(rt, self.member_names)?;
        set(rt, member, &SORT_ORDER, small(count as i64))?;
        let name_text = super::support::text(name);
        if name_text != "name" && name_text != "value" {
            set_named(rt, self.enum_class, name, member)?;
            setitem(rt, self.member_map, name, member)
        } else {
            call_method(rt, self.enum_class, &ADD_MEMBER, &[name, member]).map(drop)
        }
    }
}

/// `body[name] = value` for one of the port's names.
fn put(rt: &mut Rt, body: Value, name: &'static Name, value: Value) -> PyResult<()> {
    let key = name.get(rt)?;
    setitem(rt, body, key, value)
}
