# Actors & supervision

`sutegi-actors` (facade feature `actors`) is the BEAM half of the stack:
lightweight, isolated actor processes multiplexed over a few scheduler
threads, and supervision trees that restart them when they crash. Zero
third-party deps and no async runtime — a handler is a plain `fn` that runs
to completion.

## The actor primitive (GenServer analog)

An `Actor` owns its state outright — no locks, no `Sync` bound on the state.
Other code holds an `ActorRef` and communicates by message:

```rust
use sutegi::prelude::*;

struct Counter { n: u64 }

enum Msg {
    Bump,
    Get(ReplyTo<u64>),
}

impl Actor for Counter {
    type Msg = Msg;
    fn handle(&mut self, msg: Msg, _ctx: &mut ActorCtx<Self>) -> Flow {
        match msg {
            Msg::Bump => self.n += 1,
            Msg::Get(reply) => reply.reply(self.n),
        }
        Flow::Continue
    }
}

let rt = ActorRuntime::new();                              // one scheduler thread per core
let counter = rt.spawn(Counter { n: 0 });
counter.tell(Msg::Bump)?;                                  // cast
let n = counter.ask(Msg::Get, Duration::from_secs(1))?;    // call
```

- **`handle` returns a `Flow`**: `Flow::Continue`, or `Flow::Stop(reason)`
  (`Flow::stop()` for a normal exit). Queued messages are dropped on exit.
- **`Ctx`** is the actor's view of itself: `ctx.myself()` (a ref to hand to
  others), `ctx.pid()`, `ctx.spawn(..)` onto the same runtime.
- **Bounded mailbox** (default 1024, `ActorOpts::mailbox`). A full mailbox
  fails `tell` at once with `TellError::Full(msg)` — the message comes back,
  so the caller can retry or reroute without cloning. A dead actor gives
  `TellError::Dead(msg)`.
- **`ask` fails fast.** `ReplyTo` is a must-use token: dropping it without
  replying — or the actor dying with the request queued — fails the asker
  with `AskError::NoReply` immediately instead of at the timeout. The actor
  may also keep the token and reply from a later message.
- **Let it crash.** A panic inside a callback is caught, kills only that
  actor, and is reported as `ExitReason::Crashed(msg)`. Unsupervised, that's
  final; supervised, it's a restart signal.
- **Exit reasons** follow Erlang: `Normal`, `Shutdown` (`ActorRef::stop`, a
  supervisor, runtime shutdown), `Killed` (`ActorRef::kill`),
  `Crashed(msg)`, `Error(msg)`. `is_abnormal()` is everything but `Normal`
  and `Shutdown`.
- **Handles don't keep actors alive.** An actor runs until it returns
  `Flow::Stop`, crashes, or is stopped; dropping every `ActorRef` does not
  stop it. `Runtime::snapshot` lists every live actor, so an orphan is
  visible rather than silent.
- **Lifecycle hooks**: `started(ctx)` before the first message, and
  `stopped(&reason, ctx)` on every exit — including after crashes.

## The runtime

`ActorRuntime` (`sutegi_actors::Runtime`) is a pool of scheduler threads
plus the table of every live actor. An actor is a few hundred bytes, not a
thread: a million of them fit in well under a gigabyte.

- **Turns.** An actor with mail is queued on a worker; the worker runs one
  turn of up to `budget` messages (default 64), then moves on — the BEAM's
  reductions, counted in messages. A hot actor goes to the back of the queue
  instead of starving its neighbours.
- **Hand-off.** A message sent from inside a handler schedules its receiver
  into the sender's "next" slot, so a request/response pair runs back to back
  on one warm core with no thread wake-up.
- **Work stealing.** An idle worker takes half of a busy worker's queue
  before parking; at most half the workers spin looking for work at a time.
- **Shutdown.** `Runtime::shutdown()` — or dropping the last clone — stops
  every actor with `ExitReason::Shutdown`, waits up to the configured
  timeout, then stops the workers.

