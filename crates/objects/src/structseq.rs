//! Immutable named tuple subclasses with CPython struct-sequence construction semantics.
use abi::{ObjKind, Value};

use crate::container;
use crate::descr;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::int;
use crate::layout::Gc;
use crate::list::{self, List};
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::slots::{self, Change};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type, TypeFlags};
use crate::typeops::{self, StaticTypeSpec};

/// One struct-sequence field, including optional unnamed visible positions.
#[derive(Clone, Copy, Debug)]
pub struct StructSeqField<'a> {
    /// Attribute name, or None for an unnamed visible sequence position.
    pub name: Option<&'a str>,
    /// The member descriptor's documentation.
    pub doc: Option<&'a str>,
    /// Copy this earlier field whenever this field would be None, as stat timestamps do.
    pub default_from: Option<usize>,
}

impl<'a> StructSeqField<'a> {
    /// Describes a named field with optional documentation.
    pub const fn named(name: &'a str, doc: Option<&'a str>) -> Self {
        Self {
            name: Some(name),
            doc,
            default_from: None,
        }
    }

    /// Describes a sequence position with no attribute or pattern-matching name.
    pub const fn unnamed() -> Self {
        Self {
            name: None,
            doc: None,
            default_from: None,
        }
    }

    /// Uses an earlier field's value whenever this field is None.
    pub const fn with_default_from(self, index: usize) -> Self {
        Self {
            default_from: Some(index),
            ..self
        }
    }
}

/// Definition of a non-subclassable immutable struct-sequence type.
#[derive(Clone, Copy, Debug)]
pub struct StructSeqSpec<'a> {
    /// Bare Python type name, for example `struct_time`.
    pub name: &'a str,
    /// Defining module, for example time.
    pub module: &'a str,
    /// Type documentation.
    pub doc: Option<&'a str>,
    /// All fields, including unnamed visible positions and named hidden positions.
    pub fields: &'a [StructSeqField<'a>],
    /// The prefix participating in tuple indexing, iteration, equality and hashing.
    pub n_in_sequence: usize,
    /// Whether Python may call this type; false for sys.flags and `sys.version_info`.
    /// False sets `DISALLOW_INSTANTIATION`, which survives inherited-slot recomputation.
    pub constructible: bool,
}

const FIELD_NAMES: usize = 1;
const DEFAULTS: usize = 2;
const VISIBLE: usize = 3;
const METADATA_LEN: usize = 4;

/// Creates a ready immutable tuple subtype and all of its read-only field descriptors.
pub fn new_type(rt: &mut Rt, spec: &StructSeqSpec<'_>) -> PyResult<Gc<Type>> {
    validate_spec(rt, spec)?;
    let hidden = u16::try_from(spec.fields.len() - spec.n_in_sequence)
        .map_err(|_| rt.raise(Exc::OverflowError, "too many struct sequence fields"))?;
    let base = rt.ty(BuiltinType::Tuple);
    let ty = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: spec.name,
            module: spec.module,
            doc: spec.doc,
            layout: InstanceLayout {
                fields: hidden,
                ..InstanceLayout::family(ObjKind::Tuple)
            },
            flags: if spec.constructible {
                TypeFlags::SEQUENCE
            } else {
                TypeFlags::SEQUENCE.union(TypeFlags::DISALLOW_INSTANTIATION)
            },
            methods: if spec.constructible {
                METHODS
            } else {
                &METHODS[1..]
            },
        },
        &[base],
    )?;
    let names = list::empty(rt)?;
    let defaults = list::empty(rt)?;
    let matches = list::empty(rt)?;
    let mut unnamed = 0;
    for (index, field) in spec.fields.iter().enumerate() {
        let name = if let Some(name) = field.name {
            string::from_str(rt, name)?
        } else {
            unnamed += 1;
            Value::NONE
        };
        list::append(rt, names, name)?;
        let default = match field.default_from {
            Some(index) => int::from_i64(rt, index as i64)?,
            None => Value::NONE,
        };
        list::append(rt, defaults, default)?;
        if field.name.is_some() {
            if index < spec.n_in_sequence {
                list::append(rt, matches, name)?;
            }
            let doc = match field.doc {
                Some(doc) => string::from_str(rt, doc)?,
                None => Value::NONE,
            };
            let descriptor = descr::new_tuple_member(rt, ty, name, index, spec.n_in_sequence, doc)?;
            dict::setitem(rt, namespace(ty), name, descriptor)?;
        }
    }
    let names = tuple_from_list(rt, names)?;
    let defaults = tuple_from_list(rt, defaults)?;
    let visible = int::from_i64(rt, spec.n_in_sequence as i64)?;
    let class = ty.value(rt);
    let metadata = tuple::from_slice(rt, &[class, names, defaults, visible])?;
    ty.native_data.set(rt, ty, metadata);
    for (name, count) in [
        ("n_fields", spec.fields.len()),
        ("n_sequence_fields", spec.n_in_sequence),
        ("n_unnamed_fields", unnamed),
    ] {
        let name = string::from_str(rt, name)?;
        let value = int::from_i64(rt, count as i64)?;
        dict::setitem(rt, namespace(ty), name, value)?;
    }
    let matches = tuple_from_list(rt, matches)?;
    let key = rt.name(Name::MatchArgs);
    dict::setitem(rt, namespace(ty), key, matches)?;
    slots::type_modified(rt, ty, Change::Attribute)?;
    Ok(ty)
}

