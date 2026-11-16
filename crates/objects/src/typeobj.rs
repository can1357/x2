//! The type object layout ([`Type`]), its flags and instance layout, the special-method slot
//! table, and the declarative method tables ([`MethodDef`]) builtin types are filled from.
//!
//! This module defines storage and the type-of queries every module needs. The types
//! implementer owns the behaviour on top of it: MRO computation (`crate::mro`), attribute
//! lookup (`crate::attrs`), slot filling and invalidation (`crate::slots`), class creation
//! and the `type` methods (`crate::typeops`).

use core::any::Any;
use core::cell::Cell;
use core::fmt;
use core::ptr::null_mut;

use abi::{GcHeader, Kind, ObjKind, Value};
use gc::Tracer;

use crate::error::PyResult;
use crate::layout::{Gc, HeapObject, ValueCell, header_type, object_of};
use crate::names::Slot;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::Str;

/// Type flag bits ([`Type::flags`]).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Hash)]
pub struct TypeFlags(u32);

impl TypeFlags {
    /// No flags.
    pub const NONE: Self = Self(0);
    /// Created by a `class` statement or `type(name, bases, ns)`, not by the runtime.
    pub const HEAP_TYPE: Self = Self(1 << 0);
    /// May be used as a base class.
    pub const BASE_TYPE: Self = Self(1 << 1);
    /// Attributes of the type itself cannot be set or deleted (every builtin type).
    pub const IMMUTABLE: Self = Self(1 << 2);
    /// MRO, namespace and slot table are complete.
    pub const READY: Self = Self(1 << 3);
    /// Has non-empty `__abstractmethods__`; instantiation raises `TypeError`.
    pub const ABSTRACT: Self = Self(1 << 4);
    /// Instances match sequence patterns in `match` (`Py_TPFLAGS_SEQUENCE`).
    pub const SEQUENCE: Self = Self(1 << 5);
    /// Instances match mapping patterns in `match` (`Py_TPFLAGS_MAPPING`).
    pub const MAPPING: Self = Self(1 << 6);
    /// Instances cannot be created from Python (`Py_TPFLAGS_DISALLOW_INSTANTIATION`, same bit
    /// as CPython): set through `StaticTypeSpec::flags`; not inherited, not derived from slots.
    pub const DISALLOW_INSTANTIATION: Self = Self(1 << 7);
    /// Some class in the MRO defines `__getattr__` (derived from the slot table).
    pub const HAS_GETATTR: Self = Self(1 << 8);
    /// `__getattribute__` is not `object.__getattribute__` (derived from the slot table).
    pub const CUSTOM_GETATTRIBUTE: Self = Self(1 << 9);
    /// `__setattr__` or `__delattr__` is not `object`'s (derived from the slot table).
    pub const CUSTOM_SETATTR: Self = Self(1 << 10);
    /// Instances are descriptors: the type has `__get__` (derived from the slot table).
    pub const DESCRIPTOR: Self = Self(1 << 11);
    /// Instances are data descriptors: the type has `__set__` or `__delete__` (derived).
    pub const DATA_DESCRIPTOR: Self = Self(1 << 12);
    /// The type has a `__del__` finalizer (derived from the slot table).
    pub const HAS_FINALIZER: Self = Self(1 << 13);
    /// Instances bind by prepending the receiver: calling `type(x).__dict__[m](x, *args)` is
    /// what `x.m(*args)` does, so special-method calls skip creating a bound method
    /// (`Py_TPFLAGS_METHOD_DESCRIPTOR`: functions, method and wrapper descriptors).
    pub const METHOD_DESCRIPTOR: Self = Self(1 << 14);
    /// Instances can be weakly referenced (CPython's nonzero `__weakrefoffset__`). Set on the
    /// builtins that support it and by native types in their `StaticTypeSpec::flags`
    /// (`deque`, `_tee`, `re.Pattern`, `memoryview`, …); inherited. Classes that gain a
    /// `__weakref__` slot qualify without it ([`crate::weakref::supports`]).
    pub const SUPPORTS_WEAKREF: Self = Self(1 << 15);
    /// Subclass of `int` (including `int` and `bool`).
    pub const INT_SUBCLASS: Self = Self(1 << 16);
    /// Subclass of `float`.
    pub const FLOAT_SUBCLASS: Self = Self(1 << 17);
    /// Subclass of `str`.
    pub const STR_SUBCLASS: Self = Self(1 << 18);
    /// Subclass of `bytes`.
    pub const BYTES_SUBCLASS: Self = Self(1 << 19);
    /// Subclass of `list`.
    pub const LIST_SUBCLASS: Self = Self(1 << 20);
    /// Subclass of `tuple`.
    pub const TUPLE_SUBCLASS: Self = Self(1 << 21);
    /// Subclass of `dict`.
    pub const DICT_SUBCLASS: Self = Self(1 << 22);
    /// Subclass of `set`.
    pub const SET_SUBCLASS: Self = Self(1 << 23);
    /// Subclass of `frozenset`.
    pub const FROZENSET_SUBCLASS: Self = Self(1 << 24);
    /// Subclass of `BaseException`.
    pub const BASE_EXC_SUBCLASS: Self = Self(1 << 25);
    /// Subclass of `type` (a metaclass).
    pub const TYPE_SUBCLASS: Self = Self(1 << 26);
    /// Subclass of `bytearray`.
    pub const BYTEARRAY_SUBCLASS: Self = Self(1 << 27);

