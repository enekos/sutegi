use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);

/// A counter that reports its exit reason, so tests observe exits without
/// polling.
struct Counter {
    n: u64,
    exits: Option<mpsc::Sender<ExitReason>>,
}

enum Msg {
    Bump,
    Get(ReplyTo<u64>),
    Ignore(ReplyTo<u64>),
    Boom,
    Quit,
    Hold(mpsc::Receiver<()>),
}

impl Actor for Counter {
    type Msg = Msg;
    fn handle(&mut self, msg: Msg, _ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            Msg::Bump => self.n += 1,
            Msg::Get(reply) => reply.reply(self.n),
            Msg::Ignore(_dropped) => {}
            Msg::Boom => panic!("boom"),
            Msg::Quit => return Flow::stop(),
            Msg::Hold(gate) => {
                let _released = gate.recv();
            }
        }
        Flow::Continue
    }
    fn stopped(&mut self, reason: &ExitReason, _ctx: &mut Ctx<Self>) {
        if let Some(exits) = &self.exits {
            let _closed = exits.send(reason.clone());
        }
    }
}

fn counter() -> Counter {
    Counter { n: 0, exits: None }
}

fn watched() -> (Counter, mpsc::Receiver<ExitReason>) {
    let (tx, rx) = mpsc::channel();
    (
        Counter {
            n: 0,
            exits: Some(tx),
        },
        rx,
    )
}

fn wait_until(cond: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "condition not met within {WAIT:?}"
        );
        std::thread::yield_now();
    }
}

#[test]
fn tell_then_ask_in_order() {
    let rt = Runtime::new();
    let c = rt.spawn(counter());
    c.tell(Msg::Bump).unwrap();
    c.tell(Msg::Bump).unwrap();
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 2);
}

#[test]
fn ask_fails_fast_when_the_reply_is_dropped() {
    let rt = Runtime::new();
    let c = rt.spawn(counter());
    let started = Instant::now();
    assert_eq!(c.ask(Msg::Ignore, WAIT), Err(AskError::NoReply));
    assert!(started.elapsed() < WAIT);
    assert!(c.is_alive());
}

#[test]
fn ask_times_out_while_the_actor_is_busy() {
    let rt = Runtime::with_config(Config::new().workers(2));
    let c = rt.spawn(counter());
    let (gate_tx, gate_rx) = mpsc::channel();
    c.tell(Msg::Hold(gate_rx)).unwrap();
    assert_eq!(
        c.ask(Msg::Get, Duration::from_millis(50)),
        Err(AskError::Timeout)
    );
    gate_tx.send(()).unwrap();
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 0);
}

#[test]
fn full_mailbox_hands_the_message_back() {
    let rt = Runtime::with_config(Config::new().workers(1));
    let c = rt.spawn_opts(counter(), Opts::new().mailbox(2));
    let (gate_tx, gate_rx) = mpsc::channel();
    c.tell(Msg::Hold(gate_rx)).unwrap();
    c.tell(Msg::Bump).unwrap();
    match c.tell(Msg::Bump) {
        Err(TellError::Full(Msg::Bump)) => {}
        other => panic!("expected Full(Bump), got {other:?}"),
    }
    gate_tx.send(()).unwrap();
    wait_until(|| c.status().mailbox_len < 2);
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 1);
}

#[test]
fn crash_kills_the_actor_not_the_caller() {
    let rt = Runtime::new();
    let (actor, exits) = watched();
    let c = rt.spawn(actor);
    c.tell(Msg::Boom).unwrap();
    assert_eq!(
        exits.recv_timeout(WAIT).unwrap(),
        ExitReason::Crashed("boom".to_string())
    );
    wait_until(|| !c.is_alive());
    assert!(c.tell(Msg::Bump).unwrap_err().is_dead());
    assert_eq!(c.ask(Msg::Get, WAIT), Err(AskError::Dead));
}

#[test]
fn flow_stop_exits_normally() {
    let rt = Runtime::new();
    let (actor, exits) = watched();
    let c = rt.spawn(actor);
    c.tell(Msg::Quit).unwrap();
    assert_eq!(exits.recv_timeout(WAIT).unwrap(), ExitReason::Normal);
}

#[test]
fn stop_drops_queued_messages_and_fails_their_asks() {
    let rt = Runtime::with_config(Config::new().workers(2));
    let (actor, exits) = watched();
    let c = rt.spawn(actor);
    let (gate_tx, gate_rx) = mpsc::channel();
    c.tell(Msg::Hold(gate_rx)).unwrap();
    let asker = {
        let c = c.clone();
        std::thread::spawn(move || c.ask(Msg::Get, WAIT))
    };
    wait_until(|| c.status().mailbox_len == 2);
    c.stop();
    gate_tx.send(()).unwrap();
    assert_eq!(exits.recv_timeout(WAIT).unwrap(), ExitReason::Shutdown);
    assert_eq!(asker.join().unwrap(), Err(AskError::NoReply));
}