fn validate_spec(rt: &mut Rt, spec: &StructSeqSpec<'_>) -> PyResult<()> {
    if spec.n_in_sequence > spec.fields.len() {
        return Err(rt.raise(
            Exc::ValueError,
            "struct sequence visible field count exceeds total field count",
        ));
    }
    for (index, field) in spec.fields.iter().enumerate() {
        if index >= spec.n_in_sequence && field.name.is_none() {
            return Err(rt.raise(
                Exc::ValueError,
                "unnamed struct sequence fields must be visible",
            ));
        }
        if field.default_from.is_some_and(|source| source >= index) {
            return Err(rt.raise(
                Exc::ValueError,
                "struct sequence defaults must refer to earlier fields",
            ));
        }
        if let Some(name) = field.name
            && spec.fields[..index]
                .iter()
                .any(|earlier| earlier.name == Some(name))
        {
            return Err(rt.raise(
                Exc::ValueError,
                format!("duplicate struct sequence field name: {name}"),
            ));
        }
    }
    Ok(())
}

fn namespace(ty: Gc<Type>) -> Gc<Dict> {
    Gc::<Dict>::downcast(ty.dict.get()).expect("a ready type has a namespace")
}

#[derive(Clone, Copy)]
struct Metadata {
    names: Gc<Tuple>,
    defaults: Gc<Tuple>,
    visible: usize,
}

impl Metadata {
    fn total(self) -> usize {
        tuple::len(self.names)
    }
    fn name(self, index: usize) -> Value {
        tuple::item(self.names, index)
    }
    fn unnamed(self) -> usize {
        (0..self.visible)
            .filter(|&index| self.name(index).is_none())
            .count()
    }
}