```rust
let rt = ActorRuntime::with_config(
    ActorConfig::new()
        .workers(8)                               // default: one per core
        .budget(64)                               // messages per turn
        .spin(Duration::from_micros(50))          // idle busy-wait before parking
        .shutdown_timeout(Duration::from_secs(5)),
);
```

> [!WARNING]
> **Ordinary handlers must not block.** A handler that sleeps or waits on
> I/O holds a scheduler thread for that long. `ask` is refused inside one
> with `AskError::WouldBlock` — use `ctx.request` (below), or make the actor
> a blocking one.

### Blocking work: dirty schedulers and the watchdog

sutegi's database driver, HTTP client and mailers block. Three tools keep
that off the scheduler threads:

```rust
// An actor whose handlers block: its turns run on the blocking pool.
let repo = rt.spawn_opts(Repo::new(pg), ActorOpts::new().blocking());

// One blocking call from an ordinary actor; the result comes back as a message.
ctx.spawn_blocking(move || pg.query("SELECT ..."), Msg::Rows);
```

- **`ActorOpts::blocking()`** — the BEAM's dirty schedulers. The actor's
  turns run on a growable pool (`ActorConfig::blocking_threads`, default
  64; threads start on demand and retire after 10 s idle). Its handlers may
  sleep, wait on I/O, or `ask` other actors. Each turn costs a thread
  hand-off, so keep hot message paths on ordinary actors.
- **`ctx.spawn_blocking(job, wrap)`** runs `job` on the same pool and
  delivers `wrap(Ok(value))` — or `wrap(Err(panic message))` — to the actor.
- **The watchdog** (`ActorConfig::watchdog`, default 20 ms) is Go's sysmon:
  it samples each worker's turn counter, and a turn that outlives the
  threshold is counted in `long_turns` (per actor and per runtime, in
  `/__actors`). The stuck worker's queued actors move to where idle workers
  can take them, and if every worker is stuck a helper thread runs the
  backlog until they free up. A blocking handler on an ordinary actor then
  costs latency, not a stalled runtime — and shows up by name.

## Timers, requests and idle actors

```rust
// Timers: one heap and one thread per runtime, not a thread per timer.
let t = counter.send_after(Duration::from_secs(5), Msg::Bump);   // or ctx.send_after(..)
t.cancel();

// Ask from inside a handler without blocking (gen_server:send_request):
// the outcome comes back as a message, exactly once.
ctx.request(&db, DbMsg::Load, Duration::from_secs(1), Msg::Loaded);
// … later, in handle:
Msg::Loaded(Ok(row)) => { /* reply arrived */ }
Msg::Loaded(Err(AskError::Timeout)) => { /* or Full, Dead, NoReply */ }

// Expire a session after 30 minutes without mail.
fn started(&mut self, ctx: &mut ActorCtx<Self>) {
    ctx.set_idle_timeout(Some(Duration::from_secs(30 * 60)));
}
fn idle(&mut self, _ctx: &mut ActorCtx<Self>) -> Flow {
    Flow::stop()
}
```

- **`send_after`** delivers a message after a delay. Timer messages bypass
  the mailbox capacity — the actor that set them already bounds how many
  there are. A dead target simply misses its timer.
- **`ctx.request`** never blocks: the reply, or why there is none (`Full`,
  `Dead`, `NoReply`, `Timeout`), arrives as one message built by your
  wrapper.
- **Idle timeout** (`ctx.set_idle_timeout`): `Actor::idle` runs once no
  message has arrived for that long — once per quiet spell, reset by the next
  message, like a GenServer timeout.
- **`Flow::Hibernate`** keeps the actor running but gives back the buffers
  its turns grew: return it from the last message of a burst before a long
  quiet period.
- On a deterministic runtime time is virtual: `rt.advance(d)` moves the
  clock, fires what came due and runs until idle, so timeout logic tests in
  microseconds.