    /// The flags a class inherits from each of its bases.
    pub const INHERITED: Self = Self(
        Self::SUPPORTS_WEAKREF.0
            | Self::SEQUENCE.0
            | Self::MAPPING.0
            | Self::INT_SUBCLASS.0
            | Self::FLOAT_SUBCLASS.0
            | Self::STR_SUBCLASS.0
            | Self::BYTES_SUBCLASS.0
            | Self::LIST_SUBCLASS.0
            | Self::TUPLE_SUBCLASS.0
            | Self::DICT_SUBCLASS.0
            | Self::SET_SUBCLASS.0
            | Self::FROZENSET_SUBCLASS.0
            | Self::BASE_EXC_SUBCLASS.0
            | Self::TYPE_SUBCLASS.0
            | Self::BYTEARRAY_SUBCLASS.0,
    );

    /// The raw bits.
    #[inline(always)]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// True when every bit of `flags` is set.
    #[inline(always)]
    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }

    /// True when any bit of `flags` is set.
    #[inline(always)]
    pub const fn intersects(self, flags: Self) -> bool {
        self.0 & flags.0 != 0
    }

    /// `self` with the bits of `flags` set.
    #[inline(always)]
    pub const fn union(self, flags: Self) -> Self {
        Self(self.0 | flags.0)
    }

    /// `self` with the bits of `flags` cleared.
    #[inline(always)]
    pub const fn without(self, flags: Self) -> Self {
        Self(self.0 & !flags.0)
    }

    /// The bits of `self` that are also in `flags`.
    #[inline(always)]
    pub const fn intersection(self, flags: Self) -> Self {
        Self(self.0 & flags.0)
    }
}

/// How instances of a type are stored: the family and the trailing fields
/// ([`crate::layout`] module docs).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct InstanceLayout {
    /// Storage family of instances; `None` only while a type object is being built.
    pub kind: Option<ObjKind>,
    /// Number of trailing `Value` fields: `__dict__`, `__slots__` members, and the fixed
    /// members of struct-like builtins.
    pub fields: u16,
    /// Index of the `__dict__` field, or [`InstanceLayout::NO_FIELD`].
    pub dict_field: u16,
    /// Content size of instances in bytes for fixed-size families; 0 for families whose
    /// size depends on the object (`str`, `bytes`, `tuple`, `int`).
    pub basic_size: u32,
}

impl InstanceLayout {
    /// `dict_field` value of instances without a `__dict__`.
    pub const NO_FIELD: u16 = u16::MAX;

