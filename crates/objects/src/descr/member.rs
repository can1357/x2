//! `member_descriptor`: the descriptor of one `__slots__` member, reading and writing a
//! field of the instance through `crate::attrs`; of one read-only field of a struct
//! sequence (`time.struct_time`, `os.stat_result`, …), reading a tuple item or a trailing
//! field; or of one field of a native type's instances (`functools.partial.func`), read as
//! `None` while unset and read-only or read-write.
//!
//! Fields of a member descriptor: the owner class, the member name, the index, the
//! `__doc__`, and, for a struct-sequence member, the number of items in the sequence part
//! (`UNBOUND` for a `__slots__` member), and the member kind.

use abi::Value;

use crate::attrs;
use crate::error::{Exc, PyResult, Raised};
use crate::int;
use crate::layout::Gc;
use crate::mro;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, MethodKind, NativeFn, Type, TypeFlags};
use crate::typeops::{self, Text};

use super::{get_arguments, instance_of};
use crate::instance::{self, Instance};

/// Number of fields of a member descriptor.
pub(super) const FIELDS: u16 = 6;
/// Field holding the owner class.
const OWNER: usize = 0;
/// Field holding the member name.
const NAME: usize = 1;
/// Field holding the index the member reads.
const INDEX: usize = 2;
/// Field holding `__doc__` (`UNBOUND` for none).
const DOC: usize = 3;
/// Field holding a struct-sequence member's `n_in_sequence`, or a native accessor member's
/// `getset_descriptor` ([`MODE_ACCESSOR`]); `UNBOUND` for slot members.
const SEQUENCE_LEN: usize = 4;
/// Field holding the member kind ([`Storage`]): `UNBOUND` for a `__slots__` member, else
/// [`MODE_SEQUENCE`], [`MODE_NATIVE_READ_ONLY`] or [`MODE_NATIVE_READ_WRITE`].
const MODE: usize = 5;
/// [`MODE`] of a struct-sequence member.
const MODE_SEQUENCE: i64 = 0;
/// [`MODE`] of a read-only native member.
const MODE_NATIVE_READ_ONLY: i64 = 1;
/// [`MODE`] of a read-write native member.
const MODE_NATIVE_READ_WRITE: i64 = 2;
/// [`MODE`] of a member read and written by a native getter and optional setter (the
/// `getset_descriptor` in [`SEQUENCE_LEN`]).
const MODE_ACCESSOR: i64 = 3;

/// The namespace of `member_descriptor`.
pub(super) static MEMBER_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: member_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method(
        "__set__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: member_set,
        },
    )
    .with_doc("Set an attribute of instance to value."),
    MethodDef::method("__delete__", NativeFn::OneArg(member_delete))
        .with_doc("Delete an attribute of instance."),
    MethodDef::method("__repr__", NativeFn::NoArgs(member_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__name__", member_name).as_member(),
    MethodDef::getter("__qualname__", member_qualname),
    MethodDef::getter("__objclass__", member_objclass).as_member(),
    MethodDef::getter("__doc__", member_doc),
    MethodDef::method("__reduce__", NativeFn::NoArgs(member_reduce)).with_doc("Helper for pickle."),
];

/// Whether a native member can be assigned and deleted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemberAccess {
    /// Setting or deleting raises `AttributeError: readonly attribute` (`Py_READONLY`).
    ReadOnly,
    /// Assignable; deleting clears the field (CPython's `Py_T_OBJECT`).
    ReadWrite,
}

/// Allocates a member descriptor with its six fields.
fn alloc_member(
    rt: &mut Rt,
    owner: Gc<Type>,
    name: Value,
    index: usize,
    doc: Value,
    (mode, sequence_len): (Value, Value),
) -> PyResult<Value> {
    let Some(index) = i64::try_from(index).ok().and_then(Value::int) else {
        return Err(rt.raise(Exc::OverflowError, "member index too large"));
    };
    let class = rt.ty(BuiltinType::MemberDescriptor);
    let member = instance::new(rt, class)?;
    let fields = instance_of(member).fields();
    fields.set(rt, OWNER, owner.value(rt));
    fields.set(rt, NAME, name);
    fields.set(rt, INDEX, index);
    fields.set(rt, DOC, doc);
    fields.set(rt, SEQUENCE_LEN, sequence_len);
    fields.set(rt, MODE, mode);
    Ok(member)
}

