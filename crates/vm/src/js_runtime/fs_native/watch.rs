//! FSEvents, inotify, or ReadDirectoryChangesW notifications, delivered through the
//! host's filesystem completion socket. Both registration (including recursive walks)
//! and teardown run on the filesystem dispatcher, not the JS thread.

use std::ffi::CString;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Weak;

use abi::Value;
use notify::event::{ModifyKind, RenameMode};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use objects::{PyResult, Rt, bytes, int, list};

use super::completion::Sender;
use super::{Job, completion_error, enqueue, ops};
use crate::js_runtime::{host, int_value, is_callable, type_error, vm_of};

// Keep ordinary filesystem jobs and completions small regardless of the platform's
// native watch state. One allocation lives for the duration of a subscription.
pub(super) type Handle = Box<RecommendedWatcher>;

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
        Some(handle) => enqueue(rt, Job::Stop(handle), None),
        None => Err(type_error(rt, "internal:fs: invalid watch id")),
    }
}

pub(super) enum Change {
    File { renamed: bool, name: Vec<u8> },
    Failed(io::Error),
}

impl Change {
    /// `[0, OSError]`, `[1, name bytes]` (rename), or `[2, name bytes]` (change).
    pub(super) fn materialize(self, rt: &mut Rt) -> PyResult<Value> {
        let (tag, value) = match self {
            Self::File { renamed, name } => (if renamed { 1 } else { 2 }, bytes::from_bytes(rt, &name)?),
            Self::Failed(error) => {
                let _ = ops::failure(rt, error);
                (0, rt.take_exception())
            }
        };
        list::from_slice(rt, &[int_value(tag), value])
    }
}

impl Start {
    pub(super) fn open(self, id: u64, sender: Weak<Sender>) -> io::Result<Handle> {
        #[cfg(unix)]
        let path: PathBuf = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(self.path.into_bytes()).into()
        };
        #[cfg(windows)]
        let path = ops::windows_path(&self.path);
        let root = path.canonicalize().map_err(completion_error)?;
        #[cfg(target_os = "macos")]
        if root.to_str().is_none() {
            // The system FSEvents API takes CFStrings, not arbitrary pathname bytes.
            return Err(io::Error::from_raw_os_error(libc::EILSEQ));
        }
        let mode = if self.recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        let base = root.clone();
        let on_event = move |event: notify::Result<notify::Event>| {
            let Some(sender) = sender.upgrade() else { return };
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    sender.change(id, Change::Failed(notify_error(error)));
                    return;
                }
            };
            let renamed = match event.kind {
                // inotify also emits a synthetic paired rename after the two directional
                // events. It adds no new information to Node's one-name event model.
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) | EventKind::Access(_) => return,
                EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
                EventKind::Modify(_) => false,
                _ => return,
            };
            for path in event.paths {
                let Ok(relative) = path.strip_prefix(&base) else { continue };
                let name = if relative.as_os_str().is_empty() { base.file_name() } else { Some(relative.as_os_str()) };
                if let Some(name) = name {
                    sender.change(id, Change::File { renamed, name: name.as_encoded_bytes().to_vec() });
                }
            }
        };
        let mut watcher = RecommendedWatcher::new(on_event, Config::default().with_follow_symlinks(false)).map_err(notify_error)?;
        watcher.watch(&root, mode).map_err(notify_error)?;
        Ok(Box::new(watcher))
    }
}

fn notify_error(err: notify::Error) -> io::Error {
    match err.kind {
        notify::ErrorKind::Io(error) => completion_error(error),
        notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound => io::Error::from_raw_os_error(libc::ENOENT),
        notify::ErrorKind::MaxFilesWatch => io::Error::from_raw_os_error(libc::ENOSPC),
        _ => io::Error::from_raw_os_error(libc::EIO),
    }
}
