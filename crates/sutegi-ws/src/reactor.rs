//! The connection engine: sharded event loops that own every upgraded
//! socket in the process.
//!
//! ## Shape
//!
//! `WsRuntime::start` spawns one reactor thread per shard (default: one per
//! core). Each shard owns a poller (kqueue/epoll), a slab of connection
//! states, and a self-pipe for cross-thread wake-ups. An adopted socket is
//! made non-blocking, registered with the shard's poller, and from then on
//! costs **no thread** — an idle connection is a slab slot of a couple
//! hundred bytes plus its kernel socket buffers. That, and nothing else, is
//! what makes very large fleets (hundreds of thousands to millions of
//! sockets per process) feasible.
//!
//! ## Threading contract
//!
//! `on_open` / `on_message` / `on_close` run **inline on the shard thread**,
//! like a Phoenix channel process: per-connection ordering is guaranteed and
//! there is no cross-thread handoff on the hot path. The flip side: a
//! blocking handler stalls every connection on that shard. Do CPU-quick work
//! inline; push slow work (DB, upstream calls) to your own threads and reply
//! through the cloned [`Conn`] handle, which is `Send + Sync` and safe to
//! use from anywhere.
//!
//! ## Backpressure
//!
//! Outbound bytes queue per connection up to `max_buffered`; a consumer that
//! can't keep up is disconnected rather than allowed to pin process memory.
//! Broadcasts share one encoded buffer (`Arc`) across all queues, so fanning
//! a frame to a million sockets allocates it once.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use sutegi_http::{Lifecycle, Phase, Request};

use crate::poller::{Poller, WakePipe, raise_nofile_limit};
use crate::protocol::{
    Opcode, ProtocolError, decode_frame, encode_close, encode_frame, parse_close,
};

/// Reserved poller token for the shard's wake pipe.
const WAKE_TOKEN: usize = usize::MAX;
/// How long to wait for a close handshake to complete before dropping.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Cap on bytes read per connection per loop iteration, so one firehose
/// client cannot starve the rest of the shard (level-triggered polling
/// re-fires for whatever stays in the kernel buffer).
const READ_QUANTUM: usize = 128 * 1024;
/// Cap on frames *parsed* per connection per loop iteration. Bytes alone
/// don't bound work: a client can pack thousands of tiny control frames into
/// one read, and answering them all inline (e.g. a PONG per PING) would
/// starve every other connection on the shard. Past this the connection is
/// parked on `pending_parse` and resumed round-robin next iteration.
const FRAMES_PER_WAKE: usize = 256;
/// Floor the inbound buffer keeps after a burst drains — enough to hold the
/// next few frames without reallocating, without pinning a large spike.
const RBUF_FLOOR: usize = 16 * 1024;
/// Largest frame header: 2 bytes + 8-byte extended length + 4-byte mask.
/// `max_frame + MAX_FRAME_HEADER` is the hard cap on a connection's inbound
/// buffer — always enough for the next whole frame, never more.
const MAX_FRAME_HEADER: usize = 14;

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// Runtime tuning knobs. `Default` is production-shaped.
#[derive(Clone, Debug)]
pub struct WsConfig {
    /// Reactor threads. 0 = one per available core.
    pub shards: usize,
    /// Largest single frame accepted (close code 1009 past this). Default 1 MiB.
    pub max_frame: usize,
    /// Largest assembled message across fragments. Default 1 MiB.
    pub max_message: usize,
    /// Idle time before the server pings. Default 30s.
    pub ping_interval: Duration,
    /// Idle time (no bytes at all) before the connection is dropped.
    /// Must exceed `ping_interval`. Default 75s.
    pub idle_timeout: Duration,
    /// Per-connection outbound queue cap; a slower consumer is dropped.
    /// Default 1 MiB.
    pub max_buffered: usize,
    /// Maximum pending data commands per shard. Default 4096.
    pub max_pending_commands: usize,
    /// Maximum pending data bytes per shard. Default 16 MiB.
    pub max_pending_bytes: usize,
    /// Process-wide connection cap. Default 1_048_576.
    pub max_connections: usize,
    /// Max concurrent connections from a single source IP (0 = unlimited).
    /// Bounds single-source connection-exhaustion — one IP can otherwise eat
    /// the whole `max_connections` pool. Default 1024 (generous enough for a
    /// shared NAT, tight enough that exhausting the pool needs 1000+ hosts).
    pub max_connections_per_ip: u32,
    /// Raise `RLIMIT_NOFILE` toward the hard cap at startup. Default true.
    pub raise_nofile: bool,
}

impl Default for WsConfig {
    fn default() -> WsConfig {
        WsConfig {
            shards: 0,
            max_frame: 1 << 20,
            max_message: 1 << 20,
            ping_interval: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(75),
            max_buffered: 1 << 20,
            max_pending_commands: 4096,
            max_pending_bytes: 16 << 20,
            max_connections: 1 << 20,
            max_connections_per_ip: 1024,
            raise_nofile: true,
        }
    }
}

/// A complete inbound message, fragments already assembled and text already
/// UTF-8-validated.
#[derive(Debug)]
pub enum Msg {
    Text(String),
    Binary(Vec<u8>),
}

/// `on_open(conn, upgrade_request)` callback.
pub type OnOpen = Arc<dyn Fn(&Conn, &Request) + Send + Sync>;
/// `on_message(conn, msg)` callback.
pub type OnMessage = Arc<dyn Fn(&Conn, Msg) + Send + Sync>;
/// `on_close(conn, close_code)` callback.
pub type OnClose = Arc<dyn Fn(&Conn, u16) + Send + Sync>;
/// `authorize(upgrade_request) -> allow` gate, run in the HTTP worker
/// **before** the `101` is written (unlike `on_open`, which runs after the
/// upgrade is already committed). This is where cross-site protection lives.
pub type Authorize = Arc<dyn Fn(&Request) -> bool + Send + Sync>;

