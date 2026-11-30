//! `LOAD_GLOBAL_CACHED`: the pattern slice of Phase 6 quickening (docs/contracts/caches.md).
//!
//! **Guard.** The frame function's globals are an exact dict whose `keys_version` equals the
//! record's `globals_version`; when the name was found in builtins, the builtins are also an
//! exact dict whose `keys_version` equals `builtins_version`. Keys versions are globally
//! unique and change on every key insertion or deletion and every storage change, so equal
//! versions mean the same dict with the same storage and entry positions (and, for the builtins
//! case, that globals still lack the name). The hit reloads the **live value** through the
//! cached value-slot address;
//! values are never cached.
//!
//! **Specialisation.** The canonical `LOAD_GLOBAL` calls [`specialise_global`] from its inline
//! found path when [`quicken::due`] says so. It allocates nothing and runs no Python: it reads
//! the two dicts' versions and the value-slot address of the interned name's entry.

#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::hint::cold_path;

use abi::{Ctl, FUNC_SLOT, Ins, Op, St, Thread, Value};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, Rt};

use super::access::LOAD_GLOBAL;
use crate::code::{GlobalCache, global_site};
use crate::frame::header;
use crate::function::frame_function;
use crate::operand::Operands;
use crate::quicken::{self, POISON};
use crate::slow::generic;

/// `LOAD_GLOBAL_CACHED A, D`: `LOAD_GLOBAL` specialised on the globals (and builtins) keys
/// versions; on a miss, the canonical `LOAD_GLOBAL` runs once.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_GLOBAL_CACHED(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified global site; the frame's function is live.
    let (site, function) = unsafe {
        (
            global_site(st, o.d()),
            frame_function(header(st.base, FUNC_SLOT)),
        )
    };
    // SAFETY: `site` is this instruction's record.
    if let Some(value) = unsafe { cached_value(site, function.globals(), function.builtins()) } {
        // SAFETY: verified destination.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // A miss runs in the generic variant (D8): nothing above had a visible effect.
    generic!(st, o);
    // SAFETY: `o.start()` is this quickened instruction; `site` its record.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_GLOBAL(st, o)
    }
}

/// The hit path: the live value when the guards hold.
///
/// # Safety
/// `site` is a live global record.
#[inline(always)]
unsafe fn cached_value(site: *const GlobalCache, globals: Value, builtins: Value) -> Option<Value> {
    // SAFETY: caller contract; the fields are plain words read by value.
    let (globals_version, builtins_version, slot) = unsafe {
        (
            (*site).globals_version,
            (*site).builtins_version,
            (*site).slot,
        )
    };
    let globals = Gc::<Dict>::exact(globals)?;
    if globals.keys_version.get() != globals_version {
        return None;
    }
    if builtins_version != 0 {
        let builtins = Gc::<Dict>::exact(builtins)?;
        if builtins.keys_version.get() != builtins_version {
            cold_path();
            return None;
        }
    }
    // SAFETY: `slot` was the name's value slot in the dict that holds it when that dict's keys
    // version was the one just matched; equal versions mean the same storage and positions.
    Some(unsafe { slot.read() })
}

/// Specialises the global site `site` of the `LOAD_GLOBAL` at `at`, which just found its
/// name in `globals` or `builtins` (both exact dicts or not): records the versions and the
/// value-slot address and installs `LOAD_GLOBAL_CACHED`, or records a failed attempt.
///
/// # Safety
/// `th` is the running thread; `at` is the instruction start of the `LOAD_GLOBAL` whose
/// record is `site`, in its code's execution copy.
#[cold]
#[inline(never)]
pub unsafe fn specialise_global(
    th: *mut Thread,
    at: *const Ins,
    site: *mut GlobalCache,
    globals: Value,
    builtins: Value,
) {
    // SAFETY: caller contract: `th` is the running thread, whose runtime is not borrowed
    // here.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: caller contract.
    let plan = unsafe { plan(rt, site, globals, builtins) };
    let Some((globals_version, builtins_version, slot)) = plan else {
        // SAFETY: caller contract.
        unsafe { quicken::failed(th, &raw mut (*site).state, Op::LOAD_GLOBAL) };
        return;
    };
    // SAFETY: caller contract.
    let poisoned = unsafe { quicken::poisoned(th) };
    // SAFETY: caller contract; the guard data are written before the byte changes.
    unsafe {
        (*site).globals_version = if poisoned { POISON } else { globals_version };
        (*site).builtins_version = builtins_version;
        (*site).slot = slot;
        quicken::install(th, at, Op::LOAD_GLOBAL_CACHED, &raw mut (*site).state);
    }
}

/// The guard data for `site`'s name: `(globals_version, builtins_version, slot)`, or `None`
/// when the site cannot be specialised (a non-dict namespace, an uncacheable version, a
/// name found in neither dict).
///
/// # Safety
/// `site` is a live global record.
unsafe fn plan(
    rt: &mut Rt,
    site: *const GlobalCache,
    globals: Value,
    builtins: Value,
) -> Option<(u32, u32, *const Value)> {
    // SAFETY: caller contract.
    let name = Gc::<Str>::exact(unsafe { (*site).name })?;
    let globals = Gc::<Dict>::exact(globals)?;
    // A cache asks for the keys version (assigned lazily; 0: do not cache).
    let globals_version = dict::keys_version(rt, globals);
    if globals_version == 0 {
        return None;
    }
    if let Some(index) = dict::str_entry_index(globals, name) {
        // SAFETY: `index` is a live entry of `globals` at this keys version.
        let slot = unsafe { dict::value_slot(globals, index) };
        // A lazy-import placeholder must reach the reifying slow path (PEP 810).
        // SAFETY: the slot was just taken from the live entry.
        if objects::runtime::is_lazy_import(unsafe { *slot }) {
            return None;
        }
        return Some((globals_version, 0, slot));
    }
    let builtins = Gc::<Dict>::exact(builtins)?;
    let builtins_version = dict::keys_version(rt, builtins);
    if builtins_version == 0 {
        return None;
    }
    let index = dict::str_entry_index(builtins, name)?;
    // SAFETY: `index` is a live entry of `builtins` at this keys version.
    let slot = unsafe { dict::value_slot(builtins, index) };
    // SAFETY: the slot was just taken from the live entry.
    if objects::runtime::is_lazy_import(unsafe { *slot }) {
        return None;
    }
    Some((globals_version, builtins_version, slot))
}
