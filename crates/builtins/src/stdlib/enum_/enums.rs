//! `Enum`, `ReprEnum`, `IntEnum`, `StrEnum` and `FlagBoundary`.

use objects::number::BinOp;
use objects::{BuiltinType, Exc, MethodDef, NativeFn, descr, hashing, set as pyset};
use vm::binding::{Gc, Name, PyResult, Rt, This, Value, native};

use super::basic::new_auto;
use super::meta::EnumType;
use super::support::{
    ADD_MEMBER, BOUNDARY, CLASS, DICT, DUNDER_NAME, FGET, G_EJECT, G_FLAG, G_PROPERTY,
    HASHABLE_VALUES, ITEMS, LOWER, MEMBER_MAP, MEMBER_TYPE, MISSING, MRO_METHOD, NAME, NAME_,
    QUALNAME, UNHASHABLE_VALUES, UNHASHABLE_VALUES_MAP, VALUE2MEMBER_MAP, VALUE_, VALUE_REPR,
    append, binary, builtin, call, call_method, chain, collect, contains, eq, exception, get,
    get_opt, getitem, global, is_a, isinstance, issubclass, item, iter, lookup, new_list, new_str,
    next, percent_r, repr_text, set, setdefault, small, sorted, str_text, text, truthy, tuple,
    unpack,
};

/// `enum.Enum`.
pub(super) struct Enum;

#[native(py, open, module = "enum", name = "Enum", firstlineno = 1135, metaclass = EnumType,
         doc = "\nCreate a collection of name/value pairs.\n\nExample enumeration:\n\n>>> class Color(Enum):\n...     RED = 1\n...     BLUE = 2\n...     GREEN = 3\n\nAccess them by:\n\n- attribute access:\n\n  >>> Color.RED\n  <Color.RED: 1>\n\n- value lookup:\n\n  >>> Color(1)\n  <Color.RED: 1>\n\n- name lookup:\n\n  >>> Color['RED']\n  <Color.RED: 1>\n\nEnumerations can be iterated over, and know how many members they have:\n\n>>> len(Color)\n3\n\n>>> list(Color)\n[<Color.RED: 1>, <Color.BLUE: 2>, <Color.GREEN: 3>]\n\nMethods can be added to enumerations, and members can have their own\nattributes -- see the documentation for details.\n")]
impl Enum {
    /// The member whose value is `value`, through the class's `_missing_` if none is.
    #[native(signature = "(cls, value)")]
    fn __new__(this: This, rt: &mut Rt, value: Value) -> PyResult<Value> {
        enum_new(rt, this.value(), value)
    }

    /// Binds this member under another name.
    #[native(signature = "(self, name)")]
    fn _add_alias_(this: This, rt: &mut Rt, name: Value) -> PyResult<()> {
        let class = get(rt, this.value(), &CLASS)?;
        super::support::call_method(rt, class, &ADD_MEMBER, &[name, this.value()]).map(drop)
    }

    /// Makes `value` look this member up too.
    #[native(signature = "(self, value)")]
    fn _add_value_alias_(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        add_value_alias(rt, this.value(), value)
    }

    /// The last value plus one, `start` for the first.
    #[native(signature = "(name, start, count, last_values)", doc = "\nGenerate the next value when not given.\n\nname: the name of the member\nstart: the initial start value or None\ncount: the number of existing members\nlast_values: the list of values assigned\n")]
    fn _generate_next_value_(rt: &mut Rt, name: Value, start: Value, count: Value, last_values: Value) -> PyResult<Value> {
        let _ = (name, count);
        generate_next_value(rt, start, last_values)
    }

    /// No member for `value`.
    #[native(class, signature = "(cls, value)")]
    const fn _missing_(_this: This, value: Value) -> Value {
        let _ = value;
        Value::NONE
    }

