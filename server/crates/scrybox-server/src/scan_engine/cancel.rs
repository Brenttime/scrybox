//! Cooperative cancellation for in-process scan requests (#178).
//!
//! `call_inproc` runs `handle` on the blocking pool. When the HTTP client
//! disconnects (or the upstream timeout fires), axum/tokio drop the request
//! future, but a `spawn_blocking` job keeps running to completion and keeps
//! the engine's scan lock, so the next frame waits or gets the 429 "scanner
//! busy" answer for work nobody will read. A [`CancelOnDrop`] guard owned by
//! the request future raises a shared [`CancelFlag`] when that future is
//! dropped; the engine checks the flag while queued for the scan lock and
//! before every OCR call, and unwinds through the existing `Err` paths (the
//! lock guard is RAII, so it is released on the way out).
//!
//! A request that is not cancelled never observes the flag: every check is a
//! pass-through, so its result is unchanged.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Error text the recognizer wrappers return once a request is cancelled.
pub const CANCELLED: &str = "scan cancelled: client went away";

/// Shared "the requester is gone" flag (cheap to clone).
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    cancelled: AtomicBool,
    /// OCR checkpoints passed so far (one per ORT batch).
    checkpoints: AtomicUsize,
    /// Test hook: raise the flag right after this checkpoint passes (0 = off).
    trip_after: AtomicUsize,
}

impl CancelFlag {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A flag nobody can raise (CLI/eval callers).
    #[must_use]
    pub fn never() -> Self {
        Self::default()
    }

    /// Test hook: a flag that raises itself right after OCR checkpoint `n`
    /// passes, i.e. the client disconnects while that ORT batch is running.
    #[must_use]
    pub fn trip_after(n: usize) -> Self {
        let f = Self::default();
        f.0.trip_after.store(n, Ordering::Relaxed);
        f
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// OCR checkpoints passed so far.
    #[must_use]
    pub fn checkpoints(&self) -> usize {
        self.0.checkpoints.load(Ordering::Acquire)
    }

    /// Gate before one ORT batch: [`CancelFlag::check`] plus the checkpoint
    /// count the `trip_after` test hook keys on.
    ///
    /// # Errors
    ///
    /// [`CANCELLED`] when the flag has been raised.
    pub fn checkpoint(&self) -> Result<(), String> {
        self.check()?;
        let n = self.0.checkpoints.fetch_add(1, Ordering::AcqRel) + 1;
        if n == self.0.trip_after.load(Ordering::Relaxed) {
            self.cancel();
        }
        Ok(())
    }

    /// `Err(CANCELLED)` once raised, for `?` at OCR checkpoints.
    ///
    /// # Errors
    ///
    /// [`CANCELLED`] when the flag has been raised.
    pub fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err(CANCELLED.to_string())
        } else {
            Ok(())
        }
    }

    /// A guard that raises this flag when dropped.
    #[must_use]
    pub fn on_drop(&self) -> CancelOnDrop {
        CancelOnDrop {
            flag: self.clone(),
            armed: true,
        }
    }
}

/// Raises its flag on drop unless [`CancelOnDrop::disarm`]ed. Held by the
/// request future, so a dropped future (client disconnect, timeout) cancels
/// the blocking job it spawned.
#[derive(Debug)]
pub struct CancelOnDrop {
    flag: CancelFlag,
    armed: bool,
}

impl CancelOnDrop {
    /// The job finished and its answer was taken: nothing to cancel.
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flag.cancel();
        }
    }
}

/// Why a queued request did not get the scan lock.
#[derive(Debug, PartialEq, Eq)]
pub enum LockWait {
    /// Still held at the deadline: the 429 "scanner busy" answer.
    Busy,
    /// The requester went away while queued: skip the work.
    Cancelled,
}

/// Wait for `lock` until `deadline`, polling every 5 ms, giving up early
/// once `cancel` is raised. A poisoned lock counts as held, exactly as the
/// pre-#178 `if let Ok(g) = try_lock()` loop treated it.
///
/// # Errors
///
/// [`LockWait::Busy`] at the deadline, [`LockWait::Cancelled`] when the
/// requester is gone.
pub fn lock_until<'a, T>(
    lock: &'a Mutex<T>,
    wait: Duration,
    cancel: &CancelFlag,
) -> Result<MutexGuard<'a, T>, LockWait> {
    let deadline = Instant::now() + wait;
    loop {
        if cancel.is_cancelled() {
            return Err(LockWait::Cancelled);
        }
        if let Ok(g) = lock.try_lock() {
            return Ok(g);
        }
        if Instant::now() >= deadline {
            return Err(LockWait::Busy);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_starts_clear_and_check_passes() {
        let f = CancelFlag::new();
        assert!(!f.is_cancelled());
        assert_eq!(f.check(), Ok(()));
    }

    #[test]
    fn dropping_the_guard_cancels() {
        let f = CancelFlag::new();
        drop(f.on_drop());
        assert!(f.is_cancelled());
        assert_eq!(f.check(), Err(CANCELLED.to_string()));
    }

    #[test]
    fn disarmed_guard_does_not_cancel() {
        let f = CancelFlag::new();
        f.on_drop().disarm();
        assert!(!f.is_cancelled());
    }

    #[test]
    fn checkpoint_counts_and_trip_after_raises_after_the_nth() {
        let f = CancelFlag::trip_after(2);
        assert_eq!(f.checkpoint(), Ok(()));
        assert!(!f.is_cancelled());
        assert_eq!(f.checkpoint(), Ok(()), "the 2nd batch itself still runs");
        assert!(f.is_cancelled(), "raised while batch 2 runs");
        assert_eq!(f.checkpoint(), Err(CANCELLED.to_string()));
        assert_eq!(f.checkpoints(), 2);
        let never = CancelFlag::never();
        for _ in 0..5 {
            assert_eq!(never.checkpoint(), Ok(()));
        }
        assert!(!never.is_cancelled());
    }

    #[test]
    fn lock_until_busy_then_free() {
        let m = Mutex::new(0u8);
        let held = m.lock().unwrap();
        let r = lock_until(&m, Duration::from_millis(20), &CancelFlag::never());
        assert_eq!(r.err(), Some(LockWait::Busy));
        drop(held);
        assert!(lock_until(&m, Duration::from_millis(20), &CancelFlag::never()).is_ok());
    }

    #[test]
    fn lock_until_stops_waiting_when_cancelled() {
        let m = Mutex::new(0u8);
        let _held = m.lock().unwrap();
        let f = CancelFlag::new();
        let f2 = f.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            f2.cancel();
        });
        let t0 = Instant::now();
        let r = lock_until(&m, Duration::from_secs(5), &f);
        assert_eq!(r.err(), Some(LockWait::Cancelled));
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "queued wait ignored cancel"
        );
        t.join().unwrap();
    }
}
