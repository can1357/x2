//! Trace leaves for `new` on an exact JS function.

use super::{Effects, IrType, TH, Thread, VL, Value, allocated, runtime};

super::js_helpers!(constructors;
    /// Allocates a receiver using the function's live object-valued prototype, or declines.
    JS_NEW_RECEIVER => ("js_new_receiver", new_receiver, &[TH, VL], IrType::VAL, Effects::ALLOC),
    /// An object constructor result replaces the allocated receiver; any primitive does not.
    JS_NEW_RESULT => ("js_new_result", new_result, &[VL, VL], IrType::VAL, Effects::PURE),
);

/// # Safety
/// `th` is published at the call site; `ctor` is live across the allocation.
unsafe extern "C" fn new_receiver(th: *mut Thread, ctor: Value) -> u64 {
    // SAFETY: caller contract. Probing only reads callback-free function metadata.
    let vm = unsafe { vm::VmThread::from_thread(th) };
    let Some(proto) = vm::js_runtime::js_new_function_proto(&vm.rt, ctor) else {
        return Value::MISSING.to_bits();
    };
    // The prototype remains reachable through the rooted constructor (no user code runs).
    let result = vm::js_runtime::new_proto_dict(vm, proto);
    // SAFETY: the borrow of the VM above has ended.
    allocated(unsafe { runtime(th) }, result)
}

extern "C" fn new_result(receiver: Value, result: Value) -> u64 {
    vm::js_runtime::js_new_result(receiver, result).to_bits()
}
