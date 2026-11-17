//! Module definitions, module slots and `PyABIInfo`.

#![expect(non_upper_case_globals, reason = "CPython names")]

use super::methodobject::PyMethodDef;
use super::object::{Py_ssize_t, PyObject, freefunc, inquiry, traverseproc};
use core::ffi::{c_char, c_int, c_void};

/// Header of `PyModuleDef`.
#[repr(C)]
pub struct PyModuleDef_Base {
    /// Object header.
    pub ob_base: PyObject,
    /// Single-phase init function, or None.
    pub m_init: Option<unsafe extern "C" fn() -> *mut PyObject>,
    /// Index in the per-interpreter module list.
    pub m_index: Py_ssize_t,
    /// Copy of the module dict for single-phase reinit.
    pub m_copy: *mut PyObject,
}

/// Module definition.
#[repr(C)]
pub struct PyModuleDef {
    /// Header (`PyModuleDef_HEAD_INIT`).
    pub m_base: PyModuleDef_Base,
    /// Module name.
    pub m_name: *const c_char,
    /// Docstring, or NULL.
    pub m_doc: *const c_char,
    /// Size of per-module state, or -1.
    pub m_size: Py_ssize_t,
    /// Sentinel-terminated module functions.
    pub m_methods: *mut PyMethodDef,
    /// Zero-terminated slot array for multi-phase init.
    pub m_slots: *mut PyModuleDef_Slot,
    /// GC traversal of module state.
    pub m_traverse: traverseproc,
    /// GC clear of module state.
    pub m_clear: inquiry,
    /// Module state release.
    pub m_free: freefunc,
}

/// Multi-phase init slot entry, also returned by `PyModExport_*` hooks.
#[repr(C)]
pub struct PyModuleDef_Slot {
    /// `Py_mod_*` slot id; 0 ends the array.
    pub slot: c_int,
    /// Slot value.
    pub value: *mut c_void,
}

impl PyModuleDef_Slot {
    /// All-null entry terminating a table.
    pub const SENTINEL: Self = Self {
        slot: 0,
        value: core::ptr::null_mut(),
    };
}

/// ABI description carried by the `Py_mod_abi` slot.
#[repr(C)]
pub struct PyABIInfo {
    /// Layout major version of this struct.
    pub abiinfo_major_version: u8,
    /// Layout minor version of this struct.
    pub abiinfo_minor_version: u8,
    /// `PyABIInfo_*` bits.
    pub flags: u16,
    /// `PY_VERSION_HEX` the extension was built with.
    pub build_version: u32,
    /// Minimum ABI version required.
    pub abi_version: u32,
}

/// Module slot id: module creation function `create(spec, def)`; value 1 under the pre-3.15 limited API.
pub const Py_mod_create: c_int = 84;
/// Module slot id: module execution function `exec(module)`; value 2 under the pre-3.15 limited API.
pub const Py_mod_exec: c_int = 85;
/// Module slot id: multiple-interpreter support level (`Py_MOD_MULTIPLE_INTERPRETERS_*`); value 3 under the pre-3.15 limited API.
pub const Py_mod_multiple_interpreters: c_int = 86;
/// Module slot id: GIL requirement (`Py_MOD_GIL_*`); value 4 under the pre-3.15 limited API.
pub const Py_mod_gil: c_int = 87;
/// Module slot id: nested module slot array.
pub const Py_mod_slots: c_int = 94;
/// Module slot id: module name.
pub const Py_mod_name: c_int = 100;
/// Module slot id: module docstring.
pub const Py_mod_doc: c_int = 101;
/// Module slot id: per-module state size.
pub const Py_mod_state_size: c_int = 102;
/// Module slot id: module function table.
pub const Py_mod_methods: c_int = 103;
/// Module slot id: module state GC traversal.
pub const Py_mod_state_traverse: c_int = 104;
/// Module slot id: module state GC clear.
pub const Py_mod_state_clear: c_int = 105;
/// Module slot id: module state release.
pub const Py_mod_state_free: c_int = 106;
/// Module slot id: `PyABIInfo` pointer.
pub const Py_mod_abi: c_int = 109;
/// Module slot id: module token.
pub const Py_mod_token: c_int = 110;
/// `Py_mod_multiple_interpreters` value: not supported.
pub const Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED: *mut c_void = core::ptr::null_mut();
/// `Py_mod_multiple_interpreters` value: supported with a shared GIL.
pub const Py_MOD_MULTIPLE_INTERPRETERS_SUPPORTED: *mut c_void =
    core::ptr::without_provenance_mut(1);
/// `Py_mod_multiple_interpreters` value: supported with a per-interpreter GIL.
pub const Py_MOD_PER_INTERPRETER_GIL_SUPPORTED: *mut c_void = core::ptr::without_provenance_mut(2);
/// `Py_mod_gil` value: the module needs the GIL.
pub const Py_MOD_GIL_USED: *mut c_void = core::ptr::null_mut();
/// `Py_mod_gil` value: the module runs without the GIL.
pub const Py_MOD_GIL_NOT_USED: *mut c_void = core::ptr::without_provenance_mut(1);
/// `PyABIInfo.flags` bit: built for the stable ABI.
pub const PyABIInfo_STABLE: u16 = 0x0001;
/// `PyABIInfo.flags` bit: compatible with GIL builds.
pub const PyABIInfo_GIL: u16 = 0x0002;
/// `PyABIInfo.flags` bit: compatible with free-threaded builds.
pub const PyABIInfo_FREETHREADED: u16 = 0x0004;
/// `PyABIInfo.flags` bit: uses internal API.
pub const PyABIInfo_INTERNAL: u16 = 0x0008;
/// `PyABIInfo.flags`: compatible with both GIL and free-threaded builds.
pub const PyABIInfo_FREETHREADING_AGNOSTIC: u16 = PyABIInfo_GIL | PyABIInfo_FREETHREADED;
