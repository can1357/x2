//! Linux's recursive watch: libuv's inotify handle covers a single directory, whereas
//! notify tracks newly created subdirectories too. Setup and teardown stay on a pool thread.

use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::Weak;

use notify::event::{ModifyKind, RenameMode};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use super::{Change, Start};
use crate::js_runtime::event_loop::Loop;
use crate::js_runtime::fs_native::completion::Sender;

pub(in crate::js_runtime::fs_native) type Handle = Box<RecommendedWatcher>;
pub(in crate::js_runtime::fs_native) struct Prepared(Handle);

impl Start {
    pub(in crate::js_runtime::fs_native) fn prepare(self, id: u64, sender: Weak<Sender>) -> io::Result<Prepared> {
        let path = PathBuf::from(std::ffi::OsString::from_vec(self.path.into_bytes()));
        let root = path.canonicalize()?;
        let mode = if self.recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        let base = root.clone();
        let on_event = move |event: notify::Result<notify::Event>| {
            let Some(sender) = sender.upgrade() else { return };
            let event = match event {
                Ok(event) => event,
                Err(error) => { sender.change(id, Change::Failed(notify_error(error))); return; }
            };
            let renamed = match event.kind {
                // The paired rename duplicates the two directional inotify events.
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) | EventKind::Access(_) => return,
                EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
                EventKind::Modify(_) => false,
                _ => return,
            };
            for path in event.paths {
                let Ok(relative) = path.strip_prefix(&base) else { continue };
                let name = if relative.as_os_str().is_empty() { base.file_name() } else { Some(relative.as_os_str()) };
                if let Some(name) = name {
                    sender.change(id, Change::File { renamed, name: Some(name.as_bytes().to_vec()) });
                }
            }
        };
        let mut watcher = RecommendedWatcher::new(on_event, Config::default().with_follow_symlinks(false)).map_err(notify_error)?;
        watcher.watch(&root, mode).map_err(notify_error)?;
        Ok(Prepared(Box::new(watcher)))
    }
}

impl Prepared {
    pub(in crate::js_runtime::fs_native) fn attach(self, _: Loop) -> io::Result<Handle> { Ok(self.0) }
}

fn notify_error(err: notify::Error) -> io::Error {
    match err.kind {
        notify::ErrorKind::Io(error) => error,
        notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound => io::Error::from_raw_os_error(libc::ENOENT),
        notify::ErrorKind::MaxFilesWatch => io::Error::from_raw_os_error(libc::ENOSPC),
        _ => io::Error::from_raw_os_error(libc::EIO),
    }
}
