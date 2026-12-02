//! The lazy DFA's cache lock: one compare-and-swap to take it and one release store to give it
//! back when nobody else holds it, the common case for a program searched on one thread at a
//! time, where an OS mutex costs a library call each way. A contended taker spins briefly, then
//! yields its time slice until the holder (who only extends the DFA's tables) is done.

use core::cell::UnsafeCell;
use core::fmt;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// Spins a contended taker makes before it starts yielding.
const SPINS: u32 = 64;

/// Mutual exclusion over `T` without poisoning: a holder that panics releases the lock as its
/// guard unwinds, and the next taker sees the tables as the holder left them (every update
/// leaves them consistent, as with the poisoned `Mutex` the cache used to recover from).
pub struct SpinMutex<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the lock hands out `&mut T` to one taker at a time, so sharing it moves `T` between
// threads, which `T: Send` allows.
unsafe impl<T: Send> Sync for SpinMutex<T> {}

impl<T> SpinMutex<T> {
    pub const fn new(value: T) -> Self {
        Self { locked: AtomicBool::new(false), value: UnsafeCell::new(value) }
    }

    /// Takes the lock, waiting while another thread holds it.
    #[inline]
    pub fn lock(&self) -> SpinGuard<'_, T> {
        if self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            self.lock_contended();
        }
        SpinGuard { lock: self }
    }

    #[cold]
    fn lock_contended(&self) {
        let mut spins = 0;
        loop {
            while self.locked.load(Ordering::Relaxed) {
                if spins < SPINS {
                    spins += 1;
                    core::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
            if self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return;
            }
        }
    }
}

impl<T> fmt::Debug for SpinMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SpinMutex { .. }")
    }
}

/// The holder's access to a [`SpinMutex`]'s value; dropping it releases the lock.
pub struct SpinGuard<'a, T> {
    lock: &'a SpinMutex<T>,
}

impl<T> Deref for SpinGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this guard holds the lock, so no other reference to the value exists.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this guard holds the lock, so no other reference to the value exists.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::SpinMutex;

    /// Contended takers never overlap: no increment is lost.
    #[test]
    fn takers_exclude_each_other() {
        let shared = Arc::new(SpinMutex::new(0u64));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        let mut value = shared.lock();
                        let read = *value;
                        core::hint::spin_loop();
                        *value = read + 1;
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*shared.lock(), 80_000);
    }

    /// A holder that panics releases the lock as it unwinds.
    #[test]
    fn a_panicking_holder_releases_the_lock() {
        let shared = Arc::new(SpinMutex::new(1u32));
        let holder = Arc::clone(&shared);
        let joined = std::thread::spawn(move || {
            let mut value = holder.lock();
            *value = 2;
            panic!("holder fails");
        })
        .join();
        assert!(joined.is_err());
        assert_eq!(*shared.lock(), 2);
    }
}
