//! [`GcHeader`]: the 16-byte header at the start of every heap object (PLAN.md §2.3).
//!
//! ```text
//! offset 0   ty      *mut OpaqueType   the Python type (defined by the `objects` crate)
//! offset 8   gc      GcFlags           mark / old / remembered / watch / finalized
//! offset 9   kind    ObjKind           scanner family: which trace function to run
//! offset 10  layout  u16               size or layout class
//! offset 12  aux     u32               type-local flags or a compact shape index
//! ```

use core::marker::{PhantomData, PhantomPinned};
use core::mem::offset_of;

use crate::value::Kind;

/// Stand-in for the `objects` crate's type object, so the header can point at it without a
/// dependency cycle. Never constructed; only `*mut OpaqueType` exists, cast to the real type.
#[repr(C)]
pub struct OpaqueType {
    _opaque: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// The collector's per-object state bits, stored in the header's `gc` byte.
///
/// Arm64 barriers test [`GcFlags::WATCH`] with one `ldrb` + `tbnz` at
/// [`GcHeader::GC_OFFSET`] (report 04 §4.4).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Hash)]
pub struct GcFlags(u8);

impl GcFlags {
    /// No bits set: the state of a freshly allocated object.
    pub const EMPTY: Self = Self(0);
    /// Stores into this owner must take the barrier slow path. Set whenever the owner is old
    /// and not remembered, or black in an active major mark; false positives are safe.
    pub const WATCH: Self = Self(1 << 0);
    /// Survived a minor collection; promoted in place.
    pub const OLD: Self = Self(1 << 1);
    /// Old owner already recorded in the remembered set since the last minor collection.
    pub const REMEMBERED: Self = Self(1 << 2);
    /// `__del__` has run; Python finalizers run at most once per object.
    pub const FINALIZED: Self = Self(1 << 3);
    /// Found reachable during the current collection cycle.
    pub const MARK: Self = Self(1 << 4);

    /// Its registered finalizer would do nothing in the current state. Cleared before
    /// the resource is reopened or a different finalizer takes over.
    pub const INERT_FINALIZER: Self = Self(1 << 5);
    /// The constructor certified that there are no traced fields besides the type pointer.
    pub const NO_FIELDS: Self = Self(1 << 6);
    /// This young arena object promotes on its next ordinary minor mark.
    pub const AGED: Self = Self(1 << 7);


    /// Flags from a raw `gc` byte.
    #[inline(always)]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// The raw `gc` byte.
    #[inline(always)]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// True when every bit of `flags` is set in `self`.
    #[inline(always)]
    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }

    /// `self` with every bit of `flags` set.
    #[inline(always)]
    pub const fn with(self, flags: Self) -> Self {
        Self(self.0 | flags.0)
    }

    /// `self` with every bit of `flags` cleared.
    #[inline(always)]
    pub const fn without(self, flags: Self) -> Self {
        Self(self.0 & !flags.0)
    }
}

