//! Typed native entries in the call table (ADR 0184, jit-ir.md §6.3).
//!
//! A [`MethodDef`] with a [`NativeSig`] gets one row of the call table the first time a
//! recording calls it ([`native`]): the entry's address, its arguments as [`ArgKind`]s, its
//! result as an IR type with the [`RetAbi`] the backend reads it with, and the [`Effects`] its
//! [`SigEffects`] map to. The rows follow the static helpers, so verification, the optimiser,
//! the backends and listings treat both alike. Rows are never removed or changed: a call id
//! stays valid for the process, across trace flushes.

use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::slice;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use abi::{Thread, Value};
use objects::{MethodDef, NativeSig, SigArg, SigEffects, SigRet};

use crate::ir::{ArgKind, CallId, CallInfo, Effects, IrType, RetAbi};

/// Rows the table can hold: call ids are IR literals, which stay below `0x8000`.
const CAPACITY: usize = 0x8000;

/// The process's call table: a fixed allocation of [`CAPACITY`] rows, the first `len` of them
/// written, each written once before `len` covers it. Readers take the prefix `len` covers
/// (`Acquire`), so a slice handed out stays valid while rows are appended behind it.
///
/// It lives in a `static` for the process, so the rows and argument lists it owns are
/// borrowed as `'static`.
pub(crate) struct CallTable {
    /// The row storage, [`CAPACITY`] rows owned by the table (freed by `Drop`); never
    /// reallocated.
    rows: NonNull<CallInfo>,
    len: AtomicUsize,
    natives: Mutex<Natives>,
}

/// What registration owns: the row of each registered definition (by address), `None` for one
/// that has no typed call (an unsupported signature, or a full table), and the argument lists
/// the rows point into.
#[derive(Default)]
struct Natives {
    ids: HashMap<usize, Option<CallId>>,
    args: Vec<Box<[ArgKind]>>,
}

// SAFETY: rows are written once under `natives`' lock before `len` (Release) covers them and
// never written again; readers only read rows below `len` (Acquire).
unsafe impl Sync for CallTable {}
// SAFETY: as above; the allocation is owned by the table, not by a thread.
unsafe impl Send for CallTable {}

impl Drop for CallTable {
    fn drop(&mut self) {
        let storage = core::ptr::slice_from_raw_parts_mut(
            self.rows.as_ptr().cast::<MaybeUninit<CallInfo>>(),
            CAPACITY,
        );
        // SAFETY: `rows` came from `Box::into_raw` of a `CAPACITY`-row slice; the rows are
        // `Copy`, so nothing else needs dropping.
        drop(unsafe { Box::from_raw(storage) });
    }
}

impl CallTable {
    /// A table holding `statics` (the helpers, in id order).
    pub(crate) fn new(statics: impl Iterator<Item = CallInfo>) -> Self {
        let mut storage = Box::<[CallInfo]>::new_uninit_slice(CAPACITY);
        let mut len = 0;
        for row in statics {
            storage[len].write(row);
            len += 1;
        }
        let rows = NonNull::new(Box::into_raw(storage).cast::<CallInfo>())
            .expect("a box is never null");
        Self {
            rows,
            len: AtomicUsize::new(len),
            natives: Mutex::new(Natives::default()),
        }
    }

