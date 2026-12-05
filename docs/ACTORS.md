# Actors & supervision

`sutegi-actors` (facade feature `actors`) is the OTP half of the stack:
isolated actor processes with typed mailboxes, and supervision trees that
restart them when they crash. Zero third-party deps — `std::thread` +
`std::sync::mpsc` only.

## The actor primitive (GenServer analog)

An `Actor` owns its state outright — no locks, no `Sync` bound on the state.
Other threads hold an `ActorRef` and communicate by message:

```rust
use sutegi::prelude::*;

struct Counter { n: u64 }

enum Msg {
    Bump,
    Get(ReplyTo<u64>),
}

impl Actor for Counter {
    type Msg = Msg;
    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Bump => self.n += 1,
            Msg::Get(reply) => reply.reply(self.n),
        }
    }
}

let counter = spawn(Counter { n: 0 });
counter.tell(Msg::Bump)?;                                  // cast
let n = counter.ask(Msg::Get, Duration::from_secs(1))?;    // call
```

- **Bounded mailbox** (default 1024, `ActorOpts::mailbox`). A full mailbox
  fails `tell` fast with `TellError::Full` — backpressure is explicit, never
  a hidden unbounded queue.
- **Let it crash.** A panic inside `handle` (or `started`) is caught with
  `catch_unwind` — the same posture as the ws reactor — kills only that
  actor, and is reported as `ExitReason::Crashed(msg)`. Unsupervised, that's
  final; supervised, it's a restart signal.
- **Lifecycle hooks**: `started()` on every (re)start, `stopped(&reason)` on
  every exit — including after crashes.
- `stop()` never blocks — safe from inside the actor's own `handle`, even
  with a full mailbox. Already-queued messages drain first (at most one
  mailbox-worth), then the actor exits.
- An unsupervised actor registered with `ActorOpts::registry` leaves the
  registry when it exits.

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
    .start()
    .expect("every child started");
```

- **Restart policies** (`Restart`): `Permanent` (always), `Transient` (only
  on crash), `Temporary` (never).
- **Strategies** (`Strategy`): `OneForOne`, `RestForOne` (the crashed child +
  everything started after it), `OneForAll`. Dependents are stopped in
  reverse order and restarted in start order.
- **Clean state on restart.** The child factory re-runs on every restart, so
  a crashed child comes back as a fresh value — never with the poisoned
  state it died holding.
- **Intensity cap.** More than `max` restart events inside `window` → the
  supervisor stops all children and enters `SupervisorState::Failed`. A
  crash-looping child can't burn a thread forever.
- **Backoff** per child: fixed delay before a restart, blocking the
  supervisor loop (deliberately simple).
- `SupervisorHandle::child_ref::<M>(name)` — the `whereis` analog. Re-fetch
  after a crash: an old ref still points at the dead generation's queue.
- **Panicking factories are crashes.** A factory that panics on a restart
  counts toward intensity like any other crash. One that panics on the first
  start makes `Supervisor::start()` return `Err(StartError)` (children
  already started are stopped again) — the OTP `init` failure.
- `Supervisor::start()` returns only after every child's first generation is
  up, so `child_ref` works immediately.

What the supervisor thread does with each child exit:

```mermaid
flowchart TD
    X["child thread exits: panic caught, or stopped"] --> E["Exit with id, generation, reason sent to the supervisor"]
    E --> S{"stale generation?"}
    S -->|yes| IG["ignored"]
    S -->|no| P{"restart policy"}
    P -->|"Temporary, or Transient after a clean stop"| DOWN["child stays down"]
    P -->|"Permanent, or Transient after a crash"| I{"more than max restarts in window?"}
    I -->|yes| FAIL["stop every child in reverse order, supervisor Failed"]
    I -->|no| BO["sleep the child's backoff"]
    BO --> ST{"strategy"}
    ST -->|OneForOne| R1["the exited child"]
    ST -->|RestForOne| R2["it and every later sibling"]
    ST -->|OneForAll| R3["every child"]
    R1 & R2 & R3 --> RS["stop the set in reverse order, restart in start order from the factory"]
```

Supervisors do not nest: a `ChildSpec` builds an `Actor`, so the tree is one
supervisor deep.

Stopping is cooperative (OTP's infinite shutdown timeout): `sup.stop()`
stops children in reverse order and waits for their threads.

## Observability (`/__actors`)

Every actor can register into a clone-cheap `Registry` — supervised children
do so automatically:

```rust
let sup = Supervisor::new("pipeline").child(/* … */).start()?;
let registry = sup.registry();

App::new("myapp")
    .actors(registry)   // GET /__actors
    // …
    .serve()
```

```json
[
  {
    "id": 1,
    "name": "worker-1",
    "state": "running",
    "restarts": 2,
    "mailbox_len": 0,
    "mailbox_cap": 1024,
    "last_error": "connection reset"
  }
]
```

`/__actors` is gated by `App::ops_guard` like the rest of the `/__` surface
(`403` when no guard is set, unless `App::ops_public()`).
Unsupervised actors opt in with `spawn_opts(actor, ActorOpts::new().name(..).registry(&reg))`.

## Honest limits

- One OS thread per actor. This is supervision and fault isolation, not
  BEAM-scale lightweight processes — thousands of actors, not millions.
- No process links/monitors beyond the supervisor relationship, no
  distribution (PG is the bus, per the cross-pod posture), no hot code
  reload.
- Supervision rests on `catch_unwind`, so it needs `panic = "unwind"` (the
  Rust default). An app that sets `panic = "abort"` in its own release
  profile turns every actor crash into a process exit.
