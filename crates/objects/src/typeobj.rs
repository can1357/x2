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
use core::hint::cold_path;
use core::ptr::null_mut;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::error::PyResult;
use crate::layout::{Fields, Gc, HeapObject, ValueCell, header_type, object_of};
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
    /// Subclass of `frozendict`.
    pub const FROZENDICT_SUBCLASS: Self = Self(1 << 28);
    /// The interpreter's lazy-import type (`types.LazyImportType`, PEP 810): set by
    /// `Rt::set_lazy_import_type`, never inherited.
    pub const LAZY_IMPORT: Self = Self(1 << 29);
    /// The type or a base is a C type with sequence concatenation or repetition slots
    /// (`sq_concat`, `sq_repeat` and their in-place forms): `PySequence_Concat` and its
    /// relatives ask the C API's [`crate::number::CSequenceHook`] first. Set by the C API;
    /// inherited.
    pub const C_SEQUENCE: Self = Self(1 << 30);
    /// `__getitem__` comes from a C type's `mp_subscript` alone (its `sq_item` is NULL):
    /// the instances are no sequence, so the `__getitem__` iteration and containment
    /// fallbacks do not apply ([`crate::container::sequence_item`]).
    ///
    /// Set by the C API; inherited, but dropped by a class whose own namespace defines
    /// `__getitem__` and by assigning `__getitem__` to the type.
    pub const NO_SEQUENCE_ITEM: Self = Self(1 << 31);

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
            | Self::BYTEARRAY_SUBCLASS.0
            | Self::FROZENDICT_SUBCLASS.0
            | Self::C_SEQUENCE.0
            | Self::NO_SEQUENCE_ITEM.0,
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

/// The native `__next__` body of exact instances of a type ([`Type::iternext`]).
///
/// `Ok(Some(item))` is the next item, `Ok(None)` exhaustion with no exception pending, and
/// `Err` an exception raised by the iterator.
pub type IterNextFn = fn(&mut Rt, Value) -> PyResult<Option<Value>>;

/// Reports an object's trailing fields to the cyclic-garbage census ([`Type::census_fields`]).
pub type CensusFieldsFn = fn(Fields, &mut Tracer);

/// A non-reentrant step of an exact native iterator. `None` leaves it unadvanced, and
/// the caller runs the ordinary next protocol (including exhaustion).
pub type IterNextFastFn = fn(&mut Rt, Value) -> Option<PyResult<Value>>;

