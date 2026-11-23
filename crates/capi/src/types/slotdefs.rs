//! CPython 3.15.2's `slotdefs` table: which C slot implements which special method.
//!
//! One [`SlotDef`] per (dunder, C slot) pair in `Objects/typeobject.c` order, which is also
//! the order `add_operators` installs wrappers in (`vars(T)` of an extension type lists them so).
//! Several entries share one C slot (`__add__`/`__radd__` → `nb_add`, the six comparisons →
//! `tp_richcompare`, `__setitem__`/`__delitem__` → `mp_ass_subscript`, ...): the forward
//! direction ([`super::slots_fwd`]) installs one wrapper per entry, the reverse direction
//! ([`super::slots_rev`]) fills each C slot once from the group of its entries.

use core::ffi::{c_int, c_void};
use core::mem::offset_of;
use core::ptr::null_mut;

use crate::ffi::{
    Py_EQ, Py_GE, Py_GT, Py_LE, Py_LT, Py_NE, Py_am_aiter, Py_am_anext, Py_am_await,
    Py_bf_getbuffer, Py_bf_releasebuffer, Py_mp_ass_subscript, Py_mp_length, Py_mp_subscript,
    Py_nb_absolute, Py_nb_add, Py_nb_and, Py_nb_bool, Py_nb_divmod, Py_nb_float,
    Py_nb_floor_divide, Py_nb_index, Py_nb_inplace_add, Py_nb_inplace_and,
    Py_nb_inplace_floor_divide, Py_nb_inplace_lshift, Py_nb_inplace_matrix_multiply,
    Py_nb_inplace_multiply, Py_nb_inplace_or, Py_nb_inplace_power, Py_nb_inplace_remainder,
    Py_nb_inplace_rshift, Py_nb_inplace_subtract, Py_nb_inplace_true_divide, Py_nb_inplace_xor,
    Py_nb_int, Py_nb_invert, Py_nb_lshift, Py_nb_matrix_multiply, Py_nb_multiply, Py_nb_negative,
    Py_nb_or, Py_nb_positive, Py_nb_power, Py_nb_remainder, Py_nb_rshift, Py_nb_subtract,
    Py_nb_true_divide, Py_nb_xor, Py_sq_ass_item, Py_sq_concat, Py_sq_contains,
    Py_sq_inplace_concat, Py_sq_inplace_repeat, Py_sq_item, Py_sq_length, Py_sq_repeat, Py_tp_call,
    Py_tp_descr_get, Py_tp_descr_set, Py_tp_finalize, Py_tp_getattr, Py_tp_getattro, Py_tp_hash,
    Py_tp_init, Py_tp_iter, Py_tp_iternext, Py_tp_new, Py_tp_repr, Py_tp_richcompare,
    Py_tp_setattr, Py_tp_setattro, Py_tp_str, PyAsyncMethods, PyBufferProcs, PyMappingMethods,
    PyNumberMethods, PySequenceMethods, PyTypeObject,
};

/// The struct that holds a slot's function pointer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SlotSuite {
    /// `PyTypeObject` itself.
    Type,
    /// `*tp_as_async`.
    Async,
    /// `*tp_as_number`.
    Number,
    /// `*tp_as_sequence`.
    Sequence,
    /// `*tp_as_mapping`.
    Mapping,
    /// `*tp_as_buffer`.
    Buffer,
}

/// The CPython `wrap_*` function a forward wrapper implements (its argument handling and
/// result conversion).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WrapperKind {
    /// No wrapper (`__getattr__`, `tp_new`): the entry only matters for slot inheritance and
    /// the reverse direction.
    None,
    /// x2's wrapper of the legacy `tp_getattr`: `f(self, name as UTF-8 char*)`. CPython has
    /// no wrapper but `PyObject_GetAttr` calls `tp_getattr` when `tp_getattro` is NULL; x2's
    /// attribute access goes through `__getattribute__`, so a type with only the legacy slot
    /// gets this wrapper (installed only then, `add_operators`).
    LegacyGetAttr,
    /// x2's wrapper of the legacy `tp_setattr`: `f(self, name, value)` (`PyObject_SetAttr`'s
    /// fallback when `tp_setattro` is NULL).
    LegacySetAttr,
    /// x2's wrapper of the legacy `tp_setattr` for deletion: `f(self, name, NULL)`.
    LegacyDelAttr,
    /// `wrap_unaryfunc`: `f(self)`.
    Unary,
    /// `wrap_binaryfunc`: `f(self, other)`.
    Binary,
    /// `wrap_binaryfunc_l`: `f(self, other)` (left operand).
    BinaryLeft,
    /// `wrap_binaryfunc_r`: `f(other, self)` (reflected operand).
    BinaryRight,
    /// `wrap_ternaryfunc`: `f(self, other, mod=None)`.
    Ternary,
    /// `wrap_ternaryfunc_r`: `f(other, self, mod=None)`.
    TernaryRight,
    /// `wrap_inquirypred`: `bool(f(self))`.
    InquiryPred,
    /// `wrap_lenfunc`: `int(f(self))`.
    Len,
    /// `wrap_indexargfunc`: `f(self, index(arg))` (`sq_repeat`, `sq_inplace_repeat`).
    IndexArg,
    /// `wrap_sq_item`: `f(self, i)` with a negative `i` adjusted by `sq_length`.
    SqItem,
    /// `wrap_sq_setitem`: `f(self, i, value)`.
    SqSetItem,
    /// `wrap_sq_delitem`: `f(self, i, NULL)`.
    SqDelItem,
    /// `wrap_objobjargproc`: `f(self, key, value)` (`__setitem__`).
    ObjObjArg,
    /// `wrap_delitem`: `f(self, key, NULL)` (`__delitem__`).
    DelItem,
    /// `wrap_objobjproc`: `bool(f(self, value))` (`__contains__`).
    ObjObj,
    /// `richcmp_*`: `f(self, other, op)` with the comparison code.
    RichCompare(c_int),
    /// `wrap_hashfunc`: `int(f(self))`.
    Hash,
    /// `wrap_call`: `f(self, args, kwargs)`.
    Call,
    /// `wrap_setattr`: `f(self, name, value)` behind CPython's `hackcheck`.
    SetAttr,
    /// `wrap_delattr`: `f(self, name, NULL)` behind `hackcheck`.
    DelAttr,
    /// `wrap_next`: `f(self)`; NULL without an exception raises `StopIteration`.
    Next,
    /// `wrap_descr_get`: `f(self, instance, owner)`.
    DescrGet,
    /// `wrap_descr_set`: `f(self, instance, value)`.
    DescrSet,
    /// `wrap_descr_delete`: `f(self, instance, NULL)`.
    DescrDelete,
    /// `wrap_init`: `f(self, args, kwargs)`, `None`.
    Init,
    /// `wrap_del`: `tp_finalize(self)`, `None`.
    Del,
    /// `wrap_buffer`: a `memoryview` of the C buffer.
    Buffer,
    /// `wrap_releasebuffer`: releases a `memoryview` of the C buffer.
    ReleaseBuffer,
}

