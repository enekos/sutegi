//! Bounded, ordered callback execution away from reactor threads.
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;

use crate::{Conn, Handlers, Msg};
use sutegi_http::{Lifecycle, Phase, Request};

/// Limits for one endpoint's callback pool. Running callbacks must cooperate
/// with cancellation (`Conn::is_closed`); Rust cannot forcibly stop a thread.
#[derive(Clone, Debug)]
pub struct DispatchConfig {
    pub workers: usize,
    pub max_connections: usize,
    pub max_pending_per_connection: usize,
    pub max_pending_bytes: usize,
}
impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            workers: 4,
            max_connections: 1024,
            max_pending_per_connection: 32,
            max_pending_bytes: 8 << 20,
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
struct Lane {
    conn: Conn,
    queue: VecDeque<Event>,
    scheduled: bool,
    closed: bool,
}
#[derive(Default)]
struct State {
    lanes: HashMap<u64, Lane>,
    ready: VecDeque<u64>,
    bytes: usize,
    stopping: bool,
    /// The runtime this pool serves, learned from its first connection.
    runtime: Option<Lifecycle>,
    /// Worker threads still running.
    workers: usize,
}

impl State {
    /// Workers exit when the pool is dropped, or once the runtime has
    /// stopped and every lane has seen its close (the runtime closes them
    /// all) — `Handlers` usually outlive the runtime, so a pool drop alone
    /// would leave them idling forever.
    fn finished(&self) -> bool {
        self.stopping
            || (self.lanes.is_empty()
                && self
                    .runtime
                    .as_ref()
                    .is_some_and(|l| l.phase() == Phase::Stopped))
    }
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    handlers: Handlers,
    config: DispatchConfig,
}
struct Pool(Arc<Shared>);
impl Drop for Pool {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.stopping = true;
        for lane in state.lanes.values() {
            lane.conn.close(1001, "handler pool stopped");
        }
        self.0.wake.notify_all();
    }
}

impl Pool {
    /// Wake idle workers on every phase change of the runtime owning
    /// `conn`, so they re-check [`State::finished`]. The hook holds the pool
    /// weakly: the lifecycle never keeps a dropped pool alive.
    fn bind_lifecycle(&self, conn: &Conn) -> Lifecycle {
        let weak: Weak<Shared> = Arc::downgrade(&self.0);
        conn.lifecycle().on_change(move || {
            if let Some(shared) = weak.upgrade() {
                // Taking the lock orders this wake after any worker's
                // check-then-wait, so it cannot be lost.
                let _state = shared.state.lock().unwrap();
                shared.wake.notify_all();
            }
        });
        conn.lifecycle().clone()
    }

    fn enqueue(&self, conn: &Conn, event: Event) {
        let mut state = self.0.state.lock().unwrap();
        let id = conn.id();
        if state.stopping {
            conn.close(1013, "handler pool stopped");
            return;
        }
        if state.runtime.is_none() {
            state.runtime = Some(self.bind_lifecycle(conn));
        }
        let size = event.bytes();
        if matches!(event, Event::Open(_)) {
            if state.lanes.len() >= self.0.config.max_connections
                || size > self.0.config.max_pending_bytes.saturating_sub(state.bytes)
            {
                conn.close(1013, "handler capacity reached");
                return;
            }
            state.lanes.insert(
                id,
                Lane {
                    conn: conn.clone(),
                    queue: VecDeque::new(),
                    scheduled: false,
                    closed: false,
                },
            );
        }
        let Some(lane) = state.lanes.get(&id) else {
            return;
        };
        if lane.closed {
            return;
        }
        if matches!(event, Event::Message(_))
            && (lane.queue.len() >= self.0.config.max_pending_per_connection
                || size > self.0.config.max_pending_bytes.saturating_sub(state.bytes))
        {
            conn.close(1013, "handler queue full");
            return;
        }
        let lane = state.lanes.get_mut(&id).unwrap();
        let mut removed = 0;
        if matches!(event, Event::Close(_)) {
            lane.closed = true;
            // Preserve open/close ordering, cancel work which has not started.
            lane.queue.retain(|e| {
                if matches!(e, Event::Message(_)) {
                    removed += e.bytes();
                    false
                } else {
                    true
                }
            });
        }
        lane.queue.push_back(event);
        if !lane.scheduled {
            lane.scheduled = true;
            state.ready.push_back(id);
        }
        state.bytes = state.bytes - removed + size;
        self.0.wake.notify_one();
    }
}