    /// The number of rows written so far.
    pub(crate) fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// The rows written so far.
    pub(crate) fn rows(&'static self) -> &'static [CallInfo] {
        let len = self.len.load(Ordering::Acquire);
        // SAFETY: `rows` is the table's allocation, which lives as long as `self`; the first
        // `len` rows are initialised and never written again.
        unsafe { slice::from_raw_parts(self.rows.as_ptr(), len) }
    }

    /// The row of the definition at `key`, appending `make(args)` the first time: `make` gets
    /// the argument list's storage, which the table keeps.
    fn register(
        &'static self,
        key: usize,
        make: impl FnOnce(&mut dyn FnMut(Vec<ArgKind>) -> &'static [ArgKind]) -> Option<CallInfo>,
    ) -> Option<CallId> {
        let mut natives = self.natives.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(&id) = natives.ids.get(&key) {
            return id;
        }
        let Natives { args, .. } = &mut *natives;
        let mut keep = |list: Vec<ArgKind>| -> &'static [ArgKind] {
            args.push(list.into_boxed_slice());
            let kept = args.last().expect("just pushed");
            // SAFETY: the boxed list is owned by the table, which lives as long as `self`
            // (`'static`), and is never dropped or moved out of its box.
            unsafe { slice::from_raw_parts(kept.as_ptr(), kept.len()) }
        };
        let id = make(&mut keep).and_then(|row| {
            let len = self.len.load(Ordering::Relaxed);
            (len < CAPACITY).then(|| {
                // SAFETY: `len < CAPACITY` is inside `storage` and not yet published; the
                // lock makes this the only writer.
                unsafe { self.rows.as_ptr().add(len).write(row) };
                self.len.store(len + 1, Ordering::Release);
                CallId(len as u16)
            })
        });
        natives.ids.insert(key, id);
        id
    }
}

/// Whether `X2_JIT_NOTYPED` (any value but empty or `0`, read once) turns typed calls off in
/// both tiers: natives with a sig then take the paths they would without one.
pub fn disabled() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| {
        std::env::var_os("X2_JIT_NOTYPED").is_some_and(|value| !value.is_empty() && value != "0")
    })
}

/// The call id of `def`'s typed entry, registering its row on first use; `None` when `def`
/// has no sig or its sig has no typed call here ([`row`]).
pub fn native(def: &'static MethodDef) -> Option<CallId> {
    let sig = def.sig?;
    let table: &'static CallTable = &super::TABLE;
    table.register(core::ptr::from_ref(def).addr(), |keep| row(def.name, sig, keep))
}

/// The call-table row of a sig named `name`; `None` when the platform's argument registers
/// cannot hold its arguments, or the sig breaks the contract (`THROWS` without a `Value`
/// result).
fn row(
    name: &'static str,
    sig: &'static NativeSig,
    keep: &mut dyn FnMut(Vec<ArgKind>) -> &'static [ArgKind],
) -> Option<CallInfo> {
    let effects = effects(sig)?;
    if !fits(sig) {
        return None;
    }
    let mut args = Vec::with_capacity(sig.args.len() + 1);
    if sig.thread {
        args.push(ArgKind::Thread);
    }
    args.extend(sig.args.iter().map(|&arg| arg_kind(arg)));
    let (ret, result) = ret_abi(sig.ret);
    Some(CallInfo {
        name,
        addr: sig.entry.addr(),
        args: keep(args),
        ret,
        effects,
        result,
    })
}

/// Whether the platform's argument registers hold `sig`'s arguments (the thread included):
/// typed calls pass nothing on the stack.
pub fn fits(sig: &NativeSig) -> bool {
    let (gprs, fprs) = if cfg!(target_arch = "aarch64") {
        (crate::target::arm64::ARG_GPRS.len(), crate::target::arm64::ARG_FPRS.len())
    } else {
        (crate::target::x64::ARG_GPRS.len(), crate::target::x64::ARG_FPRS.len())
    };
    let fp = sig.args.iter().filter(|&&arg| arg_kind(arg).is_fp()).count();
    fp <= fprs && sig.args.len() - fp + usize::from(sig.thread) <= gprs
}

/// The values compiled code passes as integer kind `kind`, `None` for other kinds:
/// the kind's range, `U64` and `Ptr` only below 2^63 (a larger value takes the boxed body).
pub const fn int_range(kind: SigArg) -> Option<(i64, i64)> {
    Some(match kind {
        SigArg::I8 => (i8::MIN as i64, i8::MAX as i64),
        SigArg::I16 => (i16::MIN as i64, i16::MAX as i64),
        SigArg::I32 => (i32::MIN as i64, i32::MAX as i64),
        SigArg::U8 => (0, u8::MAX as i64),
        SigArg::U16 => (0, u16::MAX as i64),
        SigArg::U32 => (0, u32::MAX as i64),
        SigArg::I64 => (i64::MIN, i64::MAX),
        SigArg::U64 | SigArg::Ptr => (0, i64::MAX),
        _ => return None,
    })
}

/// Whether `sig`'s calls may skip publishing the instruction: it neither allocates, raises,
/// writes nor runs callbacks (pure or read-only).
pub const fn quiet(sig: &NativeSig) -> bool {
    SigEffects::READS.contains(sig.effects)
}

