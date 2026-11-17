//! Buffer protocol: `Py_buffer`, buffer procs and `PyBUF_*` request flags.

#![expect(non_camel_case_types, reason = "CPython names")]
#![expect(non_upper_case_globals, reason = "CPython names")]

use super::object::{Py_ssize_t, PyObject};
use core::ffi::{c_char, c_int, c_void};

/// Buffer export slot: `f(self, view, flags)`.
pub type getbufferproc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut Py_buffer, c_int) -> c_int>;

/// Buffer release slot: `f(self, view)`.
pub type releasebufferproc = Option<unsafe extern "C" fn(*mut PyObject, *mut Py_buffer)>;

/// Buffer protocol suite (`tp_as_buffer`).
#[repr(C)]
pub struct PyBufferProcs {
    /// Export a buffer.
    pub bf_getbuffer: getbufferproc,
    /// Release an exported buffer.
    pub bf_releasebuffer: releasebufferproc,
}

impl PyBufferProcs {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        bf_getbuffer: None,
        bf_releasebuffer: None,
    };
}

/// Buffer view filled by `bf_getbuffer`.
#[repr(C)]
pub struct Py_buffer {
    /// Start of the memory.
    pub buf: *mut c_void,
    /// Owning exporter (strong reference).
    pub obj: *mut PyObject,
    /// Total length in bytes.
    pub len: Py_ssize_t,
    /// Size of one item.
    pub itemsize: Py_ssize_t,
    /// Nonzero if the memory is read-only.
    pub readonly: c_int,
    /// Number of dimensions.
    pub ndim: c_int,
    /// `struct`-module format string, or NULL for `B`.
    pub format: *mut c_char,
    /// Array of `ndim` dimension lengths.
    pub shape: *mut Py_ssize_t,
    /// Array of `ndim` byte strides.
    pub strides: *mut Py_ssize_t,
    /// Array of `ndim` suboffsets for PIL-style arrays.
    pub suboffsets: *mut Py_ssize_t,
    /// Exporter-private data.
    pub internal: *mut c_void,
}

/// Maximum number of buffer dimensions.
pub const PyBUF_MAX_NDIM: c_int = 64;
/// Request a contiguous byte buffer.
pub const PyBUF_SIMPLE: c_int = 0;
/// Request a writable buffer.
pub const PyBUF_WRITABLE: c_int = 0x0001;
/// Alias of `PyBUF_WRITABLE`.
pub const PyBUF_WRITEABLE: c_int = PyBUF_WRITABLE;
/// Request the format string.
pub const PyBUF_FORMAT: c_int = 0x0004;
/// Request shape information.
pub const PyBUF_ND: c_int = 0x0008;
/// Request stride information.
pub const PyBUF_STRIDES: c_int = 0x0010 | PyBUF_ND;
/// Require C-contiguous memory.
pub const PyBUF_C_CONTIGUOUS: c_int = 0x0020 | PyBUF_STRIDES;
/// Require Fortran-contiguous memory.
pub const PyBUF_F_CONTIGUOUS: c_int = 0x0040 | PyBUF_STRIDES;
/// Require contiguous memory of either order.
pub const PyBUF_ANY_CONTIGUOUS: c_int = 0x0080 | PyBUF_STRIDES;
/// Accept suboffsets.
pub const PyBUF_INDIRECT: c_int = 0x0100 | PyBUF_STRIDES;
/// Writable contiguous request.
pub const PyBUF_CONTIG: c_int = PyBUF_ND | PyBUF_WRITABLE;
/// Read-only contiguous request.
pub const PyBUF_CONTIG_RO: c_int = PyBUF_ND;
/// Writable strided request.
pub const PyBUF_STRIDED: c_int = PyBUF_STRIDES | PyBUF_WRITABLE;
/// Read-only strided request.
pub const PyBUF_STRIDED_RO: c_int = PyBUF_STRIDES;
/// Writable strided request with format.
pub const PyBUF_RECORDS: c_int = PyBUF_STRIDES | PyBUF_WRITABLE | PyBUF_FORMAT;
/// Read-only strided request with format.
pub const PyBUF_RECORDS_RO: c_int = PyBUF_STRIDES | PyBUF_FORMAT;
/// Writable request accepting everything.
pub const PyBUF_FULL: c_int = PyBUF_INDIRECT | PyBUF_WRITABLE | PyBUF_FORMAT;
/// Read-only request accepting everything.
pub const PyBUF_FULL_RO: c_int = PyBUF_INDIRECT | PyBUF_FORMAT;
/// `PyMemoryView_FromMemory` flag: read-only.
pub const PyBUF_READ: c_int = 0x100;
/// `PyMemoryView_FromMemory` flag: writable.
pub const PyBUF_WRITE: c_int = 0x200;
