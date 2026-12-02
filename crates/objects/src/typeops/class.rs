//! Class creation: `type.__new__(metatype, name, bases, namespace, **kwargs)` (CPython's
//! `type_new`). `__prepare__` and the evaluation of the class body are the caller's
//! business; this receives the finished namespace.
//!
//! Steps, in CPython's order: argument checks; the metaclass (deferring to a more derived
//! metaclass's own `__new__`); the best base; a copy of the namespace; `__slots__`; the type
//! object and its instance layout; `__qualname__`, the implicit `staticmethod`/`classmethod`
//! wrappers, slot member descriptors, `__dict__`/`__weakref__`, `__classcell__`; readying
//! (MRO, `__doc__`, `__hash__`, subclass registration, slot table, version); then
//! `__set_name__` on every attribute and the parent's `__init_subclass__`.

use abi::{ObjKind, Value};

use crate::call::{call, call_method_value};
use crate::descr;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult, Raised};
use crate::layout::Gc;
use crate::list::{self, List};
use crate::mro;
use crate::names::{Name, Slot};
use crate::number::truthy;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::slots;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{Type, TypeFlags, UNDECIDED_CAPACITY};
use crate::{attribute, container, intern};

use super::metatype::check_type_name;
use super::{
    COLLECTION_FLAGS, SUBTYPE_DICT, SUBTYPE_WEAKREF, add_note, call_named, call_new, call_type,
    finish_ready, keyword_count, namespace, repr_text, sequence_tuple,
};

/// `type.__new__(metatype, name, bases, namespace, **kwargs)`.
pub(super) fn type_new_method(
    rt: &mut Rt,
    metatype: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let metatype = Gc::<Type>::downcast(metatype).expect("the descriptor passes a metatype");
    let keywords = keyword_count(kwnames);
    let positional = args.len() - keywords;
    if positional != 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("type.__new__() takes exactly 3 arguments ({positional} given)"),
        ));
    }
    let Some(name) = Gc::<Str>::downcast(args[0]) else {
        return Err(argument_error(rt, 1, "str", args[0]));
    };
    let Some(bases) = Gc::<Tuple>::downcast(args[1]) else {
        return Err(argument_error(rt, 2, "tuple", args[1]));
    };
    let Some(ns) = dict::storage(args[2]) else {
        return Err(argument_error(rt, 3, "dict or frozendict", args[2]));
    };
    new_class(rt, metatype, name, bases, ns, &args[3..], kwnames)
}

/// `TypeError: type.__new__() argument N must be T, not X`.
fn argument_error(rt: &mut Rt, position: usize, expected: &str, got: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!(
            "type.__new__() argument {position} must be {expected}, not {}",
            rt.type_name(got)
        ),
    )
}

/// What `__slots__` asks for: the member names (a sorted list of interned, mangled names)
/// and whether the class adds a `__dict__` and weak-reference support.
struct SlotPlan {
    members: Option<Gc<List>>,
    add_dict: bool,
    add_weak: bool,
}