/// Per-endpoint callbacks. `on_*` run inline on the shard thread (see module
/// docs for the threading contract); `authorize`/`allowed_origins` run in the
/// HTTP worker during the handshake.
#[derive(Clone, Default)]
pub struct Handlers {
    /// Connection adopted. Receives the upgrade [`Request`] (path params,
    /// headers, cookies) for identity decisions. Runs *after* the 101 — for
    /// admission control use `authorize`/`allowed_origins` instead.
    pub on_open: Option<OnOpen>,
    /// A complete text/binary message arrived.
    pub on_message: Option<OnMessage>,
    /// Connection gone (clean close code, or 1006 for a dirty drop). The
    /// handle is already dead: sends from inside `on_close` are no-ops.
    pub on_close: Option<OnClose>,
    /// If set, the handshake is refused with `403` unless this returns `true`.
    /// Checked before the 101 so a rejected client never becomes a socket.
    pub authorize: Option<Authorize>,
    /// Explicit app authorization for reconnecting an existing session during drain.
    pub admit_during_drain: Option<Authorize>,
    /// If set, the `Origin` header must be present and exactly match one of
    /// these — the built-in defense against Cross-Site WebSocket Hijacking
    /// (a cookie-authenticated socket opened by an attacker's page). Checked
    /// before `authorize`. When unset the handshake layer applies a
    /// same-origin default (see `allow_any_origin`).
    pub allowed_origins: Option<Vec<String>>,
    /// Opt out of the same-origin default: with no `allowed_origins`, accept
    /// an upgrade from any `Origin`. Only for public, cookieless endpoints.
    /// Ignored when `allowed_origins` is set.
    pub allow_any_origin: bool,
}

/// Pre-encode a text frame for fan-out: `Conn::send_shared` clones only the
/// `Arc`, so a million-connection broadcast encodes the payload exactly once.
pub fn text_frame(text: &str) -> Arc<Vec<u8>> {
    Arc::new(encode_frame(Opcode::Text, text.as_bytes(), true))
}

/// Pre-encode a binary frame for fan-out (see [`text_frame`]).
pub fn binary_frame(data: &[u8]) -> Arc<Vec<u8>> {
    Arc::new(encode_frame(Opcode::Binary, data, true))
}

// ---------------------------------------------------------------------------
// Cross-thread command surface
// ---------------------------------------------------------------------------

/// Everything needed to take over an upgraded socket. Boxed inside
/// [`Cmd::Adopt`] so the rare, large adopt payload doesn't bloat the
/// per-message `Send` variant that dominates the inbox on a broadcast.
struct AdoptData {
    stream: TcpStream,
    leftover: Vec<u8>,
    handlers: Arc<Handlers>,
    req: Request,
    /// Source IP (for per-IP release), already reserved by the runtime.
    ip: Option<String>,
}

/// Result of accepting a frame locally; `Queued` is not a delivery receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStatus {
    Queued,
    Full,
    Closed,
}

#[derive(Default)]
struct ConnBudget {
    closed: AtomicBool,
    bytes: AtomicUsize,
}

/// Reservation follows the frame from inbox to socket, and releases on every
/// error/close path as well as successful writes.
struct Reservation {
    budget: Arc<ConnBudget>,
    bytes: usize,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

enum Cmd {
    Adopt(Box<AdoptData>),
    Send {
        token: u32,
        id: u64,
        buf: Arc<Vec<u8>>,
        reservation: Reservation,
    },
    Close {
        token: u32,
        id: u64,
        code: u16,
        reason: String,
    },
}

#[derive(Default)]
struct Inbox {
    data: Vec<Cmd>,
    control: Vec<Cmd>,
    bytes: usize,
}

struct ShardShared {
    inbox: Mutex<Inbox>,
    pipe: WakePipe,
    wake_pending: AtomicBool,
    max_commands: usize,
    max_bytes: usize,
    max_buffered: usize,
    rejected: AtomicUsize,
    lifecycle: Lifecycle,
}

impl ShardShared {
    fn wake(&self) {
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            self.pipe.wake();
        }
    }

    // Only one close per admitted connection; adopts are bounded by admission.
    // These do not compete with data for queue capacity.
    fn control(&self, cmd: Cmd) {
        self.inbox.lock().unwrap().control.push(cmd);
        self.wake();
    }

    // A graceful close queues behind the connection's accepted frames, so
    // `send(..); close(..)` delivers the frame first. It skips the command cap
    // for the same reason as `control`: one close per connection.
    fn ordered(&self, cmd: Cmd) {
        self.inbox.lock().unwrap().data.push(cmd);
        self.wake();
    }
}

/// A cheap, cloneable handle. Fallible sends reserve both shard capacity and
/// the connection's bytes, including frames not yet written to the socket.
#[derive(Clone)]
pub struct Conn {
    id: u64,
    token: u32,
    shard: Arc<ShardShared>,
    budget: Arc<ConnBudget>,
}

impl Conn {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_closed(&self) -> bool {
        self.budget.closed.load(Ordering::Acquire) || self.shard.lifecycle.phase() == Phase::Stopped
    }

    /// The lifecycle of the runtime that owns this connection.
    pub(crate) fn lifecycle(&self) -> &Lifecycle {
        &self.shard.lifecycle
    }

    pub fn buffered_bytes(&self) -> usize {
        self.budget.bytes.load(Ordering::Acquire)
    }

    pub fn try_send_text(&self, text: &str) -> SendStatus {
        if text.len() > self.shard.max_buffered {
            return self.too_large();
        }
        self.try_send_shared(&text_frame(text))
    }

    pub fn try_send_binary(&self, data: &[u8]) -> SendStatus {
        if data.len() > self.shard.max_buffered {
            return self.too_large();
        }
        self.try_send_shared(&binary_frame(data))
    }

    fn too_large(&self) -> SendStatus {
        if self.is_closed() {
            return SendStatus::Closed;
        }
        self.shard.rejected.fetch_add(1, Ordering::Relaxed);
        SendStatus::Full
    }

