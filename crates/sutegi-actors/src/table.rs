//! ETS-style tables: a sharded concurrent map that readers query directly
//! instead of funnelling every read through one actor's mailbox — the BEAM's
//! standard escape hatch when a single process becomes the bottleneck.
//!
//! A table made by [`Ctx::table`] belongs to that actor and is emptied and
//! closed when it exits (ETS ownership). [`Table`] can write; hand out
//! [`TableReader`]s for read-only access (ETS `protected`). Keys hash with
//! std's SipHash, so attacker-chosen keys cannot pile onto one shard.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::{Actor, Ctx};

const SHARDS: usize = 16;

struct Inner<K, V> {
    shards: Box<[RwLock<HashMap<K, V>>]>,
    hasher: RandomState,
    open: AtomicBool,
}

impl<K: Hash + Eq, V> Inner<K, V> {
    fn shard(&self, key: &K) -> &RwLock<HashMap<K, V>> {
        let i = (self.hasher.hash_one(key) as usize) % SHARDS;
        &self.shards[i]
    }

    // Poison policy: recover; every critical section is one map operation.
    fn read(&self, key: &K) -> RwLockReadGuard<'_, HashMap<K, V>> {
        self.shard(key)
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, key: &K) -> RwLockWriteGuard<'_, HashMap<K, V>> {
        self.shard(key)
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn clear(&self) {
        for shard in &self.shards {
            shard
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
    }
}

/// A writable handle. Cheap to clone.
pub struct Table<K, V> {
    inner: Arc<Inner<K, V>>,
}

/// A read-only handle. Cheap to clone.
pub struct TableReader<K, V> {
    inner: Arc<Inner<K, V>>,
}

impl<K, V> Clone for Table<K, V> {
    fn clone(&self) -> Table<K, V> {
        Table {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<K, V> Clone for TableReader<K, V> {
    fn clone(&self) -> TableReader<K, V> {
        TableReader {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<K, V> fmt::Debug for Table<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Table")
    }
}

impl<K, V> fmt::Debug for TableReader<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TableReader")
    }
}

impl<K: Hash + Eq + Send + Sync + 'static, V: Send + Sync + 'static> Default for Table<K, V> {
    fn default() -> Table<K, V> {
        Table::new()
    }
}

impl<K: Hash + Eq + Send + Sync + 'static, V: Send + Sync + 'static> Table<K, V> {
    /// An unowned table: it lives as long as any handle does.
    pub fn new() -> Table<K, V> {
        Table {
            inner: Arc::new(Inner {
                shards: (0..SHARDS).map(|_| RwLock::new(HashMap::new())).collect(),
                hasher: RandomState::new(),
                open: AtomicBool::new(true),
            }),
        }
    }

    /// Insert, returning the previous value. A no-op on a closed table.
    pub fn insert(&self, key: K, value: V) -> Option<V> {
        if !self.is_open() {
            return None;
        }
        self.inner.write(&key).insert(key, value)
    }

    pub fn remove(&self, key: &K) -> Option<V> {
        self.inner.write(key).remove(key)
    }

    /// Update the value at `key` in place under its shard's write lock.
    pub fn update<R>(&self, key: K, f: impl FnOnce(Option<&mut V>) -> R) -> R {
        let mut shard = self.inner.write(&key);
        f(shard.get_mut(&key))
    }

    pub fn clear(&self) {
        self.inner.clear();
    }

    /// A read-only handle to the same table.
    pub fn reader(&self) -> TableReader<K, V> {
        TableReader {
            inner: Arc::clone(&self.inner),
        }
    }

    pub fn get(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.reader().get(key)
    }

    pub fn len(&self) -> usize {
        self.reader().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// False once the owning actor has exited.
    pub fn is_open(&self) -> bool {
        self.inner.open.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.inner.open.store(false, Ordering::Release);
        self.inner.clear();
    }
}

impl<K: Hash + Eq, V> TableReader<K, V> {
    pub fn get(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.inner.read(key).get(key).cloned()
    }

    /// Read the value at `key` in place, without cloning it.
    pub fn with<R>(&self, key: &K, f: impl FnOnce(Option<&V>) -> R) -> R {
        f(self.inner.read(key).get(key))
    }

    pub fn contains(&self, key: &K) -> bool {
        self.inner.read(key).contains_key(key)
    }

    /// Entries across all shards; a moving target under concurrent writes.
    pub fn len(&self) -> usize {
        self.inner
            .shards
            .iter()
            .map(|s| s.read().unwrap_or_else(PoisonError::into_inner).len())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_open(&self) -> bool {
        self.inner.open.load(Ordering::Acquire)
    }
}

impl<A: Actor> Ctx<A> {
    /// A table owned by this actor: emptied and closed when it exits, for
    /// any reason. Keep the [`Table`] to write; hand out
    /// [`Table::reader`]s.
    pub fn table<K, V>(&self) -> Table<K, V>
    where
        K: Hash + Eq + Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        let table = Table::new();
        let owned = table.clone();
        self.myself()
            .on_exit(Box::new(move |_pid, _reason| owned.close()));
        table
    }
}