impl Handlers {
    /// Wrap callbacks in a bounded pool. Call after setting callbacks. Handshake
    /// authorization stays in the HTTP worker. Connections retain event order;
    /// one blocked connection consumes one worker, never a reactor shard.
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
        let mut wrapped = self.clone();
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            handlers: self,
            config,
        });
        let pool = Arc::new(Pool(Arc::clone(&shared)));
        for n in 0..shared.config.workers {
            let worker_shared = Arc::clone(&shared);
            shared.state.lock().unwrap().workers += 1;
            let spawned = thread::Builder::new()
                .name(format!("sutegi-ws-handler-{n}"))
                .spawn(move || worker(worker_shared));
            if let Err(e) = spawned {
                shared.state.lock().unwrap().workers -= 1;
                return Err(e);
            }
        }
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

fn worker(shared: Arc<Shared>) {
    serve(&shared);
    shared.state.lock().unwrap().workers -= 1;
}

fn serve(shared: &Shared) {
    loop {
        let (id, conn, event) = {
            let mut state = shared.state.lock().unwrap();
            while state.ready.is_empty() {
                if state.finished() {
                    return;
                }
                state = shared.wake.wait(state).unwrap();
            }
            let id = state.ready.pop_front().unwrap();
            let lane = state.lanes.get_mut(&id).unwrap();
            let event = lane.queue.pop_front().unwrap();
            let conn = lane.conn.clone();
            state.bytes -= event.bytes();
            (id, conn, event)
        };
        let closing = matches!(event, Event::Close(_));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match event {
            Event::Open(req) => {
                if let Some(f) = &shared.handlers.on_open {
                    f(&conn, &req);
                }
            }
            Event::Message(msg) => {
                if !conn.is_closed()
                    && let Some(f) = &shared.handlers.on_message
                {
                    f(&conn, msg);
                }
            }
            Event::Close(code) => {
                if let Some(f) = &shared.handlers.on_close {
                    f(&conn, code);
                }
            }
        }));
        if result.is_err() {
            conn.close(1011, "handler panicked");
        }
        let mut state = shared.state.lock().unwrap();
        if closing {
            state.lanes.remove(&id);
            if state.finished() {
                shared.wake.notify_all();
            }
        } else {
            let lane = state.lanes.get_mut(&id).unwrap();
            if lane.queue.is_empty() {
                lane.scheduled = false;
            } else {
                state.ready.push_back(id);
                shared.wake.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WsConfig, WsRuntime};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    #[test]
    fn workers_exit_when_their_runtime_stops() {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            handlers: Handlers::default(),
            config: DispatchConfig {
                workers: 2,
                ..DispatchConfig::default()
            },
        });
        let pool = Arc::new(Pool(Arc::clone(&shared)));
        for _ in 0..2 {
            let worker_shared = Arc::clone(&shared);
            shared.state.lock().unwrap().workers += 1;
            thread::spawn(move || worker(worker_shared));
        }
        let wrapped = Handlers {
            on_open: Some(Arc::new({
                let pool = Arc::clone(&pool);
                move |c: &Conn, r: &Request| pool.enqueue(c, Event::Open(r.clone()))
            })),
            on_close: Some(Arc::new({
                let pool = Arc::clone(&pool);
                move |c: &Conn, code| pool.enqueue(c, Event::Close(code))
            })),
            ..Handlers::default()
        };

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
        rt.adopt(server, Vec::new(), Arc::new(wrapped), req)
            .unwrap();
        let wait = |what: &str, cond: &dyn Fn(&State) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cond(&shared.state.lock().unwrap()) {
                assert!(Instant::now() < deadline, "timed out: {what}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait("open dispatched", &|s| s.lanes.len() == 1);

        rt.shutdown();
        // The pool (and the handlers holding it) are still alive.
        wait("workers exit", &|s| s.workers == 0);
        assert!(shared.state.lock().unwrap().lanes.is_empty());
        drop(pool);
    }
}
