//! One-shot reply slots behind [`ReplyTo`]: an `ask` waits on one; the actor
//! fills it, or drops the token and the asker learns at once.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::Thread;
use std::time::{Duration, Instant};

use crate::AskError;

enum State<R> {
    Waiting,
    Ready(R),
    Abandoned,
    Taken,
}

/// The asker parks its own thread and the replier unparks it: std's
/// park/unpark is a futex/ulock wake, measurably cheaper than a `Condvar`
/// round trip on macOS. Park tokens make an unpark before the park harmless.
pub(crate) struct Slot<R> {
    state: Mutex<State<R>>,
    waiter: Thread,
}

impl<R> Slot<R> {
    /// A slot whose waiter is the calling thread.
    pub(crate) fn new() -> Arc<Slot<R>> {
        Arc::new(Slot {
            state: Mutex::new(State::Waiting),
            waiter: std::thread::current(),
        })
    }

    /// Poison policy: recover; every transition is a single assignment.
    fn lock(&self) -> MutexGuard<'_, State<R>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, next: State<R>) {
        let mut state = self.lock();
        if matches!(*state, State::Waiting) {
            *state = next;
            drop(state);
            self.waiter.unpark();
        }
    }

    /// The reply, if one has arrived; `Err(NoReply)` once abandoned.
    pub(crate) fn try_take(&self) -> Option<Result<R, AskError>> {
        let mut state = self.lock();
        match std::mem::replace(&mut *state, State::Taken) {
            State::Ready(value) => Some(Ok(value)),
            State::Abandoned => Some(Err(AskError::NoReply)),
            other => {
                *state = other;
                None
            }
        }
    }

    /// Wait on the thread that created the slot.
    pub(crate) fn wait(&self, timeout: Duration) -> Result<R, AskError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(result) = self.try_take() {
                return result;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(AskError::Timeout);
            }
            std::thread::park_timeout(left);
        }
    }
}

/// The reply half of an `ask`. Hand it to the actor inside the message and
/// call [`ReplyTo::reply`] once — now, or later from another message. Dropping
/// it unanswered (including when the actor dies with it queued) fails the
/// asker with [`AskError::NoReply`] immediately rather than at its timeout.
#[must_use = "the asker waits until this is replied to or dropped"]
pub struct ReplyTo<R> {
    slot: Option<Arc<Slot<R>>>,
}

impl<R> ReplyTo<R> {
    pub(crate) fn new(slot: Arc<Slot<R>>) -> ReplyTo<R> {
        ReplyTo { slot: Some(slot) }
    }

    /// Send the answer. A no-op if the asker already timed out.
    pub fn reply(mut self, value: R) {
        if let Some(slot) = self.slot.take() {
            slot.settle(State::Ready(value));
        }
    }
}

impl<R> Drop for ReplyTo<R> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.settle(State::Abandoned);
        }
    }
}

impl<R> std::fmt::Debug for ReplyTo<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplyTo")
    }
}