    pub fn try_send_shared(&self, frame: &Arc<Vec<u8>>) -> SendStatus {
        let mut inbox = self.shard.inbox.lock().unwrap();
        if self.is_closed() {
            return SendStatus::Closed;
        }
        let bytes = frame.len();
        if inbox.data.len() >= self.shard.max_commands
            || bytes > self.shard.max_bytes.saturating_sub(inbox.bytes)
            || bytes
                > self
                    .shard
                    .max_buffered
                    .saturating_sub(self.budget.bytes.load(Ordering::Acquire))
        {
            self.shard.rejected.fetch_add(1, Ordering::Relaxed);
            return SendStatus::Full;
        }
        // This inbox lock serializes all reservations for the connection;
        // socket flushes can only decrease its outstanding byte count.
        self.budget.bytes.fetch_add(bytes, Ordering::AcqRel);
        inbox.bytes += bytes;
        inbox.data.push(Cmd::Send {
            token: self.token,
            id: self.id,
            buf: Arc::clone(frame),
            reservation: Reservation {
                budget: Arc::clone(&self.budget),
                bytes,
            },
        });
        drop(inbox);
        self.shard.wake();
        SendStatus::Queued
    }

    /// Compatibility helper: an overloaded connection is closed with 1013.
    pub fn send_text(&self, text: &str) {
        if self.try_send_text(text) == SendStatus::Full {
            self.overload();
        }
    }
    pub fn send_binary(&self, data: &[u8]) {
        if self.try_send_binary(data) == SendStatus::Full {
            self.overload();
        }
    }
    pub fn send_shared(&self, frame: &Arc<Vec<u8>>) {
        if self.try_send_shared(frame) == SendStatus::Full {
            self.overload();
        }
    }
    /// Close after every frame already accepted for this connection.
    pub fn close(&self, code: u16, reason: &str) {
        self.close_with(code, reason, false);
    }

    // An overloaded connection is closed ahead of its backlog: that backlog is
    // the reason it is being closed.
    fn overload(&self) {
        self.close_with(1013, "send queue full", true);
    }

    fn close_with(&self, code: u16, reason: &str, jump: bool) {
        if self.budget.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut end = reason.len().min(123);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        let cmd = Cmd::Close {
            token: self.token,
            id: self.id,
            code,
            reason: reason[..end].to_owned(),
        };
        if jump {
            self.shard.control(cmd);
        } else {
            self.shard.ordered(cmd);
        }
    }
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn").field("id", &self.id).finish()
    }
}

/// Fan one pre-encoded frame out to many connections. Each target reserves
/// its own queue budget; overloaded targets close with 1013. Frame bytes are
/// shared across targets, while admission takes one inbox lock per target.
/// Encode the frame once with [`text_frame`]/[`binary_frame`] and pass it here.
///
/// ```ignore
/// let frame = text_frame(&msg);
/// broadcast(roster.values(), &frame);   // roster: HashMap<u64, Conn>
/// ```
pub fn broadcast<'a, I>(conns: I, frame: &Arc<Vec<u8>>)
where
    I: IntoIterator<Item = &'a Conn>,
{
    for conn in conns {
        conn.send_shared(frame);
    }
}

// ---------------------------------------------------------------------------
// Admission control
// ---------------------------------------------------------------------------

/// Global + per-IP admission, shared by the runtime (which *reserves* a slot
/// before the `101` is written) and the shards (which *release* on teardown).
/// Reserving up front makes the cap a hard bound: a burst of upgrades can't
/// overshoot it in the window between an advisory check and a deferred
/// increment, because the count moves atomically at admission time.
struct Admission {
    total: AtomicUsize,
    max_total: usize,
    per_ip: Mutex<HashMap<String, u32>>,
    max_per_ip: u32,
}

