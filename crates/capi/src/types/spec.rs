//! Heap types from specs, slot access and the module association of heap types.
//!
//! `PyType_FromSpec`, `FromSpecWithBases`, `FromModuleAndSpec`, `FromMetaclass`, 3.15's
//! `FromSlots`, `PyType_GetSlot` and `PyType_GetModule*`, as CPython 3.15.2's
//! `type_from_slots_or_spec` and `Python/slots.c` do them.
//!
//! The type object is a `PyHeapTypeObject` with a head (kind `Type`), filled from the slots
//! and then readied by [`super::ready::ready`], which creates and binds its x2 type.

#![expect(
    non_upper_case_globals,
    reason = "CPython's slot id constants used as match patterns"
)]

use core::ffi::{CStr, c_int, c_void};
use core::ptr::{self, null_mut};
use std::ffi::CString;

use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, Name, PyResult, Rt, Type, TypeFlags, mro, string, typeops};

use super::builtin::{PyType_GenericAlloc, type_type};
use super::mirror::subtype_dealloc;
use super::{c_name, name_tail, record, type_of_c, type_to_c};
use crate::ffi::{
    Py_READONLY, Py_RELATIVE_OFFSET, Py_T_PYSSIZET, Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_IMMUTABLETYPE,
    Py_TPFLAGS_ITEMS_AT_END, Py_TPFLAGS_TUPLE_SUBCLASS, Py_ssize_t, PyHeapTypeObject, PyMemberDef,
    PyModuleDef, PyObject, PySlot, PySlot_INTPTR, PySlot_OPTIONAL, PySlot_STATIC, PyType_Slot,
    PyType_Spec, PyTypeObject,
};
use crate::ffi::{
    Py_am_aiter, Py_am_anext, Py_am_await, Py_am_send, Py_bf_getbuffer, Py_bf_releasebuffer,
    Py_mp_ass_subscript, Py_mp_length, Py_mp_subscript, Py_nb_absolute, Py_nb_add, Py_nb_and,
    Py_nb_bool, Py_nb_divmod, Py_nb_float, Py_nb_floor_divide, Py_nb_index, Py_nb_inplace_add,
    Py_nb_inplace_and, Py_nb_inplace_floor_divide, Py_nb_inplace_lshift,
    Py_nb_inplace_matrix_multiply, Py_nb_inplace_multiply, Py_nb_inplace_or, Py_nb_inplace_power,
    Py_nb_inplace_remainder, Py_nb_inplace_rshift, Py_nb_inplace_subtract,
    Py_nb_inplace_true_divide, Py_nb_inplace_xor, Py_nb_int, Py_nb_invert, Py_nb_lshift,
    Py_nb_matrix_multiply, Py_nb_multiply, Py_nb_negative, Py_nb_or, Py_nb_positive, Py_nb_power,
    Py_nb_remainder, Py_nb_rshift, Py_nb_subtract, Py_nb_true_divide, Py_nb_xor, Py_slot_end,
    Py_slot_invalid, Py_slot_subslots, Py_sq_ass_item, Py_sq_concat, Py_sq_contains,
    Py_sq_inplace_concat, Py_sq_inplace_repeat, Py_sq_item, Py_sq_length, Py_sq_repeat,
    Py_tp_alloc, Py_tp_base, Py_tp_bases, Py_tp_basicsize, Py_tp_call, Py_tp_clear, Py_tp_dealloc,
    Py_tp_del, Py_tp_descr_get, Py_tp_descr_set, Py_tp_doc, Py_tp_extra_basicsize, Py_tp_finalize,
    Py_tp_flags, Py_tp_free, Py_tp_getattr, Py_tp_getattro, Py_tp_getset, Py_tp_hash, Py_tp_init,
    Py_tp_is_gc, Py_tp_itemsize, Py_tp_iter, Py_tp_iternext, Py_tp_members, Py_tp_metaclass,
    Py_tp_methods, Py_tp_module, Py_tp_name, Py_tp_new, Py_tp_repr, Py_tp_richcompare,
    Py_tp_setattr, Py_tp_setattro, Py_tp_slots, Py_tp_str, Py_tp_token, Py_tp_traverse,
    Py_tp_vectorcall,
};
use crate::mirror::MirrorKind;
use crate::refcnt;

unsafe extern "C" {
    /// `PyModule_GetState` (W6).
    fn PyModule_GetState(module: *mut PyObject) -> *mut c_void;
    /// `PyModule_GetToken_DuringGC` (W6): the module's token, without exceptions.
    fn PyModule_GetToken_DuringGC(module: *mut PyObject, result: *mut *mut c_void) -> c_int;
}

/// `_Alignof(max_align_t)` of the platform (CPython's `ALIGNOF_MAX_ALIGN_T`), which aligns
/// the type data of `PyType_FromSpec` types with a negative basic size.
pub(crate) const MAX_ALIGN: isize = if cfg!(all(target_vendor = "apple", target_arch = "aarch64")) {
    8
} else {
    16
};

/// CPython's `_align_up`.
const fn align_up(size: isize) -> isize {
    (size + MAX_ALIGN - 1) & !(MAX_ALIGN - 1)
}

/// The names CPython's slot errors show (`_PySlot_names`).
const SLOT_NAMES: [&str; 111] = [
    "Py_slot_end",
    "Py_bf_getbuffer/Py_mod_create",
    "Py_bf_releasebuffer/Py_mod_exec",
    "Py_mp_ass_subscript/Py_mod_multiple_interpreters",
    "Py_mp_length/Py_mod_gil",
    "Py_mp_subscript",
    "Py_nb_absolute",
    "Py_nb_add",
    "Py_nb_and",
    "Py_nb_bool",
    "Py_nb_divmod",
    "Py_nb_float",
    "Py_nb_floor_divide",
    "Py_nb_index",
    "Py_nb_inplace_add",
    "Py_nb_inplace_and",
    "Py_nb_inplace_floor_divide",
    "Py_nb_inplace_lshift",
    "Py_nb_inplace_multiply",
    "Py_nb_inplace_or",
    "Py_nb_inplace_power",
    "Py_nb_inplace_remainder",
    "Py_nb_inplace_rshift",
    "Py_nb_inplace_subtract",
    "Py_nb_inplace_true_divide",
    "Py_nb_inplace_xor",
    "Py_nb_int",
    "Py_nb_invert",
    "Py_nb_lshift",
    "Py_nb_multiply",
    "Py_nb_negative",
    "Py_nb_or",
    "Py_nb_positive",
    "Py_nb_power",
    "Py_nb_remainder",
    "Py_nb_rshift",
    "Py_nb_subtract",
    "Py_nb_true_divide",
    "Py_nb_xor",
    "Py_sq_ass_item",
    "Py_sq_concat",
    "Py_sq_contains",
    "Py_sq_inplace_concat",
    "Py_sq_inplace_repeat",
    "Py_sq_item",
    "Py_sq_length",
    "Py_sq_repeat",
    "Py_tp_alloc",
    "Py_tp_base",
    "Py_tp_bases",
    "Py_tp_call",
    "Py_tp_clear",
    "Py_tp_dealloc",
    "Py_tp_del",
    "Py_tp_descr_get",
    "Py_tp_descr_set",
    "Py_tp_doc",
    "Py_tp_getattr",
    "Py_tp_getattro",
    "Py_tp_hash",
    "Py_tp_init",
    "Py_tp_is_gc",
    "Py_tp_iter",
    "Py_tp_iternext",
    "Py_tp_methods",
    "Py_tp_new",
    "Py_tp_repr",
    "Py_tp_richcompare",
    "Py_tp_setattr",
    "Py_tp_setattro",
    "Py_tp_str",
    "Py_tp_traverse",
    "Py_tp_members",
    "Py_tp_getset",
    "Py_tp_free",
    "Py_nb_matrix_multiply",
    "Py_nb_inplace_matrix_multiply",
    "Py_am_await",
    "Py_am_aiter",
    "Py_am_anext",
    "Py_tp_finalize",
    "Py_am_send",
    "Py_tp_vectorcall",
    "Py_tp_token",
    "Py_mod_create",
    "Py_mod_exec",
    "Py_mod_multiple_interpreters",
    "Py_mod_gil",
    "Py_bf_getbuffer",
    "Py_bf_releasebuffer",
    "Py_mp_ass_subscript",
    "Py_mp_length",
    "Py_slot_subslots",
    "Py_tp_slots",
    "Py_mod_slots",
    "Py_tp_name",
    "Py_tp_basicsize",
    "Py_tp_extra_basicsize",
    "Py_tp_itemsize",
    "Py_tp_flags",
    "Py_mod_name",
    "Py_mod_doc",
    "Py_mod_state_size",
    "Py_mod_methods",
    "Py_mod_state_traverse",
    "Py_mod_state_clear",
    "Py_mod_state_free",
    "Py_tp_metaclass",
    "Py_tp_module",
    "Py_mod_abi",
    "Py_mod_token",
];

