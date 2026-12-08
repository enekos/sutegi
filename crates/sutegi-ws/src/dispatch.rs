//! Bounded, ordered callback execution away from reactor threads, on the
//! actor runtime: each connection is a blocking actor whose mailbox is its
//! event queue. The mailbox gives per-connection ordering and the
//! per-connection bound; the blocking pool gives "one blocked callback holds
//! one thread, never a reactor shard".
use std::collections::HashMap;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{Conn, Handlers, Msg};
use sutegi_actors::{Actor, ActorRef, Config, Ctx, ExitReason, Flow, Opts, Runtime, TellError};
use sutegi_http::Request;

const LANE_SHARDS: usize = 16;

/// Connection id -> its actor, one shard of the lane table.
type LaneShard = Mutex<HashMap<u64, ActorRef<Event>>>;

/// Limits for one endpoint's callback dispatch. Running callbacks must
/// cooperate with cancellation (`Conn::is_closed`); Rust cannot forcibly stop
/// a thread.
#[derive(Clone, Debug)]
pub struct DispatchConfig {
    /// Threads that may run callbacks at once (the blocking-pool cap of the
    /// dedicated actor runtime; ignored when `runtime` is set).
    pub workers: usize,
    pub max_connections: usize,
    /// Events queued behind the one running, per connection.
    pub max_pending_per_connection: usize,
    pub max_pending_bytes: usize,
    /// Run connections on this actor runtime instead of a dedicated one, so
    /// they show in its `/__actors` and share its blocking pool.
    pub runtime: Option<Runtime>,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            workers: 4,
            max_connections: 1024,
            max_pending_per_connection: 32,
            max_pending_bytes: 8 << 20,
            runtime: None,
        }
    }
}

enum Event {
    Open(Request),
    Message(Msg),
    Close(u16),
}

impl Event {
    fn bytes(&self) -> usize {
        match self {
            Self::Open(r) => {
                r.body.len()
                    + r.path.len()
                    + r.query.len()
                    + r.headers
                        .iter()
                        .map(|(k, v)| k.len() + v.len())
                        .sum::<usize>()
            }
            Self::Message(Msg::Text(s)) => s.len(),
            Self::Message(Msg::Binary(b)) => b.len(),
            Self::Close(_) => 0,
        }
    }
}

/// State the connection actors share with the pool. Each connection holds
/// it, so the runtime outlives the handlers until the last queued close
/// callback has run.
struct Shared {
    rt: Runtime,
    handlers: Handlers,
    config: DispatchConfig,
    lanes: Box<[LaneShard]>,
    connections: AtomicUsize,
    bytes: AtomicUsize,
    stopping: AtomicBool,
}

impl Shared {
    /// Poison policy: recover; every critical section is one map operation.
    fn lanes(&self, id: u64) -> MutexGuard<'_, HashMap<u64, ActorRef<Event>>> {
        self.lanes[(id as usize) % LANE_SHARDS]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserve `size` bytes of the shared budget, or refuse.
    fn reserve(&self, size: usize) -> bool {
        self.bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |b| {
                (size <= self.config.max_pending_bytes.saturating_sub(b)).then_some(b + size)
            })
            .is_ok()
    }

    fn release(&self, size: usize) {
        self.bytes.fetch_sub(size, Ordering::AcqRel);
    }
}

/// One connection: runs its callbacks in order, one at a time.
struct Lane {
    conn: Conn,
    shared: Arc<Shared>,
}

impl Actor for Lane {
    type Msg = Event;

    fn handle(&mut self, event: Event, _ctx: &mut Ctx<Self>) -> Flow {
        let size = event.bytes();
        let closing = matches!(event, Event::Close(_));
        let handlers = &self.shared.handlers;
        let conn = &self.conn;
        let ran = catch_unwind(AssertUnwindSafe(|| match event {
            Event::Open(req) => {
                if let Some(f) = &handlers.on_open {
                    f(conn, &req);
                }
            }
            // Work queued behind a close is cancelled, not run.
            Event::Message(msg) => {
                if !conn.is_closed()
                    && let Some(f) = &handlers.on_message
                {
                    f(conn, msg);
                }
            }
            Event::Close(code) => {
                if let Some(f) = &handlers.on_close {
                    f(conn, code);
                }
            }
        }));
        self.shared.release(size);
        if ran.is_err() {
            self.conn.close(1011, "handler panicked");
        }
        if closing {
            Flow::stop()
        } else {
            Flow::Continue
        }
    }