/// Scanner family of a heap object: which layout it has, and so which trace function the
/// collector runs on it. Chosen at allocation and never changed.
///
/// `ObjKind` describes storage; the [`Value`](crate::Value) tag describes exactness. The
/// dedicated value kinds ([`Kind::Str`], [`Kind::List`], [`Kind::Dict`], [`Kind::Tuple`],
/// [`Kind::BigInt`], [`Kind::Func`]) are only for objects whose type is exactly that builtin,
/// and such an object always has the matching family here
/// ([`ObjKind::exact_value_kind`]). Every other object is tagged [`Kind::Obj`], whatever its
/// family: an instance of `class S(str)` keeps the [`ObjKind::Str`] storage but is `Obj`, as
/// are all families without a dedicated tag (types, modules, sets, ...).
///
/// Discriminants start at 1 so a zeroed header is never a valid family. Values up to 255
/// are free for new families.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ObjKind {
    /// `str`: hash, length, width state and inline code units.
    Str = 1,
    /// `bytes`: hash, length and inline bytes.
    Bytes = 2,
    /// `int` outside the immediate range: sign and limbs.
    BigInt = 3,
    /// `list`: length, capacity and an owned item buffer.
    List = 4,
    /// `tuple`: length and inline items.
    Tuple = 5,
    /// `dict`: compact ordered index table and entries.
    Dict = 6,
    /// `set`: open-addressed `{hash, key}` table.
    Set = 7,
    /// `frozenset`: the `set` table, immutable after construction.
    FrozenSet = 8,
    /// `range`: start, stop and step.
    Range = 9,
    /// `slice`: start, stop and step values.
    Slice = 10,
    /// Closure cell holding one value, possibly `Unbound`.
    Cell = 11,
    /// Python function: code, globals, defaults, closure.
    Function = 12,
    /// Function implemented in Rust (builtins and native modules).
    NativeFunction = 13,
    /// Method bound to a receiver.
    BoundMethod = 14,
    /// Code object: bytecode, constants, caches and exception table.
    Code = 15,
    /// Type object: version, MRO, namespace and slot table.
    Type = 16,
    /// Instance of a user class with no builtin storage base.
    Instance = 17,
    /// Module: namespace dict.
    Module = 18,
    /// Generator: saved frame slots and resume state.
    Generator = 19,
    /// Coroutine: saved frame slots and resume state.
    Coroutine = 20,
    /// Async generator: saved frame slots and resume state.
    AsyncGenerator = 21,
    /// Instance of `BaseException` or a subclass: args, traceback, cause, context.
    Exception = 22,
    /// Index-walking iterator over a sequence (list, tuple, str, bytes).
    SeqIter = 23,
    /// Iterator over a `range`.
    RangeIter = 24,
    /// Iterator over a dict's keys, values or items.
    DictIter = 25,
    /// Iterator over a `set` or `frozenset`.
    SetIter = 26,
    /// `bytearray`: a mutable byte buffer whose storage lives outside the heap.
    ByteArray = 27,
    /// Weak-reference storage (`weakref.ref`, proxies and `ref` subclasses): one untraced
    /// target word that the collector's weak sweep clears, plus a traced callback.
    WeakRef = 28,
    /// A native object owning Rust state or an external resource (`memoryview`, directory
    /// iterators, compiled regular expressions): its payload starts with a pointer to a static
    /// operations table that traces and releases it.
    Native = 29,
    /// Raw storage owned by another object (list items, dict tables, string builders): its
    /// contents are traced by the owner, never by itself. Allocated by
    /// `gc::Heap::alloc_buffer`; never boxed as a Python value.
    Buffer = 30,
    /// An immutable mapping (`frozendict`): the dict storage without mutation.
    FrozenDict = 31,
    /// A C extension instance's companion (`crates/capi`): holds the address of the C block
    /// (`PyObject` header + `tp_basicsize` payload) allocated outside the heap; its trace
    /// reports nothing (C references are refcounted).
    CObject = 32,
}

impl ObjKind {
    /// Every family, in discriminant order starting at 1.
    pub const ALL: [Self; 32] = [
        Self::Str,
        Self::Bytes,
        Self::BigInt,
        Self::List,
        Self::Tuple,
        Self::Dict,
        Self::Set,
        Self::FrozenSet,
        Self::Range,
        Self::Slice,
        Self::Cell,
        Self::Function,
        Self::NativeFunction,
        Self::BoundMethod,
        Self::Code,
        Self::Type,
        Self::Instance,
        Self::Module,
        Self::Generator,
        Self::Coroutine,
        Self::AsyncGenerator,
        Self::Exception,
        Self::SeqIter,
        Self::RangeIter,
        Self::DictIter,
        Self::SetIter,
        Self::ByteArray,
        Self::WeakRef,
        Self::Native,
        Self::Buffer,
        Self::FrozenDict,
        Self::CObject,
    ];

    /// The family with discriminant `byte`, or `None` if no family has it.
    #[inline]
    pub const fn from_u8(byte: u8) -> Option<Self> {
        match (byte as usize).checked_sub(1) {
            Some(index) if index < Self::ALL.len() => Some(Self::ALL[index]),
            _ => None,
        }
    }

    /// The value kind for an object of this family whose type is exactly the builtin:
    /// the dedicated tag where one exists, [`Kind::Obj`] otherwise.
    #[inline]
    pub const fn exact_value_kind(self) -> Kind {
        match self {
            Self::Str => Kind::Str,
            Self::List => Kind::List,
            Self::Dict => Kind::Dict,
            Self::Tuple => Kind::Tuple,
            Self::BigInt => Kind::BigInt,
            Self::Function => Kind::Func,
            _ => Kind::Obj,
        }
    }

