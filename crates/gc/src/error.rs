//! [`HeapError`] (why the heap could not provide memory) and [`VerifyError`] (which
//! invariant the heap verifier found broken).

use core::fmt;
use std::error::Error;

use abi::ObjKind;

/// Why the heap could not reserve, map or hand out memory.
///
/// Raised only on allocation slow paths and at heap creation; the interpreter turns it into
/// `MemoryError` or a fatal startup error.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HeapError {
    /// The operating system refused to map or protect memory.
    Os {
        /// Length of the request in bytes.
        bytes: usize,
        /// The `errno` the system call left behind.
        errno: i32,
    },
    /// Every mapping the operating system offered ended above `2**47` (rule V7).
    AddressSpace {
        /// Length of the request in bytes.
        bytes: usize,
    },
    /// Every chunk of the arena reservation is already an arena.
    ReservationFull {
        /// Size of the reservation in bytes.
        reserved: usize,
    },
    /// The requested object size overflows when rounded up to whole pages.
    TooLarge {
        /// The requested size in bytes.
        bytes: usize,
    },
    /// A heap image ([`Heap::restore_image`](crate::Heap::restore_image)) does not fit this
    /// heap: a chunk the reservation cannot hold, or a reference to no captured object.
    Image,
}

impl fmt::Display for HeapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Os { bytes, errno } => {
                write!(f, "mapping {bytes} bytes failed with errno {errno}")
            }
            Self::AddressSpace { bytes } => {
                write!(f, "no mapping of {bytes} bytes fits below 2**47")
            }
            Self::ReservationFull { reserved } => {
                write!(f, "the {reserved}-byte arena reservation is exhausted")
            }
            Self::TooLarge { bytes } => write!(f, "an object of {bytes} bytes cannot be mapped"),
            Self::Image => f.write_str("the heap image does not fit this heap"),
        }
    }
}

impl Error for HeapError {}

/// The first broken invariant [`Heap::verify`](crate::Heap::verify) found. Addresses are
/// object starts unless noted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerifyError {
    /// An allocated object's header kind byte names no [`ObjKind`].
    InvalidKind {
        /// The object.
        object: usize,
        /// The kind byte found.
        byte: u8,
    },
    /// An allocated object's kind was never registered.
    UnregisteredKind {
        /// The object.
        object: usize,
        /// Its kind.
        kind: ObjKind,
    },
    /// The kind's size function reports more bytes than the object's slot holds.
    Oversized {
        /// The object.
        object: usize,
        /// Size reported by the kind.
        size: usize,
        /// Size of the slot.
        capacity: usize,
    },
    /// An object's type pointer or a traced reference is not the start of an allocated
    /// object.
    BadReference {
        /// The referring object.
        object: usize,
        /// The address referred to.
        target: usize,
    },
    /// An object certified as a leaf reported an outgoing reference other than its type.
    LeafHasFields {
        /// The object.
        object: usize,
    },
    /// A precise root reported by the root source is not the start of an allocated object.
    BadRoot {
        /// The address the root points at.
        target: usize,
    },
    /// An object's `OLD`, `WATCH` or `REMEMBERED` flag disagrees with its age or with the
    /// remembered set.
    BadFlags {
        /// The object.
        object: usize,
        /// Its `gc` byte.
        flags: u8,
    },
    /// An old object outside the remembered set refers to a young one: a store into it
    /// skipped the write barrier.
    UnrecordedEdge {
        /// The old object.
        object: usize,
        /// The young object it refers to.
        target: usize,
    },
    /// During a major cycle, a marked object outside the remembered set refers to an object
    /// that is neither marked nor on the mark stack: a store into it skipped the barrier.
    LostEdge {
        /// The marked object.
        object: usize,
        /// The unmarked object it refers to.
        target: usize,
    },
    /// A free arena slot holds bytes other than zeros (never used) or the poison a sweep
    /// fills freed slots with: something wrote through a pointer to a dead object (poisoning
    /// is on in debug builds and under `--gc-verify`).
    FreedSlotWritten {
        /// The free slot.
        slot: usize,
        /// The first byte that is neither zero nor the poison.
        at: usize,
    },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidKind { object, byte } => {
                write!(f, "object {object:#x} has invalid kind byte {byte}")
            }
            Self::UnregisteredKind { object, kind } => {
                write!(f, "object {object:#x} has unregistered kind {kind:?}")
            }
            Self::Oversized {
                object,
                size,
                capacity,
            } => {
                write!(
                    f,
                    "object {object:#x} reports {size} bytes in a {capacity}-byte slot"
                )
            }
            Self::BadReference { object, target } => {
                write!(
                    f,
                    "object {object:#x} refers to {target:#x}, which is not a live object"
                )
            }
            Self::LeafHasFields { object } => {
                write!(f, "object {object:#x} is marked as a leaf but has traced fields")
            }

            Self::BadRoot { target } => {
                write!(
                    f,
                    "a root refers to {target:#x}, which is not a live object"
                )
            }
            Self::BadFlags { object, flags } => {
                write!(
                    f,
                    "object {object:#x} has inconsistent collector flags {flags:#04x}"
                )
            }
            Self::UnrecordedEdge { object, target } => write!(
                f,
                "old object {object:#x} refers to young {target:#x} without being remembered"
            ),
            Self::LostEdge { object, target } => write!(
                f,
                "marked object {object:#x} refers to unmarked {target:#x} without being remembered"
            ),
            Self::FreedSlotWritten { slot, at } => write!(
                f,
                "free slot {slot:#x} was written at {at:#x} after a sweep freed it"
            ),
        }
    }
}

impl Error for VerifyError {}
