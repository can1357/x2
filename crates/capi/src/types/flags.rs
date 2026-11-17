//! `tp_flags` ↔ x2 [`TypeFlags`] (`docs/contracts/capi.md` §8).
//!
//! C code tests type kinds through `tp_flags` (`PyLong_Check`, `PyTuple_Check`,
//! `PyType_Check`, …), so every `PyTypeObject` the bridge hands out carries the fast-subclass
//! bits of its x2 type. Types created from C descriptions get their x2 flags from the C ones.

use core::ffi::c_ulong;

use objects::{Gc, Type, TypeFlags};

use crate::ffi::{
    Py_TPFLAGS_BASE_EXC_SUBCLASS, Py_TPFLAGS_BASETYPE, Py_TPFLAGS_BYTES_SUBCLASS,
    Py_TPFLAGS_DICT_SUBCLASS, Py_TPFLAGS_DISALLOW_INSTANTIATION, Py_TPFLAGS_HEAPTYPE,
    Py_TPFLAGS_IMMUTABLETYPE, Py_TPFLAGS_IS_ABSTRACT, Py_TPFLAGS_LIST_SUBCLASS,
    Py_TPFLAGS_LONG_SUBCLASS, Py_TPFLAGS_MANAGED_WEAKREF, Py_TPFLAGS_MAPPING,
    Py_TPFLAGS_METHOD_DESCRIPTOR, Py_TPFLAGS_READY, Py_TPFLAGS_SEQUENCE, Py_TPFLAGS_TUPLE_SUBCLASS,
    Py_TPFLAGS_TYPE_SUBCLASS, Py_TPFLAGS_UNICODE_SUBCLASS, PyTypeObject,
};

/// The x2 flags that have a `Py_TPFLAGS_*` twin, in both directions.
const SHARED: [(TypeFlags, c_ulong); 16] = [
    (TypeFlags::INT_SUBCLASS, Py_TPFLAGS_LONG_SUBCLASS),
    (TypeFlags::LIST_SUBCLASS, Py_TPFLAGS_LIST_SUBCLASS),
    (TypeFlags::TUPLE_SUBCLASS, Py_TPFLAGS_TUPLE_SUBCLASS),
    (TypeFlags::BYTES_SUBCLASS, Py_TPFLAGS_BYTES_SUBCLASS),
    (TypeFlags::STR_SUBCLASS, Py_TPFLAGS_UNICODE_SUBCLASS),
    (TypeFlags::DICT_SUBCLASS, Py_TPFLAGS_DICT_SUBCLASS),
    (TypeFlags::BASE_EXC_SUBCLASS, Py_TPFLAGS_BASE_EXC_SUBCLASS),
    (TypeFlags::TYPE_SUBCLASS, Py_TPFLAGS_TYPE_SUBCLASS),
    (TypeFlags::HEAP_TYPE, Py_TPFLAGS_HEAPTYPE),
    (TypeFlags::BASE_TYPE, Py_TPFLAGS_BASETYPE),
    (TypeFlags::IMMUTABLE, Py_TPFLAGS_IMMUTABLETYPE),
    (TypeFlags::SEQUENCE, Py_TPFLAGS_SEQUENCE),
    (TypeFlags::MAPPING, Py_TPFLAGS_MAPPING),
    (TypeFlags::METHOD_DESCRIPTOR, Py_TPFLAGS_METHOD_DESCRIPTOR),
    (
        TypeFlags::DISALLOW_INSTANTIATION,
        Py_TPFLAGS_DISALLOW_INSTANTIATION,
    ),
    (TypeFlags::ABSTRACT, Py_TPFLAGS_IS_ABSTRACT),
];

/// The `tp_flags` bits that mirror x2 flags (the bits [`shared_bits`] computes).
pub(crate) const SHARED_MASK: c_ulong = {
    let mut mask = Py_TPFLAGS_READY;
    let mut index = 0;
    while index < SHARED.len() {
        mask |= SHARED[index].1;
        index += 1;
    }
    mask
};

/// The `tp_flags` bits of `ty`'s own x2 flags (fast-subclass bits, heap/base/immutable,
/// pattern-matching, method-descriptor, instantiation, abstract, ready).
pub(crate) fn shared_bits(ty: Gc<Type>) -> c_ulong {
    let flags = ty.flags();
    let mut bits = 0;
    for (flag, bit) in SHARED {
        if flags.contains(flag) {
            bits |= bit;
        }
    }
    if flags.contains(TypeFlags::READY) {
        bits |= Py_TPFLAGS_READY;
    }
    bits
}

/// The x2 flags a type created from the C description `tp` declares itself (the bases'
/// inherited flags are added by `new_foreign_type`).
///
/// # Safety
/// `tp` is a valid type object whose offsets are final (after `inherit_special`).
pub(crate) unsafe fn x2_flags(tp: *mut PyTypeObject) -> TypeFlags {
    // SAFETY: valid type object (caller contract).
    let (bits, weaklist) = unsafe { ((*tp).tp_flags, (*tp).tp_weaklistoffset) };
    let mut flags = TypeFlags::NONE;
    for (flag, bit) in SHARED {
        // The fast-subclass bits follow from the bases; ABSTRACT is derived by x2.
        if bits & bit != 0
            && !matches!(
                flag,
                TypeFlags::INT_SUBCLASS
                    | TypeFlags::LIST_SUBCLASS
                    | TypeFlags::TUPLE_SUBCLASS
                    | TypeFlags::BYTES_SUBCLASS
                    | TypeFlags::STR_SUBCLASS
                    | TypeFlags::DICT_SUBCLASS
                    | TypeFlags::BASE_EXC_SUBCLASS
                    | TypeFlags::TYPE_SUBCLASS
            )
        {
            flags = flags.union(flag);
        }
    }
    if weaklist != 0 || bits & Py_TPFLAGS_MANAGED_WEAKREF != 0 {
        flags = flags.union(TypeFlags::SUPPORTS_WEAKREF);
    }
    flags
}