/// The native `__next__` of an iterator whose items are fresh tuples, writing the row into
/// `out` instead ([`Type::iternext_into`]).
///
/// `None` (no effect) when `out.len()` is not this instance's row width; `Some(Ok(true))`
/// when the row was written, `Some(Ok(false))` on exhaustion with no exception pending,
/// `Some(Err)` when the iterator raised. The caller roots `out`.
pub type IterNextIntoFn = fn(&mut Rt, Value, &mut abi::RootSlots<'_>) -> Option<PyResult<bool>>;

/// [`Type::inline_capacity`] of a class whose first allocation has not decided its inline
/// capacity yet (objects-api §15.1). Above every real capacity (at most `u8::MAX`).
pub(crate) const UNDECIDED_CAPACITY: u16 = u16::MAX;

// Every class is a type object: keep one in the 1024-byte size class.
const _: () = assert!(size_of::<Type>() <= 1024);

/// A type object. Its own type (the header's `ty`) is the metaclass.
///
/// Every `Value` member starts as `Value::UNBOUND` ([`Rt::alloc_type`]) until the types
/// implementer fills it; slot entries start as `Value::MISSING`.
#[repr(C)]
pub struct Type {
    header: GcHeader,
    /// Globally unique version tag; 0 = invalid. Re-assigned whenever the type, one of its
    /// bases or its MRO changes, so caches guard on it.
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
    /// instances keep attributes only in a dict or have none; [`UNDECIDED_CAPACITY`] for a
    /// class none of whose instances was allocated yet. Read it through
    /// [`Type::inline_capacity`] or `instance::capacity`.
    pub(crate) inline_capacity: Cell<u16>,
    /// Nonliteral computed instance fields declared directly by this JS class. Each may need a
    /// symbol key and value; inherited declarations contribute at allocation time.
    pub js_computed_fields: Cell<u8>,
    /// Instances of this exact type expose their trailing dict as JS own properties. Set
    /// when registering native JS types or creating JS subclasses with native storage;
    /// never copied by Python class creation.
    pub js_native_expando: Cell<bool>,
    /// Nonzero type version at which JS prototype lookup verified the entire Python MRO
    /// has no reparented prototype. Changing an ancestor invalidates the subclass version.
    pub js_ordinary_mro_version: Cell<u32>,
    /// One bit per shared key (bit `hash % 64` of each key's string hash), so most names that
    /// are not shared keys are rejected without a dict probe (§15.1).
    pub shared_key_bloom: Cell<u64>,
    /// Positions of anonymous JS symbol pairs among the shared string slots. A set bit
    /// reserves that slot for an instance's own symbol key and the next for its value.
    /// Holds no GC edges; owned by `crate::attrs`.
    pub(crate) shared_symbol_slots: Cell<u128>,
    /// The native `__next__` body of exact instances of this type, for interpreters that
    /// advance a native iterator without a call (objects-api §17.3).
    ///
    /// Setting it also declares that the type's `__iter__` returns the instance itself
    /// (`container::iter` returns it without a call).
    ///
    /// Set only by the owner of an immutable builtin type whose `__next__` is that body;
    /// never inherited or copied to subclasses (a subclass may override `__next__`), so a
    /// reader checks the exact type it read it from. Not traced (a static function).
    pub iternext: Cell<Option<IterNextFn>>,
    /// CPython's `[tp_basicsize, tp_itemsize, tp_dictoffset, tp_weaklistoffset]` of a type the
    /// C API created ([`crate::typeops::ForeignTypeSpec::c_sizes`]) or presents as a CPython
    /// static type (the datetime classes); never inherited. Not traced (plain numbers).
    pub c_sizes: Cell<Option<[i64; 4]>>,
    /// The C `tp_flags` of a type the C API created, which `__flags__` reports; never
    /// inherited. Not traced (a plain number).
    pub c_flags: Cell<Option<u64>>,
    /// The C `tp_base` of a type the C API created when it differs from [`Type::base`]
    /// (ADR 0072 §1): what `__base__` reports, while `base` keeps laying out instances.
    /// Never inherited.
    pub c_base: Cell<Option<Gc<Self>>>,
    /// Binary number slots (bit `1 << slot`, forward, reflected or in-place) whose C slot a
    /// C API type leaves NULL although a base class defines the dunder (numpy's `str_`
    /// shares `str`'s number suite): [`crate::number`] then treats the slot as absent, as
    /// CPython does. Set by the C API, never inherited, cleared when a dunder is assigned.
    /// Not traced (plain bits).
    pub c_number_absent: Cell<u128>,
    /// [`Type::iternext`] for iterators whose items are fresh tuples (`enumerate`, `zip`):
    /// writes the row into a caller buffer instead of allocating the tuple. Same rules as
    /// `iternext`: set by the owner of the exact type only, never inherited, not traced.
    pub iternext_into: Cell<Option<IterNextIntoFn>>,
    /// A native type CPython creates with `PyType_FromSpec` (an extension module's class):
    /// `__flags__` reports `Py_TPFLAGS_HEAPTYPE` and `Py_TPFLAGS_HAVE_GC` for it, which
    /// `copyreg` reads to find the first non-heap base of a pickled subclass. Set by the
    /// module that creates the type; never inherited. Only `__flags__` reads it.
    pub native_heap: Cell<bool>,
    /// The special-method slot table, indexed by [`Slot`]: what an MRO lookup of the dunder
    /// finds, or `Value::MISSING`. Refreshed whenever the version changes. Special methods
    /// only builtins call (`__round__`, `__format__`, `__reversed__`, …) have no slot: a
    /// cached MRO lookup finds them (`mro::lookup_name_cached`), which keeps a type in a
    /// 1024-byte slot.
    pub slots: [ValueCell; Slot::COUNT],
    /// A checked native next step; unlike `iternext` it says nothing about `__iter__`.
    pub iternext_fast: Cell<Option<IterNextFastFn>>,
    /// Uncontended `with` entry for an exact native lock. Returns the bound exit; the
    /// entered value is `True`. `None` leaves the lock unacquired.
    pub lock_enter: Cell<Option<IterNextFastFn>>,
    /// Reports the trailing fields of instances to the cyclic-garbage census in place of the
    /// plain walk, for a type whose fields CPython owns differently from how x2 keeps them
    /// alive (a generator's frame object: CPython's owns the generator's locals once the
    /// generator is freed, not the generator). Marking always walks the fields.
    ///
    /// Set by the owner of a type that cannot be subclassed; never inherited. Not traced (a
    /// static function).
    pub census_fields: Cell<Option<CensusFieldsFn>>,
    /// JS class prototype handle: `UNBOUND` for non-JS types, `None` for a JS class
    /// whose prototype has not been materialized. Owned by the VM; never inherited.
    pub js_prototype: ValueCell,
    /// Hidden trailing fields this JS class added to its instance layout for its instance
    /// private names ([`crate::typeops::reserve_private_fields`]); 0 for every other type.
    /// No descriptor names them, so only the class's private-name operations reach them.
    /// Never inherited: a subclass keeps the fields at the same indices through its layout.
    pub js_private_fields: Cell<u16>,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (zero cells, `None`
// options, `0.0` values); `trace` reports every value and the base pointer.
unsafe impl HeapObject for Type {
    const KIND: ObjKind = ObjKind::Type;

    fn trace(&self, tracer: &mut Tracer) {
        if let Some(base) = self.base.get() {
            tracer.object(base.as_ptr());
        }
        if let Some(base) = self.c_base.get() {
            tracer.object(base.as_ptr());
        }
        for cell in [
            &self.name,
            &self.qualname,
            &self.bases,
            &self.mro,
            &self.dict,
            &self.native_data,
            &self.shared_keys,
            &self.js_prototype,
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

    /// Inline attribute value slots of this type's instances (objects-api §15.1); `None`
    /// for a class whose first allocation has not decided them yet (`instance::capacity`
    /// decides).
    #[inline(always)]
    pub const fn inline_capacity(&self) -> Option<u16> {
        match self.inline_capacity.get() {
            UNDECIDED_CAPACITY => {
                cold_path();
                None
            }
            capacity => Some(capacity),
        }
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

/// The current docstring of a C definition (one with nonzero [`MethodDef::data`]).
///
/// Read from C memory by the C API: `None` means [`MethodDef::doc`] applies. Never
/// allocates on the heap or runs Python. Installed with [`crate::Rt::set_foreign_doc_hook`].
pub type ForeignDocFn = fn(&'static MethodDef) -> Option<String>;

/// A bad argument's type for `format_args!`: [`Rt::arg_type_name`].
#[derive(Clone, Copy, Debug)]
pub struct ArgTypeName(Option<Gc<Type>>);

impl fmt::Display for ArgTypeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(ty) => fmt::Display::fmt(&TypeName(ty), f),
            None => f.write_str("None"),
        }
    }
}

/// A type's `__name__` for `format_args!`: [`Rt::type_name`], [`Gc::display_name`].
///
/// Holds the type, not a borrow of the runtime, so it can be formatted into the message of
/// `rt.raise(…)`.
#[derive(Clone, Copy, Debug)]
pub struct TypeName(Gc<Type>);

impl TypeName {
    /// Reads the display spelling without allocating for builtins and ASCII names.
    pub(crate) fn with_str<R>(self, f: impl FnOnce(&str) -> R) -> R {
        if let Some(builtin) = self.0.builtin.get() {
            return f(builtin.spec().name);
        }
        if let Some(name) = Gc::<Str>::downcast(self.0.name.get())
            && crate::string::is_ascii(name)
            && let Some(units) = name.narrow()
        {
            // SAFETY: a string marked ASCII contains only ASCII code points.
            return f(unsafe { core::str::from_utf8_unchecked(units) });
        }
        f(&self.to_string())
    }
}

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
    /// `f(self, from_frame)` (`METH_NOARGS`), with the immediate call's provenance, as
    /// [`NativeFn::OneArgWithFrameOrigin`].
    NoArgsWithFrameOrigin(fn(&mut Rt, Value, bool) -> PyResult<Value>),
    /// `f(self, x)` (`METH_O`).
    OneArg(fn(&mut Rt, Value, Value) -> PyResult<Value>),
    /// `f(self, x, from_frame)` (`METH_O`), with the immediate call's provenance.
    ///
    /// `from_frame` certifies a published bytecode call window, not the absence of a
    /// suspended trace. Native dispatch that did not prove the call window passes `false`.
    /// Bodies that resize an exporter use it to collect obsolete views from the driver floor
    /// up ([`crate::buffer::ExportCounter::held_from_frame`]).
    OneArgWithFrameOrigin(fn(&mut Rt, Value, Value, bool) -> PyResult<Value>),
    /// `f(self)` for a JS native; ignores all positional arguments.
    JsNoArgs(fn(&mut Rt, Value) -> PyResult<Value>),
    /// `f(self, x)` for a JS native; defaults to `undefined` and ignores extras.
    JsOneArg(fn(&mut Rt, Value, Value) -> PyResult<Value>),
    /// `f(self, x, y)` for a JS native; defaults to `undefined` and ignores extras.
    JsTwoArgs(fn(&mut Rt, Value, Value, Value) -> PyResult<Value>),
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
    /// [`NativeFn::Positional`] with the immediate call's provenance, as
    /// [`NativeFn::OneArgWithFrameOrigin`].
    PositionalWithFrameOrigin {
        /// Fewest positional arguments accepted.
        min: u16,
        /// Most positional arguments accepted, or [`NativeFn::VARARGS`].
        max: u16,
        /// The body; receives exactly the positional arguments and `from_frame`.
        f: fn(&mut Rt, Value, &[Value], bool) -> PyResult<Value>,
    },
    /// `f(self, args, kwnames)`: vectorcall form. `args` holds the positional arguments
    /// followed by one value per keyword; `kwnames` is a `tuple` of the keyword names, or
    /// `Value::NONE` when there are none. The body binds and checks everything itself.
    Keywords(fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>),
    /// The vectorcall form of [`NativeFn::Keywords`] for bodies shared by many definitions
    /// (the C API's trampolines): the body also receives its definition, whose
    /// [`MethodDef::data`] identifies the C function to run.
    Foreign(ForeignFn),
}

impl NativeFn {
    /// [`NativeFn::Positional`] `max` meaning "no upper bound".
    pub const VARARGS: u16 = u16::MAX;
}

impl fmt::Debug for NativeFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NoArgs(_) => f.write_str("NoArgs"),
            Self::NoArgsWithFrameOrigin(_) => f.write_str("NoArgsWithFrameOrigin"),
            Self::OneArg(_) => f.write_str("OneArg"),
            Self::OneArgWithFrameOrigin(_) => f.write_str("OneArgWithFrameOrigin"),
            Self::JsNoArgs(_) => f.write_str("JsNoArgs"),
            Self::JsOneArg(_) => f.write_str("JsOneArg"),
            Self::JsTwoArgs(_) => f.write_str("JsTwoArgs"),
            Self::Positional { min, max, .. } => write!(f, "Positional({min}..={max})"),
            Self::PositionalWithFrameOrigin { min, max, .. } => {
                write!(f, "PositionalWithFrameOrigin({min}..={max})")
            }
            Self::Keywords(_) => f.write_str("Keywords"),
            Self::Foreign(_) => f.write_str("Foreign"),
        }
    }
}

/// Reads an attribute of an instance: `getter(self)`.
pub type GetterFn = fn(&mut Rt, Value) -> PyResult<Value>;

/// Writes (`Some`) or deletes (`None`) an attribute of an instance: `setter(self, value)`.
pub type SetterFn = fn(&mut Rt, Value, Option<Value>) -> PyResult<()>;

/// A shared native body ([`NativeFn::Foreign`]): `f(definition, self, args, kwnames)` with the
/// arguments of [`NativeFn::Keywords`].
pub type ForeignFn = fn(&mut Rt, &'static MethodDef, Value, &[Value], Value) -> PyResult<Value>;

/// A native call which neither runs Python nor inspects the Python frame. Returns `None`
/// before any observable effect if the arguments require the interpreter.
pub type TraceFn = fn(&mut Rt, Value, &[Value], Value) -> Option<PyResult<Value>>;

/// The entries of a JavaScript method for a call whose result nothing reads (an expression
/// statement, by the caller's register liveness): they may leave the result unbuilt, as
/// long as nothing else could observe it, and answer anything.
#[derive(Clone, Copy, Debug)]
pub struct JsVoid {
    /// The interpreter's entry, with the body's own signature; it answers every call.
    pub call: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
    /// The trace body, as [`MethodDef::trace`].
    pub trace: TraceFn,
}

/// An immediate-value implementation of a standalone native function.
///
/// Unlike a [`TraceFn`] it needs neither a runtime nor a receiver: the interpreter may use
/// it on a positional argument window without publishing the frame.
#[derive(Clone, Copy, Debug)]
pub struct TypedWindow {
    /// Checks the full arity and primitive argument types before calling the stateless
    /// kernel. A hit returns the same immediate value as the boxed body, with no allocation
    /// or guest call; a decline has no effects, so the ordinary body can coerce or raise.
    pub call: fn(&[Value]) -> Option<Value>,
    /// Integer parameters require Python integers (not integral-valued floats). Compiled
    /// tiers must respect this when guarding the associated [`crate::NativeSig`].
    pub python_ints: bool,
}

/// Fused dict subscription, integer `+= 1` and assignment, selected from `__missing__`.
#[derive(Clone, Copy, Debug)]
pub struct DictIncrement {
    /// Whether this receiver has the builtin zero default and inherited dict slots.
    pub accepts: fn(&Rt, Value) -> bool,
    /// The counter step of `receiver[key] += 1` (`dict::increment_counter`): the existing
    /// int plus one or, for a missing key, one, stored, and the new count returned; `None`
    /// without effects for an unsupported receiver, key or value. Must not run Python.
    pub run: TraceFn,
    /// The miss arm (`dict::insert_counter_one`): one stored for a missing key and returned,
    /// `Value::UNBOUND` with nothing changed for a present one; `None` as for [`Self::run`].
    pub miss: TraceFn,
}

/// The body of a [`TracePlan`]: `(rt, keyword value, plan items, field values)`. Like a
/// [`TraceFn`], `None` means no observable effect.
pub type TracePlanFn = fn(&mut Rt, Value, &[Value], &[Value]) -> Option<PyResult<Value>>;

/// A trace body for a builtin taking one formatted string and one keyword argument.
#[derive(Clone, Copy, Debug)]
pub struct TracePlan {
    /// The required keyword name.
    pub keyword: &'static str,
    /// The body. It never runs Python or releases the GIL.
    pub write: TracePlanFn,
}

/// Whether a [`TraceFn`] would take this receiver, these arguments and keyword names now.
///
/// It only reads. A recorder asks it once, so that a call its trace body would decline at
/// every execution stays on the generic path instead.
pub type ProbeFn = fn(&mut Rt, Value, &[Value], Value) -> bool;

/// A shared attribute reader ([`MethodKind::ForeignGetSet`]): `getter(definition, self)`.
pub type ForeignGetterFn = fn(&mut Rt, &'static MethodDef, Value) -> PyResult<Value>;

/// A shared attribute writer ([`MethodKind::ForeignGetSet`]): `setter(definition, self,
/// value)`, `None` deleting; a read-only attribute raises its own error.
pub type ForeignSetterFn = fn(&mut Rt, &'static MethodDef, Value, Option<Value>) -> PyResult<()>;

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
    /// An attribute (`getset_descriptor`, or `member_descriptor` with [`MethodDef::member`])
    /// whose accessors are shared bodies that receive their definition (the C API's
    /// `PyGetSetDef`/`PyMemberDef`).
    ForeignGetSet(ForeignGetterFn, ForeignSetterFn),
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
    /// A C wrapper for `PyObject_GenericGetAttr`, not a custom attribute hook.
    pub generic_getattro: bool,
    /// True for a dunder the type defines as an ordinary method (CPython's
    /// `METH_COEXIST`: `list.__getitem__`, `dict.__contains__`), installed as a
    /// `method_descriptor` rather than a `wrapper_descriptor`.
    pub method_descriptor: bool,
    /// True for an attribute CPython declares as a `PyMemberDef` (`slice.start`,
    /// `property.fget`, exception members): installed as a `member_descriptor` over the
    /// getter and setter, whose missing setter reads `readonly attribute`.
    pub member: bool,
    /// The interpreter or trace recorder may answer calls of this builtin inline ([`Intrinsic`]).
    pub intrinsic: Option<Intrinsic>,
    /// A non-reentrant implementation for calls from compiled traces.
    pub trace: Option<TraceFn>,
    /// A typed fast path for the dict increment idiom, not for direct native calls.
    pub dict_increment: Option<DictIncrement>,
    /// True for a dict subclass's native `__setitem__` that, for a key already present, does
    /// exactly what `dict.__setitem__` does and nothing else (`OrderedDict`'s): compiled code
    /// may overwrite that entry in place.
    pub dict_overwrite: bool,
    /// A trace body that consumes a compact string plan without materializing it.
    pub trace_plan: Option<TracePlan>,
    /// The probe of [`MethodDef::trace`] ([`ProbeFn`]); without one the body is always tried.
    pub probe: Option<ProbeFn>,
    /// The entries for a JS call whose result nothing reads ([`JsVoid`]).
    pub js_void: Option<&'static JsVoid>,
    /// A typed entry compiled code calls directly instead of this definition's boxed body
    /// (ADR 0184, [`crate::NativeSig`]).
    pub sig: Option<&'static crate::NativeSig>,
    /// An immediate-only positional entry for a pure standalone native ([`TypedWindow`]).
    pub typed_window: Option<&'static TypedWindow>,
    /// True for a JavaScript prototype method whose body takes the receiver (`this`) as its
    /// first argument: a JS method call (`obj.m()`) binds `obj` to it. On a class method it
    /// marks a JS static whose class is the call's `this` (`Uint8Array.from`), so JS reads it
    /// unbound.
    pub js_receiver: bool,
    /// True for the native `__init__` of a JavaScript class that behaves as an ES5
    /// constructor function: `F.call(obj, …)`, `F.apply(obj, …)` and `Reflect.apply` run it
    /// on `obj` instead of constructing (Node's `Readable.call(this, opts)`; ADR 0200).
    /// What it returns, when not `undefined`, is the call's result.
    pub js_es5_init: bool,
    /// True for a method of a Python class built from Rust (`#[native(py, open)]`): its
    /// `method_descriptor` accepts any receiver, as a Python function does, instead of
    /// checking it against the owning class. A call of the unbound descriptor without
    /// positional arguments passes `Value::UNBOUND` as the receiver, so the body's binder
    /// reports the missing `self` (or takes it by keyword) as a Python function would.
    pub any_receiver: bool,
    /// A leaf declaration ([`MethodDef::as_leaf`], [`MethodDef::as_leaf_when`]): for
    /// arguments of the declared kinds the boxed body runs no Python, inspects no frame,
    /// does not release the GIL, and has at most the declared effects. Compiled code then
    /// calls the boxed body itself, as a call with those effects, instead of stepping the
    /// interpreter's `CALL`.
    pub leaf: Option<crate::Leaf>,
    /// Data for shared bodies ([`NativeFn::Foreign`], [`MethodKind::ForeignGetSet`]): the
    /// address of the C definition they run; 0 for every other definition.
    pub data: usize,
    /// The JavaScript `length` of the function, when it is not the arity the body's
    /// [`NativeFn`] implies (`Math.max.length` is 2).
    pub js_length: Option<u16>,
}

/// A builtin whose call the interpreter or trace recorder may answer inline for exact argument types,
/// with exactly the result the body would give (CPython's `CALL_LEN` and friends).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intrinsic {
    /// `len(x)`.
    Len,
    /// `ord(c)`.
    Ord,
    /// `min` or `max`: a trace may fold homogeneous positional numbers in argument order.
    Extremum,
    /// Integer subscription reads or writes the corresponding item of the exact native
    /// receiver's writable contiguous buffer, with the buffer format's numeric conversion.
    /// Its element storage is disjoint from object metadata; only a call can relocate it.
    BufferItem,
    /// Python `array.index`, searching the receiver's native-format elements in order.
    BufferIndex,
    /// The `index` method of a list or tuple.
    SequenceIndex,
    /// A `math` function with an IR implementation for exact numbers.
    Math,
    /// Python `math.isfinite` or JavaScript's global `isFinite` on an immediate number.
    IsFinite,
    /// Python `math.isnan` or JavaScript's global `isNaN` on an immediate number.
    IsNan,
    /// Python `str.startswith`, with Python slice bounds.
    PyStartsWith,
    /// Python `str.endswith`, with Python slice bounds.
    PyEndsWith,
    /// JavaScript `String.prototype.startsWith`, with a UTF-16 start position.
    JsStartsWith,
    /// JavaScript `String.prototype.endsWith`, with a UTF-16 end position.
    JsEndsWith,
    /// Python `str.find`, returning a code-point index.
    PyFind,
    /// JavaScript `String.prototype.indexOf`, returning a UTF-16 index.
    JsIndexOf,
    /// `chr`, `String.fromCharCode` or `String.fromCodePoint` of one immediate byte.
    ByteCharacter,
    /// JavaScript `String.prototype.at` (one UTF-16 unit).
    StringAt,
    /// Trusted map output writer: `CreateDataProperty` at the source index.
    JsDefineResultIndex,
    /// Trusted filter output writer: append the accepted value to the private result.
    JsAppendResult,
    /// Trusted `Map`/`Set` `forEach` cursor step: the next entry of the private iterator into
    /// the private `[key, value]` pair, `true`, or `false` at the end.
    CollectionForEachStep,
    /// JavaScript `Array.prototype.at` on an exact dense array.
    ArrayAt,
    /// `%TypedArray%.prototype.at` on an in-bounds fixed-length numeric view.
    TypedArrayAt,
    /// `DataView.prototype.getInt8` on a live, fixed-length view.
    DataViewGetInt8,
    /// `DataView.prototype.setInt8` on a live, fixed-length view.
    DataViewSetInt8,
    /// `DataView.prototype.getUint8` on a live, fixed-length view.
    DataViewGetUint8,
    /// `DataView.prototype.setUint8` on a live, fixed-length view.
    DataViewSetUint8,
    /// `DataView.prototype.getInt16` on a live, fixed-length view.
    DataViewGetInt16,
    /// `DataView.prototype.setInt16` on a live, fixed-length view.
    DataViewSetInt16,
    /// `DataView.prototype.getUint16` on a live, fixed-length view.
    DataViewGetUint16,
    /// `DataView.prototype.setUint16` on a live, fixed-length view.
    DataViewSetUint16,
    /// `DataView.prototype.getInt32` on a live, fixed-length view.
    DataViewGetInt32,
    /// `DataView.prototype.setInt32` on a live, fixed-length view.
    DataViewSetInt32,
    /// `DataView.prototype.getUint32` on a live, fixed-length view.
    DataViewGetUint32,
    /// `DataView.prototype.setUint32` on a live, fixed-length view.
    DataViewSetUint32,
    /// `DataView.prototype.getFloat16` on a live, fixed-length view.
    DataViewGetFloat16,
    /// `DataView.prototype.setFloat16` on a live, fixed-length view.
    DataViewSetFloat16,
    /// `DataView.prototype.getFloat32` on a live, fixed-length view.
    DataViewGetFloat32,
    /// `DataView.prototype.setFloat32` on a live, fixed-length view.
    DataViewSetFloat32,
    /// `DataView.prototype.getFloat64` on a live, fixed-length view.
    DataViewGetFloat64,
    /// `DataView.prototype.setFloat64` on a live, fixed-length view.
    DataViewSetFloat64,
    /// `DataView.prototype.getBigInt64` on a live, fixed-length view.
    DataViewGetBigInt64,
    /// `DataView.prototype.setBigInt64` on a live, fixed-length view.
    DataViewSetBigInt64,
    /// `DataView.prototype.getBigUint64` on a live, fixed-length view.
    DataViewGetBigUint64,
    /// `DataView.prototype.setBigUint64` on a live, fixed-length view.
    DataViewSetBigUint64,
    /// `%TypedArray%.prototype.fill` with integral Number value and bounds.
    TypedArrayFill,
    /// `%TypedArray%.prototype.indexOf`: a vector scan of the live elements.
    TypedArrayIndexOf,
    /// `%TypedArray%.prototype.lastIndexOf`: a reverse vector scan of the live elements.
    TypedArrayLastIndexOf,
    /// `%TypedArray%.prototype.includes`: a vector scan of the live elements.
    TypedArrayIncludes,
    /// `%TypedArray%.prototype.set`: copies a live typed view or dense exact array.
    TypedArraySet,
    /// `%TypedArray%.prototype.copyWithin`: moves elements within a writable view.
    TypedArrayCopyWithin,
    /// `%TypedArray%.prototype.slice`: allocates and copies using the guarded builtin species.
    TypedArraySlice,
    /// `%TypedArray%.prototype.subarray`: allocates a view using the guarded builtin species.
    TypedArraySubarray,
    /// `Bun.indexOfLine`: `memchr` of `\n` in a JS buffer's bytes.
    IndexOfLine,
    /// UTF-8 bytes of a guarded string as a fresh `Uint8Array`.
    ByteEncodeUtf8,
    /// UTF-8 bytes of a guarded string as a registered Node Buffer.
    ByteEncodeUtf8Buffer,
    /// UTF-8 scalars written within the bounds of a live byte view.
    ByteEncodeInto,
    /// UTF-8 decoding of a live view's byte interval.
    ByteDecodeUtf8,
    /// UTF-8-complete prefix length of a live view's byte interval.
    ByteUtf8CompleteLength,
    /// UTF-8 length of a guarded string.
    ByteUtf8Length,
    /// Low bytes of a guarded string's UTF-16 units.
    ByteEncodeLatin1,
    /// Latin-1 decoding of a live view's byte interval.
    ByteDecodeLatin1,
    /// ASCII decoding of a live view's byte interval.
    ByteDecodeAscii,
    /// Windows-1252 decoding of a live view's byte interval.
    ByteDecodeWindows1252,
    /// Little-endian UTF-16 encoding of a guarded string.
    ByteEncodeUtf16,
    /// Little-endian UTF-16 decoding of a live view's byte interval.
    ByteDecodeUtf16Le,
    /// Big-endian UTF-16 decoding of a live view's byte interval.
    ByteDecodeUtf16Be,
    /// Base64 encoding of a live view's byte interval.
    ByteEncodeBase64,
    /// Lenient base64 decoding of a guarded string.
    ByteDecodeBase64,
    /// Hex encoding of a live view's byte interval.
    ByteEncodeHex,
    /// Hex decoding of a guarded string.
    ByteDecodeHex,
    /// Lexicographic order of two byte views.
    ByteCompare,
    /// First match of a byte view or UTF-8 needle in a byte view.
    ByteIndexOf,
    /// Last match of a byte view or UTF-8 needle in a byte view.
    ByteLastIndexOf,
    /// Repeat a pattern over a writable byte view's interval.
    ByteFillPattern,
    /// Overlap-safe copy between two live byte views.
    ByteCopy,
    /// `ArrayBuffer.isView` on a guarded typed-array or `DataView` class.
    ByteIsView,
    /// JavaScript `Array.isArray` for inputs whose tag decides the brand.
    IsArray,
    /// `Atomics.load` on a live integer typed array.
    AtomicsLoad,
    /// `Atomics.store` on a live integer typed array.
    AtomicsStore,
    /// `Atomics.add` on a live integer typed array.
    AtomicsAdd,
    /// `Atomics.sub` on a live integer typed array.
    AtomicsSub,
    /// `Atomics.and` on a live integer typed array.
    AtomicsAnd,
    /// `Atomics.or` on a live integer typed array.
    AtomicsOr,
    /// `Atomics.xor` on a live integer typed array.
    AtomicsXor,
    /// `Atomics.exchange` on a live integer typed array.
    AtomicsExchange,
    /// `Atomics.compareExchange` on a live integer typed array.
    AtomicsCompareExchange,
    /// `Object.keys`: enumerable own strings.
    JsObjectKeys,
    /// `Reflect.ownKeys`: all own names and symbols.
    JsOwnKeys,
    /// `Object.getOwnPropertySymbols`: only own symbols.
    JsOwnSymbols,
    /// `Object.getOwnPropertyDescriptor`: a fresh descriptor or undefined.
    JsOwnDescriptor,
    /// Static `Object.hasOwn`.
    JsHasOwn,
    /// The receiver-taking `Object.prototype.hasOwnProperty`.
    JsHasOwnProperty,
    /// `Function.prototype.call`, with the target as its first positional argument.
    JsFunctionCall,
    /// `Function.prototype.apply` or `Reflect.apply`, with a packed argument source.
    JsFunctionApply,
    /// Python `int.is_integer` on its receiver.
    IntIsInteger,
    /// Python `float.is_integer` on its receiver.
    FloatIsInteger,
    /// JavaScript `Number.isInteger`, without numeric coercion.
    NumberIsInteger,
    /// JavaScript `Number.isSafeInteger`, without numeric coercion.
    NumberIsSafeInteger,
    /// `int.bit_length` of the absolute magnitude, including zero.
    BitLength,
    /// `int.bit_count` (the population count) of the absolute magnitude, including zero.
    BitCount,
    /// JavaScript `atob` on an exact binary string.
    Atob,
    /// JavaScript `btoa` on an exact binary string.
    Btoa,
    /// `Bun.escapeHTML` on an exact string, without coercion.
    EscapeHtml,
    /// JavaScript `String.prototype.substr(start, length)`, in UTF-16 units.
    Substr,
    /// JavaScript `String.prototype.repeat` on an exact string and nonnegative integer.
    StringRepeat,
    /// `Bun.stripANSI` on an exact string.
    BunStripAnsi,
    /// `Bun.stringWidth` on an exact string with default or literal options.
    BunStringWidth,
    /// `Bun.hash` on exact strings and live typed arrays with integer seeds.
    BunHash,
    /// `sum(it)`: a trace may fold an immediately consumed, read-only map.
    Sum,
    /// `next(it)`: an exact generator is resumed in the caller's driver.
    Next,
    /// `isinstance(x, cls)`: answered by `typeops::isinstance_quick` when it can.
    IsInstance,
    /// `generator.__next__`: a call of its bound form (`step = g.__next__; step()`) or a
    /// method call (`g.__next__()`) resumes the generator in the caller's driver, as
    /// `next(g)` does.
    GeneratorNext,
    /// `generator.send`: a method call of it (`g.send(x)`) resumes the generator in the
    /// caller's driver, as `next(g)` does, with `x` sent.
    GeneratorSend,
    /// `object.__setattr__(obj, name, value)` called unbound: a trace stores as the generic
    /// setattr plans it (`attrs::probe_generic_store`), bypassing the class's own
    /// `__setattr__` as the call does (frozen dataclasses' generated `__init__`).
    ObjectSetattr,
    /// The JavaScript control helper (`_js_control`): the interpreter answers the array
    /// destructuring checks (`BindStart` of a dense array, `ArrayIntact`) without the call.
    JsControl,
    /// The JavaScript `catch` helper (`_js_unwrap_exc`): the interpreter passes an exception
    /// of a type it saw caught as it is through without the call.
    JsUnwrapExc,
    /// The JavaScript constructor-result helper (`_js_constructor_result`): the interpreter
    /// picks the result of a `new` or `super(...)` without the call when nothing can throw.
    JsConstructorResult,
}

impl MethodDef {
    const fn with_kind(name: &'static str, kind: MethodKind) -> Self {
        Self {
            name,
            kind,
            doc: None,
            sequence_slot: false,
            generic_getattro: false,
            method_descriptor: false,
            member: false,
            intrinsic: None,
            dict_increment: None,
            dict_overwrite: false,
            trace: None,
            trace_plan: None,
            probe: None,
            js_void: None,
            sig: None,
            typed_window: None,
            js_receiver: false,
            js_es5_init: false,
            any_receiver: false,
            leaf: None,
            data: 0,
            js_length: None,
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

    /// Marks a dunder the type defines as an ordinary method (`METH_COEXIST`), so it is
    /// installed as a `method_descriptor` and words arity errors as methods do.
    pub const fn as_method_descriptor(mut self) -> Self {
        self.method_descriptor = true;
        self
    }

    /// Marks a getter or getter-setter as a CPython member (`PyMemberDef`), installed as a
    /// `member_descriptor` (see [`MethodDef::member`]).
    pub const fn as_member(mut self) -> Self {
        self.member = true;
        self
    }

    /// Marks a builtin the interpreter may answer inline ([`Intrinsic`]).
    pub const fn as_intrinsic(mut self, intrinsic: Intrinsic) -> Self {
        self.intrinsic = Some(intrinsic);
        self
    }

    /// Supplies the implementation to use when calling this native from a trace.
    pub const fn with_trace(mut self, trace: TraceFn) -> Self {
        self.trace = Some(trace);
        self
    }

    /// Supplies the fused string-plan implementation for this native builtin.
    pub const fn with_trace_plan(mut self, plan: TracePlan) -> Self {
        self.trace_plan = Some(plan);
        self
    }

    /// Offers a fused increment for `__missing__` with a builtin zero default.
    pub const fn with_dict_increment(mut self, increment: DictIncrement) -> Self {
        self.dict_increment = Some(increment);
        self
    }

    /// Marks a dict subclass's `__setitem__` whose overwrite of a present key is dict's
    /// ([`MethodDef::dict_overwrite`]).
    pub const fn with_dict_overwrite(mut self) -> Self {
        self.dict_overwrite = true;
        self
    }

    /// Supplies the probe of the trace body ([`ProbeFn`]).
    pub const fn with_probe(mut self, probe: ProbeFn) -> Self {
        self.probe = Some(probe);
        self
    }

    /// Supplies the entries for a JS call whose result nothing reads ([`JsVoid`]).
    pub const fn with_js_void(mut self, void: &'static JsVoid) -> Self {
        self.js_void = Some(void);
        self
    }

    /// Supplies the typed entry compiled code calls directly ([`MethodDef::sig`]).
    pub const fn with_sig(mut self, sig: &'static crate::NativeSig) -> Self {
        self.sig = Some(sig);
        self
    }

    /// Offers an allocation-free interpreter entry ([`TypedWindow`]) for a definition
    /// whose behavior does not depend on the receiver.
    pub const fn with_typed_window(mut self, window: &'static TypedWindow) -> Self {
        self.typed_window = Some(window);
        self
    }

    /// Marks a JavaScript prototype method that takes `this` first ([`MethodDef::js_receiver`]).
    pub const fn with_js_receiver(mut self) -> Self {
        self.js_receiver = true;
        self
    }

    /// The same `__init__` entry, callable with a receiver as an ES5 constructor
    /// ([`MethodDef::js_es5_init`]); it also takes `this` first.
    pub const fn with_js_es5_init(mut self) -> Self {
        self.js_receiver = true;
        self.js_es5_init = true;
        self
    }

    /// Declares the boxed body a leaf with at most `effects` ([`MethodDef::leaf`]): without
    /// `CALLBACKS` it runs no Python (no conversion protocol such as `__index__`, `__eq__` or
    /// `__hash__` of an argument, no callback), inspects no frame and, without `YIELDS`,
    /// keeps the GIL. A collection it causes only queues finalizers, which run at the next
    /// safe point. With `CALLBACKS` the body may run Python (a native standing for Python
    /// source, reading attributes through the protocol): compiled code calls it directly
    /// only where it may expose the frame (inline depth 0, every cell published), with the
    /// effects of any Python code. A wrong declaration is a miscompile.
    ///
    /// # Panics
    /// At compile time, for `CALLBACKS` without `THROWS`.
    pub const fn as_leaf(self, effects: crate::SigEffects) -> Self {
        self.as_leaf_when(effects, &[])
    }

    /// Declares the boxed body a leaf with at most `effects` for calls whose positional
    /// arguments are of the kinds `args` lists ([`crate::LeafArg`]: an in-range immediate
    /// int, a number, an exact `str`, a short exact `bytes`, anything), as [`Self::as_leaf`]
    /// does for all arguments. Compiled code guards the kinds; other calls stay generic.
    ///
    /// # Panics
    /// At compile time, for `CALLBACKS` without `THROWS`.
    pub const fn as_leaf_when(mut self, effects: crate::SigEffects, args: &'static [crate::LeafArg]) -> Self {
        assert!(
            !effects.contains(crate::SigEffects::CALLBACKS)
                || effects.contains(crate::SigEffects::THROWS),
            "a leaf with callbacks must also declare THROWS"
        );
        self.leaf = Some(crate::Leaf { effects, args });
        self
    }

    /// Marks a method whose descriptor accepts any receiver ([`MethodDef::any_receiver`]).
    pub const fn with_any_receiver(mut self) -> Self {
        self.any_receiver = true;
        self
    }

    /// The same entry with the JavaScript `length` `length` ([`MethodDef::js_length`]).
    pub const fn with_js_length(mut self, length: u16) -> Self {
        self.js_length = Some(length);
        self
    }

    /// The same entry carrying `data` for its shared body ([`MethodDef::data`]).
    pub const fn with_data(mut self, data: usize) -> Self {
        self.data = data;
        self
    }

    /// An attribute whose accessors are shared bodies ([`MethodKind::ForeignGetSet`]).
    pub const fn foreign_getset(
        name: &'static str,
        get: ForeignGetterFn,
        set: ForeignSetterFn,
    ) -> Self {
        Self::with_kind(name, MethodKind::ForeignGetSet(get, set))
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
        self.shared().immediate_type(value)
    }

    /// The type of a value in a running ABI thread, without a runtime load for heap values.
    ///
    /// # Safety
    /// `th` is live, linked to a bootstrapped runtime and running under its interpreter's GIL.
    #[inline(always)]
    pub unsafe fn type_of_thread(th: *const abi::Thread, value: Value) -> Gc<Type> {
        if let Some(object) = object_of(value) {
            return header_type(object);
        }
        // SAFETY: the ABI link points to the stable shared object runtime at the interpreter's
        // start (or directly at the shared runtime for a standalone object embedder).
        let shared = unsafe { &*(*th).interpreter().cast::<crate::runtime::RtShared>() };
        shared.immediate_type(value)
    }

    /// `type(value).__name__`, for error messages.
    #[inline]
    pub fn type_name(&self, value: Value) -> TypeName {
        TypeName(self.type_of(value))
    }

    /// The type of a bad argument as Argument Clinic's errors name it (`_PyArg_BadArgument`).
    ///
    /// That is `type(value).__name__`, except `None` for `None` itself: `__format__()
    /// argument must be str, not None`.
    #[inline]
    pub fn arg_type_name(&self, value: Value) -> ArgTypeName {
        ArgTypeName((!value.is_none()).then(|| self.type_of(value)))
    }

    /// True when `type(value)` is exactly the builtin `builtin`.
    #[inline]
    pub fn is_exact(&self, value: Value, builtin: BuiltinType) -> bool {
        self.type_of(value).builtin.get() == Some(builtin)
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
        let next = &mut self.shared.get_mut().next_type_version;
        let version = *next;
        if version == 0 || version == u32::MAX {
            cold_path();
            *next = 0;
            return 0;
        }
        *next = version + 1;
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
        &ty.native_data,
        &ty.shared_keys,
        &ty.js_prototype,
    ] {
        cell.set_immediate(Value::UNBOUND);
    }
    for cell in &ty.slots {
        cell.set_immediate(Value::MISSING);
    }
    ty.builtin.set(None);
    ty.inline_capacity.set(0);
    ty.js_computed_fields.set(0);
    ty.js_private_fields.set(0);
    ty.js_native_expando.set(false);
    ty.js_ordinary_mro_version.set(0);
    ty.shared_key_bloom.set(0);
    ty.shared_symbol_slots.set(0);
    ty.iternext.set(None);
    ty.iternext_into.set(None);
    ty.iternext_fast.set(None);
    ty.lock_enter.set(None);
    ty.c_sizes.set(None);
    ty.c_flags.set(None);
    ty.c_base.set(None);
    ty.c_number_absent.set(0);
    ty.native_heap.set(false);
}

impl crate::runtime::RtShared {
    /// The Python type of a value of this interpreter.
    #[inline]
    pub fn type_of(&self, value: Value) -> Gc<Type> {
        object_of(value).map_or_else(|| self.immediate_type(value), header_type)
    }

    #[inline]
    fn immediate_type(&self, value: Value) -> Gc<Type> {
        // Off the heap-receiver path that cached attribute and call hits inline: placed out of
        // their hot code (a compare chain with 64-bit constants in every handler).
        cold_path();
        // Plain tests rather than a `kind()` decode and the checked `ty`: cached attribute
        // hits inline this, and no panic path means no stack frame for them.
        let builtin = if value.is_float() {
            BuiltinType::Float
        } else if value.is_int() {
            BuiltinType::Int
        } else if value.is_bool() {
            BuiltinType::Bool
        } else if value.is_none() {
            BuiltinType::NoneType
        } else if value.is_ellipsis() {
            BuiltinType::Ellipsis
        } else if value.is_undefined() {
            BuiltinType::UndefinedType
        } else {
            // `--gc-verify` poisons the dead temporaries the collector clears: a read of one
            // is a liveness bug (a collection with a stale published `pc`), trapped here in
            // debug builds (release keeps this function free of panic paths).
            debug_assert!(
                !value.is_cleared(),
                "a register the collector cleared as dead was read"
            );
            debug_assert!(
                value.is_not_implemented(),
                "internal marker {value:?} reached type_of"
            );
            BuiltinType::NotImplementedType
        };
        // SAFETY: a value exists only once the runtime is bootstrapped (bootstrap allocates
        // every builtin type before it creates any object or asks for a type).
        unsafe { self.ty_unchecked(builtin) }
    }
}
