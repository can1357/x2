//! Native `_uuid`: `generate_time_safe()` over the system UUID library.
//!
//! macOS: libSystem's `uuid_generate_time(3)`; libSystem has no `uuid_generate_time_safe`, so
//! the status is `None`, as in a CPython built against the system library. Linux:
//! util-linux's `libuuid` (`cfg(x2_uuid)`, found by `build.rs` and opened on import), whose
//! `uuid_generate_time_safe` reports whether the UUID was made safely (0) or not (-1), as
//! CPython's Linux builds return it; without `libuuid` the module is left out and `uuid.py`
//! falls back to its pure-Python generators, as CPython built without it does.

use abi::Value;
use objects::{MethodDef, NativeFn, PyResult, Rt, bytes, tuple};
use vm::VmThread;

#[cfg(not(x2_uuid))]
unsafe extern "C" {
    fn uuid_generate_time(out: *mut u8);
}

/// libuuid's `uuid_generate_time_safe`.
#[cfg(x2_uuid)]
type GenerateTimeSafe = unsafe extern "C" fn(*mut u8) -> core::ffi::c_int;

/// `uuid_generate_time_safe` of `X2_UUID_LIBRARY`, opened once; why it cannot be.
#[cfg(x2_uuid)]
static GENERATE_TIME_SAFE: std::sync::LazyLock<Result<GenerateTimeSafe, String>> =
    std::sync::LazyLock::new(|| {
        // `option_env!`: rustdoc compiles the crate without the build script's variables.
        let name = option_env!("X2_UUID_LIBRARY").ok_or("libuuid was not found at build time")?;
        let library = super::system_library::Library::open(name)?;
        // SAFETY: `GenerateTimeSafe` is the function's declaration in `<uuid/uuid.h>`.
        unsafe { library.function(c"uuid_generate_time_safe") }
    });

/// `(uuid bytes, status)`: the status is `None` where the generator does not report whether
/// the UUID is safe.
fn generate_time_safe(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let mut uuid = [0u8; 16];
    #[cfg(not(x2_uuid))]
    let status = {
        // SAFETY: `uuid_t` is 16 writable bytes.
        unsafe { uuid_generate_time(uuid.as_mut_ptr()) };
        Value::NONE
    };
    #[cfg(x2_uuid)]
    let status = {
        let generate = *GENERATE_TIME_SAFE
            .as_ref()
            .expect("`_uuid` opens libuuid when it is imported");
        // SAFETY: `uuid_t` is 16 writable bytes.
        let safe = unsafe { generate(uuid.as_mut_ptr()) };
        Value::int(i64::from(safe)).expect("uuid status")
    };
    let data = bytes::from_bytes(rt, &uuid)?;
    tuple::from_slice(rt, &[data, status])
}

static METHODS: &[MethodDef] = &[MethodDef::method(
    "generate_time_safe",
    NativeFn::NoArgs(generate_time_safe),
)];

/// Creates the native `_uuid` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    // A missing library fails the import, as a missing dependency of CPython's extension does.
    #[cfg(x2_uuid)]
    if let Err(message) = GENERATE_TIME_SAFE.as_ref() {
        return Err(vm.rt.raise(objects::Exc::ImportError, message.clone()));
    }
    let module = crate::module::new(vm, "_uuid")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    for (name, value) in [
        ("has_uuid_generate_time_safe", i64::from(cfg!(x2_uuid))),
        ("has_stable_extractable_node", 0),
    ] {
        crate::module::add(vm, module, name, Value::int(value).expect("flag"))?;
    }
    Ok(module)
}
