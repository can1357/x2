//! `ctypes.CField`: the descriptor of one structure or union member (`cfield.c`).

use core::cell::Cell;
use core::ptr::NonNull;

use abi::{GcHeader, Value};
use objects::layout::object_of;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, int, native, number, string,
};
use vm::VmThread;

use super::super::clinic::{self, Signature};
use super::fields::{self, Accessor};
use super::{ARRAY_TYPE, CFIELD, cdata, registered, stginfo};

/// A structure or union member.
pub struct CField {
    owner: Cell<Option<NonNull<GcHeader>>>,
    /// The member name (an exact `str`).
    pub name: Cell<Value>,
    /// The member's ctypes type.
    pub proto: Cell<Value>,
    /// Offset in bytes of the memory chunk holding the member.
    pub byte_offset: Cell<isize>,
    /// Size in bytes of that chunk (the type's size).
    pub byte_size: Cell<isize>,
    /// Index into the owner's keep-alive list.
    pub index: Cell<isize>,
    /// The string conversion of `c_char`/`c_wchar` array members.
    pub accessor: Cell<Option<Accessor>>,
    /// Set for members named in `_anonymous_`.
    pub anonymous: Cell<bool>,
    /// Bits of a bit field (0 for ordinary members).
    pub bitfield_size: Cell<u8>,
    /// Offset in bits of a bit field inside its chunk.
    pub bit_offset: Cell<u8>,
}

impl CField {
    fn store(&self, rt: &Rt, cell: &Cell<Value>, value: Value) {
        if let Some(owner) = self.owner.get() {
            rt.barrier_object(owner);
        }
        cell.set(value);
    }

    /// The legacy packed size the accessors take: bit-field size and offset, or bytes.
    const fn packed_size(&self) -> isize {
        let bits = self.bitfield_size.get();
        if bits != 0 {
            ((bits as isize) << 16) | self.bit_offset.get() as isize
        } else {
            self.byte_size.get()
        }
    }
}

// SAFETY: both Python references are in traced cells; destruction frees nothing.
unsafe impl native::NativeObject for CField {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.name.get());
        tracer.value(self.proto.get());
    }
}

/// The member behind `value`.
pub fn get(value: &Value) -> Option<&CField> {
    native::get::<CField>(value)
}

fn allocate(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    let field = CField {
        owner: Cell::new(None),
        name: Cell::new(Value::NONE),
        proto: Cell::new(Value::NONE),
        byte_offset: Cell::new(0),
        byte_size: Cell::new(0),
        index: Cell::new(0),
        accessor: Cell::new(None),
        anonymous: Cell::new(false),
        bitfield_size: Cell::new(0),
        bit_offset: Cell::new(0),
    };
    let object = native::alloc(rt, class, field)?;
    get(&object)
        .expect("fresh CField")
        .owner
        .set(object_of(object));
    Ok(object)
}

/// A copy of `source` moved by `index` fields and `offset` bytes (`MakeFields`).
pub fn copy_shifted(rt: &mut Rt, source: Value, index: isize, offset: isize) -> PyResult<Value> {
    let class = registered(rt, &CFIELD);
    let object = allocate(rt, class)?;
    let from = get(&source).expect("CField");
    let to = get(&object).expect("CField");
    to.store(rt, &to.name, from.name.get());
    to.store(rt, &to.proto, from.proto.get());
    to.byte_size.set(from.byte_size.get());
    to.byte_offset.set(from.byte_offset.get() + offset);
    to.bitfield_size.set(from.bitfield_size.get());
    to.bit_offset.set(from.bit_offset.get());
    to.index.set(from.index.get() + index);
    to.accessor.set(from.accessor.get());
    to.anonymous.set(from.anonymous.get());
    Ok(object)
}

static NEW_SIGNATURE: Signature = Signature {
    name: "CField",
    qualified: "CField",
    params: &[
        "name",
        "type",
        "byte_size",
        "byte_offset",
        "index",
        "_internal_use",
        "bit_size",
        "bit_offset",
    ],
    positional_only: 0,
    positional: 0,
    required: 0,
};

fn required(rt: &mut Rt, value: Value, name: &str, position: usize) -> PyResult<Value> {
    if value.is_missing() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("CField() missing required keyword-only argument '{name}' (pos {position})"),
        ));
    }
    Ok(value)
}

