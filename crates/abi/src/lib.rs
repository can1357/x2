//! `abi`: the low-level contract every x2 crate depends on.
//!
//! It defines the bit-level shapes that cross crate boundaries:
//!
//! - the NaN-boxed [`Value`] (PLAN.md §2.2);
//! - the [`GcHeader`] at the start of every heap object (PLAN.md §2.3);
//! - the frame header words [`FrameRet`], [`FrameInfo`] and [`CallerBase`] (PLAN.md §2.5);
//! - the instruction words [`Ins`], the opcode table [`Op`] and the `BR_CMP_*` comparison
//!   flags [`CmpFlags`] (PLAN.md §2.6);
//! - the dispatch ABI [`St`], [`Ctl`] and [`Thread`] (PLAN.md §2.7).
//!
//! Rule V8 makes this crate the only place that shifts or masks a `Value`; everything else
//! goes through the accessors exported here.
#![cfg_attr(not(target_family = "wasm"), feature(rust_preserve_none_cc))]

mod compare;
mod dispatch;
mod frame;
mod header;
mod ins;
mod opcodes;
mod thread;
mod value;

pub use compare::{BranchSense, CmpFlags, CmpOp, CmpOrdering};
#[cfg(not(target_family = "wasm"))]
pub use dispatch::{Entry, Handler};
pub use dispatch::{Ctl, St, branch_barrier};
pub use frame::{
    CALLER_BASE_SLOT, CallerBase, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind, FrameRet,
    INFO_SLOT, RET_SLOT,
};

pub use header::{GcFlags, GcHeader, ObjKind, OpaqueType};
pub use ins::{Ins, Wide};
pub use opcodes::{
    Access, CommonConst, INSTRUMENTATION_OPCODES, JENTER, JIT_OPCODES, JLOOP, JS_BR_CMP_CONST, Op,
    OpInfo, Operands, Role, SiteKind, Span,
};
pub use thread::{RootContext, RootRange, RootSlots, Thread, rooted, try_rooted};
pub use value::{Kind, Value};

/// Largest fixed-key dict display whose values fit the compact inline layout.
pub const MAX_INLINE_DICT_VALUES: usize = 255;
