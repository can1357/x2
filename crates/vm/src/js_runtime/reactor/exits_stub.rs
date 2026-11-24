//! Child-process exit on platforms with neither a kernel exit watch nor process handles:
//! there is none. The reactor still compiles, and watching an exit fails rather than lying.

use std::io;
use std::rc::Rc;

use super::super::event_loop::Loop;
use super::{ExitStatus, ExitWatch, Pid, Sink};

/// The host's child-exit source: empty.
pub(super) struct Exits;

impl Exits {
    pub(super) fn new(_: Loop, _: &Rc<Sink>) -> io::Result<Self> {
        Ok(Self)
    }

    pub(super) fn pending(&self) -> bool {
        false
    }

    pub(super) fn collect(&self, _: &mut Vec<(u64, i32)>) -> io::Result<()> {
        Ok(())
    }

    /// Fails: this platform cannot watch a process exit.
    pub(super) fn add_exit(&mut self, _: Pid, _: u64) -> io::Result<ExitWatch> {
        Err(io::Error::other("child process exit watches are unavailable on this platform"))
    }

    /// Fails: this platform cannot watch a process exit.
    pub(super) fn rearm_exit(&mut self, _: Pid, _: u64) -> io::Result<ExitWatch> {
        Err(io::Error::other("child process exit watches are unavailable on this platform"))
    }

    pub(super) fn remove_exit(&mut self, _: Pid, _: u64) {}

    pub(super) fn close(&self) {}
}

/// Reaps nothing: no child processes exist here.
pub(in crate::js_runtime) fn reap(_: Pid, _: bool) -> Option<ExitStatus> {
    None
}