impl Admission {
    /// Try to reserve one slot for `ip`. Returns false (nothing reserved) if
    /// the global or per-IP cap is already met.
    fn reserve(&self, ip: Option<&str>) -> bool {
        let prev = self.total.fetch_add(1, Ordering::AcqRel);
        if prev >= self.max_total {
            self.total.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        if self.max_per_ip > 0
            && let Some(ip) = ip
        {
            let mut map = self.per_ip.lock().unwrap();
            let n = map.entry(ip.to_string()).or_insert(0);
            if *n >= self.max_per_ip {
                drop(map);
                self.total.fetch_sub(1, Ordering::AcqRel);
                return false;
            }
            *n += 1;
        }
        true
    }

    /// Release a previously reserved slot.
    fn release(&self, ip: Option<&str>) {
        self.total.fetch_sub(1, Ordering::AcqRel);
        if self.max_per_ip > 0
            && let Some(ip) = ip
        {
            let mut map = self.per_ip.lock().unwrap();
            if let Some(n) = map.get_mut(ip) {
                *n -= 1;
                if *n == 0 {
                    map.remove(ip);
                }
            }
        }
    }

    fn count(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    fn has_capacity(&self) -> bool {
        self.total.load(Ordering::Relaxed) < self.max_total
    }
}

/// One reserved connection slot (see [`WsRuntime::reserve`]). Released on
/// drop unless handed to [`WsRuntime::adopt_reserved`], so a handshake that
/// never completes cannot leak capacity.
pub struct Slot {
    admission: Arc<Admission>,
    ip: Option<String>,
    held: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.held {
            self.admission.release(self.ip.as_deref());
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

/// The process-wide WebSocket engine. Start once, adopt every upgraded
/// socket into it.
pub struct WsRuntime {
    lifecycle: Lifecycle,
    shards: Vec<Arc<ShardShared>>,
    next_shard: AtomicUsize,
    admission: Arc<Admission>,
}

impl WsRuntime {
    /// Spawn the reactor threads and return the shared runtime handle.
    pub fn start(cfg: WsConfig) -> io::Result<Arc<WsRuntime>> {
        Self::start_with_lifecycle(cfg, Lifecycle::new())
    }

    pub fn start_with_lifecycle(cfg: WsConfig, lifecycle: Lifecycle) -> io::Result<Arc<WsRuntime>> {
        if cfg.raise_nofile {
            raise_nofile_limit();
        }
        let n = if cfg.shards == 0 {
            thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(4)
        } else {
            cfg.shards
        };
        let admission = Arc::new(Admission {
            total: AtomicUsize::new(0),
            max_total: cfg.max_connections,
            per_ip: Mutex::new(HashMap::new()),
            max_per_ip: cfg.max_connections_per_ip,
        });
        let mut shards = Vec::with_capacity(n);
        for i in 0..n {
            let shared = Arc::new(ShardShared {
                inbox: Mutex::new(Inbox::default()),
                max_commands: cfg.max_pending_commands,
                max_bytes: cfg.max_pending_bytes,
                max_buffered: cfg.max_buffered,
                rejected: AtomicUsize::new(0),
                lifecycle: lifecycle.clone(),
                pipe: WakePipe::new()?,
                wake_pending: AtomicBool::new(false),
            });
            let weak = Arc::downgrade(&shared);
            lifecycle.on_change(move || {
                if let Some(shared) = weak.upgrade() {
                    shared.wake();
                }
            });
            let poller = Poller::new()?;
            poller.add(shared.pipe.read_fd(), WAKE_TOKEN, false)?;
            let shard = Shard {
                shared: Arc::clone(&shared),
                poller,
                slab: Vec::new(),
                free: Vec::new(),
                pending_parse: Vec::new(),
                cfg: cfg.clone(),
                admission: Arc::clone(&admission),
                last_sweep: Instant::now(),
                scratch: vec![0u8; 64 * 1024],
            };
            thread::Builder::new()
                .name(format!("sutegi-ws-{i}"))
                .spawn(move || shard.run())?;
            shards.push(shared);
        }
        Ok(Arc::new(WsRuntime {
            lifecycle,
            shards,
            next_shard: AtomicUsize::new(0),
            admission,
        }))
    }

    /// Hand an upgraded socket to a shard. `leftover` is whatever the HTTP
    /// parser had already buffered past the upgrade request; `req` is the
    /// upgrade request itself, passed to `on_open`.
    ///
    /// Reserves the connection slot atomically here, so the global and
    /// per-IP caps are hard bounds. Returns `Err` (and adopts nothing) when a
    /// cap is met. An HTTP layer that writes the `101` should instead
    /// [`reserve`](Self::reserve) before writing it and
    /// [`adopt_reserved`](Self::adopt_reserved) after, so a refused client
    /// gets a clean `503` rather than a `101` and a dropped socket.
    pub fn adopt(
        &self,
        stream: TcpStream,
        leftover: Vec<u8>,
        handlers: Arc<Handlers>,
        req: Request,
    ) -> io::Result<()> {
        self.adopt_with_policy(stream, leftover, handlers, req, false)
    }

    /// `existing` is an app-authorized reconnect to an already running session.
    pub fn adopt_with_policy(
        &self,
        stream: TcpStream,
        leftover: Vec<u8>,
        handlers: Arc<Handlers>,
        req: Request,
        existing: bool,
    ) -> io::Result<()> {
        let slot = self.reserve(&req, existing)?;
        self.adopt_reserved(slot, stream, leftover, handlers, req);
        Ok(())
    }

    /// Reserve a connection slot for `req`'s peer ahead of the handshake.
    /// The slot is held until it is adopted or dropped (dropping releases it).
    ///
    /// # Errors
    /// The runtime is stopped (or draining and `existing` is false), or the
    /// global or per-IP connection cap is met.
    pub fn reserve(&self, req: &Request, existing: bool) -> io::Result<Slot> {
        match self.lifecycle.phase() {
            Phase::Stopped => return Err(io::Error::other("runtime stopped")),
            Phase::Draining if !existing => return Err(io::Error::other("runtime draining")),
            _ => {}
        }
        let ip = req.peer_ip();
        if !self.admission.reserve(ip.as_deref()) {
            return Err(io::Error::other("connection cap reached"));
        }
        Ok(Slot {
            admission: Arc::clone(&self.admission),
            ip,
            held: true,
        })
    }

    /// Adopt an upgraded socket into the slot [`reserve`](Self::reserve)
    /// handed out; the shard releases the slot when the connection ends.
    pub fn adopt_reserved(
        &self,
        mut slot: Slot,
        stream: TcpStream,
        leftover: Vec<u8>,
        handlers: Arc<Handlers>,
        req: Request,
    ) {
        slot.held = false;
        let ip = slot.ip.take();
        let i = self.next_shard.fetch_add(1, Ordering::Relaxed) % self.shards.len();
        self.shards[i].control(Cmd::Adopt(Box::new(AdoptData {
            stream,
            leftover,
            handlers,
            req,
            ip,
        })));
    }

    /// Pending commands/bytes and rejected sends, summed across shards.
    pub fn stats(&self) -> WsStats {
        let mut stats = WsStats {
            connections: self.connections(),
            ..WsStats::default()
        };
        for shard in &self.shards {
            let inbox = shard.inbox.lock().unwrap();
            stats.pending_commands += inbox.data.len();
            stats.pending_bytes += inbox.bytes;
            stats.rejected_sends += shard.rejected.load(Ordering::Relaxed);
        }
        stats
    }

    pub fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    /// Stop the runtime; reactor threads close their sockets and exit.
    pub fn shutdown(&self) {
        self.lifecycle.stop();
    }

    /// Live connection count (admitted, not yet released) across all shards.
    pub fn connections(&self) -> usize {
        self.admission.count()
    }

    /// Whether a new connection would currently be admitted (advisory: the
    /// authoritative reservation happens in [`adopt`](Self::adopt)).
    pub fn has_capacity(&self) -> bool {
        self.admission.has_capacity()
    }
}

// ---------------------------------------------------------------------------
// Per-connection state
// ---------------------------------------------------------------------------

struct OutBuf {
    _reservation: Option<Reservation>,
    buf: Arc<Vec<u8>>,
    pos: usize,
}

struct ConnState {
    budget: Arc<ConnBudget>,
    stream: TcpStream,
    id: u64,
    /// Unparsed inbound bytes. Hard-capped at `max_frame + MAX_FRAME_HEADER`
    /// (past the adopt leftover): reads stop at the cap until the parser
    /// catches up, and TCP backpressure holds the rest in the kernel.
    rbuf: Vec<u8>,
    /// Inbound is no longer parsed — framing was lost to a protocol error,
    /// or the peer already sent its close. Reads are drained (to see FIN)
    /// and dropped; nothing is buffered.
    discard: bool,
    /// Already queued on `pending_parse`, so it is queued at most once.
    parked: bool,
    /// In-flight fragmented message: (type, bytes so far).
    assembly: Option<(Opcode, Vec<u8>)>,
    out: VecDeque<OutBuf>,
    out_bytes: usize,
    want_write: bool,
    /// Set once we've sent a close frame; holds the drop deadline and the
    /// code to report to `on_close`.
    closing: Option<(Instant, u16)>,
    /// The peer already sent its close frame: drop the socket the moment our
    /// echo flushes (RFC 6455 §5.5.1 — the server closes first).
    peer_closed: bool,
    last_activity: Instant,
    awaiting_pong: bool,
    handlers: Arc<Handlers>,
    /// Source IP, for releasing the per-IP reservation on teardown.
    peer: Option<String>,
}

// ---------------------------------------------------------------------------
// Shard
// ---------------------------------------------------------------------------

struct Shard {
    shared: Arc<ShardShared>,
    poller: Poller,
    /// Slot per token. A command names its target by `(token, id)`: the id
    /// is process-unique and never reused, so a stale `Conn` (or a queued
    /// command) for a slot since reused by another connection is dropped.
    slab: Vec<Option<ConnState>>,
    free: Vec<u32>,
    /// Connections that hit the per-wakeup frame cap with bytes still
    /// buffered — resumed round-robin next iteration so no single peer can
    /// monopolize the shard thread.
    pending_parse: Vec<u32>,
    cfg: WsConfig,
    admission: Arc<Admission>,
    last_sweep: Instant,
    scratch: Vec<u8>,
}

impl Shard {
    fn run(mut self) {
        let mut events = Vec::with_capacity(1024);
        loop {
            if self.shared.lifecycle.phase() == Phase::Stopped {
                // Release pending upgrade reservations too.
                self.drain_inbox();
                for token in 0..self.slab.len() {
                    if self.slab[token].is_some() {
                        self.begin_close(token as u32, 1001, "server stopped");
                        self.remove(token as u32, 1001);
                    }
                }
                return;
            }
            // Don't block for a second when connections are mid-parse waiting
            // to resume (frame-cap fairness) — poll and come straight back.
            let timeout = if self.pending_parse.is_empty() {
                Duration::from_secs(1)
            } else {
                Duration::ZERO
            };
            let timeout = self
                .shared
                .lifecycle
                .deadline()
                .map(|d| timeout.min(d.saturating_duration_since(Instant::now())))
                .unwrap_or(timeout);
            if let Err(e) = self.poller.wait(&mut events, timeout) {
                // A failing poller is unrecoverable for this shard; don't
                // spin at 100% CPU on a persistent error.
                sutegi_log::error!("ws", "poller error", error = %e);
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            let batch = std::mem::take(&mut events);
            for ev in &batch {
                if ev.token == WAKE_TOKEN {
                    self.shared.pipe.drain();
                    self.shared.wake_pending.store(false, Ordering::Release);
                    continue;
                }
                if ev.readable || ev.hup {
                    self.handle_readable(ev.token as u32);
                }
                if ev.writable {
                    self.flush_out(ev.token as u32);
                }
            }
            events = batch;
            self.drain_inbox();
            // Resume connections parked by the per-wakeup frame cap. One pass
            // per loop = round-robin fairness; re-parking is fine.
            if !self.pending_parse.is_empty() {
                let todo = std::mem::take(&mut self.pending_parse);
                for token in todo {
                    if let Some(state) = self.slab.get_mut(token as usize).and_then(Option::as_mut)
                    {
                        state.parked = false;
                    }
                    self.parse_frames(token);
                }
            }
            self.tick();
        }
    }

    fn drain_inbox(&mut self) {
        // Swap the queue out under the lock, process outside it.
        let cmds = {
            let mut inbox = self.shared.inbox.lock().unwrap();
            if inbox.data.is_empty() && inbox.control.is_empty() {
                return;
            }
            std::mem::take(&mut *inbox)
        };
        // Overload closes (control) jump ahead of the backlog they were caused
        // by; graceful closes sit in `data`, behind their connection's frames.
        for cmd in cmds.control.into_iter().chain(cmds.data) {
            match cmd {
                Cmd::Adopt(data) => self.adopt(*data),
                Cmd::Send {
                    token,
                    id,
                    buf,
                    reservation,
                } => {
                    if self.live(token, id)
                        && self.slab[token as usize]
                            .as_ref()
                            .is_some_and(|s| s.closing.is_none())
                    {
                        self.enqueue_reserved(token, buf, Some(reservation));
                    }
                }
                Cmd::Close {
                    token,
                    id,
                    code,
                    reason,
                } => {
                    if self.live(token, id) {
                        self.begin_close(token, code, &reason);
                    }
                }
            }
        }
    }

    fn live(&self, token: u32, id: u64) -> bool {
        self.slab
            .get(token as usize)
            .and_then(Option::as_ref)
            .is_some_and(|s| s.id == id)
    }

    fn conn_handle(&self, token: u32) -> Conn {
        let state = self.slab[token as usize].as_ref().unwrap();
        Conn {
            id: state.id,
            budget: Arc::clone(&state.budget),
            token,
            shard: Arc::clone(&self.shared),
        }
    }

    fn adopt(&mut self, data: AdoptData) {
        let AdoptData {
            stream,
            leftover,
            handlers,
            req,
            ip,
        } = data;
        if self.shared.lifecycle.phase() == Phase::Stopped {
            self.admission.release(ip.as_deref());
            return;
        }
        // The slot was already reserved by `WsRuntime::adopt`; any early
        // return here must release it or the count leaks.
        if stream.set_nonblocking(true).is_err() {
            self.admission.release(ip.as_deref());
            return;
        }
        let _ = stream.set_nodelay(true);

        let token = match self.free.pop() {
            Some(t) => t,
            None => {
                self.slab.push(None);
                (self.slab.len() - 1) as u32
            }
        };
        if self
            .poller
            .add(stream.as_fd(), token as usize, false)
            .is_err()
        {
            self.free.push(token);
            self.admission.release(ip.as_deref());
            return;
        }
        let state = ConnState {
            budget: Arc::new(ConnBudget::default()),
            stream,
            id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
            rbuf: leftover,
            discard: false,
            parked: false,
            assembly: None,
            out: VecDeque::new(),
            out_bytes: 0,
            want_write: false,
            closing: None,
            peer_closed: false,
            last_activity: Instant::now(),
            awaiting_pong: false,
            handlers,
            peer: ip,
        };
        self.slab[token as usize] = Some(state);

        let conn = self.conn_handle(token);
        let handlers = Arc::clone(&self.slab[token as usize].as_ref().unwrap().handlers);
        if let Some(on_open) = &handlers.on_open {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_open(&conn, &req)));
        }
        // The client may have pipelined frames behind its handshake.
        self.parse_frames(token);
    }

    fn handle_readable(&mut self, token: u32) {
        let t = token as usize;
        if t >= self.slab.len() || self.slab[t].is_none() {
            return; // already removed this iteration
        }
        let cap = self.cfg.max_frame.saturating_add(MAX_FRAME_HEADER);
        let mut read_total = 0usize;
        let mut eof = false;
        loop {
            let state = match self.slab[t].as_mut() {
                Some(s) => s,
                None => return,
            };
            // A full buffer is always parked on `pending_parse` (a buffer
            // this size holds a whole frame or a decode error), so leaving
            // the bytes in the kernel cannot stall the connection.
            let room = if state.discard {
                self.scratch.len()
            } else {
                cap.saturating_sub(state.rbuf.len()).min(self.scratch.len())
            };
            if room == 0 {
                break;
            }
            match (&state.stream).read(&mut self.scratch[..room]) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) if state.discard => {
                    read_total += n;
                    if read_total >= READ_QUANTUM {
                        break;
                    }
                }
                Ok(n) => {
                    state.rbuf.extend_from_slice(&self.scratch[..n]);
                    state.last_activity = Instant::now();
                    state.awaiting_pong = false;
                    read_total += n;
                    if read_total >= READ_QUANTUM {
                        break; // fairness: poller re-fires for the rest
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.remove(token, 1006);
                    return;
                }
            }
        }
        self.parse_frames(token);
        if eof {
            // Peer sent FIN. If a close handshake was in flight this is the
            // expected completion; otherwise it's an abnormal drop.
            let code = match self.slab[t].as_ref() {
                Some(s) => s.closing.map(|(_, c)| c).unwrap_or(1006),
                None => return, // parse_frames already removed it
            };
            self.remove(token, code);
        }
    }

    fn parse_frames(&mut self, token: u32) {
        let t = token as usize;
        let mut consumed = 0usize;
        let mut frames = 0usize;
        // Set when we stop with parseable bytes still buffered (frame cap hit)
        // — the connection is parked and resumed next loop for fairness.
        let mut more = false;
        loop {
            let state = match self.slab[t].as_mut() {
                Some(s) => s,
                None => return, // removed by a handler mid-loop
            };
            if state.discard {
                state.rbuf = Vec::new();
                return;
            }
            if frames >= FRAMES_PER_WAKE {
                more = consumed < state.rbuf.len();
                break;
            }
            match decode_frame(&state.rbuf[consumed..], self.cfg.max_frame) {
                Ok(None) => break,
                Ok(Some((frame, used))) => {
                    consumed += used;
                    frames += 1;
                    self.handle_frame(token, frame);
                }
                Err(err) => {
                    self.protocol_error(token, err);
                    return; // framing is lost: protocol_error dropped rbuf
                }
            }
        }
        if let Some(state) = self.slab[t].as_mut() {
            if consumed > 0 {
                state.rbuf.drain(..consumed);
            }
            // Reclaim a large post-burst buffer, but keep a working floor so
            // steady traffic doesn't free-and-regrow every read.
            if state.rbuf.len() < RBUF_FLOOR && state.rbuf.capacity() > RBUF_FLOOR {
                state.rbuf.shrink_to(RBUF_FLOOR);
            }
            if more && !state.parked {
                state.parked = true;
                self.pending_parse.push(token);
            }
        }
    }

    fn handle_frame(&mut self, token: u32, frame: crate::protocol::Frame) {
        let t = token as usize;
        match frame.opcode {
            Opcode::Ping => {
                // RFC 6455 §5.5.1: nothing follows our Close frame.
                if self.slab[t].as_ref().is_some_and(|s| s.closing.is_none()) {
                    let pong = Arc::new(encode_frame(Opcode::Pong, &frame.payload, true));
                    self.enqueue(token, pong);
                }
            }
            Opcode::Pong => {
                if let Some(state) = self.slab[t].as_mut() {
                    state.awaiting_pong = false;
                }
            }
            Opcode::Close => match parse_close(&frame.payload) {
                Ok((code, _reason)) => {
                    let already_closing =
                        self.slab[t].as_ref().is_some_and(|s| s.closing.is_some());
                    if already_closing {
                        // Our close was acknowledged: drop now.
                        self.remove(token, code);
                    } else {
                        // Peer-initiated: echo the code, then drop once the
                        // echo is flushed (or on their FIN).
                        if let Some(state) = self.slab[t].as_mut() {
                            state.closing = Some((Instant::now() + CLOSE_GRACE, code));
                            state.peer_closed = true;
                            // The peer may send nothing after its Close.
                            state.discard = true;
                        }
                        let echo = Arc::new(encode_close(code, ""));
                        self.enqueue(token, echo);
                    }
                }
                Err(err) => self.protocol_error(token, err),
            },
            Opcode::Text | Opcode::Binary => {
                let state = match self.slab[t].as_mut() {
                    Some(s) => s,
                    None => return,
                };
                if state.closing.is_some() {
                    return; // draining a closing connection: ignore data
                }
                if state.assembly.is_some() {
                    self.protocol_error(token, ProtocolError::BadFragmentation);
                    return;
                }
                if frame.payload.len() > self.cfg.max_message {
                    self.protocol_error(token, ProtocolError::TooBig);
                    return;
                }
                if frame.fin {
                    self.deliver(token, frame.opcode, frame.payload);
                } else {
                    state.assembly = Some((frame.opcode, frame.payload));
                }
            }
            Opcode::Continuation => {
                let state = match self.slab[t].as_mut() {
                    Some(s) => s,
                    None => return,
                };
                if state.closing.is_some() {
                    return;
                }
                let Some((op, mut data)) = state.assembly.take() else {
                    self.protocol_error(token, ProtocolError::BadFragmentation);
                    return;
                };
                if data.len() + frame.payload.len() > self.cfg.max_message {
                    self.protocol_error(token, ProtocolError::TooBig);
                    return;
                }
                data.extend_from_slice(&frame.payload);
                if frame.fin {
                    self.deliver(token, op, data);
                } else {
                    state.assembly = Some((op, data));
                }
            }
        }
    }

    /// A complete message: validate text, run the user handler.
    fn deliver(&mut self, token: u32, opcode: Opcode, payload: Vec<u8>) {
        let msg = match opcode {
            Opcode::Text => match String::from_utf8(payload) {
                Ok(s) => Msg::Text(s),
                Err(_) => {
                    self.protocol_error(token, ProtocolError::BadUtf8);
                    return;
                }
            },
            _ => Msg::Binary(payload),
        };
        let handlers = match self.slab[token as usize].as_ref() {
            Some(s) => Arc::clone(&s.handlers),
            None => return,
        };
        if let Some(on_message) = &handlers.on_message {
            let conn = self.conn_handle(token);
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_message(&conn, msg)));
        }
    }

