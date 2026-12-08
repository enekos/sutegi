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
> **Handlers must not block.** A handler that sleeps or waits on I/O holds a
> scheduler thread for that long. `ask` is refused inside a handler with
> `AskError::WouldBlock` — use `ctx.request` (below).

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

## Supervision trees

```rust
let sup = Supervisor::new("pipeline")
    .strategy(Strategy::OneForOne)          // default
    .intensity(3, Duration::from_secs(5))   // OTP defaults
    .child(ChildSpec::new("worker-1", || Worker::new()))
    .child(
        ChildSpec::new("flaky-api", || ApiClient::new())
            .restart(Restart::Transient)
            .backoff(Duration::from_millis(250)),
    )
    .start(&rt)
    .expect("every child started");
```

- **Restart policies** (`Restart`): `Permanent` (always), `Transient` (only
  on an abnormal exit), `Temporary` (never).
- **Strategies** (`Strategy`): `OneForOne`, `RestForOne` (the crashed child +
  everything started after it), `OneForAll`. Dependents are stopped in
  reverse order and restarted in start order.
- **Clean state on restart.** The child factory re-runs on every restart, so
  a crashed child comes back as a fresh value — and as a new process with a
  new pid.
- **Intensity cap.** More than `max` restart events inside `window` → the
  supervisor stops all children and enters `SupervisorState::Failed`.
- **Backoff** per child: a fixed delay before a restart.
- `SupervisorHandle::child_ref::<M>(name)` — the `whereis` analog. Re-fetch
  after a crash: an old ref points at the dead process.
- **Panicking factories are crashes.** A factory that panics on a restart
  counts toward intensity like any other crash. One that panics on the first
  start makes `start` return `Err(StartError)` (children already started are
  stopped again) — the OTP `init` failure.
- `status()` reports each child's current pid, restart count and how its
  last generation ended.

What the supervisor does with each child exit:

```mermaid
flowchart TD
    X["child exits: returned Stop, stopped, or panicked"] --> E["exit hook sends pid + reason to the supervisor"]
    E --> S{"pid of the current generation?"}
    S -->|no| IG["ignored"]
    S -->|yes| P{"restart policy"}
    P -->|"Temporary, or Transient after a clean exit"| DOWN["child stays down"]
    P -->|"Permanent, or Transient after an abnormal exit"| I{"more than max restarts in window?"}
    I -->|yes| FAIL["stop every child in reverse order, supervisor Failed"]
    I -->|no| BO["wait the child's backoff"]
    BO --> ST{"strategy"}
    ST -->|OneForOne| R1["the exited child"]
    ST -->|RestForOne| R2["it and every later sibling"]
    ST -->|OneForAll| R3["every child"]
    R1 & R2 & R3 --> RS["stop the set in reverse order, restart in start order from the factory"]
```

Stopping is cooperative: `sup.stop()` stops children in reverse order and
waits for each exit.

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

## Honest limits

- Timers are a heap, not a wheel: `O(log n)` per timer; cancelled timers
  stay queued until their deadline.
- Handlers can't be preempted: fairness is per message, so one handler that
  loops for a second holds its worker for a second.
- No distribution (PG is the bus, per the cross-pod posture) and no hot
  code reload.
- Supervision rests on `catch_unwind`, so it needs `panic = "unwind"` (the
  Rust default). An app that sets `panic = "abort"` in its own release
  profile turns every actor crash into a process exit.