/// `_PySlot_GetName`.
fn slot_name(id: c_int) -> &'static str {
    usize::try_from(id)
        .ok()
        .and_then(|index| SLOT_NAMES.get(index))
        .copied()
        .unwrap_or("Py_slot_invalid")
}

/// `_PySlot_resolve_type_slot`: the 3.15 id of a type slot (the pre-3.15 limited-API ids 1…4
/// are the buffer and mapping slots), or `Py_slot_invalid`.
const fn resolve_type_slot(id: u16) -> c_int {
    let id = id as c_int;
    match id {
        1 => Py_bf_getbuffer,
        2 => Py_bf_releasebuffer,
        3 => Py_mp_ass_subscript,
        4 => Py_mp_length,
        0 | 5..=83 | 88..=93 | 95..=99 | 107 | 108 => id,
        _ => Py_slot_invalid,
    }
}

/// How a slot's value is read (`_PySlot_get_dtype`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dtype {
    /// No value (`Py_slot_end`).
    Void,
    /// A data pointer.
    Ptr,
    /// A function pointer.
    Func,
    /// A `Py_ssize_t`.
    Size,
    /// A `uint64_t`.
    Uint64,
}

/// `_PySlot_get_dtype` for type slots.
const fn dtype(id: c_int) -> Dtype {
    match id {
        Py_slot_end => Dtype::Void,
        Py_tp_base | Py_tp_bases | Py_tp_doc | Py_tp_methods | Py_tp_members | Py_tp_getset
        | Py_tp_token | Py_slot_subslots | Py_tp_slots | Py_tp_name | Py_tp_metaclass
        | Py_tp_module => Dtype::Ptr,
        Py_tp_basicsize | Py_tp_extra_basicsize | Py_tp_itemsize => Dtype::Size,
        Py_tp_flags => Dtype::Uint64,
        _ => Dtype::Func,
    }
}

/// How a slot treats a problem (`_PySlot_PROBLEM_HANDLING`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Problem {
    /// Accepted silently.
    Allow,
    /// A `DeprecationWarning` for `PySlot` arrays; silent in legacy structs.
    Deprecated,
    /// A `SystemError`.
    Reject,
}

/// True for the slots of the protocol suites (all function pointers).
const fn suite_slot(id: c_int) -> bool {
    matches!(id, 5..=46 | 75..=79 | 81 | 88..=91)
}

/// `_PySlot_get_duplicate_handling` for type slots.
const fn duplicate_handling(id: c_int) -> Problem {
    match id {
        Py_tp_alloc | Py_tp_base | Py_tp_bases | Py_tp_call | Py_tp_clear | Py_tp_dealloc
        | Py_tp_del | Py_tp_descr_get | Py_tp_descr_set | Py_tp_getattr | Py_tp_getattro
        | Py_tp_hash | Py_tp_init | Py_tp_is_gc | Py_tp_iter | Py_tp_iternext | Py_tp_methods
        | Py_tp_new | Py_tp_repr | Py_tp_richcompare | Py_tp_setattr | Py_tp_setattro
        | Py_tp_str | Py_tp_traverse | Py_tp_getset | Py_tp_free | Py_tp_finalize
        | Py_tp_vectorcall | Py_tp_token => Problem::Deprecated,
        _ if suite_slot(id) => Problem::Deprecated,
        _ => Problem::Reject,
    }
}

/// `_PySlot_get_null_handling` for type slots.
const fn null_handling(id: c_int) -> Problem {
    match id {
        Py_slot_end
        | Py_tp_doc
        | Py_tp_token
        | Py_slot_subslots
        | Py_tp_slots
        | Py_tp_basicsize
        | Py_tp_extra_basicsize
        | Py_tp_itemsize
        | Py_tp_flags => Problem::Allow,
        Py_tp_alloc | Py_tp_base | Py_tp_bases | Py_tp_call | Py_tp_clear | Py_tp_dealloc
        | Py_tp_del | Py_tp_descr_get | Py_tp_descr_set | Py_tp_getattr | Py_tp_getattro
        | Py_tp_hash | Py_tp_init | Py_tp_is_gc | Py_tp_iter | Py_tp_iternext | Py_tp_methods
        | Py_tp_new | Py_tp_repr | Py_tp_richcompare | Py_tp_setattr | Py_tp_setattro
        | Py_tp_str | Py_tp_traverse | Py_tp_getset | Py_tp_free | Py_tp_finalize
        | Py_tp_vectorcall => Problem::Deprecated,
        _ if suite_slot(id) => Problem::Deprecated,
        _ => Problem::Reject,
    }
}

/// `_PySlot_get_must_be_static` for type slots.
const fn must_be_static(id: c_int) -> bool {
    matches!(id, Py_tp_methods | Py_tp_members | Py_tp_getset)
}

/// Maximum nesting of slot arrays (`_PySlot_MAX_NESTING`).
const MAX_NESTING: usize = 5;

/// One level of slot arrays being read.
#[derive(Clone, Copy, Debug)]
enum Level {
    /// A `PyType_Slot` array (legacy struct).
    Legacy(*const PyType_Slot),
    /// A 3.15 `PySlot` array.
    Generic(*const PySlot),
}

/// One resolved slot.
#[derive(Clone, Copy, Debug)]
struct Slot {
    /// The resolved id.
    id: c_int,
    /// The value as a pointer (data or function).
    ptr: *mut c_void,
    /// The value as a size.
    size: Py_ssize_t,
    /// The value as an unsigned integer.
    uint: u64,
}

