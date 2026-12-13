//! Describes and bootstraps the builtin types.
//!
//! The builtin types: their identities ([`BuiltinType`]), static descriptions
//! ([`BuiltinSpec`]), the runtime's table of their type objects ([`BuiltinTypes`]), and the
//! two-phase bootstrap that creates them ([`Rt::bootstrap`]).
//!
//! `type`, `object`, `str`, `tuple` and `dict` need one another: a type's name is a `str`,
//! its MRO a `tuple`, its namespace a `dict`, and each of those is an instance of a type.
//! Bootstrap therefore runs in two phases:
//!
//! 1. **Allocate.** Every builtin type object is allocated empty, with its metaclass, family,
//!    flags and `__base__` taken from [`BuiltinSpec`]. Nothing else is needed for this, so
//!    the phase depends on no type module.
//! 2. **Fill.** Each type module's `init` registers its storage families with the collector,
//!    sets the instance layout of the types it implements, records their method tables and
//!    creates its singletons; the interned-name table is built as soon as strings work; the
//!    types implementer's `typeops::init` runs last and turns all of it into names, MROs,
//!    namespaces, slot tables and versions.

use abi::{ObjKind, Value};

use crate::error::PyResult;
use crate::layout::Gc;
use crate::names::Name;
use crate::runtime::Rt;
use crate::typeobj::{InstanceLayout, MethodDef, Type, TypeFlags};
use crate::{
    bytes, complex, descr, dict, exceptions, float, instance, int, intern, list, range, seqiter,
    set, slice, string, tuple, typeops, weakref,
};

/// The static description of a builtin type.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinSpec {
    /// `__name__`.
    pub name: &'static str,
    /// Storage family of instances (and of subclass instances).
    pub kind: ObjKind,
    /// `__bases__`, solid base first; empty only for `object`.
    pub bases: &'static [BuiltinType],
    /// Flags set on this type itself; [`TypeFlags::INHERITED`] bits of the bases are added
    /// at bootstrap, and every builtin type is [`TypeFlags::IMMUTABLE`].
    pub flags: TypeFlags,
}

macro_rules! builtin_types {
    ($($id:ident = $name:literal, $kind:ident, [$($base:ident),*], [$($flag:ident),*];)*) => {
        /// The builtin types the runtime creates at bootstrap, in an order where every base
        /// precedes its subclasses.
        #[repr(u8)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum BuiltinType {
            $(
                #[doc = concat!("`", $name, "`")]
                $id,
            )*
        }

        impl BuiltinType {
            /// Every builtin type, bases first.
            pub const ALL: &'static [Self] = &[$(Self::$id,)*];
            /// Number of builtin types.
            pub const COUNT: usize = Self::ALL.len();

            /// The static description.
            #[inline]
            pub const fn spec(self) -> &'static BuiltinSpec {
                &SPECS[self as usize]
            }
        }

        static SPECS: [BuiltinSpec; BuiltinType::COUNT] = [
            $(
                BuiltinSpec {
                    name: $name,
                    kind: ObjKind::$kind,
                    bases: &[$(BuiltinType::$base),*],
                    flags: TypeFlags::NONE$(.union(TypeFlags::$flag))*,
                },
            )*
        ];
    };
}

