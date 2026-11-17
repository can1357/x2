//! `#[repr(C)]` mirrors of the CPython 3.15.2 C API structs, function pointer types and constants (GIL, non-debug, 64-bit build).
//!
//! Item and field names are the C names; `capi/tests/layout_probe.c` checks every size, offset and
//! value against the CPython headers.

pub mod buffer;
pub mod descrobject;
pub mod methodobject;
pub mod moduleobject;
pub mod numbers;
pub mod object;
pub mod pymem;
pub mod structseq;
pub mod typeobject;
pub mod typeslots;

pub use buffer::*;
pub use descrobject::*;
pub use methodobject::*;
pub use moduleobject::*;
pub use numbers::*;
pub use object::*;
pub use pymem::*;
pub use structseq::*;
pub use typeobject::*;
pub use typeslots::*;