    /// The layout of a builtin family with no fields and no `__dict__`.
    pub const fn family(kind: ObjKind) -> Self {
        Self {
            kind: Some(kind),
            fields: 0,
            dict_field: Self::NO_FIELD,
            basic_size: 0,
        }
    }

    /// True when instances carry a `__dict__` field.
    pub const fn has_dict(self) -> bool {
        self.dict_field != Self::NO_FIELD
    }
}

/// The opaque type of [`Type::buffer`]: a static operations table defined by
/// `objects::buffer` (`BufferProcs`), recovered with `Any::downcast_ref`.
pub type BufferOps = dyn Any + Sync;

/// A type object. Its own type (the header's `ty`) is the metaclass.
///
/// Every `Value` member starts as `Value::UNBOUND` ([`Rt::alloc_type`]) until the types
/// implementer fills it; slot entries start as `Value::MISSING`.
#[repr(C)]
pub struct Type {
    header: GcHeader,
    /// Globally unique version tag; 0 = invalid. Re-assigned whenever the type, one of its
    /// bases or its MRO changes, so caches guard on it (PLAN.md §2.4).
    pub version: Cell<u32>,
    /// Flags.
    pub flags: Cell<TypeFlags>,
    /// How instances are stored.
    pub layout: Cell<InstanceLayout>,
    /// The builtin this type object is, for builtin types; `None` for heap types.
    pub builtin: Cell<Option<BuiltinType>>,
    /// `__base__`: the solid base whose instance layout this type extends; `None` for
    /// `object`.
    pub base: Cell<Option<Gc<Self>>>,
    /// `__name__` (`str`).
    pub name: ValueCell,
    /// `__qualname__` (`str`).
    pub qualname: ValueCell,
    /// `__bases__` (`tuple` of types).
    pub bases: ValueCell,
    /// `__mro__` (`tuple` of types), starting with this type.
    pub mro: ValueCell,
    /// The namespace (`dict`); `__dict__` exposes it read-only through a mappingproxy.
    pub dict: ValueCell,
    /// Direct subclasses (`list` of types, creation order), for version invalidation and
    /// `__subclasses__()`; `UNBOUND` until the first subclass. Strong references for now:
    /// a class lives as long as its bases (revisit with weakrefs in Phase 7).
    pub subclasses: ValueCell,
    /// Native per-type metadata Python cannot see: a GC object chosen by whoever creates or
    /// manages the type (`structseq` field names and flags, `_abc` data per ABC, native
    /// enum tables). Traced; `UNBOUND` until set; never inherited by subclasses. Each user
    /// recognises its types first (by metaclass, builtin identity or its own registry) before
    /// interpreting the value.
    pub native_data: ValueCell,
    /// The buffer-protocol operations of this type's instances, set by `objects::buffer` for
    /// the types it implements (`bytes`, `bytearray`, `memoryview`, `array`, …). Opaque here
    /// so the type object does not depend on that module: the owner stores a
    /// `&'static BufferProcs` and recovers it with `downcast_ref`. Subclasses find it through
    /// [`Type::buffer_ops`], which follows the solid-base chain.
    pub buffer: Cell<Option<&'static BufferOps>>,
    /// The class's shared attribute keys (`dict` from interned `str` to its inline index,
    /// append-only, first-insertion order) indexing its instances' inline values (objects-api
    /// §15.1); `UNBOUND` until the first instance attribute is stored. Owned by `crate::attrs`.
    pub shared_keys: ValueCell,
    /// Inline attribute value slots each new instance gets (§15.1); 0 for types whose
    /// instances keep attributes only in a dict or have none.
    pub inline_capacity: Cell<u16>,
    /// One bit per shared key (bit `hash % 64` of each key's string hash), so most names that
    /// are not shared keys are rejected without a dict probe (§15.1).
    pub shared_key_bloom: Cell<u64>,
    /// The special-method slot table, indexed by [`Slot`]: what an MRO lookup of the dunder
    /// finds, or `Value::MISSING`. Refreshed whenever the version changes.
    pub slots: [ValueCell; Slot::COUNT],
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (zero cells, `None`
// options, `0.0` values); `trace` reports every value and the base pointer.
unsafe impl HeapObject for Type {
    const KIND: ObjKind = ObjKind::Type;

    fn trace(&self, tracer: &mut Tracer) {
        if let Some(base) = self.base.get() {
            tracer.object(base.as_ptr());
        }
        for cell in [
            &self.name,
            &self.qualname,
            &self.bases,
            &self.mro,
            &self.dict,
            &self.subclasses,
            &self.native_data,
            &self.shared_keys,
        ] {
            tracer.value(cell.get());
        }
        for cell in &self.slots {
            tracer.value(cell.get());
        }
    }
}

impl Type {
    /// Flags.
    #[inline(always)]
    pub const fn flags(&self) -> TypeFlags {
        self.flags.get()
    }

    /// True when every bit of `flags` is set.
    #[inline(always)]
    pub const fn has_flags(&self, flags: TypeFlags) -> bool {
        self.flags.get().contains(flags)
    }

    /// How instances are stored.
    #[inline(always)]
    pub const fn layout(&self) -> InstanceLayout {
        self.layout.get()
    }

    /// The buffer-protocol operations of instances: this type's own [`Type::buffer`], else
    /// the nearest solid base's (a subclass of `bytes` exports the `bytes` buffer).
    pub fn buffer_ops(&self) -> Option<&'static BufferOps> {
        if let Some(ops) = self.buffer.get() {
            return Some(ops);
        }
        let mut base = self.base.get();
        while let Some(ty) = base {
            if let Some(ops) = ty.buffer.get() {
                return Some(ops);
            }
            base = ty.base.get();
        }
        None
    }

    /// The cached special method for `slot`; `None` when no class in the MRO defines it.
    /// `Some(Value::NONE)` means a class set it to `None` (for example `__hash__ = None`).
    #[inline(always)]
    pub fn slot(&self, slot: Slot) -> Option<Value> {
        let value = self.slots[slot as usize].get();
        (!value.is_missing()).then_some(value)
    }
}

impl Gc<Type> {
    /// Fills `slot` with `value` (`Value::MISSING` to clear it), behind the barrier.
    #[inline]
    pub fn set_slot(self, rt: &Rt, slot: Slot, value: Value) {
        self.slots[slot as usize].set(rt, self, value);
    }

