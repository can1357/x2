//! `compiler`: Python 3.15 arena AST and symbol table → register-bytecode code units.
//!
//! [`compile_with_options`] (or [`compile`], with default [`Options`]) turns a parsed module and
//! its symbol table into a [`CodeUnit`] tree that the
//! runtime turns into `Code` objects. The crate depends on `abi` and
//! `frontend` only; nothing here is a runtime `Value`.
//!
//! # Structure
//!
//! The core:
//!
//! - `code`: the output model ([`CodeUnit`], the typed constant pool, cells, sites, tables).
//! - `emit`: one emitter per code object. Typed operands checked against the `abi` opcode
//!   table, labels with full-width ids, automatic `WIDE`, exception regions, positions,
//!   loop headers, definite assignment of fast locals (`flow`), branch inversion and jump
//!   threading, and the final layout.
//! - `regs`: the fixed slot prefix, the temporary watermark and call windows (F2).
//! - `desc`: expression descriptors (`ExprDesc`) and the operations on them; operations on
//!   constants fold through `folding` (CPython 3.14's constant folding, exact cases only).
//! - `names`: name resolution; loads, stores and deletes of names, attributes and items.
//! - `call`, `closure`: call windows (including `Compiler::pack_positional`, which turns
//!   arguments already staged into a `CALL_EX` positional pack) and iteration;
//!   `MAKE_FUNCTION` and closures.
//! - `decode`: encoded words back to instructions with typed fields (verifier, liveness).
//! - `live`: register liveness and the live-top table the collector scans by
//!   ([`live_tops`]; runtime code computes the table on demand, [`bounded_live_tops`]),
//!   and the per-instruction live-register sets ([`live_sets`]) over any [`LiveCode`], none
//!   past [`MAX_SET_WORDS`].
//! - `driver`: the `Compiler`, units and frame layout, scope entry, blocks (`BlockKind::With`
//!   carries the context expression's location for exits on `return`/`break`/`continue`),
//!   [`compile`].
//!
//! Lowering runs for all code, reachable or not, so every diagnostic fires; the emitter
//! drops instructions while control cannot reach them (`docs/contracts/codegen.md` §2.0).
//!
//! # Lowering and tools
//!
//! `docs/contracts/codegen.md` is the contract for everything below: opcode semantics
//! (Part 1), the lowering of every construct (Part 2) and the modules (Part 3) with their
//! files and entry points:
//!
//! - `expr`: expressions.
//! - `stmt`: simple statements and control flow.
//! - `definition`: functions, classes, lambdas, comprehensions, type
//!   parameters, annotation scopes.
//! - `exception`, `pattern`: `try`, `with`, `raise`, `match`.
//! - `verify`: the bytecode verifier, [`verify`].
//! - `disasm`: the `x2 --dump=bc` disassembler, [`disassemble`] (instruction
//!   lines over any [`Listing`]: [`write_listing`]), and `x2 --dump=live`, [`dump_live`].
//!
//! [`cpython`] is a separate back end: CPython 3.15 bytecode for code objects that foreign
//! tools read (ADR 0181). x2 never runs it, so it does not feed the bytecode cache magic.

pub mod cache;
mod call;
mod closure;
mod code;
pub mod cpython;
mod decode;
mod definition;
mod desc;
pub mod disasm;
mod driver;
mod emit;
mod exception;
mod expr;
mod flow;
mod folding;
mod live;
mod names;
mod operand;
pub mod opflags;
mod pattern;
mod pool;
mod regs;
mod scan;
mod stmt;
pub mod ui_pubsub;
mod verify;
mod warnings;

/// The emitter and operand types a front end outside this crate (`TypeScript`) builds code
/// units with.
pub mod build {
    pub use crate::emit::{Emitter, InsId, Region, ScratchStack, Suspended, UnitMeta};
    pub use crate::flow::SlotSet;
    pub use crate::operand::{Count, Flags, Imm, Label, Operand, Reg, Site};
    pub use crate::regs::{CallWindow, Registers};
}

pub use code::{
    BranchHint, CallSite, CellDesc, CellIdx, CellSource, ClassPattern, CodeFlags, CodeUnit,
    ConstIdx, Constant, EnvSpec, ExceptionEntry, FunctionInputs, FunctionSpec, Int, Intrinsic,
    IterSite, LimitError, Location, MAX_FRAMESIZE, MAX_PARAMETERS, MembershipJump,
    MembershipRegion, NameIdx, PositionEntry, Sites, VirtualTuple, lookup_branch_hint,
};
pub use decode::{DecodeError, Instruction, StepSites, decode, step_sites};
pub use disasm::{
    Listing, Text, disassemble, dump_live, write_instruction, write_listing, write_membership,
    write_temporaries,
};
pub use driver::{Options, compile, compile_source, compile_with_options, compile_with_warnings};
pub use live::{
    LiveCode, LiveSets, MAX_SET_WORDS, Origin, Origins, bounded_live_tops, collector_sets,
    collector_sets_and_tops, js_local_sets, live_sets, live_sets_and_tops, live_tops, origins,
};
pub use verify::{VerifyError, verify};
pub use warnings::preprocess_warnings;