/// Creates the class `name` with `bases` and the namespace `ns` (copied) as an instance of
/// `metatype` or of the more derived metaclass of the bases; `kwargs` (named by `kwnames`)
/// go to `__init_subclass__`.
pub fn new_class(
    rt: &mut Rt,
    metatype: Gc<Type>,
    name: Gc<Str>,
    bases: Gc<Tuple>,
    ns: Gc<Dict>,
    kwargs: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let mut metatype = metatype;
    let (bases, base) = if tuple::len(bases) == 0 {
        let object = rt.ty(BuiltinType::Object);
        let object_value = object.value(rt);
        let only = tuple::from_slice(rt, &[object_value])?;
        (Gc::<Tuple>::downcast(only).expect("a tuple"), object)
    } else {
        for index in 0..tuple::len(bases) {
            let item = tuple::item(bases, index);
            if Gc::<Type>::downcast(item).is_some() {
                continue;
            }
            let entries = rt.name(Name::MroEntries);
            if attribute::getattr_opt(rt, item, entries)?.is_some() {
                return Err(rt.raise(
                    Exc::TypeError,
                    "type() doesn't support MRO entry resolution; use types.new_class()",
                ));
            }
        }
        let winner = mro::calculate_metaclass(rt, metatype, bases)?;
        if winner != metatype {
            let type_new = rt.ty(BuiltinType::Type).slot(Slot::New);
            if let Some(new) = winner.slot(Slot::New)
                && Some(new) != type_new
            {
                let mut forwarded = vec![name.value(rt), bases.value(rt), ns.value(rt)];
                forwarded.extend_from_slice(kwargs);
                return call_new(rt, winner, new, &forwarded, kwnames);
            }
            metatype = winner;
        }
        (bases, mro::best_base(rt, bases)?)
    };

    let ns = copy_dict(rt, ns)?;
    set_default_module(rt, ns)?;
    let plan = plan_slots(rt, name, bases, base, ns)?;
    let ty = rt.alloc_type(metatype)?;
    let base_layout = base.layout();
    let member_count = plan.members.map_or(0, list::len);
    let mut layout = base_layout;
    let first_member = if crate::instance::has_inline_dict(base_layout) && member_count > 0 {
        // A subclass declaring `__slots__` switches back to a trailing `__dict__` so every
        // class with `INLINE_DICT_FIELD` keeps zero physical trailing fields.
        let fields = member_count + 1;
        let Ok(fields) = u16::try_from(fields) else {
            return Err(rt.raise(Exc::OverflowError, "too many __slots__"));
        };
        layout.fields = fields;
        layout.dict_field = fields - 1;
        0
    } else {
        let fields = usize::from(base_layout.fields) + member_count + usize::from(plan.add_dict);
        let Ok(fields) = u16::try_from(fields) else {
            return Err(rt.raise(Exc::OverflowError, "too many __slots__"));
        };
        layout.fields = fields;
        if plan.add_dict {
            layout.dict_field = fields - 1;
        }
        usize::from(base_layout.fields)
    };
    ty.layout.set(layout);
    let mut flags = TypeFlags::HEAP_TYPE.union(TypeFlags::BASE_TYPE);
    if plan.add_weak {
        flags = flags.union(TypeFlags::SUPPORTS_WEAKREF);
    }
    let subclass_bits = TypeFlags::INHERITED.without(COLLECTION_FLAGS);
    for class in mro::bases_types(bases) {
        flags = flags.union(class.flags().intersection(subclass_bits));
    }
    let getitem = rt.name(Name::GetItem);
    if dict::lookup(rt, ns, getitem)?.is_some() {
        flags = flags.without(TypeFlags::NO_SEQUENCE_ITEM);
    }
    ty.flags.set(flags);
    ty.base.set(Some(base));
    rt.barrier(ty);
    let name_value = name.value(rt);
    ty.name.set(rt, ty, name_value);
    ty.qualname.set(rt, ty, name_value);
    ty.bases.set(rt, ty, bases.value(rt));
    ty.dict.set(rt, ty, ns.value(rt));

    set_attributes(rt, ty, name, &plan, first_member)?;
    finish_ready(rt, ty)?;
    let capacity = if has_inline_values(rt, ty) {
        UNDECIDED_CAPACITY
    } else {
        0
    };
    ty.inline_capacity.set(capacity);
    set_names(rt, ty)?;
    init_subclass(rt, ty, kwargs, kwnames)?;
    Ok(ty.value(rt))
}

/// A new exact dict with the entries of `source` (CPython's `PyDict_Copy`).
fn copy_dict(rt: &mut Rt, source: Gc<Dict>) -> PyResult<Gc<Dict>> {
    if dict::has_only_exact_str_keys(&source) {
        let copy = dict::copy(rt, source)?;
        return Ok(Gc::<Dict>::downcast(copy).expect("dict::copy returns a dict"));
    }
    let copy = dict::new(rt)?;
    let copy = Gc::<Dict>::downcast(copy).expect("dict::new returns a dict");
    let iterator = dict::iter(rt, source)?;
    while let Some(key) = container::next(rt, iterator)? {
        if let Some(value) = dict::lookup(rt, source, key)? {
            dict::setitem(rt, copy, key, value)?;
        }
    }
    Ok(copy)
}

