//! Poison-tolerant mutex helpers.
//!
//! A panic while a lock is held poisons it. The SDK's shared state is plain
//! data and remains usable after such a panic, so callers recover the guard
//! instead of propagating a second panic.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, WaitTimeoutResult};
use std::time::Duration;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(any(unix, test))]
pub(crate) fn wait<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn wait_timeout<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
    timeout: Duration,
) -> (MutexGuard<'a, T>, WaitTimeoutResult) {
    condvar
        .wait_timeout(guard, timeout)
        .unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn wait_wakes_up_when_another_thread_notifies() {
        use std::sync::Arc;

        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let signal = Arc::clone(&pair);
        let notifier = std::thread::spawn(move || {
            let (mutex, condvar) = &*signal;
            let mut ready = mutex.lock().unwrap();
            *ready = true;
            condvar.notify_one();
        });

        let (mutex, condvar) = &*pair;
        let mut ready = lock(mutex);
        while !*ready {
            ready = wait(condvar, ready);
        }
        assert!(*ready);
        notifier.join().unwrap();
    }

    #[test]
    fn poisoned_locks_and_condvars_are_recovered() {
        let mutex = Mutex::new(1);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("poison the lock");
        }));
        assert!(mutex.is_poisoned());
        assert_eq!(*lock(&mutex), 1);

        let condvar = Condvar::new();
        let guard = lock(&mutex);
        let (guard, _) = wait_timeout(&condvar, guard, Duration::from_millis(10));
        drop(guard);
        assert_eq!(
            *lock(&mutex),
            1,
            "waiting on a poisoned lock must not panic"
        );
    }
}
