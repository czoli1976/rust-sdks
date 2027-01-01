// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::cell::RefCell;

use parking_lot::{ReentrantMutex, ReentrantMutexGuard};

/// Teardown hook run on a processor once it is detached.
pub(crate) trait Detach {
    fn detach(&mut self);
}

pub(crate) struct State<T> {
    /// `None` when nothing is attached, and also while the attached value is running.
    slot: Option<T>,
    /// Bumped by every replacement, so a running value can tell whether it is still attached.
    revision: u64,
}

/// Holds a user-supplied processor and lets the processor replace or remove itself while running.
///
/// The value is taken out of the slot while its callbacks run, and a replacement made meanwhile by
/// the callback takes effect once it returns. The lock is reentrant, so such a call never waits for
/// itself. Other threads do wait for a running callback: when [`ProcessorCell::replace`] returns to
/// them, the old processor is no longer running.
pub(crate) struct ProcessorCell<T: Detach>(ReentrantMutex<RefCell<State<T>>>);

impl<T: Detach> ProcessorCell<T> {
    pub(crate) const fn new() -> Self {
        Self(ReentrantMutex::new(RefCell::new(State { slot: None, revision: 0 })))
    }

    /// Keeps other threads from running or replacing the value until the guard is dropped.
    pub(crate) fn hold(&self) -> ReentrantMutexGuard<'_, RefCell<State<T>>> {
        self.0.lock()
    }

    /// Whether a value is attached and not currently running.
    pub(crate) fn is_ready(&self) -> bool {
        self.0.lock().borrow().slot.is_some()
    }

    pub(crate) fn replace(&self, slot: Option<T>) {
        self.replace_if(slot, || true);
    }

    /// Replaces the value if `condition`, evaluated under the lock, returns `true`.
    pub(crate) fn replace_if(&self, slot: Option<T>, condition: impl FnOnce() -> bool) {
        let old = {
            let state = self.0.lock();
            if !condition() {
                return;
            }
            let mut state = state.borrow_mut();
            state.revision += 1;
            std::mem::replace(&mut state.slot, slot)
        };
        if let Some(mut old) = old {
            old.detach();
        }
    }

    /// Runs `f` on the attached value, or returns `None` if there is none.
    ///
    /// The second argument of `f` reports whether the value is still attached.
    pub(crate) fn run<R>(&self, f: impl FnOnce(&mut T, &dyn Fn() -> bool) -> R) -> Option<R> {
        Self::run_locked(self.0.lock(), f)
    }

    /// Like [`ProcessorCell::run`], but returns `None` instead of waiting for another thread.
    pub(crate) fn try_run<R>(&self, f: impl FnOnce(&mut T, &dyn Fn() -> bool) -> R) -> Option<R> {
        Self::run_locked(self.0.try_lock()?, f)
    }

    fn run_locked<R>(
        guard: ReentrantMutexGuard<'_, RefCell<State<T>>>,
        f: impl FnOnce(&mut T, &dyn Fn() -> bool) -> R,
    ) -> Option<R> {
        let (mut value, revision) = {
            let mut state = guard.borrow_mut();
            (state.slot.take()?, state.revision)
        };
        let is_attached = || guard.borrow().revision == revision;
        let result = f(&mut value, &is_attached);
        if is_attached() {
            guard.borrow_mut().slot = Some(value);
        } else {
            drop(guard);
            value.detach();
        }
        Some(result)
    }
}

impl<T: Detach> Drop for ProcessorCell<T> {
    fn drop(&mut self) {
        if let Some(mut value) = self.0.get_mut().get_mut().slot.take() {
            value.detach();
        }
    }
}

/// Initializes a processor for `wanted` unless `current` says it already is.
///
/// `current` is cleared first: a failed `init` may have released what the previous format needed,
/// so going back to that format must initialize again.
pub(crate) fn ensure_init<F: Copy + PartialEq>(
    current: &mut Option<F>,
    wanted: F,
    init: impl FnOnce() -> Result<(), String>,
) -> bool {
    if *current == Some(wanted) {
        return true;
    }
    *current = None;
    match init() {
        Ok(()) => {
            *current = Some(wanted);
            true
        }
        Err(e) => {
            log::warn!("track processor init failed: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };

    use super::*;

    struct Value(Arc<AtomicBool>);
    impl Detach for Value {
        fn detach(&mut self) {
            assert!(self.0.load(Ordering::SeqCst), "detached while still running");
        }
    }

    #[test]
    fn replacing_from_another_thread_waits_for_a_running_callback() {
        let finished = Arc::new(AtomicBool::new(false));
        let cell = ProcessorCell::new();
        cell.replace(Some(Value(finished.clone())));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        std::thread::scope(|scope| {
            // Moved in, so that a failed assertion below also releases the callback.
            let release_tx = release_tx;
            let cell = &cell;
            scope.spawn(move || {
                cell.run(|value, _| {
                    started_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    value.0.store(true, Ordering::SeqCst);
                })
            });
            started_rx.recv().unwrap();
            assert!(cell.try_run(|_, _| ()).is_none());

            let replacing = scope.spawn(|| {
                cell.replace(None);
                assert!(finished.load(Ordering::SeqCst));
            });
            release_tx.send(()).unwrap();
            replacing.join().unwrap();
        });
        assert!(!cell.is_ready());
    }
}
