//! `internal:markdown-native`: a CommonMark/GFM event stream from vendored MD4C.

use abi::Value;
use core::ffi::{c_int, c_uint, c_void};
use objects::dict::{self, Dict};
use objects::{ErrArg, Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, to_abi};

use super::buffers::{uint8_from_vec, with_pinned_byte_source, with_stable_byte_source};
use super::{add_natives, arg, call_this, js_to_uint32};
use crate::VmThread;
use crate::registry::StateKey;

static MODULE: StateKey = StateKey::new("js.library.markdown-native");

unsafe extern "C" {
    fn x2_markdown_parse(
        input: *const u8,
        size: c_uint,
        flags: c_uint,
        emit: extern "C" fn(*mut c_void, *const u8, usize) -> c_int,
        output: *mut c_void,
    ) -> c_int;
}

extern "C" fn emit(output: *mut c_void, data: *const u8, len: usize) -> c_int {
    // SAFETY: `parse` exclusively lends the output Vec for this synchronous call;
    // MD4C's caller supplies a valid, nonempty readable span that does not alias it.
    let output = unsafe { &mut *output.cast::<Vec<u8>>() };
    if output.try_reserve(len).is_err() {
        return 1;
    }
    output.extend_from_slice(unsafe { core::slice::from_raw_parts(data, len) });
    0
}

fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    enum Failure {
        TooLong,
        Allocation,
    }

    let flags = js_to_uint32(rt, arg(args, 1))?;
    let output = with_stable_byte_source(rt, arg(args, 0), |input| {
        let size = u32::try_from(input.len()).map_err(|_| Failure::TooLong)?;
        let mut output = Vec::new();
        // SAFETY: input lives for the call, and the output is used only by `emit`;
        // there is no guest reentry, and MD4C does not retain pointers after returning.
        let status = unsafe {
            x2_markdown_parse(input.as_ptr(), size, flags, emit, (&raw mut output).cast())
        };
        if status == 0 { Ok(output) } else { Err(Failure::Allocation) }
    })?
    .map_err(|failure| match failure {
        Failure::TooLong => rt.raise(Exc::OverflowError, "Markdown input is too large"),
        Failure::Allocation => rt.raise(Exc::MemoryError, ErrArg::Empty),
    })?;
    uint8_from_vec(rt, output)
}

extern "C" fn parse_typed(th: *mut abi::Thread, source: Value, flags: u32) -> u64 {
    // SAFETY: compiled code passes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(parse(rt, Value::UNDEFINED, &[source, super::int_value(i64::from(flags))]))
}

static PARSE: NativeSig = NativeSig {
    entry: parse_typed as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::U32],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

fn with_input(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = arg(args, 0);
    let callback = arg(args, 1);
    with_pinned_byte_source(rt, source, |rt, input| {
        call_this(rt, callback, Value::UNDEFINED, &[input])
    })
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("parse", NativeFn::Positional { min: 2, max: 2, f: parse }).with_sig(&PARSE),
    // No NativeSig: invokes a guest callback with the scoped buffer pin.
    MethodDef::method("withInput", NativeFn::Positional { min: 2, max: 2, f: with_input }),
];

pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let value = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(value).expect("fresh dict");
    add_natives(&mut vm.rt, storage, FUNCTIONS)?;
    vm.set_state(&MODULE, value);
    Ok(value)
}
