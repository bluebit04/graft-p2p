//! Poison-tolerant locking.
//!
//! A panic inside one connection handler must not take every other task down with it
//! through a `PoisonError`. All state guarded by these mutexes is either a cache, a
//! counter table, or a map that is re-validated on use, so continuing with the data as
//! it was when the panicking holder released the lock is the right recovery. The
//! poisoning is logged so it is never silent.

use std::sync::{Mutex, MutexGuard};

pub trait MutexExt<T> {
    /// Lock, recovering the guard if a previous holder panicked.
    fn lock_safe(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_safe(&self) -> MutexGuard<'_, T> {
        match self.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::error!(
                    "mutex poisoned by a panicking task; continuing with recovered state"
                );
                self.clear_poison();
                poisoned.into_inner()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn recovers_after_poison() {
        let m = Arc::new(Mutex::new(5u32));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(m.lock().is_err());
        assert_eq!(*m.lock_safe(), 5);
        // Poison is cleared, so plain locking works again.
        assert!(m.lock().is_ok());
    }
}
