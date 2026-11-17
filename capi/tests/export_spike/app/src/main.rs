//! Loads `argv[1]` with dlopen(RTLD_NOW | RTLD_LOCAL) and calls its `spike_entry`, which uses the
//! ten symbols this executable must export.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::CString;

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

#[cfg(target_os = "macos")]
const RTLD_NOW: c_int = 0x2;
#[cfg(target_os = "macos")]
const RTLD_LOCAL: c_int = 0x4;
#[cfg(not(target_os = "macos"))]
const RTLD_NOW: c_int = 0x2;
#[cfg(not(target_os = "macos"))]
const RTLD_LOCAL: c_int = 0;

fn main() {
    // Reference the keep table so the rt crate is linked and nothing in it is dropped.
    std::hint::black_box(&rt::KEEP);
    let path = std::env::args().nth(1).expect("usage: spike EXTENSION.so");
    let path = CString::new(path).expect("no NUL in path");
    // SAFETY: plain libc calls with valid NUL-terminated strings.
    unsafe {
        let handle = dlopen(path.as_ptr(), RTLD_NOW | RTLD_LOCAL);
        if handle.is_null() {
            let error = core::ffi::CStr::from_ptr(dlerror());
            eprintln!("dlopen failed: {}", error.to_string_lossy());
            std::process::exit(1);
        }
        let entry = dlsym(handle, c"spike_entry".as_ptr());
        if entry.is_null() {
            eprintln!("no spike_entry");
            std::process::exit(1);
        }
        let entry: extern "C" fn() -> c_int = core::mem::transmute(entry);
        std::process::exit(entry());
    }
}