fn field_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [
        name,
        proto,
        byte_size,
        byte_offset,
        index,
        internal,
        bit_size,
        bit_offset,
    ] = clinic::bind(rt, &NEW_SIGNATURE, args, kwnames)?;
    let name = required(rt, name, "name", 1)?;
    if Gc::<string::Str>::downcast(name).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "CField() argument 'name' must be str, not {}",
                rt.arg_type_name(name)
            ),
        ));
    }
    let proto = required(rt, proto, "type", 2)?;
    let byte_size = required(rt, byte_size, "byte_size", 3)?;
    let byte_size = clinic::ssize(rt, byte_size, 0)?;
    let byte_offset = required(rt, byte_offset, "byte_offset", 4)?;
    let byte_offset = clinic::ssize(rt, byte_offset, 0)?;
    let index = required(rt, index, "index", 5)?;
    let index = clinic::ssize(rt, index, 0)?;
    let internal = required(rt, internal, "_internal_use", 6)?;
    let internal = clinic::flag(rt, internal, false)?;
    let bit_size = if bit_size.is_missing() {
        Value::NONE
    } else {
        bit_size
    };
    let bit_offset = if bit_offset.is_missing() {
        Value::NONE
    } else {
        bit_offset
    };
    let class_type = Gc::<Type>::downcast(class).expect("class");
    if !internal {
        return Err(rt.raise(
            Exc::TypeError,
            format!("cannot create {} object", class_type.display_name()),
        ));
    }
    let shown = super::repr_text(rt, name)?;
    if byte_size < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("byte size of field {shown} must not be negative, got {byte_size}"),
        ));
    }
    let Some(info) = stginfo::from_type(proto) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("type of field {shown} must be a C type"),
        ));
    };
    if byte_size != info.size.get() {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "byte size of field {shown} ({byte_size}) does not match type size ({})",
                info.size.get()
            ),
        ));
    }
    let mut bitfield_size = 0;
    let mut bit_offset_value = 0;
    if !bit_size.is_none() {
        let narrow_char = info
            .accessor
            .get()
            .is_some_and(|accessor| accessor.is_native("c") || accessor.is_native("u"));
        let allowed = match info.ffi_kind() {
            super::ffi::TYPE_UINT8
            | super::ffi::TYPE_UINT16
            | super::ffi::TYPE_UINT32
            | super::ffi::TYPE_SINT64
            | super::ffi::TYPE_UINT64 => true,
            super::ffi::TYPE_SINT8 | super::ffi::TYPE_SINT16 | super::ffi::TYPE_SINT32 => {
                !narrow_char
            }
            _ => false,
        };
        if !allowed {
            let type_name = Gc::<Type>::downcast(proto)
                .expect("type")
                .display_name()
                .to_string();
            return Err(rt.raise(
                Exc::TypeError,
                format!("bit fields not allowed for type {type_name}"),
            ));
        }
        if byte_size > 100 {
            return Err(rt.raise(
                Exc::ValueError,
                format!("bit field {shown} size too large, got {byte_size}"),
            ));
        }
        bitfield_size = number::index_isize(rt, bit_size, Some(Exc::OverflowError))?;
        if !(1..=255).contains(&bitfield_size) {
            return Err(rt.raise(
                Exc::ValueError,
                format!("bit size of field {shown} out of range, got {bitfield_size}"),
            ));
        }
        bit_offset_value = number::index_isize(rt, bit_offset, Some(Exc::OverflowError))?;
        if !(0..=255).contains(&bit_offset_value) {
            return Err(rt.raise(
                Exc::ValueError,
                format!("bit offset of field {shown} out of range, got {bit_offset_value}"),
            ));
        }
        if bitfield_size + bit_offset_value > byte_size * 8 {
            return Err(rt.raise(
                Exc::ValueError,
                format!(
                    "bit field {shown} overflows its type ({bit_offset_value} + {bitfield_size} > {})",
                    byte_size * 8
                ),
            ));
        }
    } else if !bit_offset.is_none() {
        return Err(rt.raise(
            Exc::ValueError,
            format!("field {shown}: bit_offset must be specified if bit_size is"),
        ));
    }
    let object = allocate(rt, class_type)?;
    let field = get(&object).expect("CField");
    let exact_name = string::from_str(rt, &super::text(name))?;
    field.store(rt, &field.name, exact_name);
    field.store(rt, &field.proto, proto);
    field.byte_size.set(byte_size);
    field.byte_offset.set(byte_offset);
    field.bitfield_size.set(bitfield_size as u8);
    field.bit_offset.set(bit_offset_value as u8);
    field.index.set(index);
    if super::type_instance_of(rt, proto, &ARRAY_TYPE)
        && let Some(item_info) = stginfo::from_type(info.proto.get())
    {
        let item = item_info.accessor.get();
        if item.is_some_and(|accessor| accessor.is_native("c")) {
            field
                .accessor
                .set(Some(Accessor::native(fields::known("s"))));
        } else if item.is_some_and(|accessor| accessor.is_native("u")) {
            field
                .accessor
                .set(Some(Accessor::native(fields::known("U"))));
        }
    }
    Ok(object)
}

fn not_instance(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::TypeError, "not a ctype instance")
}