    /// Displays `__name__`, for error messages.
    #[inline]
    pub const fn display_name(self) -> TypeName {
        TypeName(self)
    }
}

/// A type's `__name__` for `format_args!`: [`Rt::type_name`], [`Gc::display_name`].
///
/// Holds the type, not a borrow of the runtime, so it can be formatted into the message of
/// `rt.raise(…)`.
#[derive(Clone, Copy, Debug)]
pub struct TypeName(Gc<Type>);

impl fmt::Display for TypeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(builtin) = self.0.builtin.get() {
            return f.write_str(builtin.spec().name);
        }
        if let Some(name) = Gc::<Str>::downcast(self.0.name.get()) {
            return fmt::Display::fmt(&*name, f);
        }
        f.write_str("<unnamed type>")
    }
}

/// A native method: `self_` is the receiver (instance, class for class methods and
/// `__new__`, module for module functions); positional arguments follow it.
///
/// The variants let the caller check arity once, with CPython's messages, before the body
/// runs. A body receives a receiver already checked to be an instance of the owning type, so
/// `Gc::<List>::downcast(self_)` cannot fail there.
#[derive(Clone, Copy)]
pub enum NativeFn {
    /// `f(self)` (`METH_NOARGS`).
    NoArgs(fn(&mut Rt, Value) -> PyResult<Value>),
    /// `f(self, x)` (`METH_O`).
    OneArg(fn(&mut Rt, Value, Value) -> PyResult<Value>),
    /// `f(self, *args)` with `min..=max` positional arguments; `max == VARARGS` means
    /// unbounded. No keywords.
    Positional {
        /// Fewest positional arguments accepted.
        min: u16,
        /// Most positional arguments accepted, or [`NativeFn::VARARGS`].
        max: u16,
        /// The body; receives exactly the positional arguments.
        f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
    },
    /// `f(self, args, kwnames)`: vectorcall form. `args` holds the positional arguments
    /// followed by one value per keyword; `kwnames` is a `tuple` of the keyword names, or
    /// `Value::NONE` when there are none. The body binds and checks everything itself.
    Keywords(fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>),
}