impl WrapperKind {
    /// True for x2's wrappers of the legacy `tp_getattr`/`tp_setattr` slots.
    pub const fn is_legacy_attr(self) -> bool {
        matches!(
            self,
            Self::LegacyGetAttr | Self::LegacySetAttr | Self::LegacyDelAttr
        )
    }
}

/// One entry of the slot table (`docs/contracts/capi.md` §8).
#[derive(Debug)]
pub struct SlotDef {
    /// The special method's name.
    pub name: &'static str,
    /// The already interned spelling in each runtime.
    pub name_id: objects::Name,
    /// Which struct holds the pointer.
    pub suite: SlotSuite,
    /// Byte offset of the pointer inside that struct.
    pub offset: usize,
    /// The `Py_tp_*`/`Py_nb_*`/... id of `typeslots.h`.
    pub id: c_int,
    /// The `wrap_*` function the forward wrapper implements.
    pub wrapper: WrapperKind,
    /// CPython's wrapper doc: `name(signature)\n--\n\ndoc` (the text signature and `__doc__`).
    pub doc: &'static str,
    /// `PyWrapperFlag_KEYWORDS` (`tp_init`, `tp_call`): the wrapper accepts keywords.
    pub keywords: bool,
    /// A `sq_concat`/`sq_repeat`/`sq_inplace_*` wrapper ([`objects::MethodDef::as_sequence_slot`]).
    pub sequence_slot: bool,
}

/// A forward wrapper's identity: its slot and the C function it calls. The address of a
/// leaked `ForeignSlot` is the `data` of the wrapper's `MethodDef`.
#[derive(Debug)]
pub struct ForeignSlot {
    /// The slot table entry.
    pub slotdef: &'static SlotDef,
    /// The C function (`*const c_void` of the slot's function pointer type).
    pub func: *const c_void,
}

// SAFETY: a C function pointer and a static table entry, both immutable.
unsafe impl Sync for ForeignSlot {}
// SAFETY: as above.
unsafe impl Send for ForeignSlot {}

const fn def(
    name: &'static str,
    suite: SlotSuite,
    offset: usize,
    id: c_int,
    wrapper: WrapperKind,
    doc: &'static str,
) -> SlotDef {
    SlotDef {
        name,
        name_id: interned_slot_name(name),
        suite,
        offset,
        id,
        wrapper,
        doc,
        keywords: false,
        sequence_slot: false,
    }
}

const fn interned_slot_name(name: &str) -> objects::Name {
    let bytes = name.as_bytes();
    let mut index = 0;
    while index < objects::Name::COUNT {
        let candidate = objects::Name::ALL[index];
        let other = candidate.as_str().as_bytes();
        if bytes.len() == other.len() {
            let mut i = 0;
            while i < bytes.len() && bytes[i] == other[i] {
                i += 1;
            }
            if i == bytes.len() {
                return candidate;
            }
        }
        index += 1;
    }
    panic!("C slot name is not in objects::Name")
}

const fn keywords(mut slot: SlotDef) -> SlotDef {
    slot.keywords = true;
    slot
}

const fn sequence(mut slot: SlotDef) -> SlotDef {
    slot.sequence_slot = true;
    slot
}

macro_rules! tp {
    ($field:ident) => {
        offset_of!(PyTypeObject, $field)
    };
}
macro_rules! nb {
    ($field:ident) => {
        offset_of!(PyNumberMethods, $field)
    };
}
macro_rules! sq {
    ($field:ident) => {
        offset_of!(PySequenceMethods, $field)
    };
}
macro_rules! mp {
    ($field:ident) => {
        offset_of!(PyMappingMethods, $field)
    };
}
macro_rules! am {
    ($field:ident) => {
        offset_of!(PyAsyncMethods, $field)
    };
}
macro_rules! bf {
    ($field:ident) => {
        offset_of!(PyBufferProcs, $field)
    };
}

