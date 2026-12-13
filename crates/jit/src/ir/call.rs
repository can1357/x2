//! Helper-call descriptors (jit-ir.md §6): what a `CALL*` instruction's call id names.

use crate::ir::{IrOp, IrType};

/// The kind of one helper argument, which decides its register class.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ArgKind {
    /// The running thread (the pinned TH register); not an IR operand.
    Thread,
    /// `Value` bits.
    Val,
    /// A raw signed 64-bit integer.
    I64,
    /// A raw address.
    Ptr,
    /// A float, passed in a floating-point register.
    F64,
    /// A raw 32-bit integer.
    I32,
    /// A `flt` IR argument passed as a C `float` in a floating-point register: the backend
    /// rounds it to single precision (round to nearest, as C's `(float)` conversion).
    F32,
}

impl ArgKind {
    /// Whether the argument goes into a floating-point register.
    pub const fn is_fp(self) -> bool {
        matches!(self, Self::F64 | Self::F32)
    }
}

/// How the backend turns the C result register into the call's IR result (jit-ir.md §6.3).
///
/// The runtime's helpers return their IR type exactly ([`Self::Exact`]); typed native
/// entries (ADR 0184) return C values the backend reads at their width and converts.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Default)]
pub enum RetAbi {
    /// The result register holds `ret` as the IR represents it.
    #[default]
    Exact,
    /// A C `bool` in the low byte of the integer result register: `ret` is `bool` (0 or 1).
    Bool,
    /// A C integer of `bits` (8, 16 or 32) bits, sign-extended when `signed`, else
    /// zero-extended: `ret` is `int` (every such value is an immediate).
    Narrow {
        /// 8, 16 or 32.
        bits: u8,
        /// Whether the value is signed.
        signed: bool,
    },
    /// A 64-bit integer (a raw address when not `signed`): `ret` is `val`, the immediate int
    /// when the value is in the immediate range, otherwise the nearest float.
    Wide {
        /// Whether the value is signed.
        signed: bool,
    },
    /// A C `float` in the floating-point result register: `ret` is `flt`, widened exactly,
    /// a NaN made canonical (`Value::from_f64`).
    F32,
    /// A C `double`: `ret` is `flt`, a NaN made canonical.
    F64,
}

impl RetAbi {
    /// The IR result type this conversion produces, `None` for [`Self::Exact`].
    pub const fn ir_type(self) -> Option<IrType> {
        match self {
            Self::Exact => None,
            Self::Bool => Some(IrType::BOOL),
            Self::Narrow { .. } => Some(IrType::INT),
            Self::Wide { .. } => Some(IrType::VAL),
            Self::F32 | Self::F64 => Some(IrType::FLT),
        }
    }
}

/// What a helper may do.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Default)]
pub struct Effects(pub u16);

impl Effects {
    /// No allocation, no raise, no memory access visible to the trace.
    pub const PURE: Self = Self(0);
    /// May allocate (and so collect).
    pub const ALLOC: Self = Self(0x01);
    /// May raise: returns `Value::ERR` with the exception pending.
    pub const RAISE: Self = Self(0x02);
    /// May run Python code.
    pub const PYTHON: Self = Self(0x04);
    /// Writes memory the trace can see.
    pub const STORE: Self = Self(0x08);
    /// Reads memory the trace can write.
    pub const LOAD: Self = Self(0x10);
    /// With [`Self::STORE`]: every write stays inside dicts (their `dict.*` fields, index and
    /// entry buffers, a fresh table), so loads of other memory survive the call.
    pub const STORE_DICT: Self = Self(0x20);
    /// With [`Self::LOAD`] alone: the helper reads only set memory (`set.*` fields and the
    /// set's table) and immutable memory (object types, the contents of ints, floats and
    /// strs), so a pending store elsewhere is invisible to it.
    pub const LOAD_SET: Self = Self(0x40);
    /// With [`Self::STORE`]: every write is to the private state of the iterator the helper
    /// steps (memory no IR field names), and no Python runs: loads of everything but raw
    /// memory of unknown region and items of arrays of unknown owner survive the call, and no
    /// dict, set or class changes.
    pub const STORE_ITER: Self = Self(0x80);
    /// With [`Self::STORE`]: writes only list fields and item storage, without running Python.
    pub const STORE_LIST: Self = Self(0x100);
    /// With [`Self::STORE`]: every write stays inside the private native payloads of JS
    /// collections (`Map`/`Set`/`WeakMap`/`WeakSet` tables, `Map`/`Set` iterators), the
    /// buffers they own and fresh objects (besides filling a key str's hash cache, which a
    /// trace only guards), and no Python runs. A trace reads that memory only
    /// raw (`XLOAD`, `TPROBE`, from addresses it loads off the table) or through helpers, so
    /// every load an IR field, an array item of known owner or a known raw region names
    /// survives the call, and no dict, list, set, class or function changes.
    pub const STORE_TABLE: Self = Self(0x200);
    /// With [`Self::LOAD`] alone: the helper reads only dict memory (`dict.*` fields, entry
    /// and index buffers) and immutable memory, so only a store that may reach a dict ends
    /// the validity of its result.
    pub const LOAD_DICT: Self = Self(0x400);
    /// With [`Self::STORE`]: only the bytes of a buffer's element storage may be affected;
    /// addresses, bounds, view metadata and existing heap objects are unchanged.
    pub const STORE_BUFFER: Self = Self(0x800);
    /// Needs the current `th.pc`/`th.base` even though it neither allocates, raises nor
    /// runs Python.
    pub const PUBLISH: Self = Self(0x1000);