    /// `<Class.NAME: value>`.
    #[native(signature = "(self)")]
    fn __repr__(this: This, rt: &mut Rt) -> PyResult<String> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let class_name = get(rt, class, &DUNDER_NAME)?;
        let class_name = str_text(rt, class_name)?;
        let name = get(rt, this, &NAME_)?;
        let name = str_text(rt, name)?;
        let value = get(rt, this, &VALUE_)?;
        let shown = value_repr(rt, class, value)?;
        Ok(format!("<{class_name}.{name}: {shown}>"))
    }

    /// `Class.NAME`.
    #[native(signature = "(self)")]
    fn __str__(this: This, rt: &mut Rt) -> PyResult<String> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let class_name = get(rt, class, &DUNDER_NAME)?;
        let class_name = str_text(rt, class_name)?;
        let name = get(rt, this, &NAME_)?;
        let name = str_text(rt, name)?;
        Ok(format!("{class_name}.{name}"))
    }

    /// The public methods and other interesting attributes.
    #[native(signature = "(self)", doc = "\nReturns public methods and other interesting attributes.\n")]
    fn __dir__(this: This, rt: &mut Rt) -> PyResult<Value> {
        member_dir(rt, this.value())
    }

    /// `str(self)` formatted with `format_spec`.
    #[native(signature = "(self, format_spec)")]
    fn __format__(this: This, rt: &mut Rt, format_spec: Value) -> PyResult<Value> {
        let shown = objects::repr::to_str(rt, this.value())?;
        let str_class = builtin(rt, BuiltinType::Str);
        let format = get(rt, str_class, &super::support::DUNDER_FORMAT)?;
        call(rt, format, &[shown, format_spec])
    }

    /// `hash(self._name_)`.
    #[native(signature = "(self)")]
    fn __hash__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = get(rt, this.value(), &NAME_)?;
        let hash = hashing::hash(rt, name)?;
        objects::int::from_i64(rt, hash)
    }

    /// `(self.__class__, (self._value_,))`.
    #[native(signature = "(self, proto)")]
    fn __reduce_ex__(this: This, rt: &mut Rt, proto: Value) -> PyResult<Value> {
        let _ = proto;
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let value = get(rt, this, &VALUE_)?;
        let args = tuple(rt, &[value])?;
        tuple(rt, &[class, args])
    }

    /// The member itself.
    #[native(signature = "(self, memo)")]
    const fn __deepcopy__(this: This, memo: Value) -> This {
        let _ = memo;
        this
    }

    /// The member itself.
    #[native(signature = "(self)")]
    const fn __copy__(this: This) -> This {
        this
    }

    /// The member's name: an `enum.property`.
    #[native(attr)]
    fn name(rt: &mut Rt) -> PyResult<Value> {
        member_property(rt, &NAME_FGET)
    }

    /// The member's value: an `enum.property`.
    #[native(attr)]
    fn value(rt: &mut Rt) -> PyResult<Value> {
        member_property(rt, &VALUE_FGET)
    }
}

/// The getter of `Enum.name`.
static NAME_FGET: MethodDef =
    MethodDef::method("name", NativeFn::OneArg(name_fget)).with_doc("The name of the Enum member.");

/// The getter of `Enum.value`.
static VALUE_FGET: MethodDef =
    MethodDef::method("value", NativeFn::OneArg(value_fget)).with_doc("The value of the Enum member.");

/// `self._name_`.
fn name_fget(rt: &mut Rt, _module: Value, this: Value) -> PyResult<Value> {
    get(rt, this, &NAME_)
}

/// `self._value_`.
fn value_fget(rt: &mut Rt, _module: Value, this: Value) -> PyResult<Value> {
    get(rt, this, &VALUE_)
}

/// The attribute the getter `fget` reads when it is `Enum.name`'s or `Enum.value`'s: an
/// `enum.property` reads it directly instead of calling the getter.
pub(super) fn member_field(fget: Value) -> Option<&'static Name> {
    let def = descr::native_def(fget)?;
    if core::ptr::eq(def, &VALUE_FGET) {
        Some(&VALUE_)
    } else if core::ptr::eq(def, &NAME_FGET) {
        Some(&NAME_)
    } else {
        None
    }
}