/// CPython's `_PySlotIterator` (first run: validates and records every slot).
struct SlotReader {
    /// Nested levels (innermost last).
    levels: Vec<Level>,
    /// The outermost array is a legacy struct.
    legacy_root: bool,
    /// Ids seen so far.
    seen: [bool; 112],
    /// The type name for messages, once known.
    name: Option<String>,
}

impl SlotReader {
    /// A reader of `root`.
    fn new(root: Level, name: Option<String>) -> Self {
        Self {
            levels: vec![root],
            legacy_root: matches!(root, Level::Legacy(_)),
            seen: [false; 112],
            name,
        }
    }

    /// Moves the innermost level to its next entry.
    fn advance(&mut self) {
        if let Some(level) = self.levels.last_mut() {
            *level = match *level {
                Level::Legacy(entry) => Level::Legacy(entry.wrapping_add(1)),
                Level::Generic(entry) => Level::Generic(entry.wrapping_add(1)),
            };
        }
    }

    /// True when `id` was seen.
    fn saw(&self, id: c_int) -> bool {
        usize::try_from(id)
            .ok()
            .and_then(|index| self.seen.get(index))
            .copied()
            .unwrap_or(false)
    }

    /// The next slot, `None` at the end.
    ///
    /// # Safety
    /// The arrays are valid and terminated by `Py_slot_end`.
    unsafe fn next(&mut self, rt: &mut Rt) -> PyResult<Option<Slot>> {
        loop {
            let Some(&level) = self.levels.last() else {
                return Ok(None);
            };
            // SAFETY: the current entry of a valid, terminated array (caller contract).
            let (orig, flags, ptr, bits, generic_level) = unsafe {
                match level {
                    Level::Legacy(entry) => {
                        let pfunc = (*entry).pfunc;
                        (
                            (*entry).slot as u16,
                            PySlot_INTPTR,
                            pfunc,
                            pfunc.addr() as u64,
                            false,
                        )
                    }
                    Level::Generic(entry) => {
                        let value = &(*entry).sl_value;
                        (
                            (*entry).sl_id,
                            (*entry).sl_flags,
                            value.sl_ptr,
                            value.sl_uint64,
                            true,
                        )
                    }
                }
            };
            let id = resolve_type_slot(orig);
            if id == Py_slot_invalid {
                if flags & PySlot_OPTIONAL != 0 {
                    self.advance();
                    continue;
                }
                return Err(bad_slot(rt, "type", orig));
            }
            if id == Py_slot_end {
                if flags & PySlot_OPTIONAL != 0 {
                    return Err(rt.raise(
                        Exc::SystemError,
                        format_args!("invalid flags for Py_slot_end: 0x{flags:x}"),
                    ));
                }
                self.levels.pop();
                if self.levels.is_empty() {
                    return Ok(None);
                }
                self.advance();
                continue;
            }
            if id == Py_slot_subslots || id == Py_tp_slots {
                if ptr.is_null() {
                    self.advance();
                    continue;
                }
                if self.levels.len() >= MAX_NESTING {
                    return Err(rt.raise(
                        Exc::SystemError,
                        format_args!(
                            "{} (slot {orig}): too many levels of nested slots",
                            slot_name(id)
                        ),
                    ));
                }
                self.levels.push(if id == Py_slot_subslots {
                    Level::Generic(ptr.cast_const().cast())
                } else {
                    Level::Legacy(ptr.cast_const().cast())
                });
                continue;
            }
            let size = if flags & PySlot_INTPTR != 0 {
                ptr.addr() as isize
            } else {
                bits as i64 as isize
            };
            let uint = if flags & PySlot_INTPTR != 0 {
                ptr.addr() as u64
            } else {
                bits
            };
            let slot = Slot {
                id,
                ptr,
                size,
                uint,
            };
            self.advance();
            self.validate(rt, slot, flags, generic_level)?;
            if id == Py_tp_name && !ptr.is_null() {
                // SAFETY: a type name is a NUL-terminated string.
                self.name = Some(
                    unsafe { CStr::from_ptr(ptr.cast()) }
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            return Ok(Some(slot));
        }
    }

    /// `handle_first_run`: static, NULL and duplicate rules.
    fn validate(
        &mut self,
        rt: &mut Rt,
        slot: Slot,
        flags: u16,
        generic_level: bool,
    ) -> PyResult<()> {
        let id = slot.id;
        if must_be_static(id) && flags & PySlot_STATIC == 0 && generic_level {
            return Err(rt.raise(
                Exc::SystemError,
                format_args!("{} requires PySlot_STATIC", slot_name(id)),
            ));
        }
        let nulls = null_handling(id);
        if nulls != Problem::Allow
            && matches!(dtype(id), Dtype::Ptr | Dtype::Func)
            && slot.ptr.is_null()
        {
            if nulls == Problem::Reject {
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("NULL not allowed for slot {}", slot_name(id)),
                ));
            }
            if !self.legacy_root {
                rt.warn(
                    Exc::DeprecationWarning,
                    &format!("NULL value in slot {} is deprecated", slot_name(id)),
                    1,
                )?;
            }
        }
        let duplicates = duplicate_handling(id);
        if duplicates != Problem::Allow && self.saw(id) {
            let name = self
                .name
                .as_deref()
                .map_or_else(String::new, |name| format!(" {name}"));
            if duplicates == Problem::Reject {
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("type{name} has multiple {} ({id}) slots", slot_name(id)),
                ));
            }
            if !self.legacy_root {
                let message = format!(
                    "type{name} has multiple {} ({id}) slots. This is deprecated.",
                    slot_name(id)
                );
                rt.warn(Exc::DeprecationWarning, &message, 0)?;
            }
        }
        if let Some(seen) = usize::try_from(id)
            .ok()
            .and_then(|index| self.seen.get_mut(index))
        {
            *seen = true;
        }
        Ok(())
    }
}

/// `_PySlot_err_bad_slot`.
fn bad_slot(rt: &mut Rt, kind: &str, id: u16) -> objects::Raised {
    let index = usize::from(id);
    if index < SLOT_NAMES.len() {
        rt.raise(
            Exc::SystemError,
            format_args!("invalid {kind} slot {id} ({})", SLOT_NAMES[index]),
        )
    } else if c_int::from(id) == Py_slot_invalid {
        rt.raise(
            Exc::SystemError,
            format_args!("invalid slot (Py_slot_invalid, {id})"),
        )
    } else {
        rt.raise(
            Exc::SystemError,
            format_args!("unknown {kind} slot ID {id}"),
        )
    }
}

