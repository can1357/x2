//! `internal:node/warning`: Node's `isInsideNodeModules` (`internalBinding('util')`), the
//! stack check behind the deprecations Node leaves out for code in `node_modules`
//! (`url.parse`'s DEP0169, `Buffer()`'s DEP0005).

use abi::Value;
use objects::string::Str;
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use super::export_functions;
use crate::code::JitPolicy;
use crate::js_runtime::{arg, utf16_units, vm_of};
use crate::state::VmThread;

static MODULE: &[MethodDef] = &[MethodDef::method(
    "isInsideNodeModules",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: is_inside_node_modules },
)
.with_js_length(0)];

/// Fills `internal:node/warning`: `isInsideNodeModules`.
///
/// # Errors
/// Allocation failures.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    export_functions(&mut vm.rt, module, MODULE)
}

/// The frames Node looks at when `isInsideNodeModules` gets no integer limit.
const DEFAULT_FRAME_LIMIT: usize = 10;

/// `isInsideNodeModules(frameLimit = 10)`: [`inside_node_modules`] from the caller's frame.
fn is_inside_node_modules(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let limit = arg(args, 0);
    let limit = if limit.is_int() { usize::try_from(limit.as_int()).unwrap_or(0) } else { DEFAULT_FRAME_LIMIT };
    Ok(Value::from_bool(inside_node_modules(vm_of(rt), limit)))
}

/// Node's `IsInsideNodeModules` (src/node_util.cc): among the innermost `frame_limit`
/// frames, the first that is neither x2's library code nor a script without a name or
/// named `node:…` decides; it is inside `node_modules` when its file name holds a
/// `node_modules` directory with either separator. No such frame: `false`.
pub(crate) fn inside_node_modules(vm: &VmThread, frame_limit: usize) -> bool {
    for frame in vm.python_frames().take(frame_limit) {
        let code = frame.function.code();
        if code.jit_policy().contains(JitPolicy::NATIVE_BUILTIN) {
            continue;
        }
        let Some(name) = Gc::<Str>::exact(code.filename()) else {
            continue;
        };
        let name = utf16_units(name);
        if name.is_empty() || name.starts_with(&units("node:")) {
            continue;
        }
        return ["/node_modules/", "\\node_modules\\", "/node_modules\\", "\\node_modules/"]
            .iter()
            .any(|pattern| {
                let pattern = units(pattern);
                name.windows(pattern.len()).any(|window| window == pattern)
            });
    }
    false
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}