/// `enum.property(getter)`.
fn member_property(rt: &mut Rt, getter: &'static MethodDef) -> PyResult<Value> {
    let fget = descr::new_native_function(rt, getter, Value::NONE)?;
    let module = crate::stdlib::port::building_namespace(rt)?;
    let key = super::support::DUNDER_NAME.get(rt)?;
    if let Some(name) = objects::dict::lookup(rt, module, key)? {
        descr::set_native_module(rt, fget, name);
    }
    let property = super::support::building_global(rt, &G_PROPERTY)?;
    call(rt, property, &[fget])
}

/// `(cls._value_repr_ or repr)(value)` as text.
fn value_repr(rt: &mut Rt, class: Value, value: Value) -> PyResult<String> {
    let custom = get(rt, class, &VALUE_REPR)?;
    if truthy(rt, custom)? {
        let shown = call(rt, custom, &[value])?;
        return str_text(rt, shown);
    }
    repr_text(rt, value)
}

/// `Enum.__new__`.
pub(super) fn enum_new(rt: &mut Rt, cls: Value, value: Value) -> PyResult<Value> {
    // all enum instances are actually created during class construction
    // without calling this method; this method is called by the metaclass'
    // __call__ (i.e. Color(3) ), and by pickle
    if super::support::type_of(rt, value) == cls {
        // For lookups like Color(Color.RED)
        return Ok(value);
    }
    // by-value search for a matching enum member
    // see if it's in the reverse mapping (for hashable values)
    let map = get(rt, cls, &VALUE2MEMBER_MAP)?;
    match lookup(rt, map, value) {
        Ok(Some(member)) => return Ok(member),
        Ok(None) => {}
        Err(_) if rt.catch(Exc::TypeError) => {
            // not there, now do long search -- O(n) behavior
            let unhashable = get(rt, cls, &UNHASHABLE_VALUES_MAP)?;
            let entries = call_method(rt, unhashable, &ITEMS, &[])?;
            let entries = iter(rt, entries)?;
            while let Some(entry) = next(rt, entries)? {
                let [name, values] = unpack::<2>(rt, entry)?;
                if contains(rt, values, value)? {
                    return getitem(rt, cls, name);
                }
            }
            let members = get(rt, cls, &MEMBER_MAP)?;
            let entries = call_method(rt, members, &ITEMS, &[])?;
            let entries = iter(rt, entries)?;
            while let Some(entry) = next(rt, entries)? {
                let [name, member] = unpack::<2>(rt, entry)?;
                let member_value = get(rt, member, &VALUE_)?;
                if eq(rt, value, member_value)? {
                    return getitem(rt, cls, name);
                }
            }
        }
        Err(raised) => return Err(raised),
    }
    // still not found -- verify that members exist, in-case somebody got here mistakenly
    // (such as via super when trying to override __new__)
    let members = get(rt, cls, &MEMBER_MAP)?;
    if !truthy(rt, members)? {
        let class_name = get(rt, cls, &DUNDER_NAME)?;
        let progress = format!("_{}__in_progress", super::support::percent_s(rt, class_name)?);
        let progress = new_str(rt, &progress)?;
        let busy = objects::attribute::getattr_opt(rt, cls, progress)?.unwrap_or(Value::FALSE);
        if truthy(rt, busy)? {
            let error = exception(rt, Exc::TypeError, "do not use `super().__new__; call the appropriate __new__ directly");
            chain(rt, error, objects::Name::Cause, Value::NONE);
            return Err(rt.raise_value(error));
        }
        let shown = percent_r(rt, cls)?;
        return Err(rt.raise(Exc::TypeError, format!("{shown} has no members defined")));
    }
    // still not found -- try _missing_ hook
    let (result, exc) = match super::support::call_method(rt, cls, &MISSING, &[value]) {
        Ok(result) => (result, Value::NONE),
        Err(_) if rt.pending_matches(Exc::Exception) => (Value::NONE, rt.take_exception()),
        Err(raised) => return Err(raised),
    };
    if isinstance(rt, result, cls)? {
        return Ok(result);
    }
    let flag = global(rt, cls, &G_FLAG)?;
    if !flag.is_none() && issubclass(rt, cls, flag)? {
        let boundary = get(rt, cls, &BOUNDARY)?;
        let eject = global(rt, cls, &G_EJECT)?;
        if boundary == eject && is_a(rt, result, BuiltinType::Int) {
            return Ok(result);
        }
    }
    let shown = repr_text(rt, value)?;
    let qualname = get(rt, cls, &QUALNAME)?;
    let qualname = str_text(rt, qualname)?;
    let invalid = exception(rt, Exc::ValueError, format!("{shown} is not a valid {qualname}"));
    if result.is_none() && exc.is_none() {
        return Err(rt.raise_value(invalid));
    }
    let exc = if exc.is_none() {
        let class_name = get(rt, cls, &DUNDER_NAME)?;
        let class_name = str_text(rt, class_name)?;
        let result = repr_text(rt, result)?;
        exception(
            rt,
            Exc::TypeError,
            format!("error in {class_name}._missing_: returned {result} instead of None or a valid member"),
        )
    } else {
        exc
    };
    if !is_a(rt, exc, BuiltinType::ValueError) {
        chain(rt, exc, objects::Name::Context, invalid);
    }
    Err(rt.raise_value(exc))
}