/// The address of the field slot `id` of `tp` (null when its suite is missing), for the
/// function and pointer slots `_PySlot_type_getslot` knows.
///
/// # Safety
/// `tp` is a valid type object (a heap type for `Py_tp_token`).
unsafe fn field(tp: *mut PyTypeObject, id: c_int) -> Option<*mut *mut c_void> {
    macro_rules! own {
        ($field:ident) => {
            // SAFETY: a valid type object (caller contract); the fields are pointer-sized,
            // nullable pointers.
            Some(unsafe { (&raw mut (*tp).$field).cast::<*mut c_void>() })
        };
    }
    macro_rules! suite {
        ($suite:ident, $field:ident) => {{
            // SAFETY: a valid type object; suites are null or valid.
            let suite = unsafe { (*tp).$suite };
            if suite.is_null() {
                Some(null_mut())
            } else {
                // SAFETY: as above.
                Some(unsafe { (&raw mut (*suite).$field).cast::<*mut c_void>() })
            }
        }};
    }
    match id {
        Py_mp_subscript => suite!(tp_as_mapping, mp_subscript),
        Py_mp_ass_subscript => suite!(tp_as_mapping, mp_ass_subscript),
        Py_mp_length => suite!(tp_as_mapping, mp_length),
        Py_nb_absolute => suite!(tp_as_number, nb_absolute),
        Py_nb_add => suite!(tp_as_number, nb_add),
        Py_nb_and => suite!(tp_as_number, nb_and),
        Py_nb_bool => suite!(tp_as_number, nb_bool),
        Py_nb_divmod => suite!(tp_as_number, nb_divmod),
        Py_nb_float => suite!(tp_as_number, nb_float),
        Py_nb_floor_divide => suite!(tp_as_number, nb_floor_divide),
        Py_nb_index => suite!(tp_as_number, nb_index),
        Py_nb_inplace_add => suite!(tp_as_number, nb_inplace_add),
        Py_nb_inplace_and => suite!(tp_as_number, nb_inplace_and),
        Py_nb_inplace_floor_divide => suite!(tp_as_number, nb_inplace_floor_divide),
        Py_nb_inplace_lshift => suite!(tp_as_number, nb_inplace_lshift),
        Py_nb_inplace_multiply => suite!(tp_as_number, nb_inplace_multiply),
        Py_nb_inplace_or => suite!(tp_as_number, nb_inplace_or),
        Py_nb_inplace_power => suite!(tp_as_number, nb_inplace_power),
        Py_nb_inplace_remainder => suite!(tp_as_number, nb_inplace_remainder),
        Py_nb_inplace_rshift => suite!(tp_as_number, nb_inplace_rshift),
        Py_nb_inplace_subtract => suite!(tp_as_number, nb_inplace_subtract),
        Py_nb_inplace_true_divide => suite!(tp_as_number, nb_inplace_true_divide),
        Py_nb_inplace_xor => suite!(tp_as_number, nb_inplace_xor),
        Py_nb_int => suite!(tp_as_number, nb_int),
        Py_nb_invert => suite!(tp_as_number, nb_invert),
        Py_nb_lshift => suite!(tp_as_number, nb_lshift),
        Py_nb_multiply => suite!(tp_as_number, nb_multiply),
        Py_nb_negative => suite!(tp_as_number, nb_negative),
        Py_nb_or => suite!(tp_as_number, nb_or),
        Py_nb_positive => suite!(tp_as_number, nb_positive),
        Py_nb_power => suite!(tp_as_number, nb_power),
        Py_nb_remainder => suite!(tp_as_number, nb_remainder),
        Py_nb_rshift => suite!(tp_as_number, nb_rshift),
        Py_nb_subtract => suite!(tp_as_number, nb_subtract),
        Py_nb_true_divide => suite!(tp_as_number, nb_true_divide),
        Py_nb_xor => suite!(tp_as_number, nb_xor),
        Py_nb_matrix_multiply => suite!(tp_as_number, nb_matrix_multiply),
        Py_nb_inplace_matrix_multiply => suite!(tp_as_number, nb_inplace_matrix_multiply),
        Py_sq_ass_item => suite!(tp_as_sequence, sq_ass_item),
        Py_sq_concat => suite!(tp_as_sequence, sq_concat),
        Py_sq_contains => suite!(tp_as_sequence, sq_contains),
        Py_sq_inplace_concat => suite!(tp_as_sequence, sq_inplace_concat),
        Py_sq_inplace_repeat => suite!(tp_as_sequence, sq_inplace_repeat),
        Py_sq_item => suite!(tp_as_sequence, sq_item),
        Py_sq_length => suite!(tp_as_sequence, sq_length),
        Py_sq_repeat => suite!(tp_as_sequence, sq_repeat),
        Py_am_await => suite!(tp_as_async, am_await),
        Py_am_aiter => suite!(tp_as_async, am_aiter),
        Py_am_anext => suite!(tp_as_async, am_anext),
        Py_am_send => suite!(tp_as_async, am_send),
        Py_bf_getbuffer => suite!(tp_as_buffer, bf_getbuffer),
        Py_bf_releasebuffer => suite!(tp_as_buffer, bf_releasebuffer),
        Py_tp_alloc => own!(tp_alloc),
        Py_tp_base => own!(tp_base),
        Py_tp_bases => own!(tp_bases),
        Py_tp_call => own!(tp_call),
        Py_tp_clear => own!(tp_clear),
        Py_tp_dealloc => own!(tp_dealloc),
        Py_tp_del => own!(tp_del),
        Py_tp_descr_get => own!(tp_descr_get),
        Py_tp_descr_set => own!(tp_descr_set),
        Py_tp_doc => own!(tp_doc),
        Py_tp_getattr => own!(tp_getattr),
        Py_tp_getattro => own!(tp_getattro),
        Py_tp_hash => own!(tp_hash),
        Py_tp_init => own!(tp_init),
        Py_tp_is_gc => own!(tp_is_gc),
        Py_tp_iter => own!(tp_iter),
        Py_tp_iternext => own!(tp_iternext),
        Py_tp_methods => own!(tp_methods),
        Py_tp_new => own!(tp_new),
        Py_tp_repr => own!(tp_repr),
        Py_tp_richcompare => own!(tp_richcompare),
        Py_tp_setattr => own!(tp_setattr),
        Py_tp_setattro => own!(tp_setattro),
        Py_tp_str => own!(tp_str),
        Py_tp_traverse => own!(tp_traverse),
        Py_tp_members => own!(tp_members),
        Py_tp_getset => own!(tp_getset),
        Py_tp_free => own!(tp_free),
        Py_tp_finalize => own!(tp_finalize),
        Py_tp_vectorcall => own!(tp_vectorcall),
        Py_tp_token => {
            // SAFETY: a valid type object.
            if unsafe { (*tp).tp_flags } & Py_TPFLAGS_HEAPTYPE == 0 {
                Some(null_mut())
            } else {
                // SAFETY: a heap type object is a `PyHeapTypeObject`.
                Some(unsafe {
                    (&raw mut (*tp.cast::<PyHeapTypeObject>()).ht_token).cast::<*mut c_void>()
                })
            }
        }
        _ => None,
    }
}

/// `PyType_GetSlot`: the function or pointer in slot `slot` of `tp` (null when unset);
/// `SystemError` for an id that is not a type slot.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetSlot(tp: *mut PyTypeObject, slot: c_int) -> *mut c_void {
    let id = resolve_type_slot(slot as u16);
    // SAFETY: valid type object (caller contract).
    match unsafe { field(tp, id) } {
        Some(address) if address.is_null() => null_mut(),
        // SAFETY: the field's address.
        Some(address) => unsafe { *address },
        None => {
            // SAFETY: exported-function contract.
            let rt = unsafe { crate::rt() };
            let _raised = bad_slot(rt, "PyType_GetSlot", id as u16);
            null_mut()
        }
    }
}