/// `BINSLOT`: `__op__` on a binary number slot (`wrap_binaryfunc_l`).
macro_rules! binslot {
    ($name:literal, $field:ident, $id:expr, $op:literal) => {
        def(
            $name,
            SlotSuite::Number,
            nb!($field),
            $id,
            WrapperKind::BinaryLeft,
            concat!($name, "($self, value, /)\n--\n\nReturn self", $op, "value."),
        )
    };
}
/// `RBINSLOT`: `__rop__` on a binary number slot (`wrap_binaryfunc_r`).
macro_rules! rbinslot {
    ($name:literal, $field:ident, $id:expr, $op:literal) => {
        def(
            $name,
            SlotSuite::Number,
            nb!($field),
            $id,
            WrapperKind::BinaryRight,
            concat!($name, "($self, value, /)\n--\n\nReturn value", $op, "self."),
        )
    };
}
/// `IBSLOT`: `__iop__` on an in-place number slot (`wrap_binaryfunc`).
macro_rules! ibslot {
    ($name:literal, $field:ident, $id:expr, $wrapper:expr, $op:literal) => {
        def(
            $name,
            SlotSuite::Number,
            nb!($field),
            $id,
            $wrapper,
            concat!($name, "($self, value, /)\n--\n\nReturn self", $op, "value."),
        )
    };
}
/// `UNSLOT`: a unary number slot.
macro_rules! unslot {
    ($name:literal, $field:ident, $id:expr, $wrapper:expr, $doc:literal) => {
        def(
            $name,
            SlotSuite::Number,
            nb!($field),
            $id,
            $wrapper,
            concat!($name, "($self, /)\n--\n\n", $doc),
        )
    };
}
/// `TPSLOT` for the six comparisons.
macro_rules! cmpslot {
    ($name:literal, $op:expr, $sym:literal) => {
        def(
            $name,
            SlotSuite::Type,
            tp!(tp_richcompare),
            Py_tp_richcompare,
            WrapperKind::RichCompare($op),
            concat!(
                $name,
                "($self, value, /)\n--\n\nReturn self",
                $sym,
                "value."
            ),
        )
    };
}

