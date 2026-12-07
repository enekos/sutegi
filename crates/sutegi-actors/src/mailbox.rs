//! The bounded per-actor mailbox: user messages under a hard capacity, plus
//! an uncapped side queue for runtime signals so a stop never waits for space.
//!
//! The bound lives in an atomic outside the queue lock: a sender reserves a
//! slot before it pushes, and the actor releases slots once it has handled
//! them, so a batch in flight still counts toward the capacity. The actor
//! takes the lock once per turn and moves the whole queue out in one swap.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{Down, ExitReason, Pid};

/// A runtime signal. Delivered before any queued message at the start of the
/// actor's next turn.
pub(crate) enum Signal {
    Stop(ExitReason),
    /// An idle timer armed after the turn with this generation fired.
    Idle(u64),
    /// Another process linked to this one; `link` is the shared flag that
    /// `unlink` (from either side) clears.
    Link {
        from: Pid,
        link: Arc<AtomicBool>,
    },
    /// A linked process exited.
    Exit {
        from: Pid,
        reason: ExitReason,
        link: Arc<AtomicBool>,
    },
    /// A monitored process exited.
    Down(Down),
}

pub(crate) enum Push<M> {
    Accepted,
    Full(M),
    Closed(M),
}

struct Queue<M> {
    msgs: VecDeque<M>,
    signals: VecDeque<Signal>,
    closed: bool,
}

pub(crate) struct Mailbox<M> {
    queue: Mutex<Queue<M>>,
    cap: usize,
    /// Reserved by senders, released by the actor after handling.
    pending: AtomicUsize,
    has_signals: AtomicBool,
}

impl<M> Mailbox<M> {
    pub(crate) fn new(cap: usize) -> Mailbox<M> {
        Mailbox {
            queue: Mutex::new(Queue {
                msgs: VecDeque::new(),
                signals: VecDeque::new(),
                closed: false,
            }),
            cap,
            pending: AtomicUsize::new(0),
            has_signals: AtomicBool::new(false),
        }
    }

    /// Poison policy: recover. Every critical section below leaves the queue
    /// consistent before it can panic (allocation failure aborts anyway).
    fn lock(&self) -> MutexGuard<'_, Queue<M>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    /// Accepted and not yet handled.
    pub(crate) fn len(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    pub(crate) fn push(&self, msg: M) -> Push<M> {
        let reserved = self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.cap).then_some(n + 1)
            })
            .is_ok();
        if !reserved {
            return Push::Full(msg);
        }
        let mut q = self.lock();
        if q.closed {
            drop(q);
            return Push::Closed(msg);
        }
        q.msgs.push_back(msg);
        Push::Accepted
    }

    /// Push past the capacity: for messages the actor arranged itself
    /// (timers, `request` outcomes), whose number it already bounds.
    pub(crate) fn push_force(&self, msg: M) -> Push<M> {
        let mut q = self.lock();
        if q.closed {
            return Push::Closed(msg);
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        q.msgs.push_back(msg);
        Push::Accepted
    }

    /// Give back the queue's spare capacity (hibernation).
    pub(crate) fn shrink(&self) {
        let mut q = self.lock();
        q.msgs.shrink_to_fit();
        q.signals.shrink_to_fit();
    }

    /// Queue a signal. False when the mailbox is already closed.
    pub(crate) fn signal(&self, signal: Signal) -> bool {
        let mut q = self.lock();
        if q.closed {
            return false;
        }
        q.signals.push_back(signal);
        self.has_signals.store(true, Ordering::Release);
        true
    }

    /// Move every signal and up to `max` messages out. When the whole queue
    /// fits into an empty `batch`, the buffers are swapped instead of copied.
    pub(crate) fn take(&self, batch: &mut VecDeque<M>, signals: &mut VecDeque<Signal>, max: usize) {
        let mut q = self.lock();
        if self.has_signals.swap(false, Ordering::AcqRel) {
            signals.extend(q.signals.drain(..));
        }
        if q.msgs.len() <= max && batch.is_empty() {
            std::mem::swap(&mut q.msgs, batch);
        } else {
            let n = q.msgs.len().min(max);
            batch.extend(q.msgs.drain(..n));
        }
    }

    /// Move queued signals out, if any arrived since the last look.
    pub(crate) fn take_signals(&self, signals: &mut VecDeque<Signal>) {
        if self.has_signals.swap(false, Ordering::AcqRel) {
            signals.extend(self.lock().signals.drain(..));
        }
    }

    /// Release `handled` slots after a turn.
    pub(crate) fn release(&self, handled: usize) {
        self.pending.fetch_sub(handled, Ordering::AcqRel);
    }

    /// A signal arrived since the last `take`.
    pub(crate) fn has_signals(&self) -> bool {
        self.has_signals.load(Ordering::Acquire)
    }

    /// Close for good and hand back what was still queued, to be dropped by
    /// the caller outside the lock (dropping a message may drop a `ReplyTo`,
    /// which wakes an asker).
    pub(crate) fn close(&self) -> VecDeque<M> {
        let mut q = self.lock();
        q.closed = true;
        q.signals.clear();
        self.has_signals.store(false, Ordering::Relaxed);
        self.pending.store(0, Ordering::Relaxed);
        std::mem::take(&mut q.msgs)
    }
}
