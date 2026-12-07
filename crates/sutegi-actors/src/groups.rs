//! Process groups (Erlang's `pg`): named, typed sets of actors to broadcast
//! to or pick from. A member leaves its groups when it exits. Groups are
//! per runtime; cross-pod fan-out stays the pubsub `Broker`'s job.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{ActorRef, Pid, RegisterError, Runtime};

struct Members<M> {
    refs: Mutex<HashMap<Pid, ActorRef<M>>>,
}

impl<M> Members<M> {
    fn lock(&self) -> MutexGuard<'_, HashMap<Pid, ActorRef<M>>> {
        self.refs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
pub(crate) struct Groups {
    map: Mutex<HashMap<Arc<str>, Arc<dyn Any + Send + Sync>>>,
}

impl Groups {
    fn members<M: Send + 'static>(&self, group: &str) -> Result<Arc<Members<M>>, RegisterError> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(Arc::from(group)).or_insert_with(|| {
            let members: Arc<dyn Any + Send + Sync> = Arc::new(Members::<M> {
                refs: Mutex::new(HashMap::new()),
            });
            members
        });
        Arc::clone(entry)
            .downcast::<Members<M>>()
            .map_err(|_| RegisterError::WrongType)
    }
}

impl Runtime {
    /// Add `member` to `group`; it leaves on exit. Joining twice is a no-op.
    pub fn join<M: Send + 'static>(
        &self,
        group: &str,
        member: &ActorRef<M>,
    ) -> Result<(), RegisterError> {
        let members = self.inner().groups().members::<M>(group)?;
        let pid = member.pid();
        if members.lock().insert(pid, member.clone()).is_none() {
            let weak = Arc::downgrade(&members);
            member.on_exit(Box::new(move |pid, _reason| {
                if let Some(members) = weak.upgrade() {
                    members.lock().remove(&pid);
                }
            }));
        }
        Ok(())
    }

    pub fn leave<M: Send + 'static>(&self, group: &str, member: &ActorRef<M>) {
        if let Ok(members) = self.inner().groups().members::<M>(group) {
            members.lock().remove(&member.pid());
        }
    }

    /// Live members of `group`, ordered by pid.
    pub fn members<M: Send + 'static>(&self, group: &str) -> Vec<ActorRef<M>> {
        let Ok(members) = self.inner().groups().members::<M>(group) else {
            return Vec::new();
        };
        let mut refs: Vec<_> = members
            .lock()
            .values()
            .filter(|r| r.is_alive())
            .cloned()
            .collect();
        refs.sort_by_key(ActorRef::pid);
        refs
    }

    /// Tell every member a clone of `msg`; returns how many accepted it
    /// (a full or dead member is skipped).
    pub fn broadcast<M: Clone + Send + 'static>(&self, group: &str, msg: &M) -> usize {
        self.members::<M>(group)
            .iter()
            .filter(|r| r.tell(msg.clone()).is_ok())
            .count()
    }
}