/// The slot table, in CPython 3.15.2 `slotdefs` order.
pub static SLOTDEFS: &[SlotDef] = &[
    def(
        "__getattribute__",
        SlotSuite::Type,
        tp!(tp_getattr),
        Py_tp_getattr,
        WrapperKind::LegacyGetAttr,
        "__getattribute__($self, name, /)\n--\n\nReturn getattr(self, name).",
    ),
    def(
        "__getattr__",
        SlotSuite::Type,
        tp!(tp_getattr),
        Py_tp_getattr,
        WrapperKind::None,
        "",
    ),
    def(
        "__setattr__",
        SlotSuite::Type,
        tp!(tp_setattr),
        Py_tp_setattr,
        WrapperKind::LegacySetAttr,
        "__setattr__($self, name, value, /)\n--\n\nImplement setattr(self, name, value).",
    ),
    def(
        "__delattr__",
        SlotSuite::Type,
        tp!(tp_setattr),
        Py_tp_setattr,
        WrapperKind::LegacyDelAttr,
        "__delattr__($self, name, /)\n--\n\nImplement delattr(self, name).",
    ),
    def(
        "__repr__",
        SlotSuite::Type,
        tp!(tp_repr),
        Py_tp_repr,
        WrapperKind::Unary,
        "__repr__($self, /)\n--\n\nReturn repr(self).",
    ),
    def(
        "__hash__",
        SlotSuite::Type,
        tp!(tp_hash),
        Py_tp_hash,
        WrapperKind::Hash,
        "__hash__($self, /)\n--\n\nReturn hash(self).",
    ),
    keywords(def(
        "__call__",
        SlotSuite::Type,
        tp!(tp_call),
        Py_tp_call,
        WrapperKind::Call,
        "__call__($self, /, *args, **kwargs)\n--\n\nCall self as a function.",
    )),
    def(
        "__str__",
        SlotSuite::Type,
        tp!(tp_str),
        Py_tp_str,
        WrapperKind::Unary,
        "__str__($self, /)\n--\n\nReturn str(self).",
    ),
    def(
        "__getattribute__",
        SlotSuite::Type,
        tp!(tp_getattro),
        Py_tp_getattro,
        WrapperKind::Binary,
        "__getattribute__($self, name, /)\n--\n\nReturn getattr(self, name).",
    ),
    def(
        "__getattr__",
        SlotSuite::Type,
        tp!(tp_getattro),
        Py_tp_getattro,
        WrapperKind::None,
        "__getattr__($self, name, /)\n--\n\nImplement getattr(self, name).",
    ),
    def(
        "__setattr__",
        SlotSuite::Type,
        tp!(tp_setattro),
        Py_tp_setattro,
        WrapperKind::SetAttr,
        "__setattr__($self, name, value, /)\n--\n\nImplement setattr(self, name, value).",
    ),
    def(
        "__delattr__",
        SlotSuite::Type,
        tp!(tp_setattro),
        Py_tp_setattro,
        WrapperKind::DelAttr,
        "__delattr__($self, name, /)\n--\n\nImplement delattr(self, name).",
    ),
    cmpslot!("__lt__", Py_LT, "<"),
    cmpslot!("__le__", Py_LE, "<="),
    cmpslot!("__eq__", Py_EQ, "=="),
    cmpslot!("__ne__", Py_NE, "!="),
    cmpslot!("__gt__", Py_GT, ">"),
    cmpslot!("__ge__", Py_GE, ">="),
    def(
        "__iter__",
        SlotSuite::Type,
        tp!(tp_iter),
        Py_tp_iter,
        WrapperKind::Unary,
        "__iter__($self, /)\n--\n\nImplement iter(self).",
    ),
    def(
        "__next__",
        SlotSuite::Type,
        tp!(tp_iternext),
        Py_tp_iternext,
        WrapperKind::Next,
        "__next__($self, /)\n--\n\nImplement next(self).",
    ),
    def(
        "__get__",
        SlotSuite::Type,
        tp!(tp_descr_get),
        Py_tp_descr_get,
        WrapperKind::DescrGet,
        "__get__($self, instance, owner=None, /)\n--\n\nReturn an attribute of instance, which is of type owner.",
    ),
    def(
        "__set__",
        SlotSuite::Type,
        tp!(tp_descr_set),
        Py_tp_descr_set,
        WrapperKind::DescrSet,
        "__set__($self, instance, value, /)\n--\n\nSet an attribute of instance to value.",
    ),
    def(
        "__delete__",
        SlotSuite::Type,
        tp!(tp_descr_set),
        Py_tp_descr_set,
        WrapperKind::DescrDelete,
        "__delete__($self, instance, /)\n--\n\nDelete an attribute of instance.",
    ),
    keywords(def(
        "__init__",
        SlotSuite::Type,
        tp!(tp_init),
        Py_tp_init,
        WrapperKind::Init,
        "__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See help(type(self)) for accurate signature.",
    )),
    def(
        "__new__",
        SlotSuite::Type,
        tp!(tp_new),
        Py_tp_new,
        WrapperKind::None,
        "__new__(type, /, *args, **kwargs)\n--\n\nCreate and return new object.  See help(type) for accurate signature.",
    ),
    def(
        "__del__",
        SlotSuite::Type,
        tp!(tp_finalize),
        Py_tp_finalize,
        WrapperKind::Del,
        "__del__($self, /)\n--\n\nCalled when the instance is about to be destroyed.",
    ),
    def(
        "__buffer__",
        SlotSuite::Buffer,
        bf!(bf_getbuffer),
        Py_bf_getbuffer,
        WrapperKind::Buffer,
        "__buffer__($self, flags, /)\n--\n\nReturn a buffer object that exposes the underlying memory of the object.",
    ),
    def(
        "__release_buffer__",
        SlotSuite::Buffer,
        bf!(bf_releasebuffer),
        Py_bf_releasebuffer,
        WrapperKind::ReleaseBuffer,
        "__release_buffer__($self, buffer, /)\n--\n\nRelease the buffer object that exposes the underlying memory of the object.",
    ),
    def(
        "__await__",
        SlotSuite::Async,
        am!(am_await),
        Py_am_await,
        WrapperKind::Unary,
        "__await__($self, /)\n--\n\nReturn an iterator to be used in await expression.",
    ),
    def(
        "__aiter__",
        SlotSuite::Async,
        am!(am_aiter),
        Py_am_aiter,
        WrapperKind::Unary,
        "__aiter__($self, /)\n--\n\nReturn an awaitable, that resolves in asynchronous iterator.",
    ),
    def(
        "__anext__",
        SlotSuite::Async,
        am!(am_anext),
        Py_am_anext,
        WrapperKind::Unary,
        "__anext__($self, /)\n--\n\nReturn a value or raise StopAsyncIteration.",
    ),
    binslot!("__add__", nb_add, Py_nb_add, "+"),
    rbinslot!("__radd__", nb_add, Py_nb_add, "+"),
    binslot!("__sub__", nb_subtract, Py_nb_subtract, "-"),
    rbinslot!("__rsub__", nb_subtract, Py_nb_subtract, "-"),
    binslot!("__mul__", nb_multiply, Py_nb_multiply, "*"),
    rbinslot!("__rmul__", nb_multiply, Py_nb_multiply, "*"),
    binslot!("__mod__", nb_remainder, Py_nb_remainder, "%"),
    rbinslot!("__rmod__", nb_remainder, Py_nb_remainder, "%"),
    def(
        "__divmod__",
        SlotSuite::Number,
        nb!(nb_divmod),
        Py_nb_divmod,
        WrapperKind::BinaryLeft,
        "__divmod__($self, value, /)\n--\n\nReturn divmod(self, value).",
    ),
    def(
        "__rdivmod__",
        SlotSuite::Number,
        nb!(nb_divmod),
        Py_nb_divmod,
        WrapperKind::BinaryRight,
        "__rdivmod__($self, value, /)\n--\n\nReturn divmod(value, self).",
    ),
    def(
        "__pow__",
        SlotSuite::Number,
        nb!(nb_power),
        Py_nb_power,
        WrapperKind::Ternary,
        "__pow__($self, value, mod=None, /)\n--\n\nReturn pow(self, value, mod).",
    ),
    def(
        "__rpow__",
        SlotSuite::Number,
        nb!(nb_power),
        Py_nb_power,
        WrapperKind::TernaryRight,
        "__rpow__($self, value, mod=None, /)\n--\n\nReturn pow(value, self, mod).",
    ),
    unslot!(
        "__neg__",
        nb_negative,
        Py_nb_negative,
        WrapperKind::Unary,
        "-self"
    ),
    unslot!(
        "__pos__",
        nb_positive,
        Py_nb_positive,
        WrapperKind::Unary,
        "+self"
    ),
    unslot!(
        "__abs__",
        nb_absolute,
        Py_nb_absolute,
        WrapperKind::Unary,
        "abs(self)"
    ),
    unslot!(
        "__bool__",
        nb_bool,
        Py_nb_bool,
        WrapperKind::InquiryPred,
        "True if self else False"
    ),
    unslot!(
        "__invert__",
        nb_invert,
        Py_nb_invert,
        WrapperKind::Unary,
        "~self"
    ),
    binslot!("__lshift__", nb_lshift, Py_nb_lshift, "<<"),
    rbinslot!("__rlshift__", nb_lshift, Py_nb_lshift, "<<"),
    binslot!("__rshift__", nb_rshift, Py_nb_rshift, ">>"),
    rbinslot!("__rrshift__", nb_rshift, Py_nb_rshift, ">>"),
    binslot!("__and__", nb_and, Py_nb_and, "&"),
    rbinslot!("__rand__", nb_and, Py_nb_and, "&"),
    binslot!("__xor__", nb_xor, Py_nb_xor, "^"),
    rbinslot!("__rxor__", nb_xor, Py_nb_xor, "^"),
    binslot!("__or__", nb_or, Py_nb_or, "|"),
    rbinslot!("__ror__", nb_or, Py_nb_or, "|"),
    unslot!(
        "__int__",
        nb_int,
        Py_nb_int,
        WrapperKind::Unary,
        "int(self)"
    ),
    unslot!(
        "__float__",
        nb_float,
        Py_nb_float,
        WrapperKind::Unary,
        "float(self)"
    ),
    ibslot!(
        "__iadd__",
        nb_inplace_add,
        Py_nb_inplace_add,
        WrapperKind::Binary,
        "+="
    ),
    ibslot!(
        "__isub__",
        nb_inplace_subtract,
        Py_nb_inplace_subtract,
        WrapperKind::Binary,
        "-="
    ),
    ibslot!(
        "__imul__",
        nb_inplace_multiply,
        Py_nb_inplace_multiply,
        WrapperKind::Binary,
        "*="
    ),
    ibslot!(
        "__imod__",
        nb_inplace_remainder,
        Py_nb_inplace_remainder,
        WrapperKind::Binary,
        "%="
    ),
    ibslot!(
        "__ipow__",
        nb_inplace_power,
        Py_nb_inplace_power,
        WrapperKind::Ternary,
        "**="
    ),
    ibslot!(
        "__ilshift__",
        nb_inplace_lshift,
        Py_nb_inplace_lshift,
        WrapperKind::Binary,
        "<<="
    ),
    ibslot!(
        "__irshift__",
        nb_inplace_rshift,
        Py_nb_inplace_rshift,
        WrapperKind::Binary,
        ">>="
    ),
    ibslot!(
        "__iand__",
        nb_inplace_and,
        Py_nb_inplace_and,
        WrapperKind::Binary,
        "&="
    ),
    ibslot!(
        "__ixor__",
        nb_inplace_xor,
        Py_nb_inplace_xor,
        WrapperKind::Binary,
        "^="
    ),
    ibslot!(
        "__ior__",
        nb_inplace_or,
        Py_nb_inplace_or,
        WrapperKind::Binary,
        "|="
    ),
    binslot!("__floordiv__", nb_floor_divide, Py_nb_floor_divide, "//"),
    rbinslot!("__rfloordiv__", nb_floor_divide, Py_nb_floor_divide, "//"),
    binslot!("__truediv__", nb_true_divide, Py_nb_true_divide, "/"),
    rbinslot!("__rtruediv__", nb_true_divide, Py_nb_true_divide, "/"),
    ibslot!(
        "__ifloordiv__",
        nb_inplace_floor_divide,
        Py_nb_inplace_floor_divide,
        WrapperKind::Binary,
        "//="
    ),
    ibslot!(
        "__itruediv__",
        nb_inplace_true_divide,
        Py_nb_inplace_true_divide,
        WrapperKind::Binary,
        "/="
    ),
    def(
        "__index__",
        SlotSuite::Number,
        nb!(nb_index),
        Py_nb_index,
        WrapperKind::Unary,
        "__index__($self, /)\n--\n\nReturn self converted to an integer, if self is suitable for use as an index into a list.",
    ),
    binslot!("__matmul__", nb_matrix_multiply, Py_nb_matrix_multiply, "@"),
    rbinslot!(
        "__rmatmul__",
        nb_matrix_multiply,
        Py_nb_matrix_multiply,
        "@"
    ),
    ibslot!(
        "__imatmul__",
        nb_inplace_matrix_multiply,
        Py_nb_inplace_matrix_multiply,
        WrapperKind::Binary,
        "@="
    ),
    def(
        "__len__",
        SlotSuite::Mapping,
        mp!(mp_length),
        Py_mp_length,
        WrapperKind::Len,
        "__len__($self, /)\n--\n\nReturn len(self).",
    ),
    def(
        "__getitem__",
        SlotSuite::Mapping,
        mp!(mp_subscript),
        Py_mp_subscript,
        WrapperKind::Binary,
        "__getitem__($self, key, /)\n--\n\nReturn self[key].",
    ),
    def(
        "__setitem__",
        SlotSuite::Mapping,
        mp!(mp_ass_subscript),
        Py_mp_ass_subscript,
        WrapperKind::ObjObjArg,
        "__setitem__($self, key, value, /)\n--\n\nSet self[key] to value.",
    ),
    def(
        "__delitem__",
        SlotSuite::Mapping,
        mp!(mp_ass_subscript),
        Py_mp_ass_subscript,
        WrapperKind::DelItem,
        "__delitem__($self, key, /)\n--\n\nDelete self[key].",
    ),
    def(
        "__len__",
        SlotSuite::Sequence,
        sq!(sq_length),
        Py_sq_length,
        WrapperKind::Len,
        "__len__($self, /)\n--\n\nReturn len(self).",
    ),
    sequence(def(
        "__add__",
        SlotSuite::Sequence,
        sq!(sq_concat),
        Py_sq_concat,
        WrapperKind::Binary,
        "__add__($self, value, /)\n--\n\nReturn self+value.",
    )),
    sequence(def(
        "__mul__",
        SlotSuite::Sequence,
        sq!(sq_repeat),
        Py_sq_repeat,
        WrapperKind::IndexArg,
        "__mul__($self, value, /)\n--\n\nReturn self*value.",
    )),
    sequence(def(
        "__rmul__",
        SlotSuite::Sequence,
        sq!(sq_repeat),
        Py_sq_repeat,
        WrapperKind::IndexArg,
        "__rmul__($self, value, /)\n--\n\nReturn value*self.",
    )),
    def(
        "__getitem__",
        SlotSuite::Sequence,
        sq!(sq_item),
        Py_sq_item,
        WrapperKind::SqItem,
        "__getitem__($self, key, /)\n--\n\nReturn self[key].",
    ),
    def(
        "__setitem__",
        SlotSuite::Sequence,
        sq!(sq_ass_item),
        Py_sq_ass_item,
        WrapperKind::SqSetItem,
        "__setitem__($self, key, value, /)\n--\n\nSet self[key] to value.",
    ),
    def(
        "__delitem__",
        SlotSuite::Sequence,
        sq!(sq_ass_item),
        Py_sq_ass_item,
        WrapperKind::SqDelItem,
        "__delitem__($self, key, /)\n--\n\nDelete self[key].",
    ),
    def(
        "__contains__",
        SlotSuite::Sequence,
        sq!(sq_contains),
        Py_sq_contains,
        WrapperKind::ObjObj,
        "__contains__($self, key, /)\n--\n\nReturn bool(key in self).",
    ),
    sequence(def(
        "__iadd__",
        SlotSuite::Sequence,
        sq!(sq_inplace_concat),
        Py_sq_inplace_concat,
        WrapperKind::Binary,
        "__iadd__($self, value, /)\n--\n\nImplement self+=value.",
    )),
    sequence(def(
        "__imul__",
        SlotSuite::Sequence,
        sq!(sq_inplace_repeat),
        Py_sq_inplace_repeat,
        WrapperKind::IndexArg,
        "__imul__($self, value, /)\n--\n\nImplement self*=value.",
    )),
];