impl NativeFn {
    /// [`NativeFn::Positional`] `max` meaning "no upper bound".
    pub const VARARGS: u16 = u16::MAX;
}

impl fmt::Debug for NativeFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NoArgs(_) => f.write_str("NoArgs"),
            Self::OneArg(_) => f.write_str("OneArg"),
            Self::Positional { min, max, .. } => write!(f, "Positional({min}..={max})"),
            Self::Keywords(_) => f.write_str("Keywords"),
        }
    }
}

/// Reads an attribute of an instance: `getter(self)`.
pub type GetterFn = fn(&mut Rt, Value) -> PyResult<Value>;

/// Writes (`Some`) or deletes (`None`) an attribute of an instance: `setter(self, value)`.
pub type SetterFn = fn(&mut Rt, Value, Option<Value>) -> PyResult<()>;

/// What a [`MethodDef`] puts into the type's namespace.
#[derive(Clone, Copy, Debug)]
pub enum MethodKind {
    /// An instance method (`method_descriptor`).
    Method(NativeFn),
    /// A class method (`classmethod_descriptor`); `self_` is the class.
    ClassMethod(NativeFn),
    /// A static method; `self_` is `Value::NONE`.
    StaticMethod(NativeFn),
    /// The type's `__new__`; `self_` is the class being instantiated, which may be a
    /// subclass.
    New(NativeFn),
    /// A read-only attribute (`getset_descriptor`).
    Getter(GetterFn),
    /// A read-write attribute (`getset_descriptor`).
    GetSet(GetterFn, SetterFn),
    /// A class attribute bound to `None`, such as `__hash__ = None` on mutable containers.
    NoneValue,
}

/// One entry of a builtin type's namespace, declared statically by the module that
/// implements the type and installed by the types implementer at bootstrap.
///
/// Dunders are ordinary entries (`MethodDef::method("__add__", …)`); the slot table then
/// picks them up like any class attribute.
#[derive(Clone, Copy, Debug)]
pub struct MethodDef {
    /// Attribute name.
    pub name: &'static str,
    /// What to install.
    pub kind: MethodKind,
    /// `__doc__`, if any.
    pub doc: Option<&'static str>,
    /// True for a native `sq_concat/sq_repeat/sq_inplace`_* wrapper, not a number slot.
    pub sequence_slot: bool,
}

impl MethodDef {
    const fn with_kind(name: &'static str, kind: MethodKind) -> Self {
        Self {
            name,
            kind,
            doc: None,
            sequence_slot: false,
        }
    }

    /// An instance method, treated as a numeric slot unless explicitly marked otherwise.
    pub const fn method(name: &'static str, f: NativeFn) -> Self {
        Self::with_kind(name, MethodKind::Method(f))
    }

    /// A class method.
    pub const fn class_method(name: &'static str, f: NativeFn) -> Self {
        Self::with_kind(name, MethodKind::ClassMethod(f))
    }

    /// A static method.
    pub const fn static_method(name: &'static str, f: NativeFn) -> Self {
        Self::with_kind(name, MethodKind::StaticMethod(f))
    }

    /// The type's __new__.
    pub const fn new(f: NativeFn) -> Self {
        Self::with_kind("__new__", MethodKind::New(f))
    }

    /// A read-only attribute.
    pub const fn getter(name: &'static str, get: GetterFn) -> Self {
        Self::with_kind(name, MethodKind::Getter(get))
    }

    /// A read-write attribute.
    pub const fn getset(name: &'static str, get: GetterFn, set: SetterFn) -> Self {
        Self::with_kind(name, MethodKind::GetSet(get, set))
    }

    /// A class attribute set to None.
    pub const fn none(name: &'static str) -> Self {
        Self::with_kind(name, MethodKind::NoneValue)
    }