fn metadata(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Metadata> {
    metadata_of(ty).ok_or_else(|| rt.raise(Exc::TypeError, "expected a struct sequence type"))
}

/// The struct-sequence metadata `new_type` stored on `ty` itself; `None` for other types
/// (a subclass has its own type object and no metadata of its own).
fn metadata_of(ty: Gc<Type>) -> Option<Metadata> {
    let data = Gc::<Tuple>::downcast(ty.native_data.get())?;
    if tuple::len(data) != METADATA_LEN || Gc::<Type>::downcast(tuple::item(data, 0)) != Some(ty)
    {
        return None;
    }
    let names =
        Gc::<Tuple>::downcast(tuple::item(data, FIELD_NAMES)).expect("structseq field names");
    let defaults = Gc::<Tuple>::downcast(tuple::item(data, DEFAULTS)).expect("structseq defaults");
    let visible =
        int::to_i64(tuple::item(data, VISIBLE)).expect("structseq visible count") as usize;
    Some(Metadata {
        names,
        defaults,
        visible,
    })
}

/// `(n_in_sequence, n_fields)` of a struct-sequence type; `None` for other types.
pub fn shape(ty: Gc<Type>) -> Option<(usize, usize)> {
    metadata_of(ty).map(|info| (info.visible, info.total()))
}

/// Field `index` of a struct-sequence instance, visible or hidden; `None` out of range or
/// for anything else.
pub fn get_item(value: Value, index: usize) -> Option<Value> {
    let tuple = Gc::<Tuple>::downcast(value)?;
    let info = metadata_of(tuple.ty())?;
    (index < info.total()).then(|| value_at(tuple, info, index))
}

/// Stores field `index` of a struct-sequence instance under construction: a visible field
/// in the tuple items, a hidden one in the trailing fields.
///
/// # Safety
/// `value` is a construction-private instance of a struct-sequence type (no borrowed
/// element storage, not yet published) and `index` is below its `n_fields`.
pub unsafe fn set_item(rt: &Rt, value: Value, index: usize, item: Value) {
    let tuple = Gc::<Tuple>::downcast(value).expect("a struct sequence instance");
    let info = metadata_of(tuple.ty()).expect("a struct sequence type");
    debug_assert!(index < info.total(), "struct sequence field out of range");
    store(rt, tuple, info, index, item);
}

fn tuple_from_list(rt: &mut Rt, list: Gc<List>) -> PyResult<Value> {
    let tuple = tuple::new_uninitialized(rt, list::len(list))?;
    for index in 0..list::len(list) {
        let value = list::item_at(list, index).expect("private list index");
        // SAFETY: this tuple is construction-private and has no borrowed element storage.
        unsafe { tuple::set_initial_item(rt, tuple, index, value) };
    }
    Ok(tuple.value(rt))
}

fn value_at(tuple: Gc<Tuple>, info: Metadata, index: usize) -> Value {
    if index < info.visible {
        tuple::item(tuple, index)
    } else {
        tuple.fields().get(index - info.visible)
    }
}

fn store(rt: &Rt, tuple: Gc<Tuple>, info: Metadata, index: usize, value: Value) {
    if index < info.visible {
        // SAFETY: callers hold a construction-private structseq with no element borrows.
        unsafe { tuple::set_initial_item(rt, tuple, index, value) };
    } else {
        tuple.fields().set(rt, index - info.visible, value);
    }
}

fn check_length(rt: &mut Rt, ty: Gc<Type>, info: Metadata, count: usize) -> PyResult<()> {
    let total = info.total();
    let visible = info.visible;
    if total == visible && count != visible {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}() takes a {visible}-sequence ({count}-sequence given)",
                ty.display_name()
            ),
        ));
    }
    if count < visible {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}() takes an at least {visible}-sequence ({count}-sequence given)",
                ty.display_name()
            ),
        ));
    }
    if count > total {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}() takes an at most {total}-sequence ({count}-sequence given)",
                ty.display_name()
            ),
        ));
    }
    Ok(())
}

fn apply_defaults(rt: &Rt, tuple: Gc<Tuple>, info: Metadata) {
    for index in 0..info.total() {
        let default = tuple::item(info.defaults, index);
        if !default.is_none() && value_at(tuple, info, index).is_none() {
            let source = int::to_i64(default).expect("default field index") as usize;
            store(rt, tuple, info, index, value_at(tuple, info, source));
        }
    }
}