    fn stopped(&mut self, reason: &ExitReason, _ctx: &mut Ctx<Self>) {
        if *reason != ExitReason::Normal {
            // Stopped from outside (runtime shutdown): no close callback ran.
            self.conn.close(1001, "handler runtime stopped");
        }
        self.shared.lanes(self.conn.id()).remove(&self.conn.id());
        self.shared.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What the wrapped callbacks hold. The transport keeps the callbacks while
/// any connection is open, so by the time this drops every close has been
/// queued; the connections finish on their own and the last one out drops
/// a dedicated runtime.
struct Pool {
    shared: Arc<Shared>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
    }
}

impl Pool {
    fn enqueue(&self, conn: &Conn, event: Event) {
        let shared = &self.shared;
        let id = conn.id();
        if shared.stopping.load(Ordering::Acquire) {
            conn.close(1013, "handler pool stopped");
            return;
        }
        let size = event.bytes();
        match event {
            Event::Open(_) => {
                let admitted = shared
                    .connections
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n < shared.config.max_connections).then_some(n + 1)
                    })
                    .is_ok();
                if !admitted {
                    conn.close(1013, "handler capacity reached");
                    return;
                }
                if !shared.reserve(size) {
                    shared.connections.fetch_sub(1, Ordering::AcqRel);
                    conn.close(1013, "handler capacity reached");
                    return;
                }
                let lane = shared.rt.spawn_opts(
                    Lane {
                        conn: conn.clone(),
                        shared: Arc::clone(shared),
                    },
                    Opts::new()
                        .name("ws-conn")
                        .blocking()
                        .mailbox(shared.config.max_pending_per_connection + 1),
                );
                shared.lanes(id).insert(id, lane.clone());
                // A fresh mailbox has room for its first event.
                let _queued = lane.tell(event);
            }
            Event::Message(_) => {
                let Some(lane) = shared.lanes(id).get(&id).cloned() else {
                    return;
                };
                if !shared.reserve(size) {
                    conn.close(1013, "handler queue full");
                    return;
                }
                if let Err(err) = lane.tell(event) {
                    shared.release(size);
                    if matches!(err, TellError::Full(_)) {
                        conn.close(1013, "handler queue full");
                    }
                }
            }
            Event::Close(_) => {
                let Some(lane) = shared.lanes(id).get(&id).cloned() else {
                    return;
                };
                // A close must get through a full queue; it is one per lane.
                let _dead = lane.tell_control(event);
            }
        }
    }
}

impl Handlers {
    /// Wrap callbacks so they run on actors, away from the reactor. Call
    /// after setting callbacks. Handshake authorization stays in the HTTP
    /// worker. Connections retain event order; one blocked connection holds
    /// one blocking-pool thread, never a reactor shard.
    pub fn dispatched(self, config: DispatchConfig) -> io::Result<Self> {
        if config.workers == 0
            || config.max_connections == 0
            || config.max_pending_per_connection == 0
            || config.max_pending_bytes == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "dispatch limits must be positive",
            ));
        }
        let rt = match &config.runtime {
            Some(rt) => rt.clone(),
            None => Runtime::with_config(
                Config::new()
                    .workers(1)
                    .watchdog(None)
                    .blocking_threads(config.workers)
                    .name("sutegi-ws-handler"),
            ),
        };
        let mut wrapped = self.clone();
        let shared = Arc::new(Shared {
            rt,
            handlers: self,
            config,
            lanes: (0..LANE_SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect(),
            connections: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            stopping: AtomicBool::new(false),
        });
        let pool = Arc::new(Pool { shared });
        let open = Arc::clone(&pool);
        wrapped.on_open = Some(Arc::new(move |c, r| {
            open.enqueue(c, Event::Open(r.clone()))
        }));
        let message = Arc::clone(&pool);
        wrapped.on_message = Some(Arc::new(move |c, m| message.enqueue(c, Event::Message(m))));
        wrapped.on_close = Some(Arc::new(move |c, code| pool.enqueue(c, Event::Close(code))));
        Ok(wrapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WsConfig, WsRuntime};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    #[test]
    fn connections_leave_when_their_runtime_stops() {
        let actors = Runtime::with_config(Config::new().workers(1));
        let handlers = Handlers::default()
            .dispatched(DispatchConfig {
                runtime: Some(actors.clone()),
                ..DispatchConfig::default()
            })
            .unwrap();
        let rt = WsRuntime::start(WsConfig {
            shards: 1,
            raise_nofile: false,
            ..WsConfig::default()
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let req = Request {
            method: sutegi_http::Method::Get,
            path: "/ws".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: Vec::new(),
            body: Vec::new(),
            peer: None,
        };
        rt.adopt(server, Vec::new(), Arc::new(handlers), req)
            .unwrap();
        let wait = |what: &str, cond: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cond() {
                assert!(Instant::now() < deadline, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait("connection actor", &|| {
            actors
                .snapshot()
                .iter()
                .any(|a| a.name.as_deref() == Some("ws-conn") && a.blocking)
        });
        rt.shutdown();
        wait("connection actor exits", &|| actors.stats().actors == 0);
    }
}