### Deterministic tests

`ActorRuntime::deterministic(seed)` runs nothing until the test drives it.
`run_until_idle()` runs turns until no actor is runnable, picking the next
runnable actor in an order fixed by `seed`, and `ask` drives the runtime
until its reply arrives. The same seed replays the same interleaving; a loop
over seeds explores others.

```rust
let rt = ActorRuntime::deterministic(42);
let counter = rt.spawn(Counter { n: 0 });
counter.tell(Msg::Bump)?;
rt.run_until_idle();
assert_eq!(counter.ask(Msg::Get, Duration::ZERO)?, 1);
```

## Links, monitors and names

```rust
// Inside a handler:
ctx.link(other.pid());              // die together (abnormal exits only)
let worker = ctx.spawn_link(Worker::new());
ctx.trap_exits(true);               // ... or receive them in Actor::exit_signal
let m = ctx.monitor(db.pid());      // one-way: Actor::down gets a Down
m.demonitor();

// Anywhere:
let addr = rt.register("cache", &cache)?;      // Addr<CacheMsg>
rt.whereis::<CacheMsg>("cache");               // Option<ActorRef<CacheMsg>>
addr.tell(CacheMsg::Put(k, v))?;               // resolves the current holder
```

- **Links** are two-way. When a linked process exits abnormally, a
  non-trapping actor stops with `ExitReason::Linked { pid, reason }`; a
  `Normal` exit is ignored. With `ctx.trap_exits(true)` the exit arrives in
  `Actor::exit_signal` instead. `unlink` works from either side. Linking to
  a pid that is already gone signals `ExitReason::NoProc`.
- **Monitors** are one-way and stack: `Actor::down` receives a `Down` with
  the monitor, the pid and its exit reason (`NoProc` if it was already
  gone). A monitor never kills the watcher.
- **Names** are typed: an `Addr<M>` only binds an `ActorRef<M>`, and looking
  a name up as another type is `RegisterError::WrongType`. A name frees
  itself when its holder exits, and an `Addr` survives that — it resolves to
  whoever registers next. Sending to an unbound `Addr` fails like sending to
  a dead actor.

## Supervision trees

A supervisor is an actor too: it learns of each child's exit as a message,
stops dependents one at a time and waits for each exit before going on, and
backs off with a timer — it never blocks a scheduler thread.

```rust
let api = ChildSpec::new("flaky-api", || ApiClient::new())
    .restart(Restart::Transient)
    .backoff(Duration::from_millis(250));
let api_addr = api.addr();                  // Addr<ApiMsg>, stable across restarts

let sup = Supervisor::new("pipeline")
    .strategy(Strategy::OneForOne)          // default
    .intensity(3, Duration::from_secs(5))   // OTP defaults
    .child(ChildSpec::new("worker-1", || Worker::new()))
    .child(api)
    .start(&rt)
    .expect("every child started");

api_addr.tell(ApiMsg::Fetch)?;              // whichever generation is running
```

- **Restart policies** (`Restart`): `Permanent` (always), `Transient` (only
  on an abnormal exit), `Temporary` (never).
- **Strategies** (`Strategy`): `OneForOne`, `RestForOne` (the crashed child +
  everything started after it), `OneForAll`. Dependents are stopped in
  reverse order and restarted in start order.
- **Clean state on restart.** The child factory re-runs on every restart, so
  a crashed child comes back as a fresh value — and as a new process with a
  new pid. Hold the spec's `Addr`, not an `ActorRef`.
- **Intensity cap.** More than `max` restart events inside `window` → the
  supervisor stops all children and exits with `ExitReason::Error`;
  `status()` shows `SupervisorState::Failed`.
- **Backoff** per child: a timer before the restart; other messages keep
  being handled meanwhile.