/// How the typed entry receives an argument of kind `arg`: integer kinds, booleans and
/// addresses as a 64-bit integer the recorder has range-checked (so already sign- or
/// zero-extended), floats in floating-point registers, `Value`s boxed.
const fn arg_kind(arg: SigArg) -> ArgKind {
    match arg {
        SigArg::Value => ArgKind::Val,
        SigArg::F64 => ArgKind::F64,
        SigArg::F32 => ArgKind::F32,
        SigArg::Bool
        | SigArg::I8
        | SigArg::I16
        | SigArg::I32
        | SigArg::I64
        | SigArg::U8
        | SigArg::U16
        | SigArg::U32
        | SigArg::U64
        | SigArg::Ptr => ArgKind::I64,
    }
}

/// The IR result type of `ret` and how the backend reads it.
const fn ret_abi(ret: SigRet) -> (IrType, RetAbi) {
    const fn narrow(bits: u8, signed: bool) -> (IrType, RetAbi) {
        (IrType::INT, RetAbi::Narrow { bits, signed })
    }
    match ret {
        SigRet::Void => (IrType::NIL, RetAbi::Exact),
        SigRet::Value => (IrType::VAL, RetAbi::Exact),
        SigRet::Bool => (IrType::BOOL, RetAbi::Bool),
        SigRet::I8 => narrow(8, true),
        SigRet::I16 => narrow(16, true),
        SigRet::I32 => narrow(32, true),
        SigRet::U8 => narrow(8, false),
        SigRet::U16 => narrow(16, false),
        SigRet::U32 => narrow(32, false),
        SigRet::I64 => (IrType::VAL, RetAbi::Wide { signed: true }),
        SigRet::U64 | SigRet::Ptr => (IrType::VAL, RetAbi::Wide { signed: false }),
        SigRet::F32 => (IrType::FLT, RetAbi::F32),
        SigRet::F64 => (IrType::FLT, RetAbi::F64),
    }
}

/// The call effects of `sig` (jit-ir.md §6.3): `READS` → `LOAD`, `WRITES` → `STORE` (and
/// `LOAD`), `ALLOCATES` → `ALLOC`, `THROWS` → `RAISE` (a `Value` result, `ERRCHK` after),
/// `CALLBACKS` → everything but `RAISE` (`PYTHON` publishes the pc; a callback's pending
/// exception is checked by [`super::EXC_PENDING`] after the call). `None` for `THROWS` without
/// a `Value` result, which the contract forbids.
pub fn effects(sig: &NativeSig) -> Option<Effects> {
    if sig.throws() && sig.ret != SigRet::Value {
        return None;
    }
    Some(call_effects(sig.effects))
}

/// The call effects declared effects `declared` map to, as [`effects`] maps a sig's.
pub fn call_effects(declared: SigEffects) -> Effects {
    let has = |effect| declared.contains(effect);
    let mut effects = Effects::PURE;
    if has(SigEffects::READS) {
        effects = effects.with(Effects::LOAD);
    }
    if has(SigEffects::WRITES) {
        effects = effects.with(Effects::STORE).with(Effects::LOAD);
    }
    if has(SigEffects::ALLOCATES) {
        effects = effects.with(Effects::ALLOC);
    }
    if has(SigEffects::THROWS) {
        effects = effects.with(Effects::RAISE);
    }
    if has(SigEffects::CALLBACKS) || has(SigEffects::YIELDS) {
        effects = effects
            .with(Effects::ALLOC)
            .with(Effects::PYTHON)
            .with(Effects::STORE)
            .with(Effects::LOAD);
    }
    effects
}

/// The argument list of a leaf row ([`leaf`]): the thread, the definition, the receiver, the
/// argument count and two argument slots.
const LEAF_ARGS: &[ArgKind] = &[
    ArgKind::Thread,
    ArgKind::Ptr,
    ArgKind::Val,
    ArgKind::I64,
    ArgKind::Val,
    ArgKind::Val,
];

/// The call id of the leaf row of `def` (`MethodDef::as_leaf`), registering it on first use:
/// [`super::trace_leaf`] with `def`'s declared effects; its result is the body's `Value`
/// (`Value::ERR` with the exception pending). `None` when `def` declares no leaf or the
/// table is full.
pub fn leaf(def: &'static MethodDef) -> Option<CallId> {
    let declared = def.leaf?.effects;
    let table: &'static CallTable = &super::TABLE;
    // A definition's address is aligned, so its leaf row's key differs from its sig row's.
    let key = core::ptr::from_ref(def).addr() | 1;
    table.register(key, |_| {
        Some(CallInfo {
            name: def.name,
            addr: super::trace_leaf as *const () as usize,
            args: LEAF_ARGS,
            ret: IrType::VAL,
            // A raised exception comes back as `Value::ERR` like any `RAISE` helper's.
            effects: call_effects(declared),
            result: RetAbi::Exact,
        })
    })
}