/// Processes `__slots__` (CPython's `type_new_slots`): validates the names, decides about
/// `__dict__` and `__weakref__`, mangles and sorts the members.
fn plan_slots(
    rt: &mut Rt,
    class_name: Gc<Str>,
    bases: Gc<Tuple>,
    base: Gc<Type>,
    ns: Gc<Dict>,
) -> PyResult<SlotPlan> {
    let may_add_dict = !mro::has_instance_dict(base);
    let slots_key = rt.name(Name::Slots);
    let Some(declared) = dict::lookup(rt, ns, slots_key)? else {
        return Ok(SlotPlan {
            members: None,
            add_dict: may_add_dict,
            add_weak: !mro::has_weakref(rt, base) && mro::item_size(base) == 0,
        });
    };
    let members = list::from_slice(rt, &[])?;
    let members = Gc::<List>::downcast(members).expect("a list");
    let names = if Gc::<Str>::downcast(declared).is_some() {
        tuple::from_slice(rt, &[declared])?
    } else {
        sequence_tuple(rt, declared)?
    };
    let names = Gc::<Tuple>::downcast(names).expect("tuple() returns a tuple");
    let count = tuple::len(names);
    let (dict_name, weakref_name) = (rt.name(Name::Dict), rt.name(Name::Weakref));
    // Variable-size bases (CPython 3.15) take `__dict__` and `__weakref__` slots; only
    // tuple subclasses also take member slots.
    if mro::item_size(base) != 0 && base.layout().kind != Some(ObjKind::Tuple) {
        let arbitrary = (0..count)
            .map(|index| tuple::item(names, index))
            .any(|item| !same_text(item, dict_name) && !same_text(item, weakref_name));
        if arbitrary {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "arbitrary __slots__ not supported for subtype of '{}'",
                    base.display_name()
                ),
            ));
        }
    }
    let may_add_weak = !mro::has_weakref(rt, base);
    let (mut add_dict, mut add_weak) = (false, false);
    for index in 0..count {
        let item = tuple::item(names, index);
        check_identifier(rt, item)?;
        if same_text(item, dict_name) {
            if !may_add_dict || add_dict {
                return Err(rt.raise(
                    Exc::TypeError,
                    "__dict__ slot disallowed: we already got one",
                ));
            }
            add_dict = true;
        }
        if same_text(item, weakref_name) {
            if !may_add_weak || add_weak {
                return Err(rt.raise(
                    Exc::TypeError,
                    "__weakref__ slot disallowed: we already got one",
                ));
            }
            add_weak = true;
        }
    }
    let exempt = [
        rt.name(Name::QualName),
        rt.name(Name::ClassCell),
        rt.name(Name::ClassDictCell),
    ];
    for index in 0..count {
        let item = tuple::item(names, index);
        if (add_dict && same_text(item, dict_name)) || (add_weak && same_text(item, weakref_name)) {
            continue;
        }
        let member = mangle(rt, class_name, item)?;
        if dict::lookup(rt, ns, member)?.is_some()
            && !exempt.iter().any(|&name| same_text(member, name))
        {
            let shown = repr_text(rt, member)?;
            return Err(rt.raise(
                Exc::ValueError,
                format_args!("{shown} in __slots__ conflicts with class variable"),
            ));
        }
        list::append(rt, members, member)?;
    }
    let members_value = members.value(rt);
    call_named(rt, members_value, "sort", &[])?;

    if tuple::len(bases) > 1 && ((may_add_dict && !add_dict) || (may_add_weak && !add_weak)) {
        for other in mro::bases_types(bases) {
            if other == base {
                continue;
            }
            if may_add_dict && !add_dict && mro::has_instance_dict(other) {
                add_dict = true;
            }
            if may_add_weak && !add_weak && mro::has_weakref(rt, other) {
                add_weak = true;
            }
            if (may_add_dict && !add_dict) || (may_add_weak && !add_weak) {
                continue;
            }
            break;
        }
    }
    Ok(SlotPlan {
        members: Some(members),
        add_dict,
        add_weak,
    })
}