    /// Send a close frame for a violation and stop parsing the peer: after
    /// a violation the byte stream can't be trusted to frame a Close, so
    /// inbound is discarded until FIN or the close grace expires.
    fn protocol_error(&mut self, token: u32, err: ProtocolError) {
        let code = err.close_code();
        self.begin_close(token, code, "");
        if let Some(state) = self.slab[token as usize].as_mut() {
            state.discard = true;
            state.rbuf = Vec::new();
        }
    }

    /// Server-initiated close: send the frame, then wait (bounded) for the
    /// peer's acknowledgment before dropping.
    fn begin_close(&mut self, token: u32, code: u16, reason: &str) {
        let t = token as usize;
        let already = match self.slab[t].as_ref() {
            Some(s) => s.closing.is_some(),
            None => return,
        };
        if already {
            return;
        }
        if let Some(state) = self.slab[t].as_ref() {
            state.budget.closed.store(true, Ordering::Release);
        }
        let frame = Arc::new(encode_close(code, reason));
        self.enqueue(token, frame);
        if let Some(state) = self.slab[t].as_mut() {
            state.closing = Some((Instant::now() + CLOSE_GRACE, code));
            state.assembly = None;
        }
    }

    /// Queue bytes and try to flush immediately (the hot path writes with a
    /// single syscall and never touches the poller).
    fn enqueue(&mut self, token: u32, buf: Arc<Vec<u8>>) {
        self.enqueue_reserved(token, buf, None);
    }

