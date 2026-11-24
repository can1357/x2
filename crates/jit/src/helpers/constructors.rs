//! Trace leaves for `new` on an exact JS function.

use objects::{Gc, Type};

use super::{ArgKind, Effects, IrType, TH, Thread, VL, Value, allocated, runtime};

super::js_helpers!(constructors;
    /// Stock empty Map/Set construction after guarding class, metaclass and allocator.
    JS_EMPTY_COLLECTION => ("js_empty_collection", empty_collection, &[TH, ArgKind::Ptr, ArgKind::Ptr],
        IrType::VAL, Effects::ALLOC),
    /// Allocates a receiver using the function's live object-valued prototype, or declines.
    JS_NEW_RECEIVER => ("js_new_receiver", new_receiver, &[TH, VL], IrType::VAL, Effects::ALLOC),
    /// Constructs an exact JS Error with an explicit virtual-frame stack prefix.
    JS_NEW_ERROR => ("js_new_error", new_error, &[TH, ArgKind::Ptr, VL, VL], IrType::VAL, Effects::ALLOC),
    /// Exact registered typed array, fresh zeroed backing, callback-free primitive length.
    JS_NEW_TYPED_ARRAY => ("js_new_typed_array", new_typed_array, &[TH, ArgKind::I64, VL, VL], IrType::VAL, Effects::ALLOC),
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

/// # Safety
/// `th` is the live trace thread; `ctor` and `length` are live across the allocation.
unsafe extern "C" fn new_typed_array(th: *mut Thread, kind: i64, ctor: Value, length: Value) -> u64 {
    use vm::js_runtime::buffers::{ElemKind, trace_new_length};
    let kind = ElemKind::from_tag(kind as u8).expect("recorded typed-array kind");
    // SAFETY: this allocating helper publishes its caller.
    let rt = unsafe { runtime(th) };
    let result = trace_new_length(rt, kind, ctor, length);
    allocated(rt, result)
}

extern "C" fn new_result(receiver: Value, result: Value) -> u64 {
    vm::js_runtime::js_new_result(receiver, result).to_bits()
}

/// # Safety
/// The recorder pinned a registered Error class; arguments and metadata are trace roots.
unsafe extern "C" fn new_error(th: *mut Thread, class: Gc<Type>, message: Value, inline: Value) -> u64 {
    // SAFETY: the allocating helper publishes the trace's physical root frame.
    let rt = unsafe { runtime(th) };
    // SAFETY: the recorder guards the accepted class's identity and class/metaclass versions.
    let result = unsafe { vm::js_runtime::trace_new_error(rt, class, message, inline) };
    allocated(rt, result)
}

unsafe extern "C" fn empty_collection(th: *mut Thread, class: Gc<Type>, table: Gc<Type>) -> u64 {
    // SAFETY: allocating trace call; the recorder fixed the initializer, allocator
    // and private table type before entering this leaf.
    let rt = unsafe { runtime(th) };
    let result = unsafe { vm::js_runtime::trace_empty_collection(rt, class, table) };
    allocated(rt, result)
}