/// True when both values are strs with the same text.
fn same_text(a: Value, b: Value) -> bool {
    match (Gc::<Str>::downcast(a), Gc::<Str>::downcast(b)) {
        (Some(a), Some(b)) => string::eq(a, b),
        _ => false,
    }
}

/// A `__slots__` entry must be a `str` that is an identifier (`str.isidentifier`).
fn check_identifier(rt: &mut Rt, item: Value) -> PyResult<()> {
    if Gc::<Str>::downcast(item).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "__slots__ items must be strings, not '{}'",
                rt.type_name(item)
            ),
        ));
    }
    let key = intern::intern_static(rt, "isidentifier")?;
    let key = Gc::<Str>::downcast(key).expect("intern returns a str");
    let str_type = rt.ty(BuiltinType::Str);
    let Some(method) = mro::lookup(str_type, key) else {
        return Err(rt.raise(Exc::SystemError, "str.isidentifier is missing"));
    };
    let result = call_method_value(rt, method, item, &[], Value::NONE)?;
    if truthy(rt, result)? {
        return Ok(());
    }
    Err(rt.raise(Exc::TypeError, "__slots__ must be identifiers"))
}

/// CPython's private-name mangling (`_Py_Mangle`): `__x` in class `_Cls` becomes `_Cls__x`;
/// dunder names, dotted names and classes named only with underscores are left alone. The
/// result is interned.
pub fn mangle(rt: &mut Rt, class_name: Gc<Str>, ident: Value) -> PyResult<Value> {
    let text = Gc::<Str>::downcast(ident).expect("checked to be a str");
    let underscore = u32::from('_');
    let points: Vec<u32> = string::code_points(text).collect();
    let n = points.len();
    let private = n >= 2 && points[0] == underscore && points[1] == underscore;
    let dunder = n >= 2 && points[n - 1] == underscore && points[n - 2] == underscore;
    let dotted = points.contains(&u32::from('.'));
    let class_points: Vec<u32> = string::code_points(class_name)
        .skip_while(|&code| code == underscore)
        .collect();
    if !private || dunder || dotted || class_points.is_empty() {
        return intern::intern(rt, text);
    }
    let mut mangled = Vec::with_capacity(1 + class_points.len() + n);
    mangled.push(underscore);
    mangled.extend_from_slice(&class_points);
    mangled.extend_from_slice(&points);
    let value = string::from_code_points(rt, &mangled)?;
    intern::intern(rt, Gc::<Str>::downcast(value).expect("a str"))
}

/// CPython's `type_new_set_module`: a namespace without `__module__` gets the calling
/// code's `__name__` (none when there are no calling globals or they lack `__name__`).
fn set_default_module(rt: &mut Rt, ns: Gc<Dict>) -> PyResult<()> {
    let key = rt.name(Name::Module);
    if dict::lookup(rt, ns, key)?.is_some() {
        return Ok(());
    }
    let Some(globals) = rt.caller_globals() else {
        return Ok(());
    };
    let name_key = rt.name(Name::DunderName);
    if let Some(module) = dict::lookup(rt, globals, name_key)? {
        dict::setitem(rt, ns, key, module)?;
    }
    Ok(())
}

/// `ns[key] = value` unless `key` is already there (`PyDict_SetDefault`).
fn set_default(rt: &mut Rt, ns: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if dict::lookup(rt, ns, key)?.is_none() {
        dict::setitem(rt, ns, key, value)?;
    }
    Ok(())
}

/// Wraps a plain Python function stored under `name` in `wrapper` (`staticmethod` or
/// `classmethod`).
fn wrap_function(rt: &mut Rt, ns: Gc<Dict>, name: Name, wrapper: BuiltinType) -> PyResult<()> {
    let key = rt.name(name);
    let Some(function) = dict::lookup(rt, ns, key)? else {
        return Ok(());
    };
    if !function.is_func() {
        return Ok(());
    }
    let class = rt.ty(wrapper);
    let wrapped = call_type(rt, class, &[function], Value::NONE)?;
    dict::setitem(rt, ns, key, wrapped)
}

