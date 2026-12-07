//! Runtime timers: one heap and one thread per runtime, not a sleeping
//! thread per timer. The thread starts on the first timer, sleeps until the
//! earliest deadline, and runs due actions outside the lock. A deterministic
//! runtime has no thread: its clock only moves on [`crate::Runtime::advance`].
//!
//! Cancelling marks the entry; it leaves the heap when its deadline passes.

use std::cmp::Ordering as CmpOrdering;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) type Fire = Box<dyn FnOnce() + Send>;

/// A pending timer. Dropping it does not cancel; [`TimerRef::cancel`] does.
#[derive(Clone, Debug)]
pub struct TimerRef {
    cancelled: Arc<AtomicBool>,
}

impl TimerRef {
    /// Stop the timer from firing. A no-op once it has fired.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

struct Entry {
    at: Duration,
    seq: u64,
    cancelled: Arc<AtomicBool>,
    fire: Fire,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Entry) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}

impl Eq for Entry {}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Entry) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for Entry {
    /// Reversed: `BinaryHeap` is a max-heap and the earliest must pop first.
    fn cmp(&self, other: &Entry) -> CmpOrdering {
        (other.at, other.seq).cmp(&(self.at, self.seq))
    }
}

struct State {
    heap: BinaryHeap<Entry>,
    seq: u64,
    stopped: bool,
    /// Deterministic runtimes: the virtual clock.
    now: Duration,
    thread: Option<JoinHandle<()>>,
}

pub(crate) struct Timers {
    state: Mutex<State>,
    wake: Condvar,
    epoch: Instant,
    virtual_clock: bool,
}

impl Timers {
    pub(crate) fn new(virtual_clock: bool) -> Arc<Timers> {
        Arc::new(Timers {
            state: Mutex::new(State {
                heap: BinaryHeap::new(),
                seq: 0,
                stopped: false,
                now: Duration::ZERO,
                thread: None,
            }),
            wake: Condvar::new(),
            epoch: Instant::now(),
            virtual_clock,
        })
    }

    /// Poison policy: recover; fire actions run outside the lock.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self, state: &State) -> Duration {
        if self.virtual_clock {
            state.now
        } else {
            self.epoch.elapsed()
        }
    }

    /// Run `fire` once `delay` has passed, unless cancelled first.
    pub(crate) fn after(self: &Arc<Self>, delay: Duration, fire: Fire) -> TimerRef {
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut state = self.lock();
        if state.stopped {
            cancelled.store(true, Ordering::Release);
            return TimerRef { cancelled };
        }
        let at = self.now(&state).saturating_add(delay);
        let seq = state.seq;
        state.seq += 1;
        let earliest = state.heap.peek().is_none_or(|e| at < e.at);
        state.heap.push(Entry {
            at,
            seq,
            cancelled: Arc::clone(&cancelled),
            fire,
        });
        if !self.virtual_clock && state.thread.is_none() {
            let timers = Arc::clone(self);
            state.thread = Some(
                std::thread::Builder::new()
                    .name("actors-timers".to_string())
                    .spawn(move || timers.run())
                    .expect("spawn actor timer thread"),
            );
        } else if earliest {
            self.wake.notify_one();
        }
        TimerRef { cancelled }
    }

    /// Timers not yet fired or skipped (cancelled ones count until due).
    pub(crate) fn len(&self) -> usize {
        self.lock().heap.len()
    }

    fn take_due(&self, state: &mut State) -> Vec<Entry> {
        let now = self.now(state);
        let mut due = Vec::new();
        while state.heap.peek().is_some_and(|e| e.at <= now) {
            if let Some(entry) = state.heap.pop() {
                due.push(entry);
            }
        }
        due
    }

    fn fire_all(due: Vec<Entry>) {
        for entry in due {
            if !entry.cancelled.swap(true, Ordering::AcqRel) {
                (entry.fire)();
            }
        }
    }

    fn run(&self) {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return;
            }
            let due = self.take_due(&mut state);
            if !due.is_empty() {
                drop(state);
                Timers::fire_all(due);
                state = self.lock();
                continue;
            }
            let wait = state
                .heap
                .peek()
                .map(|e| e.at.saturating_sub(self.now(&state)));
            state = match wait {
                Some(wait) => {
                    self.wake
                        .wait_timeout(state, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// Virtual clock: move time forward and fire what came due. Returns how
    /// many timers fired.
    pub(crate) fn advance(&self, by: Duration) -> usize {
        let due = {
            let mut state = self.lock();
            state.now = state.now.saturating_add(by);
            self.take_due(&mut state)
        };
        let fired = due
            .iter()
            .filter(|e| !e.cancelled.load(Ordering::Acquire))
            .count();
        Timers::fire_all(due);
        fired
    }

    /// Drop every pending timer and stop the thread.
    pub(crate) fn shutdown(&self) {
        let (pending, thread) = {
            let mut state = self.lock();
            state.stopped = true;
            self.wake.notify_all();
            (std::mem::take(&mut state.heap), state.thread.take())
        };
        drop(pending);
        if let Some(thread) = thread
            && thread.thread().id() != std::thread::current().id()
        {
            // The loop only returns; a panic would be a bug already reported.
            let _joined = thread.join();
        }
    }
}