/// A `member_descriptor` for the `__slots__` member `name` of `owner`, stored in field
/// `index` of its instances.
pub fn new_member(rt: &mut Rt, owner: Gc<Type>, name: Value, index: u16) -> PyResult<Value> {
    alloc_member(
        rt,
        owner,
        name,
        usize::from(index),
        Value::UNBOUND,
        (Value::UNBOUND, Value::UNBOUND),
    )
}

/// Creates a member descriptor.
///
/// A read-only `member_descriptor` for field `name` of the struct sequence `owner` (a
/// `tuple` subclass whose first `n_in_sequence` fields are its tuple items). It reads item
/// `index` when `index < n_in_sequence`, else trailing field `index - n_in_sequence` of the
/// instance (`None` while that is unset). `doc` is its `__doc__` (`Value::NONE` for none).
/// Setting or deleting raises `AttributeError: readonly attribute`.
pub fn new_tuple_member(
    rt: &mut Rt,
    owner: Gc<Type>,
    name: Value,
    index: usize,
    n_in_sequence: usize,
    doc: Value,
) -> PyResult<Value> {
    let Some(sequence_len) = i64::try_from(n_in_sequence).ok().and_then(Value::int) else {
        return Err(rt.raise(Exc::OverflowError, "struct sequence too long"));
    };
    let mode = Value::int(MODE_SEQUENCE).expect("small int");
    alloc_member(rt, owner, name, index, doc, (mode, sequence_len))
}

/// Creates a member descriptor.
///
/// A `member_descriptor` for trailing field `index` of the instances of the native type
/// `owner` (CPython's `PyMemberDef` with `Py_T_OBJECT`): reads the field, `None` while it is
/// unset; `access` decides whether it can be set and deleted (deleting clears it). `doc` is
/// its `__doc__` (`Value::NONE` for none).
pub fn new_native_member(
    rt: &mut Rt,
    owner: Gc<Type>,
    name: Value,
    index: u16,
    access: MemberAccess,
    doc: Value,
) -> PyResult<Value> {
    let mode = match access {
        MemberAccess::ReadOnly => MODE_NATIVE_READ_ONLY,
        MemberAccess::ReadWrite => MODE_NATIVE_READ_WRITE,
    };
    let mode = Value::int(mode).expect("small int");
    alloc_member(
        rt,
        owner,
        name,
        usize::from(index),
        doc,
        (mode, Value::UNBOUND),
    )
}

/// A `member_descriptor` whose value is read by the getter (and written by the setter, if
/// any) of the native `getset_descriptor` `accessor` (CPython's `PyMemberDef` members that
/// x2 stores natively: `slice.start`, `complex.real`, `property.fget`, exception members).
/// Without a setter, setting or deleting raises `AttributeError: readonly attribute`.
pub fn new_accessor_member(
    rt: &mut Rt,
    owner: Gc<Type>,
    name: Value,
    accessor: Value,
) -> PyResult<Value> {
    // member_doc reads this accessor's live native definition, including foreign docs
    // that can change. An eager copy would be allocated and retained but never returned.
    let mode = Value::int(MODE_ACCESSOR).expect("small int");
    alloc_member(rt, owner, name, 0, Value::UNBOUND, (mode, accessor))
}

/// The owner class and field index of a `__slots__` member descriptor; `None` for anything
/// else, struct-sequence members included.
pub fn member_field(value: Value) -> Option<(Gc<Type>, u16)> {
    let member = parts(value)?;
    match member.storage {
        Storage::Field => u16::try_from(member.index)
            .ok()
            .map(|index| (member.owner, index)),
        Storage::Sequence(_) | Storage::Native(_) | Storage::Accessor(_) => None,
    }
}

/// Where a member's value lives.
#[derive(Clone, Copy)]
enum Storage {
    /// A trailing field of the instance (`__slots__`), read-write.
    Field,
    /// A struct-sequence entry, read-only; the payload is `n_in_sequence`.
    Sequence(usize),
    /// A trailing field of a native type's instance, `None` while unset.
    Native(MemberAccess),
    /// Read and written through a native `getset_descriptor`.
    Accessor(Value),
}

