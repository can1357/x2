//! Trace leaves for `new` on an exact JS function.

use objects::{Gc, Type};

use super::{ArgKind, Effects, IrType, TH, Thread, VL, Value, allocated, runtime};

super::js_helpers!(constructors;
    /// Stock empty Map/Set construction after guarding class, metaclass and allocator.
    JS_EMPTY_COLLECTION => ("js_empty_collection", empty_collection, &[TH, ArgKind::Ptr],
        IrType::VAL, Effects::ALLOC),
    /// Allocates a receiver using the function's live object-valued prototype, or declines.
    JS_NEW_RECEIVER => ("js_new_receiver", new_receiver, &[TH, VL], IrType::VAL, Effects::ALLOC),
    /// Constructs an exact JS Error with an explicit virtual-frame stack prefix.
    JS_NEW_ERROR => ("js_new_error", new_error, &[TH, ArgKind::Ptr, VL, VL], IrType::VAL, Effects::ALLOC),
    /// Exact registered typed array, fresh zeroed backing, callback-free primitive length.
    JS_NEW_TYPED_ARRAY => ("js_new_typed_array", new_typed_array,
        &[TH, ArgKind::I64, ArgKind::Ptr, VL], IrType::VAL, Effects::ALLOC),
    /// Refills the small typed-array allocation grant and returns a zeroed inline view.
    JS_ALLOC_INLINE_TYPED_ARRAY => ("js_alloc_inline_typed_array", alloc_inline_typed_array,
        &[TH, ArgKind::Ptr, ArgKind::I64], IrType::VAL, Effects::ALLOC),
    /// Refill the size-class grant and make a short inline string for the payload stores.
    JS_ALLOC_INLINE_JOIN => ("js_alloc_inline_join", alloc_inline_join,
        &[TH, ArgKind::Ptr, ArgKind::I64], IrType::VAL, Effects::ALLOC),
    /// Strict unmapped arguments captured before a constructor binds its formal parameters.
    JS_ORIGINAL_ARGUMENTS => ("js_original_arguments", original_arguments, &[TH, ArgKind::I64, VL, VL, VL],
        IrType::VAL, super::ALLOC_RAISE),
    /// The receiver of a JS class extending `Error`: its exception allocator's instance
    /// holding the (at most three) arguments.
    JS_NEW_EXCEPTION => ("js_new_exception", new_exception, &[TH, ArgKind::Ptr, ArgKind::I64, VL, VL, VL],
        IrType::VAL, Effects::ALLOC),
    /// `super(message?)` reaching `Error`'s initializer on a fresh instance, with an explicit
    /// virtual-frame stack prefix; `MISSING` when it declines.
    JS_INIT_ERROR => ("js_init_error", init_error, &[TH, VL, VL, VL], IrType::VAL,
        Effects::ALLOC.with(Effects::STORE).with(Effects::LOAD)),
    /// `error.key = value` adding a plain own property to an instance of a class extending
    /// `Error`; `MISSING`, nothing stored, when it declines.
    JS_ADD_ERROR_PROPERTY => ("js_add_error_property", add_error_property, &[TH, VL, VL, VL], IrType::VAL,
        Effects::ALLOC.with(Effects::STORE).with(Effects::LOAD)),
    /// An object constructor result replaces the allocated receiver; any primitive does not.
    JS_NEW_RESULT => ("js_new_result", new_result, &[VL, VL], IrType::VAL, Effects::PURE),
    /// `target.bind(this, a?, b?)` (the count of bound arguments first) when the target has
    /// its built-in `name` and `length`; `MISSING`, nothing made, for any other target.
    JS_BIND => ("js_bind", bind, &[TH, ArgKind::I64, VL, VL, VL, VL], IrType::VAL, Effects::ALLOC),
);

/// # Safety
/// `th` is published at the call site; `count` is at most 2.
unsafe extern "C" fn bind(th: *mut Thread, count: usize, target: Value, this: Value, a: Value, b: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let state = [target, this, a, b];
    match vm::js_runtime::bind_intrinsic(rt, &state[..2 + count]) {
        Some(result) => allocated(rt, result),
        None => Value::MISSING.to_bits(),
    }
}

