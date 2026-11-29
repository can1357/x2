//! Resolve numeric builtins from the running JS frame, not from the spelling of a name.
//! No instruction in a borrowed region may change those bindings without first leaving.

use abi::{FUNC_SLOT, Thread, Value};
use objects::Rt;
use vm::function::{Function, frame_function};
use vm::js_runtime::{self as js, JsLeaf};

/// Resolve a `LOAD_GLOBAL; JS_LOAD_METHOD` pair without invoking property hooks. Only
/// a definite miss of the globals dict may continue to builtins. A getter returning a
/// native function is not interchangeable with a data property holding that function.
fn method(
    rt: &Rt,
    function: &Function,
    global: Value,
    property: Value,
    expected: JsLeaf,
) -> Option<[Value; 3]> {
    let object = match js::probe_own_data(rt, function.globals(), global)? {
        Some(value) => value,
        None => js::own_data(rt, function.builtins(), global)?,
    };
    let callee = js::own_data(rt, object, property)?;
    if JsLeaf::of(callee)? != expected {
        return None;
    }
    let receiver = if js::binds_receiver(callee) {
        object
    } else {
        Value::NO_SELF
    };
    Some([object, callee, receiver])
}

/// Bind the guaranteed noncoercing `imul` window for one native loop activation.
///
/// # Safety
/// `base`/`kbase` name the current JS frame; `out` has room for three `Value`s. The
/// rooted function's namespaces keep these materialized own entries live until the
/// region publishes its frame. Any safepoint must leave and rebind before reentry.
#[inline(never)]
pub(super) unsafe extern "C" fn bind(
    th: *mut Thread,
    base: *const Value,
    kbase: *const Value,
    global_site: usize,
    attr_site: usize,
    out: *mut Value,
) -> u32 {
    // SAFETY: the native baseline publishes these same frame registers before binding.
    let (rt, function, code) = unsafe {
        (
            Rt::from_thread_ref(th),
            frame_function(base.offset(FUNC_SLOT).read()),
            vm::code::running_code_at(kbase),
        )
    };
    let (Some(global), Some(attribute)) = (
        code.global_sites().get(global_site),
        code.attr_sites().get(attr_site),
    ) else {
        return 0;
    };
    let Some(values) = method(rt, function, global.name, attribute.name, JsLeaf::Imul) else {
        return 0;
    };
    // SAFETY: the three private output words are written together, only on a complete hit.
    unsafe {
        out.cast::<[Value; 3]>().write(values);
    }
    1
}