/// `special_offset_from_member`.
///
/// # Safety
/// `member` is null or a valid member definition.
unsafe fn special_offset(
    rt: &mut Rt,
    member: *const PyMemberDef,
    data_offset: Py_ssize_t,
) -> PyResult<Py_ssize_t> {
    if member.is_null() {
        return Ok(0);
    }
    // SAFETY: valid member definition (caller contract).
    let (kind, flags, offset, name) = unsafe {
        (
            (*member).r#type,
            (*member).flags,
            (*member).offset,
            CStr::from_ptr((*member).name),
        )
    };
    let name = name.to_string_lossy();
    if kind != Py_T_PYSSIZET {
        return Err(rt.raise(
            Exc::SystemError,
            format_args!("type of {name} must be Py_T_PYSSIZET"),
        ));
    }
    if flags == Py_READONLY {
        return Ok(offset);
    }
    if flags == Py_READONLY | Py_RELATIVE_OFFSET {
        return Ok(offset + data_offset);
    }
    Err(rt.raise(
        Exc::SystemError,
        format_args!("flags for {name} must be Py_READONLY or (Py_READONLY | Py_RELATIVE_OFFSET)"),
    ))
}

/// Where a heap type's description comes from.
#[derive(Clone, Copy, Debug)]
enum Source {
    /// A `PyType_Spec`.
    Spec(*mut PyType_Spec),
    /// A 3.15 `PySlot` array.
    Slots(*mut PySlot),
}

