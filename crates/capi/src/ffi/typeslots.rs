//! Slot ids for `PyType_Slot`/`PySlot` and the 3.15 generic `PySlot` entry.

#![expect(non_camel_case_types, reason = "CPython names")]
#![expect(non_upper_case_globals, reason = "CPython names")]

use core::ffi::{c_int, c_void};
use super::object::Py_ssize_t;

/// Generic function pointer stored in `PySlot.sl_func`.
pub type _Py_funcptr_t = Option<unsafe extern "C" fn()>;

/// Value union of `PySlot`.
#[repr(C)]
pub union PySlot_value {
    /// Data pointer.
    pub sl_ptr: *mut c_void,
    /// Function pointer.
    pub sl_func: _Py_funcptr_t,
    /// Size value.
    pub sl_size: Py_ssize_t,
    /// Signed 64-bit value.
    pub sl_int64: i64,
    /// Unsigned 64-bit value.
    pub sl_uint64: u64,
}

/// Generic 3.15 slot entry (`struct PySlot`).
#[repr(C)]
pub struct PySlot {
    /// Slot id; `Py_slot_end` ends the array.
    pub sl_id: u16,
    /// `PySlot_*` flags.
    pub sl_flags: u16,
    /// Reserved, must be 0.
    pub sl_reserved: u32,
    /// Slot value (anonymous union in C).
    pub sl_value: PySlot_value,
}