#[test]
fn kill_reports_killed() {
    let rt = Runtime::new();
    let (actor, exits) = watched();
    let c = rt.spawn(actor);
    c.kill();
    assert_eq!(exits.recv_timeout(WAIT).unwrap(), ExitReason::Killed);
}

#[test]
fn dropping_every_ref_does_not_stop_the_actor() {
    let rt = Runtime::new();
    let c = rt.spawn_opts(counter(), Opts::new().name("orphan"));
    let pid = c.pid();
    drop(c);
    std::thread::sleep(Duration::from_millis(20));
    assert!(rt.snapshot().iter().any(|s| s.pid == pid));
}

#[test]
fn mailbox_len_never_exceeds_capacity() {
    let rt = Runtime::with_config(Config::new().workers(2));
    let c = rt.spawn_opts(counter(), Opts::new().mailbox(4));
    let probe = c.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = std::sync::Arc::clone(&stop);
    let sampler = std::thread::spawn(move || {
        let mut worst = 0;
        while !stop2.load(Ordering::Relaxed) {
            worst = worst.max(probe.status().mailbox_len);
        }
        worst
    });
    for _ in 0..200_000 {
        let _shed = c.tell(Msg::Bump);
    }
    stop.store(true, Ordering::Relaxed);
    assert!(sampler.join().unwrap() <= 4);
}

#[test]
fn snapshot_lists_live_actors() {
    let rt = Runtime::new();
    let a = rt.spawn_opts(counter(), Opts::new().name("counter-a").mailbox(64));
    let _b = rt.spawn_opts(counter(), Opts::new().name("counter-b"));
    a.ask(Msg::Get, WAIT).unwrap();
    // The count is bumped after the turn, which may outlast the reply.
    wait_until(|| a.status().messages == 1);
    let snap = rt.snapshot();
    let a_status = snap
        .iter()
        .find(|s| s.name.as_deref() == Some("counter-a"))
        .unwrap();
    assert_eq!(a_status.pid, a.pid());
    assert_eq!(a_status.mailbox_cap, 64);
    assert_eq!(a_status.messages, 1);
    let json = rt.snapshot_json().to_string();
    assert!(json.contains("\"counter-a\""));
    assert!(json.contains("\"workers\""));
}

#[test]
fn exited_actors_leave_the_table() {
    let rt = Runtime::new();
    let (actor, exits) = watched();
    let c = rt.spawn(actor);
    c.tell(Msg::Quit).unwrap();
    exits.recv_timeout(WAIT).unwrap();
    wait_until(|| rt.stats().actors == 0);
}

#[test]
fn many_more_actors_than_threads() {
    let rt = Runtime::with_config(Config::new().workers(4));
    let refs: Vec<_> = (0..20_000)
        .map(|_| rt.spawn_opts(counter(), Opts::new().mailbox(4)))
        .collect();
    for r in &refs {
        r.tell(Msg::Bump).unwrap();
    }
    for r in &refs {
        assert_eq!(r.ask(Msg::Get, WAIT).unwrap(), 1);
    }
    assert_eq!(rt.stats().actors, 20_000);
}

/// Forwards every number it gets to the next actor in the chain.
struct Relay {
    next: Option<ActorRef<u64>>,
    sink: mpsc::Sender<u64>,
}

impl Actor for Relay {
    type Msg = u64;
    fn handle(&mut self, n: u64, _ctx: &mut Ctx<Self>) -> Flow {
        match &self.next {
            Some(next) => next.tell(n + 1).unwrap(),
            None => self.sink.send(n).unwrap(),
        }
        Flow::Continue
    }
}

#[test]
fn messages_cross_actors_on_every_worker() {
    let rt = Runtime::with_config(Config::new().workers(4));
    let (sink, results) = mpsc::channel();
    let mut next = None;
    for _ in 0..100 {
        next = Some(rt.spawn(Relay {
            next,
            sink: sink.clone(),
        }));
    }
    let head = next.unwrap();
    for _ in 0..500 {
        head.tell(0).unwrap();
    }
    for _ in 0..500 {
        assert_eq!(results.recv_timeout(WAIT).unwrap(), 99);
    }
}

/// Re-sends itself a message forever: a hot actor.
struct Spinner {
    spins: std::sync::Arc<AtomicUsize>,
}

impl Actor for Spinner {
    type Msg = ();
    fn handle(&mut self, _msg: (), ctx: &mut Ctx<Self>) -> Flow {
        self.spins.fetch_add(1, Ordering::Relaxed);
        let _full = ctx.myself().tell(());
        Flow::Continue
    }
}