    /// The family every value of a dedicated heap `kind` points at; `None` for
    /// [`Kind::Obj`] and the immediate kinds.
    #[inline]
    pub const fn for_exact_value_kind(kind: Kind) -> Option<Self> {
        match kind {
            Kind::Str => Some(Self::Str),
            Kind::List => Some(Self::List),
            Kind::Dict => Some(Self::Dict),
            Kind::Tuple => Some(Self::Tuple),
            Kind::BigInt => Some(Self::BigInt),
            Kind::Func => Some(Self::Function),
            _ => None,
        }
    }
}

/// The 16-byte header at the start of every heap object.
///
/// `kind` and `layout` are fixed at allocation. `ty` changes only through `__class__`
/// assignment, which the `objects` crate performs behind a write barrier. `aux` never hides
/// a pointer from the tracer.
#[repr(C, align(8))]
#[derive(Debug)]
pub struct GcHeader {
    ty: *mut OpaqueType,
    #[cfg(target_pointer_width = "32")]
    _pointer_padding: u32,
    gc: GcFlags,
    kind: ObjKind,
    layout: u16,
    aux: u32,
}

const _: () = assert!(size_of::<GcHeader>() == 16 && align_of::<GcHeader>() == 8);

impl GcHeader {
    /// Size of the header in bytes; object payloads start here.
    pub const SIZE: usize = size_of::<Self>();
    /// Byte offset of the type pointer.
    pub const TY_OFFSET: usize = offset_of!(Self, ty);
    /// Byte offset of the [`GcFlags`] byte, tested by barriers.
    pub const GC_OFFSET: usize = offset_of!(Self, gc);
    /// Byte offset of the [`ObjKind`] byte.
    pub const KIND_OFFSET: usize = offset_of!(Self, kind);
    /// Byte offset of the layout class.
    pub const LAYOUT_OFFSET: usize = offset_of!(Self, layout);
    /// Byte offset of the type-local `aux` word.
    pub const AUX_OFFSET: usize = offset_of!(Self, aux);

    /// A header for a new object with no GC flags set.
    #[inline(always)]
    pub const fn new(ty: *mut OpaqueType, kind: ObjKind, layout: u16, aux: u32) -> Self {
        Self {
            ty,
            #[cfg(target_pointer_width = "32")]
            _pointer_padding: 0,
            gc: GcFlags::EMPTY,
            kind,
            layout,
            aux,
        }
    }

    /// The object's Python type.
    #[inline(always)]
    pub const fn ty(&self) -> *mut OpaqueType {
        self.ty
    }

    /// Replaces the Python type (`__class__` assignment); the caller runs the write barrier.
    #[inline(always)]
    pub const fn set_ty(&mut self, ty: *mut OpaqueType) {
        self.ty = ty;
    }

    /// The scanner family.
    #[inline(always)]
    pub const fn kind(&self) -> ObjKind {
        self.kind
    }

    /// The collector state bits.
    #[inline(always)]
    pub const fn flags(&self) -> GcFlags {
        self.gc
    }

    /// Overwrites the collector state bits.
    #[inline(always)]
    pub const fn set_flags(&mut self, flags: GcFlags) {
        self.gc = flags;
    }

    /// The size or layout class chosen at allocation.
    #[inline(always)]
    pub const fn layout(&self) -> u16 {
        self.layout
    }

    /// The type-local tag: the high byte of the `layout` word, which no size or layout
    /// class uses (they fit the low byte). 0 at allocation.
    #[inline(always)]
    pub const fn tag(&self) -> u8 {
        (self.layout >> 8) as u8
    }

    /// Overwrites the type-local tag, leaving the layout class.
    #[inline(always)]
    pub const fn set_tag(&mut self, tag: u8) {
        self.layout = (self.layout & 0xFF) | ((tag as u16) << 8);
    }

    /// The type-local auxiliary word.
    #[inline(always)]
    pub const fn aux(&self) -> u32 {
        self.aux
    }