builtin_types! {
    Object = "object", Instance, [], [BASE_TYPE];
    Type = "type", Type, [Object], [BASE_TYPE, TYPE_SUBCLASS, SUPPORTS_WEAKREF];
    Int = "int", BigInt, [Object], [BASE_TYPE, INT_SUBCLASS];
    Bool = "bool", BigInt, [Int], [];
    Float = "float", Instance, [Object], [BASE_TYPE, FLOAT_SUBCLASS];
    Complex = "complex", Instance, [Object], [BASE_TYPE];
    Str = "str", Str, [Object], [BASE_TYPE, STR_SUBCLASS];
    Bytes = "bytes", Bytes, [Object], [BASE_TYPE, BYTES_SUBCLASS];
    ByteArray = "bytearray", ByteArray, [Object], [BASE_TYPE, BYTEARRAY_SUBCLASS];
    MemoryView = "memoryview", Native, [Object], [SEQUENCE, SUPPORTS_WEAKREF];
    List = "list", List, [Object], [BASE_TYPE, SEQUENCE, LIST_SUBCLASS];
    Tuple = "tuple", Tuple, [Object], [BASE_TYPE, SEQUENCE, TUPLE_SUBCLASS];
    Dict = "dict", Dict, [Object], [BASE_TYPE, MAPPING, DICT_SUBCLASS];
    Set = "set", Set, [Object], [BASE_TYPE, SET_SUBCLASS, SUPPORTS_WEAKREF];
    FrozenSet = "frozenset", FrozenSet, [Object], [BASE_TYPE, FROZENSET_SUBCLASS, SUPPORTS_WEAKREF];
    FrozenDict = "frozendict", FrozenDict, [Object], [BASE_TYPE, MAPPING, FROZENDICT_SUBCLASS];
    Range = "range", Range, [Object], [SEQUENCE];
    Slice = "slice", Slice, [Object], [];
    NoneType = "NoneType", Instance, [Object], [];
    NotImplementedType = "NotImplementedType", Instance, [Object], [];
    Ellipsis = "ellipsis", Instance, [Object], [];
    UndefinedType = "UndefinedType", Instance, [Object], [];
    Function = "function", Function, [Object], [METHOD_DESCRIPTOR, SUPPORTS_WEAKREF];
    BuiltinFunction = "builtin_function_or_method", NativeFunction, [Object], [SUPPORTS_WEAKREF];
    Method = "method", BoundMethod, [Object], [SUPPORTS_WEAKREF];
    MethodDescriptor = "method_descriptor", NativeFunction, [Object], [METHOD_DESCRIPTOR];
    ClassMethodDescriptor = "classmethod_descriptor", NativeFunction, [Object], [];
    WrapperDescriptor = "wrapper_descriptor", NativeFunction, [Object], [METHOD_DESCRIPTOR];
    MethodWrapper = "method-wrapper", BoundMethod, [Object], [];
    GetSetDescriptor = "getset_descriptor", NativeFunction, [Object], [];
    MemberDescriptor = "member_descriptor", Instance, [Object], [];
    ClassMethod = "classmethod", Instance, [Object], [BASE_TYPE];
    StaticMethod = "staticmethod", Instance, [Object], [BASE_TYPE];
    Property = "property", Instance, [Object], [BASE_TYPE];
    Super = "super", Instance, [Object], [BASE_TYPE];
    Cell = "cell", Cell, [Object], [];
    Code = "code", Code, [Object], [SUPPORTS_WEAKREF];
    Module = "module", Module, [Object], [BASE_TYPE, SUPPORTS_WEAKREF];
    MappingProxy = "mappingproxy", Instance, [Object], [MAPPING];
    ListIterator = "list_iterator", SeqIter, [Object], [];
    ListReverseIterator = "list_reverseiterator", SeqIter, [Object], [];
    TupleIterator = "tuple_iterator", SeqIter, [Object], [];
    StrAsciiIterator = "str_ascii_iterator", SeqIter, [Object], [];
    StrIterator = "str_iterator", SeqIter, [Object], [];
    BytesIterator = "bytes_iterator", SeqIter, [Object], [];
    ByteArrayIterator = "bytearray_iterator", SeqIter, [Object], [];
    SeqIterator = "iterator", SeqIter, [Object], [];
    CallableIterator = "callable_iterator", Instance, [Object], [];
    RangeIterator = "range_iterator", RangeIter, [Object], [];
    LongRangeIterator = "longrange_iterator", RangeIter, [Object], [];
    DictKeys = "dict_keys", Instance, [Object], [];
    DictValues = "dict_values", Instance, [Object], [];
    DictItems = "dict_items", Instance, [Object], [];
    DictKeyIterator = "dict_keyiterator", DictIter, [Object], [];
    DictValueIterator = "dict_valueiterator", DictIter, [Object], [];
    DictItemIterator = "dict_itemiterator", DictIter, [Object], [];
    DictReverseKeyIterator = "dict_reversekeyiterator", DictIter, [Object], [];
    DictReverseValueIterator = "dict_reversevalueiterator", DictIter, [Object], [];
    DictReverseItemIterator = "dict_reverseitemiterator", DictIter, [Object], [];
    SetIterator = "set_iterator", SetIter, [Object], [];
    Generator = "generator", Generator, [Object], [SUPPORTS_WEAKREF];
    Coroutine = "coroutine", Coroutine, [Object], [SUPPORTS_WEAKREF];
    AsyncGenerator = "async_generator", AsyncGenerator, [Object], [SUPPORTS_WEAKREF];
    BaseException = "BaseException", Exception, [Object], [BASE_TYPE, BASE_EXC_SUBCLASS];
    Exception = "Exception", Exception, [BaseException], [BASE_TYPE];
    BaseExceptionGroup = "BaseExceptionGroup", Exception, [BaseException], [BASE_TYPE];
    ExceptionGroup = "ExceptionGroup", Exception, [BaseExceptionGroup, Exception], [BASE_TYPE];
    GeneratorExit = "GeneratorExit", Exception, [BaseException], [BASE_TYPE];
    KeyboardInterrupt = "KeyboardInterrupt", Exception, [BaseException], [BASE_TYPE];
    SystemExit = "SystemExit", Exception, [BaseException], [BASE_TYPE];
    ArithmeticError = "ArithmeticError", Exception, [Exception], [BASE_TYPE];
    FloatingPointError = "FloatingPointError", Exception, [ArithmeticError], [BASE_TYPE];
    OverflowError = "OverflowError", Exception, [ArithmeticError], [BASE_TYPE];
    ZeroDivisionError = "ZeroDivisionError", Exception, [ArithmeticError], [BASE_TYPE];
    AssertionError = "AssertionError", Exception, [Exception], [BASE_TYPE];
    AttributeError = "AttributeError", Exception, [Exception], [BASE_TYPE];
    BufferError = "BufferError", Exception, [Exception], [BASE_TYPE];
    EOFError = "EOFError", Exception, [Exception], [BASE_TYPE];
    ImportError = "ImportError", Exception, [Exception], [BASE_TYPE];
    ImportCycleError = "ImportCycleError", Exception, [ImportError], [BASE_TYPE];
    ModuleNotFoundError = "ModuleNotFoundError", Exception, [ImportError], [BASE_TYPE];
    LookupError = "LookupError", Exception, [Exception], [BASE_TYPE];
    IndexError = "IndexError", Exception, [LookupError], [BASE_TYPE];
    KeyError = "KeyError", Exception, [LookupError], [BASE_TYPE];
    MemoryError = "MemoryError", Exception, [Exception], [BASE_TYPE];
    NameError = "NameError", Exception, [Exception], [BASE_TYPE];
    UnboundLocalError = "UnboundLocalError", Exception, [NameError], [BASE_TYPE];
    OSError = "OSError", Exception, [Exception], [BASE_TYPE];
    BlockingIOError = "BlockingIOError", Exception, [OSError], [BASE_TYPE];
    ChildProcessError = "ChildProcessError", Exception, [OSError], [BASE_TYPE];
    ConnectionError = "ConnectionError", Exception, [OSError], [BASE_TYPE];
    BrokenPipeError = "BrokenPipeError", Exception, [ConnectionError], [BASE_TYPE];
    ConnectionAbortedError = "ConnectionAbortedError", Exception, [ConnectionError], [BASE_TYPE];
    ConnectionRefusedError = "ConnectionRefusedError", Exception, [ConnectionError], [BASE_TYPE];
    ConnectionResetError = "ConnectionResetError", Exception, [ConnectionError], [BASE_TYPE];
    FileExistsError = "FileExistsError", Exception, [OSError], [BASE_TYPE];
    FileNotFoundError = "FileNotFoundError", Exception, [OSError], [BASE_TYPE];
    InterruptedError = "InterruptedError", Exception, [OSError], [BASE_TYPE];
    IsADirectoryError = "IsADirectoryError", Exception, [OSError], [BASE_TYPE];
    NotADirectoryError = "NotADirectoryError", Exception, [OSError], [BASE_TYPE];
    PermissionError = "PermissionError", Exception, [OSError], [BASE_TYPE];
    ProcessLookupError = "ProcessLookupError", Exception, [OSError], [BASE_TYPE];
    TimeoutError = "TimeoutError", Exception, [OSError], [BASE_TYPE];
    ReferenceError = "ReferenceError", Exception, [Exception], [BASE_TYPE];
    RuntimeError = "RuntimeError", Exception, [Exception], [BASE_TYPE];
    NotImplementedError = "NotImplementedError", Exception, [RuntimeError], [BASE_TYPE];
    PythonFinalizationError = "PythonFinalizationError", Exception, [RuntimeError], [BASE_TYPE];
    RecursionError = "RecursionError", Exception, [RuntimeError], [BASE_TYPE];
    StopAsyncIteration = "StopAsyncIteration", Exception, [Exception], [BASE_TYPE];
    StopIteration = "StopIteration", Exception, [Exception], [BASE_TYPE];
    SyntaxError = "SyntaxError", Exception, [Exception], [BASE_TYPE];
    IndentationError = "IndentationError", Exception, [SyntaxError], [BASE_TYPE];
    TabError = "TabError", Exception, [IndentationError], [BASE_TYPE];
    IncompleteInputError = "_IncompleteInputError", Exception, [SyntaxError], [BASE_TYPE];
    SystemError = "SystemError", Exception, [Exception], [BASE_TYPE];
    TypeError = "TypeError", Exception, [Exception], [BASE_TYPE];
    ValueError = "ValueError", Exception, [Exception], [BASE_TYPE];
    UnicodeError = "UnicodeError", Exception, [ValueError], [BASE_TYPE];
    UnicodeDecodeError = "UnicodeDecodeError", Exception, [UnicodeError], [BASE_TYPE];
    UnicodeEncodeError = "UnicodeEncodeError", Exception, [UnicodeError], [BASE_TYPE];
    UnicodeTranslateError = "UnicodeTranslateError", Exception, [UnicodeError], [BASE_TYPE];
    Warning = "Warning", Exception, [Exception], [BASE_TYPE];
    BytesWarning = "BytesWarning", Exception, [Warning], [BASE_TYPE];
    DeprecationWarning = "DeprecationWarning", Exception, [Warning], [BASE_TYPE];
    EncodingWarning = "EncodingWarning", Exception, [Warning], [BASE_TYPE];
    FutureWarning = "FutureWarning", Exception, [Warning], [BASE_TYPE];
    ImportWarning = "ImportWarning", Exception, [Warning], [BASE_TYPE];
    PendingDeprecationWarning = "PendingDeprecationWarning", Exception, [Warning], [BASE_TYPE];
    ResourceWarning = "ResourceWarning", Exception, [Warning], [BASE_TYPE];
    RuntimeWarning = "RuntimeWarning", Exception, [Warning], [BASE_TYPE];
    SyntaxWarning = "SyntaxWarning", Exception, [Warning], [BASE_TYPE];
    UnicodeWarning = "UnicodeWarning", Exception, [Warning], [BASE_TYPE];
    UserWarning = "UserWarning", Exception, [Warning], [BASE_TYPE];
}