#[test]
fn a_hot_actor_cannot_starve_others_on_one_worker() {
    let rt = Runtime::with_config(Config::new().workers(1).budget(8));
    let spins = std::sync::Arc::new(AtomicUsize::new(0));
    let hot = rt.spawn(Spinner {
        spins: std::sync::Arc::clone(&spins),
    });
    hot.tell(()).unwrap();
    wait_until(|| spins.load(Ordering::Relaxed) > 1000);
    let c = rt.spawn(counter());
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 0);
    hot.stop();
}

/// Spawns a child and relays the answer through `myself`.
struct Parent {
    got: mpsc::Sender<u64>,
}

enum ParentMsg {
    Go,
    Answer(u64),
}

impl Actor for Parent {
    type Msg = ParentMsg;
    fn handle(&mut self, msg: ParentMsg, ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            ParentMsg::Go => {
                let child = ctx.spawn(counter());
                child.tell(Msg::Bump).unwrap();
                let me = ctx.myself();
                let relay = ctx.spawn(Forward { to: me });
                relay.tell(child).unwrap();
            }
            ParentMsg::Answer(n) => self.got.send(n).unwrap(),
        }
        Flow::Continue
    }
}

struct Forward {
    to: ActorRef<ParentMsg>,
}

impl Actor for Forward {
    type Msg = ActorRef<Msg>;
    fn handle(&mut self, child: ActorRef<Msg>, _ctx: &mut Ctx<Self>) -> Flow {
        let n = child.ask(Msg::Get, WAIT).unwrap();
        self.to.tell(ParentMsg::Answer(n)).unwrap();
        Flow::stop()
    }
}

#[test]
fn ctx_spawns_and_addresses_itself() {
    let rt = Runtime::with_config(Config::new().workers(2));
    let (got_tx, got) = mpsc::channel();
    let parent = rt.spawn(Parent { got: got_tx });
    parent.tell(ParentMsg::Go).unwrap();
    assert_eq!(got.recv_timeout(WAIT).unwrap(), 1);
}

#[test]
fn shutdown_stops_every_actor() {
    let rt = Runtime::new();
    let mut exits = Vec::new();
    for _ in 0..10 {
        let (actor, rx) = watched();
        rt.spawn(actor);
        exits.push(rx);
    }
    rt.shutdown();
    for rx in exits {
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), ExitReason::Shutdown);
    }
    assert_eq!(rt.stats().actors, 0);
}

#[test]
fn deterministic_runtime_runs_only_when_driven() {
    let rt = Runtime::deterministic(7);
    let c = rt.spawn(counter());
    c.tell(Msg::Bump).unwrap();
    assert_eq!(c.status().messages, 0);
    assert!(rt.run_until_idle() > 0);
    assert_eq!(c.status().messages, 1);
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 1);
    assert_eq!(c.ask(Msg::Ignore, WAIT), Err(AskError::NoReply));
}

/// Appends its id to a shared log on every message.
struct Logger {
    id: usize,
    log: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
}

impl Actor for Logger {
    type Msg = ();
    fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
        self.log.lock().unwrap().push(self.id);
        Flow::Continue
    }
}

fn interleaving(seed: u64) -> Vec<usize> {
    let rt = Runtime::deterministic(seed);
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let actors: Vec<_> = (0..8)
        .map(|id| {
            rt.spawn(Logger {
                id,
                log: std::sync::Arc::clone(&log),
            })
        })
        .collect();
    rt.run_until_idle();
    for a in &actors {
        a.tell(()).unwrap();
    }
    rt.run_until_idle();
    log.lock().unwrap().clone()
}

#[test]
fn the_same_seed_replays_the_same_interleaving() {
    assert_eq!(interleaving(42), interleaving(42));
    assert!(
        (0..20).any(|s| interleaving(s) != interleaving(42)),
        "different seeds explore different orders"
    );
}

#[test]
fn reply_to_from_a_later_message() {
    struct Deferred {
        waiting: Option<ReplyTo<&'static str>>,
    }
    enum D {
        Wait(ReplyTo<&'static str>),
        Release,
    }
    impl Actor for Deferred {
        type Msg = D;
        fn handle(&mut self, msg: D, _ctx: &mut Ctx<Self>) -> Flow {
            match msg {
                D::Wait(reply) => self.waiting = Some(reply),
                D::Release => {
                    if let Some(reply) = self.waiting.take() {
                        reply.reply("released");
                    }
                }
            }
            Flow::Continue
        }
    }
    let rt = Runtime::new();
    let d = rt.spawn(Deferred { waiting: None });
    let asker = {
        let d = d.clone();
        std::thread::spawn(move || d.ask(D::Wait, WAIT))
    };
    wait_until(|| d.status().messages == 1);
    d.tell(D::Release).unwrap();
    assert_eq!(asker.join().unwrap(), Ok("released"));
}