impl SlotDef {
    /// The entry's index in [`SLOTDEFS`].
    pub fn index(&'static self) -> usize {
        let base = SLOTDEFS.as_ptr().addr();
        (core::ptr::from_ref(self).addr() - base) / size_of::<Self>()
    }

    /// True when `other` names the same C slot.
    pub const fn same_slot(&self, other: &Self) -> bool {
        self.offset == other.offset && suite_code(self.suite) == suite_code(other.suite)
    }
}

/// A comparable code for a suite (`PartialEq` is not `const`).
const fn suite_code(suite: SlotSuite) -> u8 {
    match suite {
        SlotSuite::Type => 0,
        SlotSuite::Async => 1,
        SlotSuite::Number => 2,
        SlotSuite::Sequence => 3,
        SlotSuite::Mapping => 4,
        SlotSuite::Buffer => 5,
    }
}

/// The address of `def`'s function pointer inside `tp` (or inside its suite), or null when
/// the suite pointer (`tp_as_number`, ...) is null.
///
/// # Safety
/// `tp` is a valid type object whose suite pointers are null or valid.
pub unsafe fn slot_ptr(tp: *mut PyTypeObject, def: &SlotDef) -> *mut *const c_void {
    // SAFETY: valid type object (caller contract).
    let base: *mut u8 = unsafe {
        match def.suite {
            SlotSuite::Type => tp.cast(),
            SlotSuite::Async => (*tp).tp_as_async.cast(),
            SlotSuite::Number => (*tp).tp_as_number.cast(),
            SlotSuite::Sequence => (*tp).tp_as_sequence.cast(),
            SlotSuite::Mapping => (*tp).tp_as_mapping.cast(),
            SlotSuite::Buffer => (*tp).tp_as_buffer.cast(),
        }
    };
    if base.is_null() {
        return null_mut();
    }
    // SAFETY: `offset` is a field offset of the suite struct `base` points to.
    unsafe { base.add(def.offset).cast() }
}