// Bootstrap and flag inheritance walk `ALL` in order, so every base must come first.
const _: () = {
    let mut index = 0;
    while index < BuiltinType::COUNT {
        let bases = SPECS[index].bases;
        let mut base = 0;
        while base < bases.len() {
            assert!(
                (bases[base] as usize) < index,
                "a builtin type precedes one of its bases"
            );
            base += 1;
        }
        assert!(!bases.is_empty() || index == 0, "only `object` has no base");
        index += 1;
    }
};

impl BuiltinType {
    /// The builtin whose exact instances of `family` get a dedicated value tag (V2):
    /// `str`, `list`, `dict`, `tuple`, `int` (big ints) and `function`.
    #[inline(always)]
    pub const fn exact_for_family(family: ObjKind) -> Option<Self> {
        match family {
            ObjKind::Str => Some(Self::Str),
            ObjKind::List => Some(Self::List),
            ObjKind::Dict => Some(Self::Dict),
            ObjKind::Tuple => Some(Self::Tuple),
            ObjKind::BigInt => Some(Self::Int),
            ObjKind::Function => Some(Self::Function),
            _ => None,
        }
    }
}

/// The runtime's builtin type objects, indexed by [`BuiltinType`].
pub struct BuiltinTypes([Option<Gc<Type>>; BuiltinType::COUNT]);