/// Creates a struct-sequence from its visible prefix and optional trailing field values.
///
/// Accepts `n_in_sequence` through `n_fields` already-rooted values. Missing fields become
/// None, then configured None-valued default aliases are resolved. This native factory
/// remains available even when the type's Python constructor is disabled.
pub fn new(rt: &mut Rt, ty: Gc<Type>, values: &[Value]) -> PyResult<Value> {
    let info = metadata(rt, ty)?;
    check_length(rt, ty, info, values.len())?;
    let tuple = tuple::new_with_type(rt, ty, info.visible)?;
    for index in 0..info.total() {
        store(
            rt,
            tuple,
            info,
            index,
            values.get(index).copied().unwrap_or(Value::NONE),
        );
    }
    apply_defaults(rt, tuple, info);
    Ok(tuple.value(rt))
}

fn collect_sequence(rt: &mut Rt, iterable: Value) -> PyResult<Gc<List>> {
    let values = list::empty(rt)?;
    if iterable.is_list() || iterable.is_tuple() {
        list::extend(rt, values, iterable)?;
    } else {
        let iterator = match container::iter(rt, iterable) {
            Ok(iterator) => iterator,
            Err(_) if rt.catch(Exc::TypeError) => {
                return Err(rt.raise(Exc::TypeError, "constructor requires a sequence"));
            }
            Err(raised) => return Err(raised),
        };
        list::extend_iterator(rt, values, iterable, iterator)?;
    }
    Ok(values)
}

fn bind_constructor(
    rt: &mut Rt,
    args: &[Value],
    kwnames: Value,
) -> PyResult<(Value, Option<Value>)> {
    let names = Gc::<Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > 2 {
        let kind = if positional == 0 {
            "keyword arguments"
        } else {
            "arguments"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("structseq() takes at most 2 {kind} ({} given)", args.len()),
        ));
    }
    let mut bound = [None; 2];
    let mut unexpected = None;
    for (index, &value) in args[..positional].iter().enumerate() {
        bound[index] = Some(value);
    }
    for (index, &argument) in args[positional..].iter().enumerate().take(keywords) {
        let name = tuple::item(names.expect("keyword names"), index);
        let text = Gc::<Str>::downcast(name).expect("keyword name string");
        let text = text.to_string();
        let target = match text.as_str() {
            "sequence" => 0,
            "dict" => 1,
            _ => {
                unexpected.get_or_insert(text);
                continue;
            }
        };
        if bound[target].is_some() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for structseq() given by name ('{text}') and position ({})",
                    target + 1
                ),
            ));
        }
        bound[target] = Some(argument);
    }
    let Some(sequence) = bound[0] else {
        return Err(rt.raise(
            Exc::TypeError,
            "structseq() missing required argument 'sequence' (pos 1)",
        ));
    };
    if let Some(name) = unexpected {
        return Err(rt.raise(
            Exc::TypeError,
            format!("structseq() got an unexpected keyword argument '{name}'"),
        ));
    }
    Ok((sequence, bound[1]))
}

fn new_method(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("structseq constructor class");
    let info = metadata(rt, ty)?;
    if typeops::instantiation_disallowed(rt, ty) {
        return Err(typeops::cannot_create(rt, ty));
    }
    let (sequence, extras) = bind_constructor(rt, args, kwnames)?;
    let values = collect_sequence(rt, sequence)?;
    let extras = match extras {
        Some(value) => match Gc::<Dict>::downcast(value) {
            Some(dict) => Some(dict),
            None => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{}() takes a dict as second arg, if any", ty.display_name()),
                ));
            }
        },
        None => None,
    };
    let count = list::len(values);
    check_length(rt, ty, info, count)?;
    let tuple = tuple::new_with_type(rt, ty, info.visible)?;
    for index in 0..count {
        store(
            rt,
            tuple,
            info,
            index,
            list::item_at(values, index).expect("collected item"),
        );
    }
    let mut found = 0;
    for index in count..info.total() {
        let value = match extras {
            Some(extras) => match dict::lookup(rt, extras, info.name(index))? {
                Some(value) => {
                    found += 1;
                    value
                }
                None => Value::NONE,
            },
            None => Value::NONE,
        };
        store(rt, tuple, info, index, value);
    }
    if extras.is_some_and(|extras| dict::len(extras) > found) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}() got duplicate or unexpected field name(s)",
                ty.display_name()
            ),
        ));
    }
    apply_defaults(rt, tuple, info);
    Ok(tuple.value(rt))
}