/// Slot id ending a slot array.
pub const Py_slot_end: c_int = 0;
/// Type slot id for `mp_subscript`.
pub const Py_mp_subscript: c_int = 5;
/// Type slot id for `nb_absolute`.
pub const Py_nb_absolute: c_int = 6;
/// Type slot id for `nb_add`.
pub const Py_nb_add: c_int = 7;
/// Type slot id for `nb_and`.
pub const Py_nb_and: c_int = 8;
/// Type slot id for `nb_bool`.
pub const Py_nb_bool: c_int = 9;
/// Type slot id for `nb_divmod`.
pub const Py_nb_divmod: c_int = 10;
/// Type slot id for `nb_float`.
pub const Py_nb_float: c_int = 11;
/// Type slot id for `nb_floor_divide`.
pub const Py_nb_floor_divide: c_int = 12;
/// Type slot id for `nb_index`.
pub const Py_nb_index: c_int = 13;
/// Type slot id for `nb_inplace_add`.
pub const Py_nb_inplace_add: c_int = 14;
/// Type slot id for `nb_inplace_and`.
pub const Py_nb_inplace_and: c_int = 15;
/// Type slot id for `nb_inplace_floor_divide`.
pub const Py_nb_inplace_floor_divide: c_int = 16;
/// Type slot id for `nb_inplace_lshift`.
pub const Py_nb_inplace_lshift: c_int = 17;
/// Type slot id for `nb_inplace_multiply`.
pub const Py_nb_inplace_multiply: c_int = 18;
/// Type slot id for `nb_inplace_or`.
pub const Py_nb_inplace_or: c_int = 19;
/// Type slot id for `nb_inplace_power`.
pub const Py_nb_inplace_power: c_int = 20;
/// Type slot id for `nb_inplace_remainder`.
pub const Py_nb_inplace_remainder: c_int = 21;
/// Type slot id for `nb_inplace_rshift`.
pub const Py_nb_inplace_rshift: c_int = 22;
/// Type slot id for `nb_inplace_subtract`.
pub const Py_nb_inplace_subtract: c_int = 23;
/// Type slot id for `nb_inplace_true_divide`.
pub const Py_nb_inplace_true_divide: c_int = 24;
/// Type slot id for `nb_inplace_xor`.
pub const Py_nb_inplace_xor: c_int = 25;
/// Type slot id for `nb_int`.
pub const Py_nb_int: c_int = 26;
/// Type slot id for `nb_invert`.
pub const Py_nb_invert: c_int = 27;
/// Type slot id for `nb_lshift`.
pub const Py_nb_lshift: c_int = 28;
/// Type slot id for `nb_multiply`.
pub const Py_nb_multiply: c_int = 29;
/// Type slot id for `nb_negative`.
pub const Py_nb_negative: c_int = 30;
/// Type slot id for `nb_or`.
pub const Py_nb_or: c_int = 31;
/// Type slot id for `nb_positive`.
pub const Py_nb_positive: c_int = 32;
/// Type slot id for `nb_power`.
pub const Py_nb_power: c_int = 33;
/// Type slot id for `nb_remainder`.
pub const Py_nb_remainder: c_int = 34;
/// Type slot id for `nb_rshift`.
pub const Py_nb_rshift: c_int = 35;
/// Type slot id for `nb_subtract`.
pub const Py_nb_subtract: c_int = 36;
/// Type slot id for `nb_true_divide`.
pub const Py_nb_true_divide: c_int = 37;
/// Type slot id for `nb_xor`.
pub const Py_nb_xor: c_int = 38;
/// Type slot id for `sq_ass_item`.
pub const Py_sq_ass_item: c_int = 39;
/// Type slot id for `sq_concat`.
pub const Py_sq_concat: c_int = 40;
/// Type slot id for `sq_contains`.
pub const Py_sq_contains: c_int = 41;
/// Type slot id for `sq_inplace_concat`.
pub const Py_sq_inplace_concat: c_int = 42;
/// Type slot id for `sq_inplace_repeat`.
pub const Py_sq_inplace_repeat: c_int = 43;
/// Type slot id for `sq_item`.
pub const Py_sq_item: c_int = 44;
/// Type slot id for `sq_length`.
pub const Py_sq_length: c_int = 45;
/// Type slot id for `sq_repeat`.
pub const Py_sq_repeat: c_int = 46;
/// Type slot id for `tp_alloc`.
pub const Py_tp_alloc: c_int = 47;
/// Type slot id for `tp_base`.
pub const Py_tp_base: c_int = 48;
/// Type slot id for `tp_bases`.
pub const Py_tp_bases: c_int = 49;
/// Type slot id for `tp_call`.
pub const Py_tp_call: c_int = 50;
/// Type slot id for `tp_clear`.
pub const Py_tp_clear: c_int = 51;
/// Type slot id for `tp_dealloc`.
pub const Py_tp_dealloc: c_int = 52;
/// Type slot id for `tp_del`.
pub const Py_tp_del: c_int = 53;
/// Type slot id for `tp_descr_get`.
pub const Py_tp_descr_get: c_int = 54;
/// Type slot id for `tp_descr_set`.
pub const Py_tp_descr_set: c_int = 55;
/// Type slot id for `tp_doc`.
pub const Py_tp_doc: c_int = 56;
/// Type slot id for `tp_getattr`.
pub const Py_tp_getattr: c_int = 57;
/// Type slot id for `tp_getattro`.
pub const Py_tp_getattro: c_int = 58;
/// Type slot id for `tp_hash`.
pub const Py_tp_hash: c_int = 59;
/// Type slot id for `tp_init`.
pub const Py_tp_init: c_int = 60;
/// Type slot id for `tp_is_gc`.
pub const Py_tp_is_gc: c_int = 61;
/// Type slot id for `tp_iter`.
pub const Py_tp_iter: c_int = 62;
/// Type slot id for `tp_iternext`.
pub const Py_tp_iternext: c_int = 63;
/// Type slot id for `tp_methods`.
pub const Py_tp_methods: c_int = 64;
/// Type slot id for `tp_new`.
pub const Py_tp_new: c_int = 65;
/// Type slot id for `tp_repr`.
pub const Py_tp_repr: c_int = 66;
/// Type slot id for `tp_richcompare`.
pub const Py_tp_richcompare: c_int = 67;
/// Type slot id for `tp_setattr`.
pub const Py_tp_setattr: c_int = 68;
/// Type slot id for `tp_setattro`.
pub const Py_tp_setattro: c_int = 69;
/// Type slot id for `tp_str`.
pub const Py_tp_str: c_int = 70;
/// Type slot id for `tp_traverse`.
pub const Py_tp_traverse: c_int = 71;
/// Type slot id for `tp_members`.
pub const Py_tp_members: c_int = 72;
/// Type slot id for `tp_getset`.
pub const Py_tp_getset: c_int = 73;
/// Type slot id for `tp_free`.
pub const Py_tp_free: c_int = 74;
/// Type slot id for `nb_matrix_multiply`.
pub const Py_nb_matrix_multiply: c_int = 75;
/// Type slot id for `nb_inplace_matrix_multiply`.
pub const Py_nb_inplace_matrix_multiply: c_int = 76;
/// Type slot id for `am_await`.
pub const Py_am_await: c_int = 77;
/// Type slot id for `am_aiter`.
pub const Py_am_aiter: c_int = 78;
/// Type slot id for `am_anext`.
pub const Py_am_anext: c_int = 79;
/// Type slot id for `tp_finalize`.
pub const Py_tp_finalize: c_int = 80;
/// Type slot id for `am_send`.
pub const Py_am_send: c_int = 81;
/// Type slot id for `tp_vectorcall`.
pub const Py_tp_vectorcall: c_int = 82;
/// Type slot id for `tp_token`.
pub const Py_tp_token: c_int = 83;
/// Type slot id for `bf_getbuffer`; value 1 under the pre-3.15 limited API.
pub const Py_bf_getbuffer: c_int = 88;
/// Type slot id for `bf_releasebuffer`; value 2 under the pre-3.15 limited API.
pub const Py_bf_releasebuffer: c_int = 89;
/// Type slot id for `mp_ass_subscript`; value 3 under the pre-3.15 limited API.
pub const Py_mp_ass_subscript: c_int = 90;
/// Type slot id for `mp_length`; value 4 under the pre-3.15 limited API.
pub const Py_mp_length: c_int = 91;
/// Slot id whose value points to a nested slot array.
pub const Py_slot_subslots: c_int = 92;
/// Type slot id whose value points to a nested slot array.
pub const Py_tp_slots: c_int = 93;
/// Type slot id giving the type's `name`.
pub const Py_tp_name: c_int = 95;
/// Type slot id giving the type's `basicsize`.
pub const Py_tp_basicsize: c_int = 96;
/// Type slot id giving the type's `extra_basicsize`.
pub const Py_tp_extra_basicsize: c_int = 97;
/// Type slot id giving the type's `itemsize`.
pub const Py_tp_itemsize: c_int = 98;
/// Type slot id giving the type's `flags`.
pub const Py_tp_flags: c_int = 99;
/// Type slot id giving the type's `metaclass`.
pub const Py_tp_metaclass: c_int = 107;
/// Type slot id giving the type's `module`.
pub const Py_tp_module: c_int = 108;
/// Number of defined slot ids.
pub const _Py_slot_COUNT: c_int = 111;
/// Slot id marking an invalid slot.
pub const Py_slot_invalid: c_int = 0xffff;
/// `PySlot` flag: unknown slot ids are ignored.
pub const PySlot_OPTIONAL: u16 = 0x0001;
/// `PySlot` flag: the value is statically allocated.
pub const PySlot_STATIC: u16 = 0x0002;
/// `PySlot` flag: the value was stored through `sl_ptr`.
pub const PySlot_INTPTR: u16 = 0x0004;