/// [`super::EXC_PENDING`].
///
/// # Safety
/// `th` is the running thread.
pub(super) unsafe extern "C" fn exc_pending(th: *mut Thread) -> u64 {
    // SAFETY: caller contract; only the pending-exception word is read.
    let pending = unsafe { (*th).exc };
    if pending.is_none() {
        Value::NONE.to_bits()
    } else {
        Value::ERR.to_bits()
    }
}

#[cfg(test)]
mod tests {
    use objects::{NativeFn, PyResult, Rt};

    use super::*;
    use crate::ir::IrOp;

    fn body(_: &mut Rt, _: Value) -> PyResult<Value> {
        Ok(Value::NONE)
    }

    extern "C" fn twice(x: f32, n: i8) -> i16 {
        (f32::from(n) * x) as i16
    }

    static TWICE: NativeSig = NativeSig {
        entry: twice as *const (),
        thread: false,
        args: &[SigArg::F32, SigArg::I8],
        ret: SigRet::I16,
        effects: SigEffects::READS,
    };
    static TWICE_DEF: MethodDef =
        MethodDef::static_method("twice", NativeFn::NoArgs(body)).with_sig(&TWICE);

    static BAD: NativeSig = NativeSig {
        entry: twice as *const (),
        thread: false,
        args: &[SigArg::I32],
        ret: SigRet::I32,
        effects: SigEffects::THROWS,
    };
    static BAD_DEF: MethodDef =
        MethodDef::static_method("bad", NativeFn::NoArgs(body)).with_sig(&BAD);

    #[test]
    fn a_sig_gets_one_lasting_row_after_the_helpers() {
        let id = native(&TWICE_DEF).expect("a typed row");
        assert!(super::super::is_native(id));
        assert_eq!(native(&TWICE_DEF), Some(id), "registered once");
        let row = super::super::info(id);
        assert_eq!(row.name, "twice");
        assert_eq!(row.addr, twice as *const () as usize);
        assert_eq!(row.args, &[ArgKind::F32, ArgKind::I64]);
        assert_eq!(row.ret, IrType::INT);
        assert_eq!(row.result, RetAbi::Narrow { bits: 16, signed: true });
        assert_eq!(row.effects.call_op(), IrOp::CALLL);
        assert_eq!(native(&BAD_DEF), None, "THROWS needs a Value result");
    }

    #[test]
    fn effects_follow_the_sig() {
        let sig = |effects, ret| NativeSig { effects, ret, ..TWICE };
        let op = |set| effects(&sig(set, SigRet::Value)).map(Effects::call_op);
        assert_eq!(op(SigEffects::PURE), Some(IrOp::CALLN));
        assert_eq!(op(SigEffects::READS), Some(IrOp::CALLL));
        assert_eq!(op(SigEffects::ALLOCATES.union(SigEffects::READS)), Some(IrOp::CALLA));
        assert_eq!(op(SigEffects::WRITES), Some(IrOp::CALLS));
        assert_eq!(op(SigEffects::CALLBACKS), Some(IrOp::CALLS));
        let callbacks = effects(&sig(SigEffects::CALLBACKS, SigRet::I32)).expect("allowed");
        assert!(callbacks.publishes() && !callbacks.contains(Effects::RAISE));
        assert!(quiet(&sig(SigEffects::READS, SigRet::Value)));
        assert!(!quiet(&sig(SigEffects::THROWS, SigRet::Value)));
    }

    #[test]
    fn arguments_must_fit_the_registers() {
        let floats = NativeSig { args: &[SigArg::F64; 9], ..TWICE };
        assert!(!fits(&floats));
        let ints = NativeSig { args: &[SigArg::I64; 6], ..TWICE };
        assert!(fits(&ints));
        assert!(!fits(&NativeSig { thread: true, args: &[SigArg::I64; 8], ..TWICE }));
    }
}