/// Reads the fields of a member descriptor; `None` for anything else.
fn parts(value: Value) -> Option<Member> {
    let member = Gc::<Instance>::downcast(value)?;
    if member.ty().builtin.get() != Some(BuiltinType::MemberDescriptor) {
        return None;
    }
    let fields = member.fields();
    let owner = Gc::<Type>::downcast(fields.get(OWNER))?;
    let index = int::to_i64(fields.get(INDEX)).and_then(|index| usize::try_from(index).ok())?;
    let mode = fields.get(MODE);
    let storage = if mode.is_unbound() {
        Storage::Field
    } else {
        match int::to_i64(mode)? {
            MODE_SEQUENCE => {
                let sequence_len = fields.get(SEQUENCE_LEN);
                Storage::Sequence(
                    int::to_i64(sequence_len).and_then(|len| usize::try_from(len).ok())?,
                )
            }
            MODE_NATIVE_READ_ONLY => Storage::Native(MemberAccess::ReadOnly),
            MODE_NATIVE_READ_WRITE => Storage::Native(MemberAccess::ReadWrite),
            MODE_ACCESSOR => Storage::Accessor(fields.get(SEQUENCE_LEN)),
            _ => return None,
        }
    };
    Some(Member {
        owner,
        name: fields.get(NAME),
        index,
        storage,
    })
}

/// The parts of a member descriptor a method receives.
struct Member {
    owner: Gc<Type>,
    name: Value,
    index: usize,
    storage: Storage,
}

/// Reads the fields of the member descriptor a method receives.
fn member(this: Value) -> Member {
    parts(this).expect("the descriptor checked the receiver")
}

/// `AttributeError: readonly attribute`.
fn read_only(rt: &mut Rt) -> Raised {
    rt.raise(Exc::AttributeError, "readonly attribute")
}

/// The receiver check of member access.
fn check(rt: &mut Rt, member: &Member, instance: Value) -> PyResult<()> {
    if mro::is_subtype(rt.type_of(instance), member.owner) {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "descriptor '{}' for '{}' objects doesn't apply to a '{}' object",
            Text(member.name),
            member.owner.display_name(),
            rt.type_name(instance)
        ),
    ))
}

/// `member.__get__(instance, owner)`: the member's value; `AttributeError` while unset.
fn member_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    member_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`member_get`]: `instance` is absent for access on the class.
pub(super) fn member_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    _: Option<Value>,
) -> PyResult<Value> {
    let Some(instance) = instance else {
        return Ok(this);
    };
    let member = member(this);
    check(rt, &member, instance)?;
    match member.storage {
        Storage::Sequence(sequence_len) => {
            return Ok(sequence_value(rt, instance, member.index, sequence_len));
        }
        Storage::Native(_) => return Ok(sequence_value(rt, instance, member.index, 0)),
        Storage::Accessor(accessor) => return super::getset_get(rt, accessor, instance),
        Storage::Field => {}
    }
    if let Some(value) = attrs::member_value(rt, instance, member.index)? {
        Ok(value)
    } else {
        let message = format!(
            "'{}' object has no attribute '{}'",
            rt.type_name(instance),
            Text(member.name)
        );
        Err(attrs::attribute_error(rt, instance, member.name, message))
    }
}

/// Entry `index` of a struct sequence: a tuple item below `sequence_len`, else a trailing
/// field; `None` when missing or unset (CPython's `T_OBJECT` members read `NULL` as `None`).
fn sequence_value(rt: &Rt, instance: Value, index: usize, sequence_len: usize) -> Value {
    let value = if index < sequence_len {
        Gc::<Tuple>::downcast(instance)
            .filter(|items| index < tuple::len(*items))
            .map(|items| tuple::item(items, index))
    } else {
        rt.fields(instance)
            .filter(|fields| index - sequence_len < fields.len())
            .map(|fields| fields.get(index - sequence_len))
    };
    value
        .filter(|value| !value.is_unbound())
        .unwrap_or(Value::NONE)
}

