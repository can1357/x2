//! Host platform primitives shared by the interpreter and native code engines.

pub mod clock;
pub mod counters;
pub mod executable;
#[cfg_attr(target_os = "emscripten", path = "memory/emscripten.rs")]
pub mod memory;
#[cfg(all(unix, not(target_os = "emscripten")))]
pub mod signal;

/// Ends a Unix process without invoking native exit handlers.
///
/// # Safety
/// The caller must have completed runtime shutdown and flushed output.
#[cfg(unix)]
pub unsafe fn exit_immediately(status: u8) -> ! {
    // SAFETY: the caller has completed its shutdown.
    unsafe { libc::_exit(i32::from(status)) }
}
