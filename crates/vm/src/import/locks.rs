//! Per-module import locks (CPython's `importlib._bootstrap._ModuleLock`,
//! docs/design/threads.md §10.4).
//!
//! A thread holds the lock of a module while it finds, creates and executes it; another thread
//! importing the same module waits until the first one finished, and a thread that finds a
//! module still initializing in `sys.modules` takes and releases its lock to wait for it. A wait
//! that would close a cycle in the waits-for graph (a circular import split across threads)
//! does not wait: the caller accepts the partially initialized module, as CPython does on
//! `_DeadlockError`. The locks are recursive per thread, so a module importing itself (on one
//! thread) never waits. Everything here changes only under the GIL.

use std::collections::HashMap;

/// One module's lock.
#[derive(Debug, Default)]
struct ModuleLock {
    /// The serial of the thread holding it (0 when free).
    owner: u64,
    /// How many times the owner took it.
    count: u32,
    /// Threads waiting for it.
    waiters: u32,
}

/// What [`ModuleLocks::try_take`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Take {
    /// The calling thread holds the lock now.
    Taken,
    /// Waiting would deadlock: the lock's owner waits, directly or not, for the caller.
    Deadlock,
    /// Another thread holds it: the caller is registered as a waiter and parks on the key,
    /// then calls [`ModuleLocks::end_wait`] and tries again.
    Wait(usize),
}

/// The interpreter's module locks; see the module docs.
#[derive(Debug, Default)]
pub struct ModuleLocks {
    /// The locks by module name; a lock is dropped when free with no waiter. Boxed so its
    /// address serves as the parking key.
    locks: HashMap<String, Box<ModuleLock>>,
    /// The module whose lock each waiting thread waits for, by thread serial.
    blocking_on: HashMap<u64, String>,
}

impl ModuleLocks {
    /// Takes the lock of `name` for the thread with serial `me` if it is free or already
    /// `me`'s; otherwise reports a deadlock or registers `me` as a waiter.
    pub(crate) fn try_take(&mut self, name: &str, me: u64) -> Take {
        let lock = self.locks.entry(name.to_owned()).or_default();
        if lock.count == 0 || lock.owner == me {
            lock.owner = me;
            lock.count += 1;
            return Take::Taken;
        }
        let owner = lock.owner;
        if self.leads_to(owner, me) {
            return Take::Deadlock;
        }
        let lock = self.locks.get_mut(name).expect("the lock just looked up");
        lock.waiters += 1;
        let key = (&raw const **lock).addr();
        self.blocking_on.insert(me, name.to_owned());
        Take::Wait(key)
    }

    /// The thread `me` stopped waiting for the lock of `name`.
    pub(crate) fn end_wait(&mut self, name: &str, me: u64) {
        self.blocking_on.remove(&me);
        if let Some(lock) = self.locks.get_mut(name) {
            lock.waiters = lock.waiters.saturating_sub(1);
        }
    }

    /// Releases one level of the lock of `name`; when it became free and a thread waits for
    /// it, returns the key to wake one waiter on.
    pub(crate) fn release(&mut self, name: &str) -> Option<usize> {
        let lock = self.locks.get_mut(name)?;
        lock.count = lock.count.saturating_sub(1);
        if lock.count > 0 {
            return None;
        }
        lock.owner = 0;
        if lock.waiters > 0 {
            return Some((&raw const **lock).addr());
        }
        self.locks.remove(name);
        None
    }

    /// Whether following "owner waits for a lock held by" from `owner` reaches `me`.
    fn leads_to(&self, owner: u64, me: u64) -> bool {
        let mut current = owner;
        for _ in 0..=self.blocking_on.len() {
            if current == me {
                return true;
            }
            let Some(name) = self.blocking_on.get(&current) else {
                return false;
            };
            let Some(lock) = self.locks.get(name) else {
                return false;
            };
            current = lock.owner;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{ModuleLocks, Take};

    #[test]
    fn locks_are_recursive_per_thread_and_wake_waiters_when_free() {
        let mut locks = ModuleLocks::default();
        assert_eq!(locks.try_take("m", 1), Take::Taken);
        assert_eq!(locks.try_take("m", 1), Take::Taken);
        let Take::Wait(key) = locks.try_take("m", 2) else {
            panic!("thread 2 must wait");
        };
        assert_eq!(locks.release("m"), None);
        assert_eq!(locks.release("m"), Some(key));
        locks.end_wait("m", 2);
        assert_eq!(locks.try_take("m", 2), Take::Taken);
        assert_eq!(locks.release("m"), None);
        assert!(locks.locks.is_empty());
    }

    #[test]
    fn a_wait_that_closes_a_cycle_is_a_deadlock() {
        let mut locks = ModuleLocks::default();
        assert_eq!(locks.try_take("a", 1), Take::Taken);
        assert_eq!(locks.try_take("b", 2), Take::Taken);
        assert!(matches!(locks.try_take("b", 1), Take::Wait(_)));
        assert_eq!(locks.try_take("a", 2), Take::Deadlock);
    }
}