/// `member.__set__(instance, value)`.
fn member_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let member = member(this);
    check(rt, &member, args[0])?;
    if let Storage::Sequence(_) | Storage::Native(MemberAccess::ReadOnly) = member.storage {
        return Err(read_only(rt));
    }
    if let Storage::Accessor(accessor) = member.storage {
        return accessor_set(rt, accessor, args[0], Some(args[1]));
    }
    attrs::set_member(rt, args[0], member.index, Some(args[1]))?;
    Ok(Value::NONE)
}

/// Writes (`Some`) or deletes (`None`) an accessor member through its setter; `readonly
/// attribute` when it has none.
fn accessor_set(
    rt: &mut Rt,
    accessor: Value,
    instance: Value,
    value: Option<Value>,
) -> PyResult<Value> {
    let Some(def) = super::native_def(accessor) else {
        return Err(read_only(rt));
    };
    match def.kind {
        MethodKind::GetSet(_, set) => set(rt, instance, value).map(|()| Value::NONE),
        MethodKind::ForeignGetSet(_, set) => set(rt, def, instance, value).map(|()| Value::NONE),
        _ => Err(read_only(rt)),
    }
}

/// `member.__delete__(instance)`: `AttributeError(name)` when it is unset.
fn member_delete(rt: &mut Rt, this: Value, instance: Value) -> PyResult<Value> {
    let member = member(this);
    check(rt, &member, instance)?;
    match member.storage {
        Storage::Sequence(_) | Storage::Native(MemberAccess::ReadOnly) => {
            return Err(read_only(rt));
        }
        Storage::Native(MemberAccess::ReadWrite) => {
            attrs::set_member(rt, instance, member.index, None)?;
            return Ok(Value::NONE);
        }
        Storage::Accessor(accessor) => return accessor_set(rt, accessor, instance, None),
        Storage::Field => {}
    }
    if attrs::member_value(rt, instance, member.index)?.is_none() {
        return Err(rt.raise(Exc::AttributeError, member.name));
    }
    attrs::set_member(rt, instance, member.index, None)?;
    Ok(Value::NONE)
}

/// `<member 'name' of 'Owner' objects>`.
fn member_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let member = member(this);
    let text = format!(
        "<member '{}' of '{}' objects>",
        Text(member.name),
        member.owner.display_name()
    );
    string::from_str(rt, &text)
}

/// `__name__`.
fn member_name(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(member(this).name)
}

/// `__qualname__`: `Owner.name`.
fn member_qualname(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let member = member(this);
    let text = format!(
        "{}.{}",
        Text(member.owner.qualname.get()),
        Text(member.name)
    );
    string::from_str(rt, &text)
}

/// `__objclass__`.
fn member_objclass(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(member(this).owner.value(rt))
}

/// `__doc__`: the docstring of a struct-sequence, native or accessor member; `None` for
/// slot members.
///
/// A member of a native core type has CPython's docstring from the generated table
/// ([`typeops::attribute_doc`]), whatever the definition passed at creation.
fn member_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let member = member(this);
    // An accessor member reads its definition's docstring at each access: a C extension
    // may rewrite it after the member exists (numpy's `add_docstring`).
    if let Storage::Accessor(accessor) = member.storage
        && let Some(def) = super::native_def(accessor)
    {
        return super::def_doc(rt, def, Some(member.owner), Value::NONE);
    }
    if !member.owner.has_flags(TypeFlags::HEAP_TYPE)
        && let Some(name) = Gc::<Str>::downcast(member.name)
        && let Some(doc) =
            typeops::attribute_doc(&member.owner.display_name().to_string(), &name.to_string())
    {
        return if doc.is_empty() {
            Ok(Value::NONE)
        } else {
            string::from_str(rt, doc)
        };
    }
    let doc = instance_of(this).fields().get(DOC);
    Ok(if doc.is_unbound() { Value::NONE } else { doc })
}

/// `member.__reduce__()`: `(getattr, (owner, name))`.
fn member_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let member = member(this);
    let owner = member.owner.value(rt);
    typeops::getattr_reduction(rt, owner, member.name)
}