fn receiver(this: Value) -> Gc<Tuple> {
    Gc::<Tuple>::downcast(this).expect("structseq descriptor receiver")
}

fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tuple = receiver(this);
    let ty = tuple.ty();
    let info = metadata(rt, ty)?;
    let mut points: Vec<u32> = ty
        .display_name()
        .to_string()
        .chars()
        .map(u32::from)
        .collect();
    points.push(u32::from(b'('));
    let mut field = 0;
    for index in 0..info.visible {
        while field < info.total() && info.name(field).is_none() {
            field += 1;
        }
        if field == info.total() {
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "In structseq_repr(), member {index} name is NULL for type {}",
                    ty.display_name()
                ),
            ));
        }
        if index != 0 {
            points.extend([u32::from(b','), u32::from(b' ')]);
        }
        let name = Gc::<Str>::downcast(info.name(field)).expect("named field");
        points.extend(string::code_points(name));
        points.push(u32::from(b'='));
        let text = repr::repr(rt, tuple::item(tuple, index))?;
        points.extend(string::code_points(
            Gc::<Str>::downcast(text).expect("repr string"),
        ));
        field += 1;
    }
    points.push(u32::from(b')'));
    string::from_code_points(rt, &points)
}

fn reduce_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tuple = receiver(this);
    let ty = tuple.ty();
    let info = metadata(rt, ty)?;
    let visible = tuple::from_slice(rt, tuple::as_slice(&tuple))?;
    let extras = dict::new(rt)?;
    let dict = Gc::<Dict>::downcast(extras).expect("new dict");
    for index in info.visible..info.total() {
        dict::setitem(rt, dict, info.name(index), value_at(tuple, info, index))?;
    }
    let arguments = tuple::from_slice(rt, &[visible, extras])?;
    let class = ty.value(rt);
    tuple::from_slice(rt, &[class, arguments])
}

fn field_named(info: Metadata, name: Value) -> Option<usize> {
    let name = Gc::<Str>::downcast(name)?;
    (0..info.total()).find(|&index| {
        Gc::<Str>::downcast(info.name(index)).is_some_and(|field| string::eq(name, field))
    })
}

fn replace_method(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let names = Gc::<Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    if args.len() != keywords {
        return Err(rt.raise(
            Exc::TypeError,
            "__replace__() takes no positional arguments",
        ));
    }
    let tuple = receiver(this);
    let ty = tuple.ty();
    let info = metadata(rt, ty)?;
    if info.unnamed() != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__replace__() is not supported for {} because it has unnamed field(s)",
                ty.display_name()
            ),
        ));
    }
    let result = tuple::new_with_type(rt, ty, info.visible)?;
    for index in 0..info.total() {
        store(rt, result, info, index, value_at(tuple, info, index));
    }
    let unexpected = list::empty(rt)?;
    #[expect(
        clippy::needless_range_loop,
        reason = "only access the argument after its keyword matches a field"
    )]
    for index in 0..keywords {
        let name = tuple::item(names.expect("keyword names"), index);
        if let Some(field) = field_named(info, name) {
            store(rt, result, info, field, args[index]);
        } else {
            list::append(rt, unexpected, name)?;
        }
    }
    if list::len(unexpected) != 0 {
        let names = list::repr(rt, unexpected)?;
        let names = Gc::<Str>::downcast(names).expect("list repr string");
        return Err(rt.raise(
            Exc::TypeError,
            format!("Got unexpected field name(s): {}", *names),
        ));
    }
    Ok(result.value(rt))
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new_method)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce_method)),
    MethodDef::method("__replace__", NativeFn::Keywords(replace_method))
        .with_doc("Return a copy of the structure with new values for the specified fields."),
];