/// The function `tp` has in `def`'s slot (null when the slot or its suite is empty).
///
/// # Safety
/// As for [`slot_ptr`].
pub unsafe fn slot_get(tp: *mut PyTypeObject, def: &SlotDef) -> *const c_void {
    // SAFETY: forwarded caller contract.
    let ptr = unsafe { slot_ptr(tp, def) };
    if ptr.is_null() {
        return core::ptr::null();
    }
    // SAFETY: a field of a valid suite.
    unsafe { *ptr }
}

/// The entries naming `name`, in table order.
pub fn by_name(name: &str) -> impl Iterator<Item = &'static SlotDef> + '_ {
    SLOTDEFS.iter().filter(move |slot| slot.name == name)
}

/// Each contiguous group of entries sharing one C slot, in table order.
pub fn groups() -> impl Iterator<Item = &'static [SlotDef]> {
    SLOTDEFS.chunk_by(SlotDef::same_slot)
}

#[cfg(test)]
mod tests {
    use super::{SLOTDEFS, SlotSuite, WrapperKind, groups};

    // The wrappers CPython 3.15.2 installs, in `vars(T)` order with their text signature
    // and doc, for a `PyType_FromSpec` type defining every non-sequence slot (`ALL`) and one
    // defining every sequence slot (`SEQ`) (`capi/tests` probe `allslots.c`).
    const ALL: &[(&str, &str)] = &[
        ("__repr__", "__repr__($self, /)\n--\n\nReturn repr(self)."),
        ("__hash__", "__hash__($self, /)\n--\n\nReturn hash(self)."),
        (
            "__call__",
            "__call__($self, /, *args, **kwargs)\n--\n\nCall self as a function.",
        ),
        ("__str__", "__str__($self, /)\n--\n\nReturn str(self)."),
        (
            "__getattribute__",
            "__getattribute__($self, name, /)\n--\n\nReturn getattr(self, name).",
        ),
        (
            "__setattr__",
            "__setattr__($self, name, value, /)\n--\n\nImplement setattr(self, name, value).",
        ),
        (
            "__delattr__",
            "__delattr__($self, name, /)\n--\n\nImplement delattr(self, name).",
        ),
        (
            "__lt__",
            "__lt__($self, value, /)\n--\n\nReturn self<value.",
        ),
        (
            "__le__",
            "__le__($self, value, /)\n--\n\nReturn self<=value.",
        ),
        (
            "__eq__",
            "__eq__($self, value, /)\n--\n\nReturn self==value.",
        ),
        (
            "__ne__",
            "__ne__($self, value, /)\n--\n\nReturn self!=value.",
        ),
        (
            "__gt__",
            "__gt__($self, value, /)\n--\n\nReturn self>value.",
        ),
        (
            "__ge__",
            "__ge__($self, value, /)\n--\n\nReturn self>=value.",
        ),
        (
            "__iter__",
            "__iter__($self, /)\n--\n\nImplement iter(self).",
        ),
        (
            "__next__",
            "__next__($self, /)\n--\n\nImplement next(self).",
        ),
        (
            "__get__",
            "__get__($self, instance, owner=None, /)\n--\n\nReturn an attribute of instance, which is of type owner.",
        ),
        (
            "__set__",
            "__set__($self, instance, value, /)\n--\n\nSet an attribute of instance to value.",
        ),
        (
            "__delete__",
            "__delete__($self, instance, /)\n--\n\nDelete an attribute of instance.",
        ),
        (
            "__init__",
            "__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See help(type(self)) for accurate signature.",
        ),
        (
            "__del__",
            "__del__($self, /)\n--\n\nCalled when the instance is about to be destroyed.",
        ),
        (
            "__buffer__",
            "__buffer__($self, flags, /)\n--\n\nReturn a buffer object that exposes the underlying memory of the object.",
        ),
        (
            "__release_buffer__",
            "__release_buffer__($self, buffer, /)\n--\n\nRelease the buffer object that exposes the underlying memory of the object.",
        ),
        (
            "__await__",
            "__await__($self, /)\n--\n\nReturn an iterator to be used in await expression.",
        ),
        (
            "__aiter__",
            "__aiter__($self, /)\n--\n\nReturn an awaitable, that resolves in asynchronous iterator.",
        ),
        (
            "__anext__",
            "__anext__($self, /)\n--\n\nReturn a value or raise StopAsyncIteration.",
        ),
        (
            "__add__",
            "__add__($self, value, /)\n--\n\nReturn self+value.",
        ),
        (
            "__radd__",
            "__radd__($self, value, /)\n--\n\nReturn value+self.",
        ),
        (
            "__sub__",
            "__sub__($self, value, /)\n--\n\nReturn self-value.",
        ),
        (
            "__rsub__",
            "__rsub__($self, value, /)\n--\n\nReturn value-self.",
        ),
        (
            "__mul__",
            "__mul__($self, value, /)\n--\n\nReturn self*value.",
        ),
        (
            "__rmul__",
            "__rmul__($self, value, /)\n--\n\nReturn value*self.",
        ),
        (
            "__mod__",
            "__mod__($self, value, /)\n--\n\nReturn self%value.",
        ),
        (
            "__rmod__",
            "__rmod__($self, value, /)\n--\n\nReturn value%self.",
        ),
        (
            "__divmod__",
            "__divmod__($self, value, /)\n--\n\nReturn divmod(self, value).",
        ),
        (
            "__rdivmod__",
            "__rdivmod__($self, value, /)\n--\n\nReturn divmod(value, self).",
        ),
        (
            "__pow__",
            "__pow__($self, value, mod=None, /)\n--\n\nReturn pow(self, value, mod).",
        ),
        (
            "__rpow__",
            "__rpow__($self, value, mod=None, /)\n--\n\nReturn pow(value, self, mod).",
        ),
        ("__neg__", "__neg__($self, /)\n--\n\n-self"),
        ("__pos__", "__pos__($self, /)\n--\n\n+self"),
        ("__abs__", "__abs__($self, /)\n--\n\nabs(self)"),
        (
            "__bool__",
            "__bool__($self, /)\n--\n\nTrue if self else False",
        ),
        ("__invert__", "__invert__($self, /)\n--\n\n~self"),
        (
            "__lshift__",
            "__lshift__($self, value, /)\n--\n\nReturn self<<value.",
        ),
        (
            "__rlshift__",
            "__rlshift__($self, value, /)\n--\n\nReturn value<<self.",
        ),
        (
            "__rshift__",
            "__rshift__($self, value, /)\n--\n\nReturn self>>value.",
        ),
        (
            "__rrshift__",
            "__rrshift__($self, value, /)\n--\n\nReturn value>>self.",
        ),
        (
            "__and__",
            "__and__($self, value, /)\n--\n\nReturn self&value.",
        ),
        (
            "__rand__",
            "__rand__($self, value, /)\n--\n\nReturn value&self.",
        ),
        (
            "__xor__",
            "__xor__($self, value, /)\n--\n\nReturn self^value.",
        ),
        (
            "__rxor__",
            "__rxor__($self, value, /)\n--\n\nReturn value^self.",
        ),
        (
            "__or__",
            "__or__($self, value, /)\n--\n\nReturn self|value.",
        ),
        (
            "__ror__",
            "__ror__($self, value, /)\n--\n\nReturn value|self.",
        ),
        ("__int__", "__int__($self, /)\n--\n\nint(self)"),
        ("__float__", "__float__($self, /)\n--\n\nfloat(self)"),
        (
            "__iadd__",
            "__iadd__($self, value, /)\n--\n\nReturn self+=value.",
        ),
        (
            "__isub__",
            "__isub__($self, value, /)\n--\n\nReturn self-=value.",
        ),
        (
            "__imul__",
            "__imul__($self, value, /)\n--\n\nReturn self*=value.",
        ),
        (
            "__imod__",
            "__imod__($self, value, /)\n--\n\nReturn self%=value.",
        ),
        (
            "__ipow__",
            "__ipow__($self, value, /)\n--\n\nReturn self**=value.",
        ),
        (
            "__ilshift__",
            "__ilshift__($self, value, /)\n--\n\nReturn self<<=value.",
        ),
        (
            "__irshift__",
            "__irshift__($self, value, /)\n--\n\nReturn self>>=value.",
        ),
        (
            "__iand__",
            "__iand__($self, value, /)\n--\n\nReturn self&=value.",
        ),
        (
            "__ixor__",
            "__ixor__($self, value, /)\n--\n\nReturn self^=value.",
        ),
        (
            "__ior__",
            "__ior__($self, value, /)\n--\n\nReturn self|=value.",
        ),
        (
            "__floordiv__",
            "__floordiv__($self, value, /)\n--\n\nReturn self//value.",
        ),
        (
            "__rfloordiv__",
            "__rfloordiv__($self, value, /)\n--\n\nReturn value//self.",
        ),
        (
            "__truediv__",
            "__truediv__($self, value, /)\n--\n\nReturn self/value.",
        ),
        (
            "__rtruediv__",
            "__rtruediv__($self, value, /)\n--\n\nReturn value/self.",
        ),
        (
            "__ifloordiv__",
            "__ifloordiv__($self, value, /)\n--\n\nReturn self//=value.",
        ),
        (
            "__itruediv__",
            "__itruediv__($self, value, /)\n--\n\nReturn self/=value.",
        ),
        (
            "__index__",
            "__index__($self, /)\n--\n\nReturn self converted to an integer, if self is suitable for use as an index into a list.",
        ),
        (
            "__matmul__",
            "__matmul__($self, value, /)\n--\n\nReturn self@value.",
        ),
        (
            "__rmatmul__",
            "__rmatmul__($self, value, /)\n--\n\nReturn value@self.",
        ),
        (
            "__imatmul__",
            "__imatmul__($self, value, /)\n--\n\nReturn self@=value.",
        ),
        ("__len__", "__len__($self, /)\n--\n\nReturn len(self)."),
        (
            "__getitem__",
            "__getitem__($self, key, /)\n--\n\nReturn self[key].",
        ),
        (
            "__setitem__",
            "__setitem__($self, key, value, /)\n--\n\nSet self[key] to value.",
        ),
        (
            "__delitem__",
            "__delitem__($self, key, /)\n--\n\nDelete self[key].",
        ),
    ];
    const SEQ: &[(&str, &str)] = &[
        ("__len__", "__len__($self, /)\n--\n\nReturn len(self)."),
        (
            "__add__",
            "__add__($self, value, /)\n--\n\nReturn self+value.",
        ),
        (
            "__mul__",
            "__mul__($self, value, /)\n--\n\nReturn self*value.",
        ),
        (
            "__rmul__",
            "__rmul__($self, value, /)\n--\n\nReturn value*self.",
        ),
        (
            "__getitem__",
            "__getitem__($self, key, /)\n--\n\nReturn self[key].",
        ),
        (
            "__setitem__",
            "__setitem__($self, key, value, /)\n--\n\nSet self[key] to value.",
        ),
        (
            "__delitem__",
            "__delitem__($self, key, /)\n--\n\nDelete self[key].",
        ),
        (
            "__contains__",
            "__contains__($self, key, /)\n--\n\nReturn bool(key in self).",
        ),
        (
            "__iadd__",
            "__iadd__($self, value, /)\n--\n\nImplement self+=value.",
        ),
        (
            "__imul__",
            "__imul__($self, value, /)\n--\n\nImplement self*=value.",
        ),
    ];