/// `Enum._add_value_alias_`.
fn add_value_alias(rt: &mut Rt, this: Value, value: Value) -> PyResult<()> {
    let cls = get(rt, this, &CLASS)?;
    let map = get(rt, cls, &VALUE2MEMBER_MAP)?;
    match contains(rt, map, value) {
        Ok(true) => {
            let bound = getitem(rt, map, value)?;
            if bound != this {
                let shown = repr_text(rt, value)?;
                let bound = repr_text(rt, bound)?;
                return Err(rt.raise(Exc::ValueError, format!("{shown} is already bound: {bound}")));
            }
            return Ok(());
        }
        Ok(false) => {}
        Err(_) if rt.catch(Exc::TypeError) => {
            // unhashable value, do long search
            let members = get(rt, cls, &MEMBER_MAP)?;
            let values = call_method(rt, members, &super::support::VALUES, &[])?;
            let values = iter(rt, values)?;
            while let Some(member) = next(rt, values)? {
                let member_value = get(rt, member, &VALUE_)?;
                if eq(rt, member_value, value)? {
                    if member != this {
                        let shown = repr_text(rt, value)?;
                        let map = get(rt, cls, &VALUE2MEMBER_MAP)?;
                        let bound = getitem(rt, map, value)?;
                        let bound = repr_text(rt, bound)?;
                        return Err(rt.raise(Exc::ValueError, format!("{shown} is already bound: {bound}")));
                    }
                    return Ok(());
                }
            }
        }
        Err(raised) => return Err(raised),
    }
    let recorded = (|| -> PyResult<()> {
        let map = get(rt, cls, &VALUE2MEMBER_MAP)?;
        setdefault(rt, map, value, this)?;
        let hashable = get(rt, cls, &HASHABLE_VALUES)?;
        append(rt, hashable, value)
    })();
    match recorded {
        Ok(()) => Ok(()),
        Err(_) if rt.catch(Exc::TypeError) => {
            let unhashable = get(rt, cls, &UNHASHABLE_VALUES)?;
            append(rt, unhashable, value)?;
            let map = get(rt, cls, &UNHASHABLE_VALUES_MAP)?;
            let name = get(rt, this, &NAME)?;
            let empty = new_list(rt)?;
            let values = setdefault(rt, map, name, empty)?;
            append(rt, values, value)
        }
        Err(raised) => Err(raised),
    }
}