    fn enqueue_reserved(
        &mut self,
        token: u32,
        buf: Arc<Vec<u8>>,
        reservation: Option<Reservation>,
    ) {
        let t = token as usize;
        let state = match self.slab[t].as_mut() {
            Some(s) => s,
            None => return,
        };
        state.out_bytes += buf.len();
        state.out.push_back(OutBuf {
            buf,
            pos: 0,
            _reservation: reservation,
        });
        if state.out_bytes > self.cfg.max_buffered {
            // Slow consumer: dropping it is the only bounded option.
            self.remove(token, 1006);
            return;
        }
        self.flush_out(token);
    }

    fn flush_out(&mut self, token: u32) {
        let t = token as usize;
        loop {
            let state = match self.slab.get_mut(t).and_then(|s| s.as_mut()) {
                Some(s) => s,
                None => return,
            };
            let Some(front) = state.out.front_mut() else {
                // Fully drained.
                if state.peer_closed {
                    // Close handshake complete on both sides and our echo is
                    // on the wire: the server closes the TCP connection.
                    let code = state.closing.map(|(_, c)| c).unwrap_or(1000);
                    self.remove(token, code);
                    return;
                }
                if state.want_write {
                    state.want_write = false;
                    let fd = state.stream.as_fd();
                    let _ = self.poller.set_write(fd, t, false);
                }
                return;
            };
            match (&state.stream).write(&front.buf[front.pos..]) {
                Ok(n) => {
                    front.pos += n;
                    state.out_bytes -= n;
                    if front.pos == front.buf.len() {
                        state.out.pop_front();
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !state.want_write {
                        state.want_write = true;
                        let fd = state.stream.as_fd();
                        let _ = self.poller.set_write(fd, t, true);
                    }
                    return;
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.remove(token, 1006);
                    return;
                }
            }
        }
    }

    /// Tear down a connection: deregister and close the fd, free the slot,
    /// and notify `on_close`.
    fn remove(&mut self, token: u32, code: u16) {
        let t = token as usize;
        let Some(state) = self.slab[t].take() else {
            return;
        };
        state.budget.closed.store(true, Ordering::Release);
        // `on_close` sees the right id; its sends are dropped because the
        // slot is already vacated (and any later occupant has another id).
        let conn = Conn {
            id: state.id,
            budget: Arc::clone(&state.budget),
            token,
            shard: Arc::clone(&self.shared),
        };
        self.free.push(token);
        // Explicit: an fd duplicated elsewhere (the HTTP side's read clone)
        // would otherwise keep epoll firing this token for the next occupant.
        // Failure only means it was never registered or is already gone.
        let _ = self.poller.del(state.stream.as_fd());
        drop(state.stream);
        self.admission.release(state.peer.as_deref());
        if let Some(on_close) = &state.handlers.on_close {
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_close(&conn, code)));
        }
    }

    /// Once a second: ping idle connections, drop dead ones, expire close
    /// handshakes that never completed. A linear slab sweep is deliberate —
    /// at 125k connections per shard it's a sub-millisecond pass, and it
    /// keeps per-connection state at two timestamps instead of a timer wheel.
    fn tick(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_sweep) < Duration::from_secs(1) {
            return;
        }
        self.last_sweep = now;
        let mut expired: Vec<(u32, u16)> = Vec::new();
        let mut ping: Vec<u32> = Vec::new();
        for (t, slot) in self.slab.iter().enumerate() {
            let Some(state) = slot else { continue };
            if let Some((deadline, code)) = state.closing {
                if now >= deadline {
                    expired.push((t as u32, code));
                }
                continue;
            }
            let idle = now.duration_since(state.last_activity);
            if idle >= self.cfg.idle_timeout {
                expired.push((t as u32, 1006));
            } else if idle >= self.cfg.ping_interval && !state.awaiting_pong {
                ping.push(t as u32);
            }
        }
        for (token, code) in expired {
            self.remove(token, code);
        }
        if !ping.is_empty() {
            // One encode for the whole sweep.
            let frame = Arc::new(encode_frame(Opcode::Ping, b"", true));
            for token in ping {
                if let Some(state) = self.slab[token as usize].as_mut() {
                    state.awaiting_pong = true;
                }
                self.enqueue(token, Arc::clone(&frame));
            }
        }
        self.reclaim_slab();
    }

    /// Give back the trailing free slots so a shard that spiked to a million
    /// connections and drained doesn't keep hundreds of MB of empty slab (and
    /// a million-entry sweep) forever. Only touches the free tail — live slots
    /// keep their tokens, so in-flight `Conn` handles stay valid. A token that
    /// is truncated and later regrown is safe to hand out again: liveness is
    /// checked against the never-reused connection id, not the token.
    fn reclaim_slab(&mut self) {
        let mut new_len = self.slab.len();
        while new_len > 0 && self.slab[new_len - 1].is_none() {
            new_len -= 1;
        }
        if new_len == self.slab.len() {
            return;
        }
        self.slab.truncate(new_len);
        self.free.retain(|&t| (t as usize) < new_len);
        // Only pay the reallocation when the win is large.
        if self.slab.capacity() > 4 * new_len.max(1) {
            self.slab.shrink_to_fit();
        }
    }
}

