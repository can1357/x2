//! Bun's credential operations on the OS credential store. Private `internal:bun-secrets`
//! receives validated arguments from `internal:bun/secrets`; only native data leaves the VM.

use std::borrow::Cow;
use std::ffi::CStr;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple;
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use super::js_error::{self, ErrorKind};
use super::{add_natives, enqueue_blocking, new_str, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

#[cfg(target_os = "macos")]
#[path = "darwin.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "libsecret.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

static MODULE: StateKey = StateKey::new("js.library.bun_secrets");
static METHODS: &[MethodDef] = &[
    // Runs once at module initialization, with the shared coded error classes.
    MethodDef::method("init", NativeFn::Positional { min: 3, max: 3, f: init }),
    // No fast call: submission inspects the running VM host and allocates a pending promise.
    MethodDef::method("submit", NativeFn::Positional { min: 6, max: 6, f: submit }),
];

pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    abi::rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        add_natives(&mut vm.rt, Gc::<Dict>::exact(value).expect("fresh dict"), METHODS)?;
        vm.set_state(&MODULE, value);
        Ok(value)
    })
}

fn init(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let classes = tuple::from_slice(rt, args)?;
    js_error::set_error_classes(vm_of(rt), classes);
    Ok(Value::UNDEFINED)
}

struct SetOptions {
    #[cfg(target_os = "macos")]
    unrestricted: bool,
    #[cfg(windows)]
    local: bool,
}

struct PlatformError {
    code: &'static str,
    status: i32,
    message: Cow<'static, str>,
}

impl PlatformError {
    fn platform(message: &'static str) -> Self {
        Self { code: "ERR_SECRETS_PLATFORM_ERROR", status: 0, message: Cow::Borrowed(message) }
    }
}

/// Plaintext on the native side is owned and wiped even when a request is abandoned.
struct SecretBytes(Vec<u8>);

fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: the mutable slice holds the byte exclusively. A volatile store cannot be
        // optimized out even when the allocation is about to be released.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Exactly one final NUL, no interior NUL. Native UTF-8 is lenient towards lone surrogates.
struct Text(SecretBytes);

impl Text {
    fn parse(rt: &mut Rt, arg: Value) -> PyResult<Self> {
        let Some(text) = Gc::<Str>::exact(arg) else {
            return Err(js_error::invalid_arguments(rt, "Expected service, name, and value to be strings"));
        };
        let mut bytes;
        if string::is_ascii(text) {
            let units = string::narrow_units(&text).expect("ASCII has narrow storage");
            bytes = SecretBytes(Vec::with_capacity(units.len() + 1));
            bytes.0.extend_from_slice(units);
        } else {
            let chars = || string::code_points(text).map(|c| char::from_u32(c).unwrap_or('\u{fffd}'));
            let capacity = chars().map(char::len_utf8).sum::<usize>() + 1;
            bytes = SecretBytes(Vec::with_capacity(capacity));
            for c in chars() {
                bytes.0.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
        if bytes.0.contains(&0) {
            return Err(js_error::throw(rt, ErrorKind::TypeError, Some("ERR_INVALID_ARG_VALUE"),
                "Expected service, name, and value to be strings without null bytes"));
        }
        bytes.0.push(0);
        Ok(Self(bytes))
    }

    fn c_str(&self) -> &CStr {
        // SAFETY: `parse` writes the sole NUL at the end and no other operation mutates it.
        unsafe { CStr::from_bytes_with_nul_unchecked(&self.0.0) }
    }

    #[cfg(any(target_os = "linux", windows))]
    fn str(&self) -> &str {
        // SAFETY: `parse` only encodes Unicode scalar values.
        unsafe { std::str::from_utf8_unchecked(self.c_str().to_bytes()) }
    }
}

enum Operation {
    Get,
    Set(Text, SetOptions),
    Delete,
}

enum Output {
    Password(Option<SecretBytes>),
    Stored,
    Deleted(bool),
}

fn submit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let service = Text::parse(rt, args[1])?;
    let name = Text::parse(rt, args[2])?;
    let operation = match args[0].is_int().then(|| args[0].as_int()) {
        Some(0) => Operation::Get,
        Some(1) => Operation::Set(Text::parse(rt, args[3])?, SetOptions {
            #[cfg(target_os = "macos")]
            unrestricted: args[4] == Value::TRUE,
            #[cfg(windows)]
            local: args[5] == Value::TRUE,
        }),
        Some(2) => Operation::Delete,
        _ => return Err(js_error::invalid_arguments(rt, "Invalid secrets operation")),
    };
    enqueue_blocking(rt, move || match operation {
        Operation::Get => platform::get(&service, &name).map(Output::Password),
        Operation::Set(password, options) => {
            if password.c_str().to_bytes().is_empty() {
                platform::delete(&service, &name)?;
            } else {
                platform::set(&service, &name, &password, options)?;
            }
            Ok(Output::Stored)
        }
        Operation::Delete => platform::delete(&service, &name).map(Output::Deleted),
    }, finish)
}

fn finish(rt: &mut Rt, result: Result<Output, PlatformError>) -> PyResult<Value> {
    match result {
        Ok(Output::Password(Some(password))) => new_str(rt, std::str::from_utf8(&password.0).unwrap_or_default()),
        Ok(Output::Password(None)) => Ok(Value::NONE),
        Ok(Output::Stored) => Ok(Value::UNDEFINED),
        Ok(Output::Deleted(deleted)) => Ok(if deleted { Value::TRUE } else { Value::FALSE }),
        Err(error) => {
            let message = if error.status == 0 { error.message } else {
                Cow::Owned(format!("{} (code: {})", error.message, error.status))
            };
            Err(js_error::throw(rt, ErrorKind::Error, Some(error.code), &message))
        }
    }
}
