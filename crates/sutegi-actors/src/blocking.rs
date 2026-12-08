//! The blocking pool — the BEAM's dirty schedulers. Blocking actors
//! ([`crate::Opts::blocking`]) run their turns here and `Ctx::spawn_blocking`
//! jobs run here, so a handler that waits on a database or a socket holds a
//! pool thread, never a scheduler thread.
//!
//! Threads start on demand up to the cap and exit after sitting idle for
//! `KEEP_ALIVE`. They are not joined on shutdown: a job may be blocked on
//! I/O indefinitely, and the pool cannot interrupt it. Shutdown stops them
//! from taking new jobs; they exit when their current one returns.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const KEEP_ALIVE: Duration = Duration::from_secs(10);

pub(crate) type Job = Box<dyn FnOnce() + Send>;

struct Queue {
    jobs: VecDeque<Job>,
    idle: usize,
    stopped: bool,
}

pub(crate) struct BlockingPool {
    queue: Mutex<Queue>,
    ready: Condvar,
    threads: AtomicUsize,
    max: usize,
    name: String,
    /// Installed on each pool thread, so code there knows where it runs.
    on_start: Box<dyn Fn() + Send + Sync>,
}

impl BlockingPool {
    pub(crate) fn new(
        max: usize,
        name: String,
        on_start: impl Fn() + Send + Sync + 'static,
    ) -> Arc<BlockingPool> {
        Arc::new(BlockingPool {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                idle: 0,
                stopped: false,
            }),
            ready: Condvar::new(),
            threads: AtomicUsize::new(0),
            max: max.max(1),
            name,
            on_start: Box::new(on_start),
        })
    }

    /// Poison policy: recover; jobs run outside the lock.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `job`, starting a thread if none is idle and the cap allows.
    /// Past the cap, jobs wait for a free thread.
    pub(crate) fn submit(self: &Arc<Self>, job: Job) {
        let mut queue = self.lock();
        if queue.stopped {
            return;
        }
        queue.jobs.push_back(job);
        let spawn = queue.idle == 0 && self.threads.load(Ordering::Acquire) < self.max;
        if spawn {
            self.threads.fetch_add(1, Ordering::AcqRel);
        } else {
            self.ready.notify_one();
        }
        drop(queue);
        if spawn {
            let pool = Arc::clone(self);
            let n = self.threads.load(Ordering::Relaxed);
            let spawned = std::thread::Builder::new()
                .name(format!("{}-blocking-{n}", self.name))
                .spawn(move || pool.run());
            if spawned.is_err() {
                // Out of threads: the job stays queued for an existing one.
                self.threads.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads.load(Ordering::Relaxed)
    }

    pub(crate) fn queued(&self) -> usize {
        self.lock().jobs.len()
    }

    fn run(&self) {
        (self.on_start)();
        let mut queue = self.lock();
        loop {
            if let Some(job) = queue.jobs.pop_front() {
                drop(queue);
                // Jobs catch their own panics; this keeps the thread count
                // right if one does not.
                let _caught = catch_unwind(AssertUnwindSafe(job));
                queue = self.lock();
                continue;
            }
            if queue.stopped {
                break;
            }
            queue.idle += 1;
            let (next, timeout) = self
                .ready
                .wait_timeout(queue, KEEP_ALIVE)
                .unwrap_or_else(PoisonError::into_inner);
            queue = next;
            queue.idle -= 1;
            if timeout.timed_out() && queue.jobs.is_empty() {
                break;
            }
        }
        self.threads.fetch_sub(1, Ordering::AcqRel);
    }

    /// Refuse new jobs, drop queued ones, and let idle threads exit.
    pub(crate) fn shutdown(&self) {
        let dropped = {
            let mut queue = self.lock();
            queue.stopped = true;
            self.ready.notify_all();
            std::mem::take(&mut queue.jobs)
        };
        drop(dropped);
    }
}