/// CPython's `type_from_slots_or_spec`: a new reference to the heap type, or null.
///
/// # Safety
/// After init; the description is valid; `metaclass`, `module` and `bases_in` are null or
/// valid objects.
#[expect(
    clippy::too_many_lines,
    reason = "CPython's type_from_slots_or_spec, step by step"
)]
#[expect(
    clippy::used_underscore_binding,
    reason = "CPython's PyHeapTypeObject._ht_tpname"
)]
unsafe fn from_slots_or_spec(
    rt: &mut Rt,
    source: Source,
    metaclass_in: *mut PyTypeObject,
    module_in: *mut PyObject,
    bases_in: *mut PyObject,
) -> PyResult<*mut PyObject> {
    let mut metaclass = metaclass_in;
    let mut module = module_in;
    let mut nmembers = 0_usize;
    let mut weaklist_member: *const PyMemberDef = ptr::null();
    let mut dict_member: *const PyMemberDef = ptr::null();
    let mut vectorcall_member: *const PyMemberDef = ptr::null();
    let mut basicsize: Py_ssize_t = 0;
    let mut extra_basicsize: Py_ssize_t = 0;
    let mut itemsize: Py_ssize_t = 0;
    let mut flags: u64 = 0;
    let mut token: *mut c_void = null_mut();
    let mut have_relative = false;
    let mut max_relative: Py_ssize_t = 0;
    let mut bases_slot: *mut PyObject = null_mut();
    let mut doc: Option<CString> = None;
    let mut name: Option<String> = None;

    let (root, is_spec) = match source {
        Source::Spec(spec) => {
            // SAFETY: valid spec (caller contract).
            unsafe {
                if (*spec).basicsize > 0 {
                    basicsize = (*spec).basicsize as Py_ssize_t;
                }
                if (*spec).basicsize < 0 {
                    extra_basicsize = -((*spec).basicsize as Py_ssize_t);
                }
                itemsize = (*spec).itemsize as Py_ssize_t;
                flags = u64::from((*spec).flags);
                if !(*spec).name.is_null() {
                    name = Some(CStr::from_ptr((*spec).name).to_string_lossy().into_owned());
                }
                (Level::Legacy((*spec).slots), true)
            }
        }
        Source::Slots(slots) => (Level::Generic(slots), false),
    };
    let mut reader = SlotReader::new(root, name.clone());
    let mut collected = Vec::new();
    // SAFETY: valid, terminated slot arrays (caller contract).
    while let Some(slot) = unsafe { reader.next(rt) }? {
        let no_spec = |rt: &mut Rt| -> PyResult<()> {
            if is_spec {
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("{} must not be used with PyType_Spec", slot_name(slot.id)),
                ));
            }
            Ok(())
        };
        match slot.id {
            Py_tp_name => {
                no_spec(rt)?;
                // SAFETY: a type name is a NUL-terminated string.
                name = Some(
                    unsafe { CStr::from_ptr(slot.ptr.cast()) }
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            Py_tp_metaclass => {
                no_spec(rt)?;
                metaclass = slot.ptr.cast();
            }
            Py_tp_module => {
                no_spec(rt)?;
                module = slot.ptr.cast();
            }
            Py_tp_bases => bases_slot = slot.ptr.cast(),
            Py_tp_base => {
                if !reader.saw(Py_tp_bases) {
                    bases_slot = slot.ptr.cast();
                }
            }
            Py_tp_basicsize => {
                no_spec(rt)?;
                basicsize = slot.size;
                if basicsize <= 0 {
                    return Err(rt.raise(Exc::SystemError, "Py_tp_basicsize must be positive"));
                }
            }
            Py_tp_extra_basicsize => {
                no_spec(rt)?;
                extra_basicsize = slot.size;
                if extra_basicsize <= 0 {
                    return Err(
                        rt.raise(Exc::SystemError, "Py_tp_extra_basicsize must be positive")
                    );
                }
            }
            Py_tp_itemsize => {
                no_spec(rt)?;
                itemsize = slot.size;
                if itemsize <= 0 {
                    return Err(rt.raise(Exc::SystemError, "Py_tp_itemsize must be positive"));
                }
            }
            Py_tp_flags => {
                no_spec(rt)?;
                flags = slot.uint & 0xFFFF_FFFF;
            }
            Py_tp_members => {
                let mut member = slot.ptr.cast::<PyMemberDef>().cast_const();
                // SAFETY: a sentinel-terminated member table.
                unsafe {
                    while !(*member).name.is_null() {
                        nmembers += 1;
                        if (*member).flags & Py_RELATIVE_OFFSET != 0 {
                            if (*member).offset < 0 {
                                return Err(rt.raise(
                                    Exc::SystemError,
                                    "Member offset must not be negative",
                                ));
                            }
                            have_relative = true;
                            max_relative = max_relative.max((*member).offset);
                        }
                        match CStr::from_ptr((*member).name).to_bytes() {
                            b"__weaklistoffset__" => weaklist_member = member,
                            b"__dictoffset__" => dict_member = member,
                            b"__vectorcalloffset__" => vectorcall_member = member,
                            _ => {}
                        }
                        member = member.add(1);
                    }
                }
            }
            Py_tp_token => {
                token = slot.ptr;
                if token.is_null() {
                    match source {
                        Source::Spec(spec) => token = spec.cast(),
                        Source::Slots(_) => {
                            return Err(rt.raise(
                                Exc::SystemError,
                                "Py_tp_token: Py_TP_USE_SPEC (NULL) can only be used with PyType_Spec",
                            ));
                        }
                    }
                }
            }
            Py_tp_doc => {
                doc = if slot.ptr.is_null() {
                    None
                } else {
                    // SAFETY: a docstring is a NUL-terminated string.
                    Some(unsafe { CStr::from_ptr(slot.ptr.cast()) }.to_owned())
                };
            }
            _ => {}
        }
        collected.push(slot);
    }

    let Some(name) = name else {
        return Err(rt.raise(
            Exc::SystemError,
            if is_spec {
                "Type spec does not define the name field."
            } else {
                "Py_tp_name slot is required."
            },
        ));
    };
    if reader.saw(Py_tp_basicsize) && reader.saw(Py_tp_extra_basicsize) {
        return Err(rt.raise(
            Exc::SystemError,
            format_args!(
                "type {name}: Py_tp_basicsize and Py_tp_extra_basicsize are mutually exclusive"
            ),
        ));
    }
    if have_relative {
        if extra_basicsize == 0 {
            return Err(rt.raise(
                Exc::SystemError,
                "With Py_RELATIVE_OFFSET, basicsize must be extended",
            ));
        }
        if max_relative >= extra_basicsize {
            return Err(rt.raise(
                Exc::SystemError,
                "Member offset out of range (0..extra_basicsize)",
            ));
        }
    }
    let short = string::from_str(rt, name_tail(&name))?;
    let tp_name = CString::new(name.as_str()).unwrap_or_default();

    // Bases (a tuple, or one base).
    let bases_arg = if bases_in.is_null() {
        bases_slot
    } else {
        bases_in
    };
    let bases_value = if bases_arg.is_null() {
        let object = rt.ty(BuiltinType::Object).value(rt);
        tuple::from_slice(rt, &[object])?
    } else {
        // SAFETY: a valid object (caller contract).
        let is_tuple = unsafe {
            let tp = (*bases_arg).ob_type;
            !tp.is_null() && (*tp).tp_flags & Py_TPFLAGS_TUPLE_SUBCLASS != 0
        };
        // SAFETY: as above.
        let value = unsafe { crate::mirror::value(rt, bases_arg) }?;
        if is_tuple {
            value
        } else {
            tuple::from_slice(rt, &[value])?
        }
    };
    let Some(bases) = Gc::<Tuple>::downcast(bases_value) else {
        return Err(rt.raise(Exc::SystemError, "bases must be a tuple"));
    };
    if flags & Py_TPFLAGS_IMMUTABLETYPE != 0 {
        for index in 0..tuple::len(bases) {
            let Some(base) = Gc::<Type>::downcast(tuple::item(bases, index)) else {
                continue;
            };
            if !base.has_flags(TypeFlags::IMMUTABLE) {
                let base_name = typeops::fully_qualified_name(rt, base)?;
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("Creating immutable type {name} from mutable base {base_name}"),
                ));
            }
        }
    }
    let best = mro::best_base(rt, bases)?;
    // SAFETY: after init.
    let base_tp = unsafe { type_to_c(rt, best) }?;

    // The metaclass.
    let meta_requested = if metaclass.is_null() {
        rt.ty(BuiltinType::Type)
    } else {
        // SAFETY: a valid type object (caller contract).
        unsafe { super::ensure_ready(rt, metaclass) }?
    };
    let mut meta = mro::calculate_metaclass(rt, meta_requested, bases)?;
    // SAFETY: after init.
    let mut meta_tp = unsafe { type_to_c(rt, meta) }?;
    // SAFETY: valid type objects.
    let custom_new = unsafe {
        let type_new = (*type_type()).tp_new.map(|f| f as *const c_void);
        (*meta_tp)
            .tp_new
            .is_some_and(|new| Some(new as *const c_void) != type_new)
    };
    if custom_new {
        if !metaclass.is_null() {
            return Err(rt.raise(
                Exc::TypeError,
                "Metaclasses with custom tp_new are not supported.",
            ));
        }
        // No metaclass requested, but a base's metaclass has its own `tp_new` (Cython's
        // `cdef class KeyValueMetadata(_Metadata, Mapping)`, whose `Mapping` is an
        // `abc.ABCMeta` class): CPython refuses, but x2's headers put Cython on this path
        // where CPython builds have Cython make a static type, which `PyType_Ready` leaves an
        // instance of `type`. The type is made an instance of `type` the same way (ADR 0178).
        meta = rt.ty(BuiltinType::Type);
        // SAFETY: after init.
        meta_tp = unsafe { type_to_c(rt, meta) }?;
    }

    // Sizes and special offsets.
    // SAFETY: valid type objects.
    let (base_basic, base_item, base_flags) = unsafe {
        (
            (*base_tp).tp_basicsize,
            (*base_tp).tp_itemsize,
            (*base_tp).tp_flags,
        )
    };
    let mut data_offset = basicsize;
    if extra_basicsize != 0 {
        data_offset = align_up(base_basic);
        basicsize = data_offset + align_up(extra_basicsize);
        if base_item != 0
            && (base_flags | flags as core::ffi::c_ulong) & Py_TPFLAGS_ITEMS_AT_END == 0
        {
            return Err(rt.raise(
                Exc::SystemError,
                "Cannot extend variable-size class without Py_TPFLAGS_ITEMS_AT_END.",
            ));
        }
    }
    if basicsize == 0 {
        basicsize = base_basic;
    }
    // SAFETY: members found in the slot tables.
    let (weaklist_offset, dict_offset, vectorcall_offset) = unsafe {
        (
            special_offset(rt, weaklist_member, data_offset)?,
            special_offset(rt, dict_member, data_offset)?,
            special_offset(rt, vectorcall_member, data_offset)?,
        )
    };

    // The type object: a PyHeapTypeObject (as large as the metatype's instances) followed by
    // the copied member table.
    // SAFETY: after init.
    let object_size = unsafe { super::mirror::type_object_size(rt, meta) };
    let members_offset = object_size;
    let total = members_offset + (nmembers + 1) * size_of::<PyMemberDef>();
    // SAFETY: after init; `meta_tp` is a valid type object.
    let op = unsafe { crate::mirror::alloc_object(rt, total, MirrorKind::Type, meta_tp) }?;
    let tp = op.cast::<PyTypeObject>();
    let heap = op.cast::<PyHeapTypeObject>();
    // SAFETY: the fresh zeroed block; references stored below are owned by the type and
    // released by the Type kind's clear.
    let filled = unsafe {
        (|| -> PyResult<()> {
            let record = super::attach_record(tp, super::Origin::CHeap);
            record.busy = true;
            (*tp).tp_flags = flags as core::ffi::c_ulong | Py_TPFLAGS_HEAPTYPE;
            if !module.is_null() {
                refcnt::incref(module);
                (*heap).ht_module = module;
            }
            (*tp).tp_as_async = &raw mut (*heap).as_async;
            (*tp).tp_as_number = &raw mut (*heap).as_number;
            (*tp).tp_as_sequence = &raw mut (*heap).as_sequence;
            (*tp).tp_as_mapping = &raw mut (*heap).as_mapping;
            (*tp).tp_as_buffer = &raw mut (*heap).as_buffer;
            refcnt::incref(base_tp.cast());
            (*tp).tp_base = base_tp;
            (*tp).tp_bases = crate::mirror::try_new_ref(rt, bases_value)?;
            if let Some(text) = doc.take() {
                (*tp).tp_doc = text.as_ptr();
                if let Some(record) = super::record(tp) {
                    record.doc = Some(text);
                }
            }
            (*heap).ht_name = crate::mirror::try_new_ref(rt, short)?;
            refcnt::incref((*heap).ht_name);
            (*heap).ht_qualname = (*heap).ht_name;
            (*tp).tp_name = tp_name.as_ptr();
            (*heap)._ht_tpname = tp_name.as_ptr().cast_mut();
            if let Some(record) = super::record(tp) {
                record.name = Some(tp_name);
            }
            (*heap).ht_token = token;
            (*tp).tp_basicsize = basicsize;
            (*tp).tp_itemsize = itemsize;

            // Second pass: the field slots.
            for slot in &collected {
                match slot.id {
                    Py_tp_base | Py_tp_bases | Py_tp_doc | Py_tp_token => {}
                    Py_tp_members => {
                        let source = slot.ptr.cast::<PyMemberDef>().cast_const();
                        let target = op.byte_add(members_offset).cast::<PyMemberDef>();
                        ptr::copy_nonoverlapping(source, target, nmembers);
                        for index in 0..nmembers {
                            let member = target.add(index);
                            if (*member).flags & Py_RELATIVE_OFFSET != 0 {
                                (*member).flags &= !Py_RELATIVE_OFFSET;
                                (*member).offset += data_offset;
                            }
                        }
                        (*tp).tp_members = target;
                    }
                    id => {
                        if let Some(address) = field(tp, id)
                            && !address.is_null()
                        {
                            *address = slot.ptr;
                        }
                    }
                }
            }
            if (*tp).tp_dealloc.is_none() {
                (*tp).tp_dealloc = Some(subtype_dealloc);
            }
            (*tp).tp_vectorcall_offset = vectorcall_offset;
            (*tp).tp_weaklistoffset = weaklist_offset;
            (*tp).tp_dictoffset = dict_offset;
            if let Some(record) = super::record(tp) {
                record.busy = false;
            }
            Ok(())
        })()
    };
    if let Err(raised) = filled {
        // SAFETY: our only reference; the unbound block is cleared and freed.
        unsafe { refcnt::decref(op) };
        return Err(raised);
    }
    // SAFETY: a filled heap type object.
    let finished = unsafe { finish_heap_type(rt, tp, &name, weaklist_offset, dict_offset) };
    if let Err(raised) = finished {
        // SAFETY: our reference.
        unsafe { refcnt::decref(op) };
        return Err(raised);
    }
    Ok(op)
}