/// `Enum._generate_next_value_`.
fn generate_next_value(rt: &mut Rt, start: Value, last_values: Value) -> PyResult<Value> {
    if !truthy(rt, last_values)? {
        return Ok(start);
    }
    let ordered = match sorted(rt, last_values) {
        Ok(ordered) => ordered,
        Err(_) if rt.pending_matches(Exc::TypeError) => {
            let handled = rt.take_exception();
            return Err(super::support::raise_from_none(rt, Exc::TypeError, "unable to sort non-numeric values", handled));
        }
        Err(raised) => return Err(raised),
    };
    let last_value = item(ordered, objects::list::len(ordered) - 1);
    match binary(rt, BinOp::Add, last_value, small(1)) {
        Ok(next) => Ok(next),
        Err(_) if rt.pending_matches(Exc::TypeError) => {
            let handled = rt.take_exception();
            let shown = repr_text(rt, last_value)?;
            Err(super::support::raise_from_none(rt, Exc::TypeError, format!("unable to increment {shown}"), handled))
        }
        Err(raised) => Err(raised),
    }
}

/// `Enum.__dir__`.
fn member_dir(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = builtin(rt, BuiltinType::Object);
    let class = get(rt, this, &CLASS)?;
    let interesting = pyset::new(rt)?;
    let found = Gc::<pyset::Set>::downcast(interesting).expect("a new set");
    let member_type = get(rt, class, &MEMBER_TYPE)?;
    if member_type != object {
        let object_dir = get(rt, object, &super::support::DUNDER_DIR)?;
        let names = call(rt, object_dir, &[this])?;
        let names = iter(rt, names)?;
        while let Some(name) = next(rt, names)? {
            pyset::add(rt, found, name)?;
        }
    }
    let member_map = get(rt, this, &MEMBER_MAP)?;
    if let Some(instance_dict) = get_opt(rt, this, &DICT)? {
        let names = iter(rt, instance_dict)?;
        while let Some(name) = next(rt, names)? {
            if !text(name).starts_with('_') && !contains(rt, member_map, name)? {
                pyset::add(rt, found, name)?;
            }
        }
    }
    let property = global(rt, this, &G_PROPERTY)?;
    let mro = super::support::call_method(rt, class, &MRO_METHOD, &[])?;
    let mro = collect(rt, mro)?;
    for index in 0..objects::list::len(mro) {
        let base = item(mro, index);
        let namespace = get(rt, base, &DICT)?;
        let entries = call_method(rt, namespace, &ITEMS, &[])?;
        let entries = iter(rt, entries)?;
        while let Some(entry) = next(rt, entries)? {
            let [name, obj] = unpack::<2>(rt, entry)?;
            if text(name).starts_with('_') {
                continue;
            }
            if isinstance(rt, obj, property)? {
                // that's an enum.property
                let fget = get(rt, obj, &FGET)?;
                if !fget.is_none() || !contains(rt, member_map, name)? {
                    pyset::add(rt, found, name)?;
                } else {
                    // in case it was added by `dir(self)`
                    pyset::discard(rt, found, name)?;
                }
            } else if !contains(rt, member_map, name)? {
                pyset::add(rt, found, name)?;
            }
        }
    }
    for name in ["__class__", "__doc__", "__eq__", "__hash__", "__module__"] {
        let name = new_str(rt, name)?;
        pyset::add(rt, found, name)?;
    }
    Ok(sorted(rt, interesting)?.value(rt))
}

/// `enum.ReprEnum`.
pub(super) struct ReprEnum;

#[native(py, open, module = "enum", name = "ReprEnum", firstlineno = 1359, bases = [Enum],
         doc = "\nOnly changes the repr(), leaving str() and format() to the mixed-in type.\n")]
impl ReprEnum {}

/// `enum.IntEnum`.
pub(super) struct IntEnum;