    /// True when every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The union of both sets.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The `CALL*` opcode a helper with these effects is called with.
    pub const fn call_op(self) -> IrOp {
        if self.contains(Self::STORE) || self.contains(Self::PYTHON) {
            IrOp::CALLS
        } else if self.contains(Self::ALLOC) {
            IrOp::CALLA
        } else if self.contains(Self::LOAD) {
            IrOp::CALLL
        } else {
            IrOp::CALLN
        }
    }

    /// True for a helper that only reads set and immutable memory ([`Self::LOAD_SET`]).
    pub const fn reads_only_sets(self) -> bool {
        self.0 == Self::LOAD.0 | Self::LOAD_SET.0
    }

    /// True for a helper that only reads dict and immutable memory ([`Self::LOAD_DICT`]).
    pub const fn reads_only_dicts(self) -> bool {
        self.0 == Self::LOAD.0 | Self::LOAD_DICT.0
    }

    /// Whether a helper with these effects may write dict memory: it runs Python, or it
    /// stores without being confined to lists, iterators, JS collections or buffers.
    pub const fn may_write_dicts(self) -> bool {
        const ELSEWHERE: u16 = Effects::STORE_LIST.0
            | Effects::STORE_ITER.0
            | Effects::STORE_TABLE.0
            | Effects::STORE_BUFFER.0;
        self.contains(Self::PYTHON)
            || (self.contains(Self::STORE) && (self.0 & ELSEWHERE == 0 || self.contains(Self::STORE_DICT)))
    }

    /// True for a helper confined to iterators, JS collections or buffer bytes that
    /// runs no Python: it cannot change the dictionary keys, classes, functions, or
    /// live view bounds a trace depends on.
    pub const fn keeps_versions(self) -> bool {
        self.0 & (Self::PYTHON.0 | Self::STORE_DICT.0) == 0
            && self.0 & (Self::STORE_ITER.0 | Self::STORE_TABLE.0 | Self::STORE_BUFFER.0) != 0
    }

    /// True when the call publishes `th.pc`/`th.base` first.
    pub const fn publishes(self) -> bool {
        self.0 & (Self::ALLOC.0 | Self::RAISE.0 | Self::PYTHON.0 | Self::PUBLISH.0) != 0
    }
}

/// An index into the engine's call table (op2 of `CALL*`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct CallId(pub u16);

/// One helper the IR can call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CallInfo {
    /// Name in dumps.
    pub name: &'static str,
    /// Address of the `extern "C"` entry point (0 for helpers only the reference interpreter
    /// runs).
    pub addr: usize,
    /// Argument kinds in C order; `Thread` is supplied by the backend, the others are the
    /// call's IR arguments in order.
    pub args: &'static [ArgKind],
    /// Result type: `nil`, `val`, `int`, `flt`, `i64`, `ptr` or `bool`.
    pub ret: IrType,
    /// What the helper may do.
    pub effects: Effects,
    /// How the C result becomes `ret`.
    pub result: RetAbi,
}

impl CallInfo {
    /// Number of IR arguments (every argument except `Thread`).
    pub fn ir_args(&self) -> usize {
        self.args
            .iter()
            .filter(|kind| **kind != ArgKind::Thread)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_choose_the_opcode() {
        assert_eq!(Effects::PURE.call_op(), IrOp::CALLN);
        assert_eq!(Effects::LOAD.call_op(), IrOp::CALLL);
        assert_eq!(Effects::ALLOC.with(Effects::RAISE).call_op(), IrOp::CALLA);
        assert_eq!(Effects::ALLOC.with(Effects::STORE).call_op(), IrOp::CALLS);
        assert_eq!(Effects::PYTHON.call_op(), IrOp::CALLS);
        assert!(Effects::RAISE.publishes() && !Effects::LOAD.publishes());
    }

    #[test]
    fn ir_args_skip_the_thread() {
        let info = CallInfo {
            name: "f",
            addr: 0,
            args: &[ArgKind::Thread, ArgKind::Val, ArgKind::F64],
            ret: IrType::VAL,
            effects: Effects::RAISE,
            result: RetAbi::Exact,
        };
        assert_eq!(info.ir_args(), 2);
    }
}