/// The steps of `type_from_slots_or_spec` after the type object is filled: readying, the
/// size checks, `__doc__`, removal of the special offset members, `__module__`.
///
/// # Safety
/// After init; `tp` is a filled, unbound spec-made heap type.
unsafe fn finish_heap_type(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    name: &str,
    weaklist: Py_ssize_t,
    dictoffset: Py_ssize_t,
) -> PyResult<()> {
    // SAFETY: forwarded caller contract.
    unsafe {
        super::ready::ready(rt, tp)?;
        let generic_alloc: unsafe extern "C" fn(*mut PyTypeObject, Py_ssize_t) -> *mut PyObject =
            PyType_GenericAlloc;
        if (*tp)
            .tp_alloc
            .is_some_and(|alloc| core::ptr::fn_addr_eq(alloc, generic_alloc))
        {
            check_sizes(rt, tp)?;
        }
    }
    // SAFETY: a ready type object.
    let Some(ty) = (unsafe { type_of_c(tp) }) else {
        return Err(rt.raise(Exc::SystemError, "PyType_Ready did not bind the type"));
    };
    let Some(ns) = Gc::<Dict>::downcast(ty.dict.get()) else {
        return Err(rt.raise(Exc::SystemError, "a C type has no type dict"));
    };
    // SAFETY: a valid type object.
    let doc = unsafe { (*tp).tp_doc };
    if !doc.is_null() {
        // SAFETY: an owned NUL-terminated copy.
        let text = unsafe { CStr::from_ptr(doc) }.to_string_lossy();
        // The internal docstring: x2 derives `__doc__` and `__text_signature__` from it.
        let value = string::from_str(rt, &text)?;
        let key = rt.name(Name::Doc);
        dict::setitem(rt, ns, key, value)?;
    }
    if weaklist != 0 {
        let key = objects::intern::intern_static(rt, "__weaklistoffset__")?;
        dict::delitem(rt, ns, key)?;
    }
    if dictoffset != 0 {
        let key = objects::intern::intern_static(rt, "__dictoffset__")?;
        dict::delitem(rt, ns, key)?;
    }
    let module_key = rt.name(Name::Module);
    if dict::lookup(rt, ns, module_key)?.is_none() {
        if let Some(dot) = name.rfind('.') {
            let module = string::from_str(rt, &name[..dot])?;
            dict::setitem(rt, ns, module_key, module)?;
        } else {
            let message = format!("builtin type {name:.200} has no __module__ attribute");
            rt.warn(Exc::DeprecationWarning, &message, 1)?;
        }
    }
    objects::slots::type_modified(rt, ty, objects::slots::Change::Attribute)?;
    // SAFETY: a valid type object; the C fields still match the namespace.
    unsafe {
        (*tp).tp_version_tag = ty.version.get();
        if let Some(record) = record(tp) {
            record.version = ty.version.get();
        }
    }
    Ok(())
}

/// `check_basicsize_includes_size_and_offsets`.
///
/// # Safety
/// `tp` is a valid type object.
unsafe fn check_sizes(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<()> {
    // SAFETY: valid type objects (caller contract).
    unsafe {
        let name = c_name(tp);
        let max = (*tp).tp_basicsize;
        let base = (*tp).tp_base;
        if !base.is_null() && (*base).tp_basicsize > max {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "tp_basicsize for type '{name}' ({max}) is too small for base '{}' ({})",
                    c_name(base),
                    (*base).tp_basicsize
                ),
            ));
        }
        let pointer = size_of::<usize>() as Py_ssize_t;
        if (*tp).tp_weaklistoffset + pointer > max {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "weaklist offset {} is out of bounds for type '{name}' (tp_basicsize = {max})",
                    (*tp).tp_weaklistoffset
                ),
            ));
        }
        if (*tp).tp_dictoffset + pointer > max {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "dict offset {} is out of bounds for type '{name}' (tp_basicsize = {max})",
                    (*tp).tp_dictoffset
                ),
            ));
        }
        if (*tp).tp_vectorcall_offset + pointer > max {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("vectorcall offset {} is out of bounds for type '{name}' (tp_basicsize = {max})", (*tp).tp_vectorcall_offset),
            ));
        }
    }
    Ok(())
}

/// Shared exported body: runs [`from_slots_or_spec`] and returns its result or null.
unsafe fn from_source(
    source: Source,
    metaclass: *mut PyTypeObject,
    module: *mut PyObject,
    bases: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { from_slots_or_spec(rt, source, metaclass, module, bases) }.unwrap_or(null_mut())
}

/// `PyType_FromMetaclass`: a new heap type from `spec` with metaclass `metaclass` (or
/// `type`), associated with `module`, over `bases` (a type or tuple; or the spec's bases).
///
/// # Safety
/// `spec` is a valid spec; the other arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_FromMetaclass(
    metaclass: *mut PyTypeObject,
    module: *mut PyObject,
    spec: *mut PyType_Spec,
    bases: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { from_source(Source::Spec(spec), metaclass, module, bases) }
}