impl BuiltinTypes {
    /// The table before bootstrap: no type allocated.
    pub(crate) const EMPTY: Self = Self([None; BuiltinType::COUNT]);

    /// The table by [`BuiltinType`] index, for a heap image (ADR 0213).
    pub(crate) const fn slots(&self) -> &[Option<Gc<Type>>; BuiltinType::COUNT] {
        &self.0
    }

    /// [`Self::slots`], to restore.
    pub(crate) const fn image_slots(&mut self) -> &mut [Option<Gc<Type>>; BuiltinType::COUNT] {
        &mut self.0
    }

    /// Every allocated builtin type object; the GC roots this table holds.
    pub(crate) fn iter(&self) -> impl Iterator<Item = Gc<Type>> + '_ {
        self.0.iter().flatten().copied()
    }
}

impl Rt {
    /// The type object of `builtin`.
    ///
    /// # Panics
    /// Before [`Rt::bootstrap`] has allocated it.
    #[inline(always)]
    pub fn ty(&self, builtin: BuiltinType) -> Gc<Type> {
        self.shared.get().types.0[builtin as usize].unwrap_or_else(|| unallocated(builtin))
    }

    /// [`Rt::ty`] without the bootstrap check, for interpreter fast paths whose only other
    /// work is a few compares (no outlined panic, so no stack frame).
    ///
    /// # Safety
    /// [`Rt::bootstrap`] has completed on this runtime (it allocates every builtin type).
    #[inline(always)]
    pub unsafe fn ty_unchecked(&self, builtin: BuiltinType) -> Gc<Type> {
        // SAFETY: the caller guarantees bootstrap populated the shared type table.
        unsafe { self.shared().ty_unchecked(builtin) }
    }

