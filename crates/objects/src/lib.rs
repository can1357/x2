//! `objects`: the x2 object runtime (PLAN.md §2.4, Phase 2).
//!
//! The shared layer, which every type module builds on:
//!
//! - [`runtime`]: [`Rt`], the context every operation receives as `rt: &mut Rt`. It *is* the
//!   thread state (`Rt` starts with [`abi::Thread`]), so `extern "C"` slow paths reach it with
//!   a cast ([`Rt::from_thread`]).
//! - [`error`]: [`PyResult`] / [`Raised`], lazily raised builtin exceptions ([`Exc`]), the
//!   `Option<Value>` convention for misses, and the conversions at the C boundary.
//! - [`layout`]: [`HeapObject`] families, [`Gc`] typed pointers, allocation, the barrier
//!   ([`ValueCell`], [`Fields`]) and out-of-line buffers.
//! - [`typeobj`]: the [`Type`] layout, its flags, instance layout and slot table, and the
//!   [`MethodDef`] tables builtin types are filled from.
//! - [`registry`]: [`BuiltinType`] identities, their static specs and the two-phase
//!   [`Rt::bootstrap`].
//! - [`names`]: interned identifiers ([`Name`]) and special-method slots ([`Slot`]).
//!
//! The cross-type operations, which dispatch exact builtins straight to a per-type entry
//! point and everything else through the type's slot table and the call hook:
//!
//! - [`call`]: calling any callable, special methods and methods by name.
//! - [`hashing`]: `hash`, with the numeric invariant and the `-1` rule.
//! - [`compare`]: rich comparison ([`RichOp`]), equality with the identity shortcut.
//! - [`number`]: arithmetic ([`BinOp`], [`UnaryOp`]) with the reflected and in-place
//!   protocol, truthiness, `__index__`, `int()`, `float()`.
//! - [`container`]: `len`, `iter` / `next` (exhaustion as `None`), items, `in`.
//! - [`attribute`]: `getattr` (with an exception-free miss), `setattr`, `delattr`.
//! - [`repr`]: `repr`, `str`, `ascii`, `format`.
//!
//! Runtime services: [`weakref`] (weak-reference storage, the weak table and callback
//! queue), [`warnings`] (the warning hook and the warnings this crate issues) and
//! [`codec_registry`] (the fall-through from the fixed codecs to Python's codec
//! and error-handler registries).
//!
//! # Per-type entry points
//!
//! The functions the shared layer calls in the type modules (paths, signatures, semantics),
//! the work packages that own them, and the test framework are specified in
//! `docs/contracts/objects-api.md` (§9–§11).
//!
//! How the API reads at five typical call sites:
//!
//! ```text
//! // list.append: store behind the barrier, re-derive the buffer after any allocation (G2, G3)
//! pub fn append(rt: &mut Rt, list: Gc<List>, item: Value) -> PyResult<()> {
//!     let len = list.len.get();
//!     if len == list.cap.get() { grow(rt, list, len + 1)?; }   // may raise MemoryError
//!     unsafe { list.items.get().add(len).write(item) };        // SAFETY: len < cap
//!     list.len.set(len + 1);
//!     rt.barrier(list);
//!     Ok(())
//! }
//!
//! // dict.__getitem__ with a user-defined key: the miss is `None`, KeyError is built once
//! let found = dict::lookup(rt, d, key)?;   // may run __hash__/__eq__; re-probes if mutated
//! found.ok_or_else(|| rt.raise(Exc::KeyError, key))
//!
//! // int.__add__ overflowing the immediate range
//! if let Some(sum) = a.int_add(b) { return Ok(sum); }
//! int::from_i128(rt, i128::from(a.as_int()) + i128::from(b.as_int()))   // allocates a BigInt
//!
//! // str.join on a non-str item
//! return Err(rt.raise(Exc::TypeError, format_args!(
//!     "sequence item {i}: expected str instance, {} found", rt.type_name(item))));
//!
//! // attribute load on an instance
//! let ty = rt.type_of(obj);
//! let class_attr = mro::lookup(ty, name);                  // no Python code runs
//! if let Some(fields) = rt.fields(obj) && ty.layout().has_dict() { … fields.get(dict_index) … }
//! ```

// `core::hint::likely`/`unlikely` mark rare leaves of `&&` chains and guards, which have no
// block of their own for `cold_path()`.
#![feature(likely_unlikely)]
#![feature(portable_simd)]
#![expect(
    clippy::unnecessary_wraps,
    reason = "native methods share one fallible signature, so many bodies wrap an infallible result"
)]

pub mod attribute;
pub mod buffer;
pub mod call;
pub mod codec_registry;
pub mod compare;
pub mod container;
pub mod error;
pub mod finalize;
pub mod hashing;
pub mod layout;
pub mod names;
pub mod native;
pub mod native_sig;
pub mod number;
pub mod registry;
pub mod repr;
pub mod runtime;
pub mod typeobj;
pub mod warnings;
pub mod weaklist;
pub mod weakref;

// Strings and bytes.
pub mod bytes;
pub mod format;
pub mod hex;
pub mod intern;
pub mod json;
pub mod string;
pub mod structseq;

// Numbers.
pub mod complex;
pub mod float;
pub mod halfpow;
pub mod int;
pub mod numeric;

// Sequences.
pub mod list;
pub mod range;
pub mod seqiter;
pub mod slice;
pub mod tuple;

// Mappings.
pub mod dict;
pub mod set;

// Types.
pub mod attrs;
pub mod cobject;
pub mod descr;
pub mod instance;
pub mod mro;
pub mod slots;
pub mod subclasses;
pub mod typeops;

// Exceptions.
pub mod exceptions;

pub use cobject::CObject;
pub use compare::RichOp;
pub use container::{Consumed, FloatSum, GeneratorSink, SinkStep};
pub use error::{ErrArg, Exc, PyResult, Raised, lookup_to_abi, to_abi, unit_to_abi};
pub use layout::{
    Fields, Gc, HeapObject, ValueCell, copy_values, family_of, fields_offset, object_of,
    release_buffer,
};
pub use names::{Name, Slot};
pub use native_sig::{Leaf, LeafArg, NativeSig, SigArg, SigEffects, SigRet};
pub use number::{BinOp, UnaryOp};
pub use registry::{BuiltinSpec, BuiltinType, BuiltinTypes};
pub use runtime::{
    CallHook, CallerGlobalsHook, CapiHooks, GeneratorConsumeHook, GeneratorNextHook,
    GenericAliasHook, Hooks, ImportHook, JitDepChange, JitDepHook, ModuleGetattrOpt, Rt, RtConfig, RtLocal,
    RtShared, Singletons, UnraisableHook,
};
pub use typeobj::{
    ArgTypeName, BufferOps, ForeignDocFn, ForeignFn, ForeignGetterFn, ForeignSetterFn, GetterFn,
    InstanceLayout, Intrinsic, IterNextFn, IterNextIntoFn, MethodDef, MethodKind, NativeFn,
    SetterFn, Type, TypeFlags, TypeName, TypedWindow,
};
pub use warnings::WarningHook;