/// Stores `ty` (or its namespace) in the cell the compiler left under `name` and removes the
/// entry (`__classcell__`, `__classdictcell__`).
fn fill_cell(rt: &mut Rt, ns: Gc<Dict>, name: Name, contents: Value) -> PyResult<()> {
    let key = rt.name(name);
    let Some(cell) = dict::lookup(rt, ns, key)? else {
        return Ok(());
    };
    if !rt.is_exact(cell, BuiltinType::Cell) {
        let cell_type = rt.type_of(cell).value(rt);
        let shown = repr_text(rt, cell_type)?;
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{} must be a nonlocal cell, not {shown}", name.as_str()),
        ));
    }
    let attribute_name = intern::intern_static(rt, "cell_contents")?;
    attribute::setattr(rt, cell, attribute_name, contents)?;
    dict::delitem(rt, ns, key)
}

/// CPython's `type_new_set_attrs`: name checks, `__qualname__`, the implicit wrappers, the
/// member and `__dict__`/`__weakref__` descriptors, the class cells and `__doc__`.
fn set_attributes(
    rt: &mut Rt,
    ty: Gc<Type>,
    name: Gc<Str>,
    plan: &SlotPlan,
    first_member: usize,
) -> PyResult<()> {
    check_type_name(rt, name)?;
    let ns = namespace(ty);
    let qualname_key = rt.name(Name::QualName);
    if let Some(qualname) = dict::lookup(rt, ns, qualname_key)? {
        if Gc::<Str>::downcast(qualname).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "type __qualname__ must be a str, not {}",
                    rt.type_name(qualname)
                ),
            ));
        }
        ty.qualname.set(rt, ty, qualname);
        dict::delitem(rt, ns, qualname_key)?;
    }
    wrap_function(rt, ns, Name::New, BuiltinType::StaticMethod)?;
    wrap_function(rt, ns, Name::InitSubclass, BuiltinType::ClassMethod)?;
    wrap_function(rt, ns, Name::ClassGetItem, BuiltinType::ClassMethod)?;
    if let Some(members) = plan.members {
        for index in 0..list::len(members) {
            let member = list::getitem(rt, members, slots::index_value(index))?;
            let field = u16::try_from(first_member + index).expect("field count checked");
            let descriptor = descr::new_member(rt, ty, member, field)?;
            set_default(rt, ns, member, descriptor)?;
        }
    }
    if plan.add_dict {
        // CPython 3.15: one generic descriptor whose `__objclass__` is `object`.
        let object = rt.ty(BuiltinType::Object);
        let descriptor = descr::from_method_def(rt, object, &SUBTYPE_DICT)?;
        let key = rt.name(Name::Dict);
        set_default(rt, ns, key, descriptor)?;
    }
    if plan.add_weak {
        let object = rt.ty(BuiltinType::Object);
        let descriptor = descr::from_method_def(rt, object, &SUBTYPE_WEAKREF)?;
        let key = rt.name(Name::Weakref);
        set_default(rt, ns, key, descriptor)?;
    }
    let class = ty.value(rt);
    fill_cell(rt, ns, Name::ClassCell, class)?;
    let ns_value = ns.value(rt);
    fill_cell(rt, ns, Name::ClassDictCell, ns_value)?;
    let doc_key = rt.name(Name::Doc);
    set_default(rt, ns, doc_key, Value::NONE)
}