/// Snapshot of transport load. Queue values exclude the batch being processed.
#[derive(Clone, Copy, Debug, Default)]
pub struct WsStats {
    pub connections: usize,
    pub pending_commands: usize,
    pub pending_bytes: usize,
    pub rejected_sends: usize,
}

impl Drop for WsRuntime {
    fn drop(&mut self) {
        self.lifecycle.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use sutegi_http::Method;

    const MAX_FRAME: usize = 1024;

    fn shard() -> Shard {
        let shared = Arc::new(ShardShared {
            inbox: Mutex::new(Inbox::default()),
            pipe: WakePipe::new().unwrap(),
            wake_pending: AtomicBool::new(false),
            max_commands: 64,
            max_bytes: 1 << 20,
            max_buffered: 1 << 20,
            rejected: AtomicUsize::new(0),
            lifecycle: Lifecycle::new(),
        });
        let cfg = WsConfig {
            shards: 1,
            max_frame: MAX_FRAME,
            max_message: MAX_FRAME,
            raise_nofile: false,
            ..WsConfig::default()
        };
        Shard {
            shared,
            poller: Poller::new().unwrap(),
            slab: Vec::new(),
            free: Vec::new(),
            pending_parse: Vec::new(),
            cfg,
            admission: Arc::new(Admission {
                total: AtomicUsize::new(1),
                max_total: 16,
                per_ip: Mutex::new(HashMap::new()),
                max_per_ip: 0,
            }),
            last_sweep: Instant::now(),
            scratch: vec![0u8; 64 * 1024],
        }
    }

    /// Adopt one server socket into a hand-driven shard; returns the client.
    fn adopt_one(shard: &mut Shard) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        shard.adopt(AdoptData {
            stream: server,
            leftover: Vec::new(),
            handlers: Arc::new(Handlers::default()),
            req: Request {
                method: Method::Get,
                path: "/ws".into(),
                query: String::new(),
                version: "HTTP/1.1".into(),
                headers: Vec::new(),
                body: Vec::new(),
                peer: None,
            },
            ip: None,
        });
        client.set_nonblocking(true).unwrap();
        client
    }