    /// Marks a native add/mul/rmul/iadd/imul wrapper as a CPython sequence slot.
    pub const fn as_sequence_slot(mut self) -> Self {
        self.sequence_slot = true;
        self
    }

    /// The same entry with a docstring.
    pub const fn with_doc(self, doc: &'static str) -> Self {
        Self {
            doc: Some(doc),
            ..self
        }
    }
}

impl Rt {
    /// The Python type of any value: one header load for heap values.
    #[inline]
    pub fn type_of(&self, value: Value) -> Gc<Type> {
        if let Some(object) = object_of(value) {
            return header_type(object);
        }
        let builtin = match value.kind() {
            Kind::Float => BuiltinType::Float,
            Kind::Int => BuiltinType::Int,
            Kind::Bool => BuiltinType::Bool,
            Kind::None => BuiltinType::NoneType,
            _ if value.is_ellipsis() => BuiltinType::Ellipsis,
            _ => {
                debug_assert!(
                    value.is_not_implemented(),
                    "internal marker {value:?} reached type_of"
                );
                BuiltinType::NotImplementedType
            }
        };
        self.ty(builtin)
    }

    /// `type(value).__name__`, for error messages.
    #[inline]
    pub fn type_name(&self, value: Value) -> TypeName {
        TypeName(self.type_of(value))
    }

    /// True when `type(value)` is exactly the builtin `builtin`.
    #[inline]
    pub fn is_exact(&self, value: Value, builtin: BuiltinType) -> bool {
        self.type_of(value) == self.ty(builtin)
    }

    /// True when `type(value)` has every bit of `flags`: with a `*_SUBCLASS` flag, a cheap
    /// `isinstance(value, <builtin>)`.
    #[inline]
    pub fn has_type_flags(&self, value: Value, flags: TypeFlags) -> bool {
        self.type_of(value).has_flags(flags)
    }

    /// A fresh type version tag; 0 once the space is exhausted, which leaves the type
    /// uncacheable. Never returns `u32::MAX`, which inline caches use as a poison value.
    pub const fn new_type_version(&mut self) -> u32 {
        let version = self.next_type_version;
        if version == 0 || version == u32::MAX {
            self.next_type_version = 0;
            return 0;
        }
        self.next_type_version = version + 1;
        version
    }

    /// Allocates an empty type object whose metaclass is `metatype`: every value member
    /// `UNBOUND`, every slot `MISSING`, no flags, no layout, version 0. Bootstrap and class
    /// creation both start here.
    pub fn alloc_type(&mut self, metatype: Gc<Type>) -> PyResult<Gc<Type>> {
        let ty = self.alloc::<Type>(metatype, size_of::<Type>())?;
        init_type(ty);
        Ok(ty)
    }

    /// Allocates `type` itself, whose header points at itself.
    pub(crate) fn alloc_metatype(&mut self) -> PyResult<Gc<Type>> {
        let object = self.alloc_object(ObjKind::Type, null_mut(), size_of::<Type>())?;
        // SAFETY: freshly allocated with family `Type`.
        let ty = unsafe { Gc::<Type>::from_header(object) };
        // SAFETY: nothing else refers to the new object yet; a type's layout matches itself.
        unsafe { ty.set_ty(self, ty) };
        init_type(ty);
        ty.layout.set(InstanceLayout::family(ObjKind::Type));
        Ok(ty)
    }
}

/// Puts a freshly allocated type object into the empty state [`Rt::alloc_type`] documents.
fn init_type(ty: Gc<Type>) {
    for cell in [
        &ty.name,
        &ty.qualname,
        &ty.bases,
        &ty.mro,
        &ty.dict,
        &ty.subclasses,
        &ty.native_data,
        &ty.shared_keys,
    ] {
        cell.set_immediate(Value::UNBOUND);
    }
    for cell in &ty.slots {
        cell.set_immediate(Value::MISSING);
    }
    ty.builtin.set(None);
    ty.inline_capacity.set(0);
    ty.shared_key_bloom.set(0);
}