    /// The entries `add_operators` installs for a type with the given suites, first entry
    /// per name winning (the legacy attribute wrappers are x2's own: CPython has none).
    fn installed(sequence: bool) -> Vec<(&'static str, &'static str)> {
        let mut seen = Vec::new();
        for slot in SLOTDEFS {
            if slot.wrapper.is_legacy_attr()
                || slot.wrapper == WrapperKind::None
                || (slot.suite == SlotSuite::Sequence) != sequence
            {
                continue;
            }
            if !seen.iter().any(|(name, _)| *name == slot.name) {
                seen.push((slot.name, slot.doc));
            }
        }
        seen
    }

    #[test]
    fn wrapper_order_signatures_and_docs_match_the_oracle() {
        assert_eq!(installed(false), ALL);
        assert_eq!(installed(true), SEQ);
    }

    #[test]
    fn groups_cover_each_c_slot_once() {
        let firsts: Vec<_> = groups().map(|group| &group[0]).collect();
        for (index, first) in firsts.iter().enumerate() {
            assert!(
                !firsts[..index].iter().any(|other| other.same_slot(first)),
                "{} repeats a slot",
                first.name
            );
        }
        assert!(
            SLOTDEFS
                .iter()
                .all(|slot| firsts.iter().any(|first| first.same_slot(slot)))
        );
        assert_eq!(firsts.len(), 67);
        for (index, slot) in SLOTDEFS.iter().enumerate() {
            assert_eq!(slot.index(), index);
        }
    }
}
