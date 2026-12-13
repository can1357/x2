//! Minimal Emscripten platform shims for the 11 `libuv` / `pthread` symbols omitted by
//! `libuv-sys2` when cross-compiling to `wasm32-unknown-emscripten`.

use core::ffi::{c_char, c_int, c_uint, c_void};
use std::sync::OnceLock;
use std::time::Instant;

const UV_ENOSYS: c_int = -38;

/// Monotonic nanosecond clock used by libuv's timers and loop time updates.
#[unsafe(no_mangle)]
pub extern "C" fn uv__hrtime(_kind: c_int) -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Platform loop initialization hook (no-op on single-threaded browser WASM).
#[unsafe(no_mangle)]
pub extern "C" fn uv__platform_loop_init(_loop: *mut c_void) -> c_int {
    0
}

/// Platform loop teardown hook.
#[unsafe(no_mangle)]
pub extern "C" fn uv__platform_loop_delete(_loop: *mut c_void) {}

/// Platform I/O poll hook (browser events enter directly through `x2_ui_dispatch_*`).
#[unsafe(no_mangle)]
pub extern "C" fn uv__io_poll(_loop: *mut c_void, _timeout: c_int) {}

/// Validates a pollable file descriptor.
#[unsafe(no_mangle)]
pub extern "C" fn uv__io_check_fd(_loop: *mut c_void, _fd: c_int) -> c_int {
    0
}

/// Invalidates a closed descriptor in platform poll queues.
#[unsafe(no_mangle)]
pub extern "C" fn uv__platform_invalidate_fd(_loop: *mut c_void, _fd: c_int) {}

/// Process title cleanup hook.
#[unsafe(no_mangle)]
pub extern "C" fn uv__process_title_cleanup() {}

/// Closes an fs-event handle.
#[unsafe(no_mangle)]
pub extern "C" fn uv__fs_event_close(_handle: *mut c_void) {}

/// Initializes an fs-event watcher (unsupported in browser WASM).
#[unsafe(no_mangle)]
pub extern "C" fn uv_fs_event_init(_loop: *mut c_void, _handle: *mut c_void) -> c_int {
    UV_ENOSYS
}

/// Starts an fs-event watcher (unsupported in browser WASM).
#[unsafe(no_mangle)]
pub extern "C" fn uv_fs_event_start(
    _handle: *mut c_void,
    _cb: *const c_void,
    _path: *const c_char,
    _flags: c_uint,
) -> c_int {
    UV_ENOSYS
}

/// Sets the OS thread name (no-op in browser WASM).
#[unsafe(no_mangle)]
pub extern "C" fn pthread_setname_np(_thread: *mut c_void, _name: *const c_char) -> c_int {
    0
}
