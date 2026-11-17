//! `#[repr(C)]` mirrors of the CPython 3.15.2 C API structs, function pointer types and constants (GIL, non-debug, 64-bit build).
//!
//! Item and field names are the C names; `capi/tests/layout_probe.c` checks every size, offset and
//! value against the CPython headers.

pub mod object;
pub mod typeobject;
pub mod methodobject;
pub mod descrobject;
pub mod moduleobject;
pub mod typeslots;
pub mod buffer;
pub mod numbers;
pub mod pymem;
pub mod structseq;

pub use object::*;
pub use typeobject::*;
pub use methodobject::*;
pub use descrobject::*;
pub use moduleobject::*;
pub use typeslots::*;
pub use buffer::*;
pub use numbers::*;
pub use pymem::*;
pub use structseq::*;