/// Calls `__set_name__(ty, name)` on every attribute of the new class that defines it, over
/// a snapshot of the namespace (CPython's `type_new_set_names`). A failure gets the note
/// `Error calling __set_name__ on 'T' instance 'name' in 'Class'`.
fn set_names(rt: &mut Rt, ty: Gc<Type>) -> PyResult<()> {
    let namespace = namespace(ty);
    if dict::has_only_exact_str_keys(&namespace) {
        let mut cursor = 0;
        // Looking for an unbound hook cannot run Python. Copy the namespace only if a
        // hook exists, but before binding it: even its __get__ could edit the class.
        if !core::iter::from_fn(|| dict::next_item(namespace, &mut cursor))
            .any(|(_, value)| mro::lookup_name(rt, rt.type_of(value), Name::SetName).is_some())
        {
            return Ok(());
        }
        let snapshot = copy_dict(rt, namespace)?;
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(snapshot, &mut cursor) {
            set_name(rt, ty, key, value)?;
        }
    } else {
        let snapshot = copy_dict(rt, namespace)?;
        let iterator = dict::iter(rt, snapshot)?;
        while let Some(key) = container::next(rt, iterator)? {
            if let Some(value) = dict::lookup(rt, snapshot, key)? {
                set_name(rt, ty, key, value)?;
            }
        }
    }
    Ok(())
}

fn set_name(rt: &mut Rt, ty: Gc<Type>, key: Value, value: Value) -> PyResult<()> {
    let Some(set_name) = slots::lookup_special(rt, value, Name::SetName)? else {
        return Ok(());
    };
    let class = ty.value(rt);
    call(rt, set_name, &[class, key], Value::NONE)
        .map(drop)
        .map_err(|_| {
            add_note(rt, |rt| {
                let shown = repr_text(rt, key)?;
                Ok(format!(
                    "Error calling __set_name__ on '{}' instance {shown} in '{}'",
                    rt.type_name(value),
                    ty.display_name()
                ))
            })
        })
}

/// `super(ty, ty).__init_subclass__(**kwargs)` (CPython's `type_new_init_subclass`).
fn init_subclass(rt: &mut Rt, ty: Gc<Type>, kwargs: &[Value], kwnames: Value) -> PyResult<()> {
    let Some(key) = Gc::<Str>::downcast(rt.name(Name::InitSubclass)) else {
        return Ok(());
    };
    let Some(found) = mro::mro_types(ty)
        .skip(1)
        .find_map(|class| mro::own_attribute(class, key))
    else {
        return Ok(());
    };
    let class = ty.value(rt);
    let method = if slots::is_descriptor(rt, found) {
        slots::descr_get(rt, found, None, class)?
    } else {
        found
    };
    call(rt, method, kwargs, kwnames).map(drop)
}

/// Most inline attribute slots a class gets (CPython's shared-keys limit).
const MAX_INLINE_VALUES: usize = 30;
/// A JS class with no statically named fields reserves room for computed keys.
const JS_DYNAMIC_INLINE_VALUES: usize = 16;
/// Each possible inline pair position has one bit in `Type::shared_symbol_slots`.
const MAX_JS_INLINE_VALUES: usize = u128::BITS as usize;
/// Inline slots of a class whose `__static_attributes__` and dataclass fields name nothing.
const DEFAULT_INLINE_VALUES: usize = 4;

/// Whether instances of the new class `ty` keep their attributes as inline values
/// (objects-api §15.1): an `Instance`-family class with a `__dict__` whose nearest static base
/// is `object`.
fn has_inline_values(rt: &Rt, ty: Gc<Type>) -> bool {
    let layout = ty.layout();
    let static_base = mro::base_chain(ty).find(|class| !class.has_flags(TypeFlags::HEAP_TYPE));
    layout.kind == Some(ObjKind::Instance)
        && layout.has_dict()
        && static_base == Some(rt.ty(BuiltinType::Object))
}

