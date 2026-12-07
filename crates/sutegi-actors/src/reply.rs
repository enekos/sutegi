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
    /// Fill the slot (a no-op once filled or abandoned).
    pub(crate) fn fill(&self, value: R) {
        self.settle(State::Ready(value));
    }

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

/// The one delivery of a `request`'s outcome as a message: whichever comes
/// first — reply, dropped token, send failure or timeout — takes it.
type DeliverFn<R> = Box<dyn FnOnce(Result<R, AskError>) + Send>;

pub(crate) struct Deliver<R> {
    to: Mutex<Option<DeliverFn<R>>>,
}

impl<R> Deliver<R> {
    pub(crate) fn new(to: impl FnOnce(Result<R, AskError>) + Send + 'static) -> Arc<Deliver<R>> {
        Arc::new(Deliver {
            to: Mutex::new(Some(Box::new(to))),
        })
    }

    pub(crate) fn fire(&self, outcome: Result<R, AskError>) {
        let to = self
            .to
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(to) = to {
            to(outcome);
        }
    }
}

enum Target<R> {
    Slot(Arc<Slot<R>>),
    Deliver(Arc<Deliver<R>>),
}

/// The reply half of an `ask` or `request`. Hand it to the actor inside the
/// message and call [`ReplyTo::reply`] once — now, or later from another
/// message. Dropping it unanswered (including when the actor dies with it
/// queued) fails the caller with [`AskError::NoReply`] immediately rather
/// than at its timeout.
#[must_use = "the caller waits until this is replied to or dropped"]
pub struct ReplyTo<R> {
    target: Option<Target<R>>,
}

impl<R> ReplyTo<R> {
    pub(crate) fn new(slot: Arc<Slot<R>>) -> ReplyTo<R> {
        ReplyTo {
            target: Some(Target::Slot(slot)),
        }
    }

    pub(crate) fn deliver(to: Arc<Deliver<R>>) -> ReplyTo<R> {
        ReplyTo {
            target: Some(Target::Deliver(to)),
        }
    }

    /// Send the answer. A no-op if the caller already timed out.
    pub fn reply(mut self, value: R) {
        match self.target.take() {
            Some(Target::Slot(slot)) => slot.settle(State::Ready(value)),
            Some(Target::Deliver(to)) => to.fire(Ok(value)),
            None => {}
        }
    }
}

impl<R> Drop for ReplyTo<R> {
    fn drop(&mut self) {
        match self.target.take() {
            Some(Target::Slot(slot)) => slot.settle(State::Abandoned),
            Some(Target::Deliver(to)) => to.fire(Err(AskError::NoReply)),
            None => {}
        }
    }
}

impl<R> std::fmt::Debug for ReplyTo<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplyTo")
    }
}