#[native(py, open, module = "enum", name = "IntEnum", firstlineno = 1365, bases = ["builtins.int", ReprEnum],
         doc = "\nEnum where members are also (and must be) ints\n")]
impl IntEnum {}

/// `enum.StrEnum`.
pub(super) struct StrEnum;

#[native(py, open, module = "enum", name = "StrEnum", firstlineno = 1371, bases = ["builtins.str", ReprEnum],
         doc = "\nEnum where members are also (and must be) strings\n")]
impl StrEnum {
    /// A str member: `values` must already be of type `str`.
    #[native(signature = "(cls, *values)", doc = "values must already be of type `str`")]
    fn __new__(this: This, rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
        str_new(rt, this.value(), values)
    }

    /// The member's name, lower-cased.
    #[native(signature = "(name, start, count, last_values)", doc = "\nReturn the lower-cased version of the member name.\n")]
    fn _generate_next_value_(rt: &mut Rt, name: Value, start: Value, count: Value, last_values: Value) -> PyResult<Value> {
        let _ = (start, count, last_values);
        call_method(rt, name, &LOWER, &[])
    }
}

/// `StrEnum.__new__`.
fn str_new(rt: &mut Rt, cls: Value, values: &[Value]) -> PyResult<Value> {
    if values.len() > 3 {
        let all = tuple(rt, values)?;
        let shown = repr_text(rt, all)?;
        return Err(rt.raise(Exc::TypeError, format!("too many arguments for str(): {shown}")));
    }
    if values.len() == 1 && !is_a(rt, values[0], BuiltinType::Str) {
        // it must be a string
        let shown = repr_text(rt, values[0])?;
        return Err(rt.raise(Exc::TypeError, format!("{shown} is not a string")));
    }
    if values.len() >= 2 && !is_a(rt, values[1], BuiltinType::Str) {
        // check that encoding argument is a string
        let shown = repr_text(rt, values[1])?;
        return Err(rt.raise(Exc::TypeError, format!("encoding must be a string, not {shown}")));
    }
    if values.len() == 3 && !is_a(rt, values[2], BuiltinType::Str) {
        // check that errors argument is a string
        let shown = percent_r(rt, values[2])?;
        return Err(rt.raise(Exc::TypeError, format!("errors must be a string, not {shown}")));
    }
    let str_class = builtin(rt, BuiltinType::Str);
    let value = call(rt, str_class, values)?;
    let new = get(rt, str_class, &super::support::NEW)?;
    let member = call(rt, new, &[cls, value])?;
    set(rt, member, &VALUE_, value)?;
    Ok(member)
}

/// `enum.FlagBoundary`.
pub(super) struct FlagBoundary;

#[native(py, open, module = "enum", name = "FlagBoundary", firstlineno = 1414, bases = [StrEnum],
         doc = "\ncontrol how out of range values are handled\n\"strict\" -> error is raised             [default for Flag]\n\"conform\" -> extra bits are discarded\n\"eject\" -> lose flag status\n\"keep\" -> keep flag status and all bits [default for IntFlag]\n")]
impl FlagBoundary {
    /// `"strict"`: an error is raised (default for `Flag`).
    #[native(py = "STRICT", attr)]
    fn strict(rt: &mut Rt) -> PyResult<Value> {
        new_auto(rt)
    }

    /// `"conform"`: extra bits are discarded.
    #[native(py = "CONFORM", attr)]
    fn conform(rt: &mut Rt) -> PyResult<Value> {
        new_auto(rt)
    }

    /// `"eject"`: the value loses flag status.
    #[native(py = "EJECT", attr)]
    fn eject(rt: &mut Rt) -> PyResult<Value> {
        new_auto(rt)
    }

    /// `"keep"`: flag status and all bits are kept (default for `IntFlag`).
    #[native(py = "KEEP", attr)]
    fn keep(rt: &mut Rt) -> PyResult<Value> {
        new_auto(rt)
    }
}