/// Appends `count` hidden trailing fields to the instance layout of the JS class `ty`, one per
/// instance private name, and returns the index of the first. Runs right after the class is
/// created, before any instance or subclass exists: an instance allocated earlier would
/// lack the fields. `None` (nothing changed) when instances are not plain `Instance`s, when
/// an allocation already decided the inline capacity, or when the class already has some.
///
/// The fields follow the inherited ones, so a subclass keeps them at the same indices. A
/// class that would inherit an inline `__dict__` switches back to a trailing one after the
/// new fields, as a `__slots__` subclass does: a class with `INLINE_DICT_FIELD` keeps zero
/// physical trailing fields.
pub fn reserve_private_fields(ty: Gc<Type>, count: u16) -> Option<u32> {
    let mut layout = ty.layout();
    if count == 0
        || !ty.has_flags(TypeFlags::HEAP_TYPE)
        || layout.kind != Some(ObjKind::Instance)
        || ty.inline_capacity.get() != UNDECIDED_CAPACITY
        || ty.js_private_fields.get() != 0
    {
        return None;
    }
    let physical = crate::instance::trailing_fields(layout) as u16;
    let first = if crate::instance::has_inline_dict(layout) && physical == 0 {
        layout.fields = count.checked_add(1)?;
        layout.dict_field = count;
        0
    } else {
        layout.fields = layout.fields.checked_add(count)?;
        physical
    };
    ty.layout.set(layout);
    ty.js_private_fields.set(count);
    Some(u32::from(first))
}

/// Decides and fixes the inline attribute capacity of class `ty`, whose instances keep their
/// attributes inline (objects-api §15.1): the number of distinct names in the
/// `__static_attributes__` and the `__dataclass_fields__` keys of `ty` and its heap bases (or
/// `DEFAULT_INLINE_VALUES` when there are none), at most `MAX_INLINE_VALUES` for Python.
/// JS classes also reserve a key/value pair per declared computed field (including
/// inherited fields), up to `MAX_JS_INLINE_VALUES`. Unknown dynamic writes can still
/// materialise the instance.
///
/// Runs at the class's first allocation, not at its creation, so it sees what class
/// decorators added: `@dataclass` generates the `__init__` that stores the fields, which no
/// class body holds. `ClassVar` and `InitVar` pseudo-fields are counted too (an unused slot
/// each). Runs no Python code and never allocates.
#[cold]
pub fn decide_inline_capacity(rt: &Rt, ty: Gc<Type>) -> u16 {
    let [statics_key, fields_key] = [Name::StaticAttributes, Name::DataclassFields]
        .map(|key| Gc::<Str>::downcast(rt.name(key)).expect("interned name"));
    // The names are held by the classes' tuples and dicts, and nothing below allocates (G1).
    let mut names: Vec<Gc<Str>> = Vec::new();
    let mut add = |name: Value| {
        if let Some(name) = Gc::<Str>::downcast(name)
            && !names.iter().any(|&seen| string::eq(seen, name))
        {
            names.push(name);
        }
    };
    let mut computed = 0;
    for class in mro::mro_types(ty).filter(|class| class.has_flags(TypeFlags::HEAP_TYPE)) {
        computed += usize::from(class.js_computed_fields.get());
        if let Some(attributes) =
            mro::own_attribute(class, statics_key).and_then(Gc::<Tuple>::downcast)
        {
            for index in 0..tuple::len(attributes) {
                add(tuple::item(attributes, index));
            }
        }
        if let Some(fields) = mro::own_attribute(class, fields_key).and_then(Gc::<Dict>::downcast) {
            let mut cursor = 0;
            while let Some((name, _)) = dict::next_item(fields, &mut cursor) {
                add(name);
            }
        }
    }
    let count = if names.is_empty() {
        DEFAULT_INLINE_VALUES
    } else {
        names.len()
    };
    let capacity = if ty.js_prototype.get().is_unbound() {
        count.min(MAX_INLINE_VALUES)
    } else if names.is_empty() {
        (count + JS_DYNAMIC_INLINE_VALUES).max(2 * computed).min(MAX_JS_INLINE_VALUES)
    } else {
        (count + 2 * computed).min(MAX_JS_INLINE_VALUES)
    } as u16;
    let mut layout = ty.layout();
    if !ty.js_prototype.get().is_unbound()
        && layout.kind == Some(ObjKind::Instance)
        && layout.fields == 1
        && layout.dict_field == 0
        && capacity >= 1
    {
        layout.dict_field = crate::instance::INLINE_DICT_FIELD;
        ty.layout.set(layout);
    }
    ty.inline_capacity.set(capacity);
    capacity
}