- **Panicking factories are crashes.** A factory that panics on a restart
  counts toward intensity like any other crash. One that panics on the first
  start makes `start` return `Err(StartError)` (children already started are
  stopped again) — the OTP `init` failure. `start` waits for the first
  generation, so it is refused inside a handler.
- `status()` reports each child's current pid, restart count and how its
  last generation ended; `stop()` stops children in reverse order and waits.

What the supervisor does with each child exit:

```mermaid
flowchart TD
    X["child exits: returned Stop, stopped, or panicked"] --> E["exit hook sends the supervisor a ChildExit message"]
    E --> S{"pid of a current child?"}
    S -->|no| IG["ignored"]
    S -->|yes| P{"restart policy"}
    P -->|"Temporary, or Transient after a clean exit"| DOWN["child stays down"]
    P -->|"Permanent, or Transient after an abnormal exit"| I{"more than max restarts in window?"}
    I -->|yes| FAIL["stop every child last-first, waiting for each; exit Error"]
    I -->|no| ST{"strategy"}
    ST -->|OneForOne| R1["the exited child"]
    ST -->|RestForOne| R2["it and every later sibling"]
    ST -->|OneForAll| R3["every child"]
    R1 & R2 & R3 --> STOP["stop the healthy ones in the set last-first, wait for their exits"]
    STOP --> BO["backoff timer, if any"]
    BO --> RS["restart the set in start order from the factory"]
```

### Nested, dynamic and partitioned

```rust
// A subtree, rebuilt on every restart. Bind its children to Addrs made
// outside the factory so they stay stable.
let db: Addr<DbMsg> = Addr::new("db");
let tree = Supervisor::new("app")
    .child(ChildSpec::supervisor("storage", move || {
        Supervisor::new("storage")
            .child(ChildSpec::new("db", || Db::connect()).bind(&db))
    }))
    .start(&rt)?;

// One actor per room, added at runtime.
let rooms = DynamicSupervisor::new("rooms").max_children(10_000).start(&rt)?;
let room: Addr<RoomMsg> = rooms
    .start_child(ChildSpec::new("room:42", || Room::new(42)))
    .expect("dynamic supervisor");

// Shard one hot actor by key.
let sessions = PartitionSupervisor::new("sessions", 16, |i| Sessions::new(i)).start(&rt)?;
sessions.tell(&user_id, SessionMsg::Touch)?;
```

- **Nesting**: when an inner supervisor gives up it exits abnormally and the
  outer one applies its own policy, so failure escalates up the tree. An
  inner supervisor starts its children after the outer `start` returns.
- **`DynamicSupervisor`**: one-for-one; `start_child` returns the child's
  `Addr` at once. A child that is not restarted (Temporary, or Transient
  after a clean exit) leaves the set; `max_children` caps it.
- **`PartitionSupervisor`**: `n` copies of one child under one supervisor;
  `Partitions::addr(&key)` picks the copy with SipHash, so attacker-chosen
  keys cannot pile onto one partition.

## Observability (`/__actors`)

```rust
App::new("myapp")
    .actors(rt.clone())   // GET /__actors
    // …
    .serve()
```

```json
{
  "runtime": { "workers": 8, "actors": 2, "queued": 0, "idle_workers": 7 },
  "actors": [
    { "pid": 1, "name": "worker-1", "state": "idle",
      "mailbox_len": 0, "mailbox_cap": 1024, "messages": 4211 }
  ]
}
```

`/__actors` is gated by `App::ops_guard` like the rest of the `/__` surface
(`403` when no guard is set, unless `App::ops_public()`).

## Numbers

From `examples/actors-load` on an M-series laptop (release build, one worker
per core), against the thread-per-actor design it replaced:

| | thread per actor | runtime |
|---|---|---|
| idle actors | ~20 KB each; 10,000 fail to spawn | ~0.7–0.8 KB each; 1,000,000 fine |
| ping-pong hop | ~2.0 µs | ~65 ns |
| ring, 1,000 actors | ~0.5 M hops/s | ~15 M hops/s |
| fan-in, 8 producers | ~3.3 M msgs/s | ~11–12 M msgs/s |
| `ask` from a plain thread | ~4.4 µs | ~4.3–5 µs |
| 1,000 `tell`s from a plain thread | ~25 µs | ~40–45 µs |
| skynet, 1,111,111 actors | — | ~0.5 s |

An `ask` from outside the runtime still costs two thread wake-ups, and a burst
of `tell`s from a plain thread pays for a locked mailbox and for the actor
moving between workers as it drains and idles. Messages between actors are
where the runtime pays off.

## Tables and process groups

```rust
// ETS-style: the owning actor writes, everyone else reads directly.
let sessions: Table<SessionId, Session> = ctx.table();   // dies with this actor
let reader = sessions.reader();                          // hand this out
reader.get(&id);                                         // no mailbox round trip

// pg-style groups: typed, members leave when they exit.
rt.join("room:42", &member)?;
rt.broadcast("room:42", &RoomMsg::Joined(user));         // count that accepted
rt.members::<RoomMsg>("room:42");
```

- **`Table<K, V>`** is a sharded `RwLock<HashMap>` keyed with SipHash. One
  made by `ctx.table()` is emptied and closed when its actor exits, like an
  ETS table and its owner; `Table::new()` makes an unowned one.
  `TableReader` is the read-only handle (ETS `protected`). Use one when an
  actor's mailbox becomes a read bottleneck.
- **Groups** are per runtime and typed like names (`RegisterError::WrongType`
  on a mismatch). Cross-pod fan-out stays the pubsub `Broker`'s job.

## WebSocket callbacks

`Ws::dispatch` / `Channels::dispatch` run each connection as a blocking
actor (named `ws-conn`): its mailbox is the connection's event queue, a slow
callback holds a blocking-pool thread instead of a reactor shard, and the
close callback always runs, after the events queued before it. Pass
`DispatchConfig { runtime: Some(rt.clone()), .. }` to put connections on
your app's runtime and see them in `/__actors`.

## Design notes: measured and rejected

Each scheduler change was A/B-measured with `examples/actors-load`; these
lost and stayed out:

- **A lock-free (Vyukov MPSC) mailbox.** A push is wait-free, and bursts
  from one plain thread got faster (~85 → ~55 ns per `tell`), but fan-in
  from 8 producers fell from ~10.5 M to ~6 M msgs/s: the consumer pays a
  pointer chase and a `free` per message, on nodes allocated on other cores,
  where the locked queue hands over the whole batch in one buffer swap.
- **std's mpsc channel as the mailbox.** Same trade (burst better, fan-in
  ~3.6 M msgs/s) at twice the memory per actor.
- **Spinning on the mailbox lock** before blocking: a 30 % better burst for
  a 15–60 % worse fan-in, depending on the spin.
- **Lingering** a turn for new mail before going idle: no gain, and it
  burns the worker.

What did stay: a raw push into the locked queue is ~11 ns; the cost of a
burst from a plain thread is the actor draining faster than its producer,
idling, and being rescheduled from outside. A woken worker counts as
searching from the moment it is woken (Tokio's rule), so a stream of
schedules wakes one worker, not one per message.

## Honest limits

- Timers are a heap, not a wheel: `O(log n)` per timer; cancelled timers
  stay queued until their deadline.
- Handlers can't be preempted: fairness is per message, so one handler that
  loops for a second holds its worker for a second. The watchdog moves other
  actors off that worker, but cannot stop the loop.
- Blocking-pool threads are not joined at shutdown: a job blocked on I/O
  forever keeps its thread until the process exits.
- No distribution (PG is the bus, per the cross-pod posture) and no hot
  code reload.
- Supervision rests on `catch_unwind`, so it needs `panic = "unwind"` (the
  Rust default). An app that sets `panic = "abort"` in its own release
  profile turns every actor crash into a process exit.