/// `PyType_FromModuleAndSpec`: `PyType_FromMetaclass(NULL, module, spec, bases)`.
///
/// # Safety
/// As for [`PyType_FromMetaclass`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_FromModuleAndSpec(
    module: *mut PyObject,
    spec: *mut PyType_Spec,
    bases: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { from_source(Source::Spec(spec), null_mut(), module, bases) }
}

/// `PyType_FromSpecWithBases`: `PyType_FromMetaclass(NULL, NULL, spec, bases)`.
///
/// # Safety
/// As for [`PyType_FromMetaclass`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_FromSpecWithBases(
    spec: *mut PyType_Spec,
    bases: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { from_source(Source::Spec(spec), null_mut(), null_mut(), bases) }
}

/// `PyType_FromSpec`: `PyType_FromMetaclass(NULL, NULL, spec, NULL)`.
///
/// # Safety
/// `spec` is a valid spec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_FromSpec(spec: *mut PyType_Spec) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { from_source(Source::Spec(spec), null_mut(), null_mut(), null_mut()) }
}

/// `PyType_FromSlots` (3.15): a new heap type from a `PySlot` array (name, sizes, flags,
/// metaclass and module are slots too).
///
/// # Safety
/// `slots` is a valid, terminated slot array.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_FromSlots(slots: *mut PySlot) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { from_source(Source::Slots(slots), null_mut(), null_mut(), null_mut()) }
}

/// The `ht_module` of a heap type (null for other types).
///
/// # Safety
/// `tp` is a valid type object.
unsafe fn heap_module(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: a heap type object is a `PyHeapTypeObject` (statics never carry HEAPTYPE).
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            return null_mut();
        }
        (*tp.cast::<PyHeapTypeObject>()).ht_module
    }
}

/// `PyType_GetModule`: the module of a heap type made by `PyType_FromModuleAndSpec`
/// (borrowed); `TypeError` otherwise.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModule(tp: *mut PyTypeObject) -> *mut PyObject {
    // The runtime and the name are only looked up on the error paths: this runs on every
    // call of a module-state-using C method (`_decimal`'s arithmetic).
    // SAFETY: valid type object (caller contract).
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            let name = c_name(tp);
            let _raised = crate::rt().raise(
                Exc::TypeError,
                format_args!("PyType_GetModule: Type '{name}' is not a heap type"),
            );
            return null_mut();
        }
        let module = heap_module(tp);
        if module.is_null() {
            let name = c_name(tp);
            let _raised = crate::rt().raise(
                Exc::TypeError,
                format_args!("PyType_GetModule: Type '{name}' has no associated module"),
            );
        }
        module
    }
}

/// `PyType_GetModule_DuringGC`: the module of a heap type, or null (no exception).
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModule_DuringGC(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { heap_module(tp) }
}

/// `PyType_GetModuleState`: the state of [`PyType_GetModule`]'s module.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModuleState(tp: *mut PyTypeObject) -> *mut c_void {
    // SAFETY: forwarded caller contract.
    let module = unsafe { PyType_GetModule(tp) };
    if module.is_null() {
        return null_mut();
    }
    // SAFETY: a module object.
    unsafe { PyModule_GetState(module) }
}

/// `PyType_GetModuleState_DuringGC`: as [`PyType_GetModuleState`] without exceptions.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModuleState_DuringGC(tp: *mut PyTypeObject) -> *mut c_void {
    // SAFETY: forwarded caller contract.
    let module = unsafe { heap_module(tp) };
    if module.is_null() {
        return null_mut();
    }
    // SAFETY: a module object.
    unsafe { PyModule_GetState(module) }
}

/// The module token of `module` (its definition, or `Py_mod_token`).
///
/// # Safety
/// `module` is a valid module object.
unsafe fn module_token(module: *mut PyObject) -> *mut c_void {
    let mut token = null_mut();
    // SAFETY: a module object; `token` is writable.
    if unsafe { PyModule_GetToken_DuringGC(module, &raw mut token) } < 0 {
        return null_mut();
    }
    token
}

/// `PyType_GetModuleByToken_DuringGC`: the module of the first heap class of the MRO whose
/// module has `token` (borrowed), or null.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModuleByToken_DuringGC(
    tp: *mut PyTypeObject,
    token: *const c_void,
) -> *mut PyObject {
    // SAFETY: valid type object (caller contract).
    if !tp.is_null() && unsafe { (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE != 0 } {
        // SAFETY: a heap type object (checked above).
        let module = unsafe { heap_module(tp) };
        // SAFETY: `module` is null or a valid module object.
        if !module.is_null() && unsafe { module_token(module).cast_const() } == token {
            return module;
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let had_exception = rt.is_pending();
    // SAFETY: valid type object (caller contract).
    let found = unsafe { module_by_token(rt, tp, token) };
    if let Ok(module) = found {
        module
    } else {
        if !had_exception {
            rt.clear_exception();
        }
        null_mut()
    }
}

/// Shared body of the module-by-token lookups.
unsafe fn module_by_token(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    token: *const c_void,
) -> PyResult<*mut PyObject> {
    // SAFETY: valid type objects (caller contract).
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            return Ok(null_mut());
        }
        let module = heap_module(tp);
        if !module.is_null() && module_token(module).cast_const() == token {
            return Ok(module);
        }
        let Some(ty) = type_of_c(tp) else {
            return Ok(null_mut());
        };
        for class in mro::mro_types(ty).skip(1) {
            let class_tp = type_to_c(rt, class)?;
            let module = heap_module(class_tp);
            if !module.is_null() && module_token(module).cast_const() == token {
                return Ok(module);
            }
        }
    }
    Ok(null_mut())
}

/// `PyType_GetModuleByDef`: the module of the first heap class of the MRO created from
/// `def` (borrowed); `TypeError` when none.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModuleByDef(
    tp: *mut PyTypeObject,
    def: *mut PyModuleDef,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let module = unsafe { PyType_GetModuleByToken_DuringGC(tp, def.cast_const().cast()) };
    if module.is_null() {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        // SAFETY: valid type object.
        let name = unsafe { c_name(tp) };
        let _raised = rt.raise(
            Exc::TypeError,
            format_args!("PyType_GetModuleByDef: No superclass of '{name}' has the given module"),
        );
    }
    module
}

/// `PyType_GetModuleByToken`: [`PyType_GetModuleByDef`] as a new reference.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModuleByToken(
    tp: *mut PyTypeObject,
    token: *const c_void,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let module = unsafe { PyType_GetModuleByDef(tp, token.cast_mut().cast()) };
    if !module.is_null() {
        // SAFETY: a valid module the caller receives a reference to.
        unsafe { refcnt::incref(module) };
    }
    module
}

/// `PyType_GetTypeDataSize`: the bytes of the type's own data after its base's aligned basic
/// size (0 when none).
///
/// # Safety
/// `cls` is a valid type object with a base.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetTypeDataSize(cls: *mut PyTypeObject) -> Py_ssize_t {
    // SAFETY: valid type objects (caller contract).
    unsafe {
        let base = (*cls).tp_base;
        let base_size = if base.is_null() {
            0
        } else {
            (*base).tp_basicsize
        };
        ((*cls).tp_basicsize - align_up(base_size)).max(0)
    }
}