/// # Safety
/// `th` is published at the call site; the argument count and callable were guarded at recording.
unsafe extern "C" fn original_arguments(th: *mut Thread, count: usize, a: Value, b: Value, c: Value) -> u64 {
    // SAFETY: caller contract.
    objects::to_abi(vm::js_runtime::original_arguments(unsafe { runtime(th) }, &[a, b, c][..count]))
}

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
/// `th` is the live trace thread; the recorder guarded `class` for `kind`, and `length` is live.
unsafe extern "C" fn new_typed_array(th: *mut Thread, kind: i64, class: Gc<Type>, length: Value) -> u64 {
    use vm::js_runtime::buffers::{ElemKind, trace_new_length};
    let kind = ElemKind::from_tag(kind as u8).expect("recorded typed-array kind");
    // SAFETY: this allocating helper publishes its caller.
    let rt = unsafe { runtime(th) };
    // SAFETY: the recorder guards the registered native constructor and its versions.
    let result = unsafe { trace_new_length(rt, kind, class, length) };
    allocated(rt, result)
}

/// # Safety
/// `th` is published and `class` is the rooted native constructor of the `NEWTYPED` recipe.
unsafe extern "C" fn alloc_inline_typed_array(th: *mut Thread, class: Gc<Type>, spec: u64) -> u64 {
    // SAFETY: the allocating refill publishes its caller and supplies a checked recipe.
    let rt = unsafe { runtime(th) };
    // SAFETY: `class` and the recipe are pinned by the allocation instruction.
    let made = unsafe { vm::js_runtime::buffers::alloc_inline_typed_array(rt, class, spec as u16) };
    allocated(rt, made)
}

/// # Safety
/// `th` is published and `class` is the rooted exact `str` type of the allocation.
unsafe extern "C" fn alloc_inline_join(th: *mut Thread, class: Gc<Type>, spec: u64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if class != rt.ty(objects::BuiltinType::Str) { return Value::MISSING.to_bits(); }
    let made = objects::string::alloc_inline_join(rt, spec as u16);
    allocated(rt, made)
}

/// # Safety
/// `th` is published at the call site; the recorder guarded `class`'s identity and versions
/// with an exception allocator that only allocates (`objects::exceptions::new_allocates`).
unsafe extern "C" fn new_exception(th: *mut Thread, class: Gc<Type>, count: i64, a0: Value, a1: Value, a2: Value) -> u64 {
    // SAFETY: this allocating helper publishes its caller.
    let rt = unsafe { runtime(th) };
    let args = [a0, a1, a2];
    let count = usize::try_from(count).unwrap_or(0).min(args.len());
    let result = objects::exceptions::construct_allocating(rt, class, &args[..count]);
    allocated(rt, result)
}

/// # Safety
/// `th` is published at the call site; the arguments and the recorded locations are trace
/// roots.
unsafe extern "C" fn init_error(th: *mut Thread, this: Value, message: Value, inline: Value) -> u64 {
    // SAFETY: this allocating helper publishes its caller.
    let rt = unsafe { runtime(th) };
    let result = vm::js_runtime::trace_init_error(rt, this, message, inline);
    allocated(rt, result)
}

/// # Safety
/// `th` is published at the call site; the arguments are trace roots.
unsafe extern "C" fn add_error_property(th: *mut Thread, object: Value, key: Value, value: Value) -> u64 {
    // SAFETY: this allocating helper publishes its caller.
    let rt = unsafe { runtime(th) };
    let result = vm::js_runtime::trace_add_error_property(rt, object, key, value);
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

unsafe extern "C" fn empty_collection(th: *mut Thread, class: Gc<Type>) -> u64 {
    // SAFETY: allocating trace call; the recorder fixed the initializer and allocator
    // before entering this leaf.
    let rt = unsafe { runtime(th) };
    let result = unsafe { vm::js_runtime::trace_empty_collection(rt, class) };
    allocated(rt, result)
}