    fn masked(opcode: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 125);
        let mut out = vec![0x80 | opcode, 0x80 | payload.len() as u8, 0, 0, 0, 0];
        out.extend_from_slice(payload);
        out
    }

    /// Push `total` bytes of `pattern` at the server, letting the shard read
    /// between writes, and report the largest inbound buffer it ever held.
    fn pump(shard: &mut Shard, client: &mut TcpStream, pattern: &[u8], total: usize) -> usize {
        let chunk: Vec<u8> = pattern.iter().copied().cycle().take(64 * 1024).collect();
        let mut sent = 0;
        let mut worst = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while sent < total && Instant::now() < deadline {
            match client.write(&chunk) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            shard.handle_readable(0);
            let Some(state) = shard.slab.first().and_then(Option::as_ref) else {
                break;
            };
            worst = worst.max(state.rbuf.len());
        }
        worst
    }

    #[test]
    fn inbound_buffer_is_discarded_after_a_protocol_error() {
        let mut shard = shard();
        let mut client = adopt_one(&mut shard);
        // An unmasked frame is a framing error: nothing after it can be parsed.
        client.write_all(&[0x82, 0x05]).unwrap();
        let worst = pump(&mut shard, &mut client, b"garbage!", 4 << 20);
        let state = shard.slab[0].as_ref().expect("still in close grace");
        assert!(state.closing.is_some());
        assert!(
            worst <= MAX_FRAME + MAX_FRAME_HEADER,
            "rbuf grew to {worst}"
        );
        assert_eq!(state.rbuf.len(), 0);
    }

    #[test]
    fn inbound_buffer_stays_capped_under_a_tiny_frame_flood() {
        let mut shard = shard();
        let mut client = adopt_one(&mut shard);
        let worst = pump(&mut shard, &mut client, &masked(0xA, b""), 4 << 20);
        assert!(shard.slab[0].is_some());
        assert!(
            worst <= MAX_FRAME + MAX_FRAME_HEADER,
            "rbuf grew to {worst}"
        );
    }

    #[test]
    fn close_handshake_still_completes_while_draining() {
        let mut shard = shard();
        let mut client = adopt_one(&mut shard);
        shard.begin_close(0, 1001, "bye");
        let mut wire = Vec::new();
        for _ in 0..64 {
            wire.extend_from_slice(&masked(0x2, b"late data"));
        }
        wire.extend_from_slice(&masked(0x8, &1001u16.to_be_bytes()));
        client.write_all(&wire).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while shard.slab[0].is_some() {
            assert!(Instant::now() < deadline, "peer close never seen");
            shard.handle_readable(0);
        }
    }
}
