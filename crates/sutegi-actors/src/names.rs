//! Registered names and [`Addr`], the address that outlives restarts.
//!
//! A pid names one life of an actor; a restart is a new process. An `Addr`
//! names the role instead: it resolves to whichever process currently holds
//! the name, so a supervisor can restart a child under it and callers keep
//! sending. Names are typed — an `Addr<M>` only ever binds an `ActorRef<M>`.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::process::{ActorRef, Ctx};
use crate::runtime::Inner;
use crate::{Actor, AskError, Pid, ReplyTo, Runtime, TellError};

pub(crate) struct NameSlot<M> {
    name: Arc<str>,
    current: Mutex<Option<ActorRef<M>>>,
}

impl<M> NameSlot<M> {
    /// Poison policy: recover; every critical section is one assignment.
    fn current(&self) -> MutexGuard<'_, Option<ActorRef<M>>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A typed address that resolves to whichever process holds a name now.
/// Cheap to clone. Sending to an unbound address fails like sending to a
/// dead actor.
pub struct Addr<M> {
    slot: Arc<NameSlot<M>>,
}

impl<M> Clone for Addr<M> {
    fn clone(&self) -> Addr<M> {
        Addr {
            slot: Arc::clone(&self.slot),
        }
    }
}

impl<M> fmt::Debug for Addr<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Addr({:?})", self.slot.name)
    }
}

impl<M: Send + 'static> Addr<M> {
    /// An address not registered with any runtime, for a supervisor child
    /// built inside a factory: create it once outside and
    /// [`ChildSpec::bind`](crate::ChildSpec::bind) every generation to it.
    pub fn new(name: &str) -> Addr<M> {
        Addr {
            slot: Arc::new(NameSlot {
                name: Arc::from(name),
                current: Mutex::new(None),
            }),
        }
    }

    pub fn name(&self) -> &str {
        &self.slot.name
    }

    /// The live process behind the address, if any.
    pub fn current(&self) -> Option<ActorRef<M>> {
        self.slot.current().clone().filter(ActorRef::is_alive)
    }

    pub fn pid(&self) -> Option<Pid> {
        self.current().map(|r| r.pid())
    }

    pub fn tell(&self, msg: M) -> Result<(), TellError<M>> {
        match self.current() {
            Some(target) => target.tell(msg),
            None => Err(TellError::Dead(msg)),
        }
    }

    pub fn ask<R: Send + 'static>(
        &self,
        make: impl FnOnce(ReplyTo<R>) -> M,
        timeout: Duration,
    ) -> Result<R, AskError> {
        match self.current() {
            Some(target) => target.ask(make, timeout),
            None => Err(AskError::Dead),
        }
    }

    /// Point the address at `target` until it exits.
    pub(crate) fn bind(&self, target: &ActorRef<M>) {
        *self.slot.current() = Some(target.clone());
        let slot = Arc::downgrade(&self.slot);
        target.on_exit(Box::new(move |pid, _reason| {
            if let Some(slot) = slot.upgrade() {
                let mut current = slot.current();
                if current.as_ref().is_some_and(|r| r.pid() == pid) {
                    *current = None;
                }
            }
        }));
    }

    /// Bind unless a live process already holds the name.
    fn claim(&self, target: &ActorRef<M>) -> Result<(), RegisterError> {
        {
            let current = self.slot.current();
            if let Some(holder) = current.as_ref().filter(|r| r.is_alive())
                && holder.pid() != target.pid()
            {
                return Err(RegisterError::Taken(holder.pid()));
            }
        }
        self.bind(target);
        Ok(())
    }
}

/// Why a name could not be registered or looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// A live process already holds the name.
    Taken(Pid),
    /// The name is registered for a different message type.
    WrongType,
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegisterError::Taken(pid) => write!(f, "name is held by {pid}"),
            RegisterError::WrongType => f.write_str("name is registered for another message type"),
        }
    }
}

impl std::error::Error for RegisterError {}

/// The runtime's name table. Entries are created on first use and kept, so
/// an `Addr` handed out before the actor starts still resolves later.
#[derive(Default)]
pub(crate) struct Names {
    map: Mutex<HashMap<Arc<str>, Arc<dyn Any + Send + Sync>>>,
}

impl Names {
    fn addr<M: Send + 'static>(&self, name: &str) -> Result<Addr<M>, RegisterError> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(Arc::from(name)).or_insert_with(|| {
            let slot: Arc<dyn Any + Send + Sync> = Arc::new(NameSlot::<M> {
                name: Arc::from(name),
                current: Mutex::new(None),
            });
            slot
        });
        Arc::clone(entry)
            .downcast::<NameSlot<M>>()
            .map(|slot| Addr { slot })
            .map_err(|_| RegisterError::WrongType)
    }
}

fn register<M: Send + 'static>(
    rt: &Inner,
    name: &str,
    target: &ActorRef<M>,
) -> Result<Addr<M>, RegisterError> {
    let addr = rt.names().addr::<M>(name)?;
    addr.claim(target)?;
    Ok(addr)
}

impl Runtime {
    /// Register `target` under `name` (`erlang:register`). The name frees
    /// itself when the process exits; registering over a dead holder is
    /// allowed.
    pub fn register<M: Send + 'static>(
        &self,
        name: &str,
        target: &ActorRef<M>,
    ) -> Result<Addr<M>, RegisterError> {
        register(self.inner(), name, target)
    }

    /// The process registered under `name` now (`whereis`).
    pub fn whereis<M: Send + 'static>(&self, name: &str) -> Option<ActorRef<M>> {
        self.addr::<M>(name).ok()?.current()
    }

    /// The address for `name`, whether or not anything holds it yet.
    pub fn addr<M: Send + 'static>(&self, name: &str) -> Result<Addr<M>, RegisterError> {
        self.inner().names().addr::<M>(name)
    }
}

impl<A: Actor> Ctx<A> {
    /// Register this actor under `name` on its runtime.
    pub fn register(&self, name: &str) -> Result<Addr<A::Msg>, RegisterError> {
        register(self.inner(), name, &self.myself())
    }

    /// The address for `name` on this actor's runtime.
    pub fn addr<M: Send + 'static>(&self, name: &str) -> Result<Addr<M>, RegisterError> {
        self.inner().names().addr::<M>(name)
    }
}
