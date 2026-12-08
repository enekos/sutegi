# Actors & supervision

The `actors` feature is the BEAM half of the stack: lightweight processes with typed mailboxes on an M:N scheduler, and supervision trees that restart them when they crash. An `Actor` owns its state outright — no locks, no `Sync` bound on the state — and handles one message at a time on whichever scheduler thread picks it up. Other code talks to it by message through an `ActorRef`.

```rust
use sutegi::prelude::*;

struct Counter { n: u64 }
enum Msg { Bump, Get(ReplyTo<u64>) }

impl Actor for Counter {
    type Msg = Msg;
    fn handle(&mut self, msg: Msg, _ctx: &mut ActorCtx<Self>) -> Flow {
        match msg {
            Msg::Bump => self.n += 1,
            Msg::Get(reply) => reply.reply(self.n),
        }
        Flow::Continue                                       // or Flow::stop()
    }
}

let rt = ActorRuntime::new();                              // a scheduler thread per core
let counter = rt.spawn(Counter { n: 0 });
counter.tell(Msg::Bump)?;                                  // cast; Full(msg) = backpressure
let n = counter.ask(Msg::Get, Duration::from_secs(1))?;    // call; NoReply if the token is dropped

// OTP-style supervision. The supervisor is an actor too; a restarted child
// is a FRESH value with a new pid, so hold its spec's stable Addr.
let api = ChildSpec::new("flaky-api", || ApiClient::new())
    .restart(Restart::Transient)            // Permanent | Transient | Temporary
    .backoff(Duration::from_millis(250));   // a timer, not a sleep
let api_addr = api.addr();
let sup = Supervisor::new("pipeline")
    .strategy(Strategy::OneForOne)          // RestForOne | OneForAll
    .intensity(3, Duration::from_secs(5))   // exceeded -> stop all, Failed
    .child(ChildSpec::new("worker-1", || Worker::new()))
    .child(api)
    .start(&rt)?;                           // Err if a factory panics on first start
api_addr.tell(ApiMsg::Fetch)?;

App::new("myapp").actors(rt.clone()).serve()?;   // GET /__actors
```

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

*What the supervisor does with each child exit: restart policy, then the intensity cap, then the strategy picks which children restart.*

- **Lightweight.** An actor is a few hundred bytes, not a thread — a million fit in well under a gigabyte. A worker runs an actor for one turn of up to 64 messages, then moves on, so a hot actor cannot starve its neighbours.
- **Bounded mailbox** (default 1024): a full mailbox fails `tell` fast with `TellError::Full(msg)` and hands the message back, so backpressure is explicit rather than a hidden unbounded queue.
- **Let it crash.** A panic in a callback kills only that actor and is reported as `ExitReason::Crashed`. Exit reasons follow Erlang (`Normal`, `Shutdown`, `Killed`, `Crashed`, `Error`). Lifecycle hooks `started(ctx)` / `stopped(&reason, ctx)` run on every (re)start and exit.
- **Handles don't keep actors alive**: an actor runs until it stops, crashes or is stopped, and `/__actors` lists every live one.
- **Links, monitors, names**: `ctx.link` / `spawn_link` / `trap_exits` (Erlang semantics: abnormal exits propagate as `ExitReason::Linked`), `ctx.monitor` → `Actor::down`, and typed registered names (`rt.register`, `rt.whereis`) behind `Addr<M>`, which outlives restarts.
- **Supervision**: nested trees (`ChildSpec::supervisor`) that escalate, `DynamicSupervisor` for one actor per room or session, `PartitionSupervisor` to shard a hot actor by key.
- **Blocking work**: `ActorOpts::blocking()` runs an actor on a dirty-scheduler pool where it may block and `ask`; `ctx.spawn_blocking` offloads one call and returns its result as a message. A watchdog counts long turns per actor and moves work off a stuck worker.
- **Tables and groups**: ETS-style `Table` (owned by an actor via `ctx.table()`, read directly through a `TableReader`) and pg-style process groups (`rt.join`, `rt.members`, `rt.broadcast`).
- **Timers and requests**: `send_after` (one timer thread per runtime), `ctx.request` for a non-blocking call whose outcome arrives as a message, `ctx.set_idle_timeout` + `Actor::idle` to expire quiet actors, and `Flow::Hibernate` to give back buffers. `ask` inside a handler is refused with `AskError::WouldBlock`.
- **Deterministic tests**: `ActorRuntime::deterministic(seed)` runs only when driven, in a seeded order, on a virtual clock (`rt.advance`), so a failing interleaving replays.
- `App::actors(runtime)` mounts `GET /__actors`: scheduler counters plus state, mailbox depth and message count per actor — the Observer-lite half of the agent contract, `ops_guard`-gated like the rest.

> [!WARNING]
> **Handlers must not block**
>
> A handler that sleeps or waits on I/O holds a scheduler thread. Handlers cannot be preempted — fairness is per message. There is no distribution (Postgres is the bus) and no hot code reload. Supervision rests on `catch_unwind`, so it needs `panic = "unwind"` (the Rust default): an app that sets `panic = "abort"` turns every actor crash into a process exit.

> [!TIP]
> **Deep dive:** [the long-form guide](../ACTORS.md), with every option, the scheduler design and benchmark numbers.