    /// Overwrites the type-local auxiliary word.
    #[inline(always)]
    pub const fn set_aux(&mut self, aux: u32) {
        self.aux = aux;
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::{null_mut, with_exposed_provenance_mut};

    use super::{GcFlags, GcHeader, ObjKind};
    use crate::value::Kind;

    #[test]
    fn header_is_16_bytes_with_fixed_offsets() {
        assert_eq!(GcHeader::SIZE, 16);
        assert_eq!(align_of::<GcHeader>(), 8);
        assert_eq!(GcHeader::TY_OFFSET, 0);
        assert_eq!(GcHeader::GC_OFFSET, 8);
        assert_eq!(GcHeader::KIND_OFFSET, 9);
        assert_eq!(GcHeader::LAYOUT_OFFSET, 10);
        assert_eq!(GcHeader::AUX_OFFSET, 12);
        assert_eq!(size_of::<GcFlags>(), 1);
        assert_eq!(size_of::<ObjKind>(), 1);
        assert_eq!(size_of::<Option<ObjKind>>(), 1);
    }

    #[test]
    fn header_accessors() {
        let ty = with_exposed_provenance_mut(0x1000);
        let mut header = GcHeader::new(ty, ObjKind::List, 3, u32::MAX);
        assert_eq!(header.ty(), ty);
        assert_eq!(header.kind(), ObjKind::List);
        assert_eq!(header.flags(), GcFlags::EMPTY);
        assert_eq!((header.layout(), header.aux()), (3, u32::MAX));

        header.set_ty(null_mut());
        header.set_flags(GcFlags::OLD.with(GcFlags::WATCH));
        header.set_aux(0);
        assert!(header.ty().is_null());
        assert_eq!(header.flags().bits(), 0b11);
        assert_eq!(header.aux(), 0);
        assert_eq!((header.kind(), header.layout()), (ObjKind::List, 3));
    }

    #[test]
    fn gc_flags_are_distinct_single_bits() {
        let all = [
            GcFlags::WATCH,
            GcFlags::OLD,
            GcFlags::REMEMBERED,
            GcFlags::FINALIZED,
            GcFlags::MARK,
            GcFlags::INERT_FINALIZER,
            GcFlags::NO_FIELDS,
            GcFlags::AGED,
        ];
        let mut union = GcFlags::EMPTY;
        for flag in all {
            assert_eq!(flag.bits().count_ones(), 1);
            assert!(!union.contains(flag));
            union = union.with(flag);
            assert!(union.contains(flag));
        }
        assert_eq!(union.bits(), u8::MAX);
        assert_eq!(GcFlags::WATCH.bits(), 1, "barriers test bit 0");

        let state = union.without(GcFlags::REMEMBERED);
        assert!(!state.contains(GcFlags::REMEMBERED));
        assert!(state.contains(GcFlags::OLD.with(GcFlags::WATCH)));
        assert!(!state.contains(GcFlags::OLD.with(GcFlags::REMEMBERED)));
        assert!(state.contains(GcFlags::EMPTY));
        assert_eq!(GcFlags::from_bits(state.bits()), state);
        assert_eq!(GcFlags::default(), GcFlags::EMPTY);
    }

    #[test]
    fn obj_kind_bytes_round_trip() {
        for (index, kind) in ObjKind::ALL.into_iter().enumerate() {
            assert_eq!(kind as usize, index + 1);
            assert_eq!(ObjKind::from_u8(kind as u8), Some(kind));
        }
        assert_eq!(ObjKind::from_u8(0), None);
        assert_eq!(ObjKind::from_u8(ObjKind::ALL.len() as u8 + 1), None);
        assert_eq!(ObjKind::from_u8(u8::MAX), None);
    }

    #[test]
    fn exact_value_kinds_match_their_families() {
        let dedicated = [
            Kind::Str,
            Kind::List,
            Kind::Dict,
            Kind::Tuple,
            Kind::BigInt,
            Kind::Func,
        ];
        for kind in dedicated {
            let family = ObjKind::for_exact_value_kind(kind).unwrap();
            assert_eq!(family.exact_value_kind(), kind);
        }
        for kind in ObjKind::ALL {
            let value_kind = kind.exact_value_kind();
            assert!(value_kind.is_heap());
            let round_trip = ObjKind::for_exact_value_kind(value_kind);
            assert_eq!(
                round_trip == Some(kind),
                value_kind != Kind::Obj,
                "{kind:?}"
            );
        }
        for kind in [
            Kind::Obj,
            Kind::Float,
            Kind::Int,
            Kind::Bool,
            Kind::None,
            Kind::Special,
        ] {
            assert_eq!(ObjKind::for_exact_value_kind(kind), None);
        }
    }
}