fn field_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let instance = args[0];
    if instance.is_none() {
        return Ok(this);
    }
    let field = get(&this).expect("CField");
    let Some(data) = cdata::get(&instance) else {
        return Err(not_instance(rt));
    };
    let address = data.ptr.get().wrapping_offset(field.byte_offset.get());
    cdata::get_value(
        rt,
        field.proto.get(),
        field.accessor.get(),
        instance,
        field.index.get(),
        field.packed_size(),
        address,
    )
}

fn field_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, value) = (args[0], args[1]);
    let field = get(&this).expect("CField");
    let Some(data) = cdata::get(&instance) else {
        return Err(not_instance(rt));
    };
    let address = data.ptr.get().wrapping_offset(field.byte_offset.get());
    cdata::set_value(
        rt,
        instance,
        field.proto.get(),
        field.accessor.get(),
        value,
        field.index.get(),
        field.packed_size(),
        address,
    )?;
    Ok(Value::NONE)
}

fn field_delete(rt: &mut Rt, _: Value, instance: Value) -> PyResult<Value> {
    if cdata::get(&instance).is_none() {
        return Err(not_instance(rt));
    }
    Err(rt.raise(Exc::TypeError, "can't delete attribute"))
}

fn field_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let field = get(&this).expect("CField");
    let shown = super::repr_text(rt, field.name.get())?;
    let type_name = Gc::<Type>::downcast(field.proto.get())
        .map_or_else(String::new, |ty| ty.display_name().to_string());
    let class = rt.type_of(this).display_name().to_string();
    let text = if field.bitfield_size.get() != 0 {
        format!(
            "<{class} {shown} type={type_name}, ofs={}, bit_size={}, bit_offset={}>",
            field.byte_offset.get(),
            field.bitfield_size.get(),
            field.bit_offset.get()
        )
    } else {
        format!(
            "<{class} {shown} type={type_name}, ofs={}, size={}>",
            field.byte_offset.get(),
            field.byte_size.get()
        )
    };
    string::from_str(rt, &text)
}

fn small(rt: &mut Rt, value: isize) -> PyResult<Value> {
    int::from_i64(rt, value as i64)
}

fn size_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    small(rt, get(&this).expect("CField").packed_size())
}

fn bit_size_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let field = get(&this).expect("CField");
    if field.bitfield_size.get() != 0 {
        return small(rt, field.bitfield_size.get() as isize);
    }
    int::from_i128(rt, i128::from(field.byte_size.get() as i64) * 8)
}

fn is_bitfield_get(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        get(&this).expect("CField").bitfield_size.get() != 0,
    ))
}

fn is_anonymous_get(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        get(&this).expect("CField").anonymous.get(),
    ))
}

fn name_get(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(&this).expect("CField").name.get())
}

fn type_get(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(&this).expect("CField").proto.get())
}

fn offset_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    small(rt, get(&this).expect("CField").byte_offset.get())
}

fn byte_size_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    small(rt, get(&this).expect("CField").byte_size.get())
}

fn bit_offset_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    small(rt, get(&this).expect("CField").bit_offset.get() as isize)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(field_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__get__", NativeFn::Positional { min: 1, max: 2, f: field_get })
        .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__set__", NativeFn::Positional { min: 2, max: 2, f: field_set })
        .with_doc("Set an attribute of instance to value."),
    MethodDef::method("__delete__", NativeFn::OneArg(field_delete))
        .with_doc("Delete an attribute of instance."),
    MethodDef::method("__repr__", NativeFn::NoArgs(field_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("size", size_get).with_doc(
        "size in bytes of this field. For bitfields, this is a legacy packed value; use byte_size instead",
    ),
    MethodDef::getter("bit_size", bit_size_get).with_doc("size of this field in bits"),
    MethodDef::getter("is_bitfield", is_bitfield_get).with_doc("true if this is a bitfield"),
    MethodDef::getter("is_anonymous", is_anonymous_get).with_doc("true if this field is anonymous"),
    MethodDef::getter("name", name_get).as_member().with_doc("name of this field"),
    MethodDef::getter("type", type_get).as_member().with_doc("type of this field"),
    MethodDef::getter("offset", offset_get)
        .as_member()
        .with_doc("offset in bytes of this field (same as byte_offset)"),
    MethodDef::getter("byte_offset", offset_get)
        .as_member()
        .with_doc("offset in bytes of this field. For bitfields: excludes bit_offset."),
    MethodDef::getter("byte_size", byte_size_get)
        .as_member()
        .with_doc("size of this field in bytes"),
    MethodDef::getter("bit_offset", bit_offset_get)
        .as_member()
        .with_doc("additional offset in bits (relative to byte_offset); zero for non-bitfields"),
];

/// Creates `ctypes.CField`.
pub fn init_type(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "CField",
            module: "ctypes",
            doc: Some("Structure/Union member"),
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&CFIELD, ty);
    Ok(())
}
