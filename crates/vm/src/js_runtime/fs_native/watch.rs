//! Filesystem subscriptions delivered by the host completion queue. Linux's recursive
//! inotify backend registers and closes off-thread; macOS/Windows attach a libuv
//! fs-event handle to the host loop after resolving the path on the worker.

use std::ffi::CString;
use std::io;

use abi::Value;
use objects::{PyResult, Rt, bytes, int, list};

use super::{Job, enqueue, ops};
use crate::js_runtime::{host, int_value, is_callable, type_error, vm_of};

#[cfg(target_os = "linux")]
#[path = "watch/inotify.rs"]
mod backend;
#[cfg(any(target_os = "macos", target_os = "emscripten", windows))]
#[path = "watch/uv.rs"]
mod backend;

pub(super) use backend::{Handle, Prepared};

/// Owner-thread state. The OS callback contains no guest values and a weak sender so
/// that late events cannot retain a finalized interpreter.
pub(super) struct Subscription {
    pub(super) callback: Value,
    pub(super) frame: Value,
    pub(super) persistent: bool,
    pub(super) handle: Option<Handle>,
}

pub(super) struct Start {
    path: CString,
    recursive: bool,
}

pub(super) fn start(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if !args[1].is_bool() || !args[2].is_bool() || !is_callable(rt, args[3]) {
        return Err(type_error(rt, "internal:fs: invalid watch options or callback"));
    }
    let start = Start { path: ops::path_arg(rt, args[0])?, recursive: args[1].as_bool() };
    let watch = Subscription {
        callback: args[3],
        frame: host::async_frame(vm_of(rt)),
        persistent: args[2].as_bool(),
        handle: None,
    };
    enqueue(rt, Job::Watch(start), Some(watch))
}

pub(super) fn stop(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = int::to_i64(args[0]).and_then(|id| u64::try_from(id).ok());
    let hv = host::host_value(vm_of(rt))?;
    let handle = id.and_then(|id| {
        let mut source = host::fs_completions(&hv).borrow_mut();
        let source = source.as_mut()?;
        let handle = source.watches.get_mut(&id)?.handle.take()?;
        source.remove_watch(id);
        Some(handle)
    });
    // The JS iterator closes each successful registration once. Remove the subscription
    // before stopping the OS watcher: already queued events must not reach it again.
    match handle {
        #[cfg(target_os = "linux")]
        Some(handle) => enqueue(rt, Job::Stop(handle), None),
        #[cfg(any(target_os = "macos", target_os = "emscripten", windows))]
        Some(handle) => {
            drop(handle);
            crate::js_runtime::promise::resolved(vm_of(rt), Value::UNDEFINED)
        }
        None => Err(type_error(rt, "internal:fs: invalid watch id")),
    }
}

pub(super) enum Change {
    File { renamed: bool, name: Option<Vec<u8>> },
    Failed(io::Error),
}

impl Change {
    /// `[0, OSError]`, or `[tag, filename]` for a rename (1) or change (2). A
    /// backend that could not supply the name delivers `null` instead of bytes.
    pub(super) fn materialize(self, rt: &mut Rt) -> PyResult<Value> {
        let (tag, value) = match self {
            Self::File { renamed, name } => (
                if renamed { 1 } else { 2 },
                match name { Some(name) => bytes::from_bytes(rt, &name)?, None => Value::NONE },
            ),
            Self::Failed(error) => {
                let _ = ops::failure(rt, error);
                (0, rt.take_exception())
            }
        };
        list::from_slice(rt, &[int_value(tag), value])
    }
}