    /// The method table a module recorded for `builtin` during bootstrap (empty if none).
    #[inline]
    pub const fn builtin_methods(&self, builtin: BuiltinType) -> &'static [MethodDef] {
        self.shared.get().builtin_methods[builtin as usize]
    }

    /// Records the method table of `builtin`; each module calls this from its `init` for the
    /// types it implements, and `typeops::init` installs the tables.
    pub const fn set_builtin_methods(
        &mut self,
        builtin: BuiltinType,
        methods: &'static [MethodDef],
    ) {
        self.shared.get_mut().builtin_methods[builtin as usize] = methods;
    }

    /// Sets the instance layout of `builtin`: modules call this from `init` for the types
    /// they implement (family fixed by [`BuiltinSpec::kind`], fields, basic size).
    pub fn set_builtin_layout(&mut self, builtin: BuiltinType, layout: InstanceLayout) {
        debug_assert!(
            layout.kind == Some(builtin.spec().kind),
            "{builtin:?} changes family"
        );
        self.ty(builtin).layout.set(layout);
    }

    /// The interned `str` for `name`.
    #[inline(always)]
    pub const fn name(&self, name: Name) -> Value {
        self.shared().name(name)
    }

    /// Creates every builtin type, then lets each module fill its own; see the module docs.
    ///
    /// Call once, after the collector's root source can reach this runtime (the runtime must
    /// not move afterwards). On error the runtime is unusable.
    pub fn bootstrap(&mut self) -> PyResult<()> {
        self.register_kind::<Type>();
        self.allocate_builtin_types()?;

        string::init(self)?;
        self.intern_names()?;
        tuple::init(self)?;
        dict::init(self)?;
        list::init(self)?;
        set::init(self)?;
        range::init(self)?;
        slice::init(self)?;
        seqiter::init(self)?;
        bytes::init(self)?;
        int::init(self)?;
        float::init(self)?;
        complex::init(self)?;
        instance::init(self)?;
        crate::native::init(self);
        crate::buffer::init(self)?;
        descr::init(self)?;
        exceptions::init(self)?;
        weakref::init(self)?;
        typeops::init(self)
    }

    /// Phase 1: allocates `type`, then every other builtin type object, empty.
    fn allocate_builtin_types(&mut self) -> PyResult<()> {
        let metatype = self.alloc_metatype()?;
        self.shared.get_mut().types.0[BuiltinType::Type as usize] = Some(metatype);
        for &builtin in BuiltinType::ALL {
            let ty = if let Some(ty) = self.shared.get_mut().types.0[builtin as usize] {
                ty
            } else {
                let ty = self.alloc_type(metatype)?;
                self.shared.get_mut().types.0[builtin as usize] = Some(ty);
                ty
            };
            let spec = builtin.spec();
            let mut flags = spec.flags.union(TypeFlags::IMMUTABLE);
            for &base in spec.bases {
                flags = flags.union(self.ty(base).flags().intersection(TypeFlags::INHERITED));
            }
            ty.flags.set(flags);
            ty.layout.set(InstanceLayout::family(spec.kind));
            ty.builtin.set(Some(builtin));
            ty.base.set(spec.bases.first().map(|&base| self.ty(base)));
            self.barrier(ty);
        }
        Ok(())
    }

    /// Fills the interned-name table; runs as soon as `str` works.
    fn intern_names(&mut self) -> PyResult<()> {
        for &name in Name::ALL {
            let value = intern::intern_static(self, name.as_str())?;
            if let Some(&slot) = crate::Slot::ALL.get(name as usize) {
                Gc::<string::Str>::exact(value).expect("interned name").mark_slot(slot);
            }
            self.shared.get_mut().names[name as usize] = value;
        }
        Ok(())
    }
}

/// Reports a builtin type used before bootstrap allocated it: an interpreter bug.
#[cold]
#[inline(never)]
fn unallocated(builtin: BuiltinType) -> ! {
    panic!("builtin type {builtin:?} used before bootstrap")
}

impl crate::runtime::RtShared {
    /// The interned `str` for `name`.
    #[inline(always)]
    pub const fn name(&self, name: Name) -> Value {
        self.names[name as usize]
    }

    /// [`Rt::ty`] without the bootstrap check, for interpreter fast paths whose only other
    /// work is a few compares (no outlined panic, so no stack frame).
    ///
    /// # Safety
    /// [`Rt::bootstrap`] has completed on this runtime (it allocates every builtin type).
    #[inline(always)]
    pub unsafe fn ty_unchecked(&self, builtin: BuiltinType) -> Gc<Type> {
        let ty = self.types.0[builtin as usize];
        debug_assert!(
            ty.is_some(),
            "builtin type {builtin:?} used before bootstrap"
        );
        // SAFETY: the caller guarantees bootstrap ran, which fills every entry.
        unsafe { ty.unwrap_unchecked() }
    }
}
