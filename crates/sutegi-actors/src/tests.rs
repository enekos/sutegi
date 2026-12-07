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

/// Spawns a child and asks it without blocking: the answer comes back as a
/// message.
struct Parent {
    got: mpsc::Sender<Result<u64, AskError>>,
}

enum ParentMsg {
    Go,
    AskDead,
    Answer(Result<u64, AskError>),
}

impl Actor for Parent {
    type Msg = ParentMsg;
    fn handle(&mut self, msg: ParentMsg, ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            ParentMsg::Go => {
                let child = ctx.spawn(counter());
                child.tell(Msg::Bump).unwrap();
                assert_eq!(child.ask(Msg::Get, WAIT), Err(AskError::WouldBlock));
                ctx.request(&child, Msg::Get, WAIT, ParentMsg::Answer);
            }
            ParentMsg::AskDead => {
                let child = ctx.spawn(counter());
                child.tell(Msg::Quit).unwrap();
                ctx.request(&child, Msg::Ignore, WAIT, ParentMsg::Answer);
            }
            ParentMsg::Answer(n) => self.got.send(n).unwrap(),
        }
        Flow::Continue
    }
}

#[test]
fn ctx_spawns_and_addresses_itself() {
    let rt = Runtime::with_config(Config::new().workers(2));
    let (got_tx, got) = mpsc::channel();
    let parent = rt.spawn(Parent { got: got_tx });
    parent.tell(ParentMsg::Go).unwrap();
    assert_eq!(got.recv_timeout(WAIT).unwrap(), Ok(1));
    // Dead before or after queueing, or dropping the token: never a hang.
    parent.tell(ParentMsg::AskDead).unwrap();
    let outcome = got.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(outcome, Err(AskError::Dead | AskError::NoReply)),
        "{outcome:?}"
    );
}

/// Asks a mute actor with a short timeout, on virtual time.
struct Requester {
    target: Option<ActorRef<ReplyTo<u8>>>,
    outcome: Option<Result<u8, AskError>>,
}

enum Req {
    Go(ActorRef<ReplyTo<u8>>),
    Done(Result<u8, AskError>),
    Read(ReplyTo<Option<Result<u8, AskError>>>),
}

impl Actor for Requester {
    type Msg = Req;
    fn handle(&mut self, msg: Req, ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            Req::Go(target) => {
                ctx.request(&target, |r| r, Duration::from_secs(2), Req::Done);
                self.target = Some(target);
            }
            Req::Done(outcome) => self.outcome = Some(outcome),
            Req::Read(reply) => reply.reply(self.outcome),
        }
        Flow::Continue
    }
}

/// Keeps every reply token it gets, answering none.
struct Hoarder(Vec<ReplyTo<u8>>);

impl Actor for Hoarder {
    type Msg = ReplyTo<u8>;
    fn handle(&mut self, reply: ReplyTo<u8>, _ctx: &mut Ctx<Self>) -> Flow {
        self.0.push(reply);
        Flow::Continue
    }
}

#[test]
fn request_times_out_on_the_virtual_clock() {
    let rt = Runtime::deterministic(3);
    let mute = rt.spawn(Hoarder(Vec::new()));
    let req = rt.spawn(Requester {
        target: None,
        outcome: None,
    });
    req.tell(Req::Go(mute)).unwrap();
    rt.run_until_idle();
    assert_eq!(req.ask(Req::Read, WAIT).unwrap(), None);
    rt.advance(Duration::from_secs(1));
    assert_eq!(req.ask(Req::Read, WAIT).unwrap(), None);
    rt.advance(Duration::from_secs(1));
    assert_eq!(
        req.ask(Req::Read, WAIT).unwrap(),
        Some(Err(AskError::Timeout))
    );
}

#[test]
fn send_after_fires_and_cancel_stops_it() {
    let rt = Runtime::deterministic(5);
    let c = rt.spawn(counter());
    c.send_after(Duration::from_millis(10), Msg::Bump);
    let cancelled = c.send_after(Duration::from_millis(10), Msg::Bump);
    cancelled.cancel();
    rt.advance(Duration::from_millis(9));
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 0);
    rt.advance(Duration::from_millis(1));
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 1);
    assert_eq!(rt.stats().timers, 0);
}

#[test]
fn send_after_on_real_time() {
    let rt = Runtime::new();
    let c = rt.spawn(counter());
    let sent = Instant::now();
    c.send_after(Duration::from_millis(30), Msg::Bump);
    wait_until(|| c.status().messages == 1);
    assert!(sent.elapsed() >= Duration::from_millis(30));
}

/// Expires after 100 ms without mail; reports each idle callback.
struct Session {
    idles: mpsc::Sender<()>,
    expire: bool,
}

impl Actor for Session {
    type Msg = ();
    fn started(&mut self, ctx: &mut Ctx<Self>) {
        ctx.set_idle_timeout(Some(Duration::from_millis(100)));
    }
    fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Hibernate
    }
    fn idle(&mut self, _ctx: &mut Ctx<Self>) -> Flow {
        self.idles.send(()).unwrap();
        if self.expire {
            Flow::stop()
        } else {
            Flow::Continue
        }
    }
}

#[test]
fn idle_timeout_resets_on_every_message() {
    let rt = Runtime::deterministic(9);
    let (idles_tx, idles) = mpsc::channel();
    let s = rt.spawn(Session {
        idles: idles_tx,
        expire: true,
    });
    rt.run_until_idle();
    rt.advance(Duration::from_millis(60));
    s.tell(()).unwrap();
    rt.run_until_idle();
    rt.advance(Duration::from_millis(60));
    assert!(idles.try_recv().is_err(), "the message reset the clock");
    assert!(s.is_alive());
    rt.advance(Duration::from_millis(60));
    assert!(idles.try_recv().is_ok());
    assert!(!s.is_alive(), "idle returned stop");
}

#[test]
fn idle_fires_once_per_quiet_spell() {
    let rt = Runtime::deterministic(11);
    let (idles_tx, idles) = mpsc::channel();
    let _s = rt.spawn(Session {
        idles: idles_tx,
        expire: false,
    });
    rt.run_until_idle();
    for _ in 0..5 {
        rt.advance(Duration::from_millis(100));
    }
    assert_eq!(idles.try_iter().count(), 1);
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

/// Links to / monitors a target on command and reports what reaches it.
struct Watcher {
    events: mpsc::Sender<String>,
    trap: bool,
}

enum Watch {
    Link(Pid),
    Unlink(Pid),
    Monitor(Pid, ReplyTo<MonitorRef>),
}

impl Actor for Watcher {
    type Msg = Watch;
    fn started(&mut self, ctx: &mut Ctx<Self>) {
        ctx.trap_exits(self.trap);
    }
    fn handle(&mut self, msg: Watch, ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            Watch::Link(pid) => ctx.link(pid),
            Watch::Unlink(pid) => ctx.unlink(pid),
            Watch::Monitor(pid, reply) => reply.reply(ctx.monitor(pid)),
        }
        Flow::Continue
    }
    fn down(&mut self, down: Down, _ctx: &mut Ctx<Self>) -> Flow {
        self.events.send(format!("down {}", down.reason)).unwrap();
        Flow::Continue
    }
    fn exit_signal(&mut self, _from: Pid, reason: ExitReason, _ctx: &mut Ctx<Self>) -> Flow {
        self.events.send(format!("exit {reason}")).unwrap();
        Flow::Continue
    }
    fn stopped(&mut self, reason: &ExitReason, _ctx: &mut Ctx<Self>) {
        let _closed = self.events.send(format!("stopped {reason}"));
    }
}

fn watcher(rt: &Runtime, trap: bool) -> (ActorRef<Watch>, mpsc::Receiver<String>) {
    let (tx, rx) = mpsc::channel();
    (rt.spawn(Watcher { events: tx, trap }), rx)
}

#[test]
fn a_crash_propagates_over_a_link() {
    let rt = Runtime::deterministic(1);
    let (w, events) = watcher(&rt, false);
    let target = rt.spawn(counter());
    w.tell(Watch::Link(target.pid())).unwrap();
    rt.run_until_idle();
    target.tell(Msg::Boom).unwrap();
    rt.run_until_idle();
    let stopped = events.try_recv().unwrap();
    assert!(stopped.starts_with("stopped linked"), "{stopped}");
    assert!(stopped.ends_with("crashed: boom"), "{stopped}");
}

#[test]
fn a_normal_exit_does_not_propagate_and_links_are_two_way() {
    let rt = Runtime::deterministic(2);
    let (w, events) = watcher(&rt, false);
    let target = rt.spawn(counter());
    w.tell(Watch::Link(target.pid())).unwrap();
    rt.run_until_idle();
    target.tell(Msg::Quit).unwrap();
    rt.run_until_idle();
    assert!(events.try_recv().is_err(), "normal exit ignored");
    assert!(w.is_alive());

    let (other, other_events) = watcher(&rt, true);
    w.tell(Watch::Link(other.pid())).unwrap();
    rt.run_until_idle();
    w.kill();
    rt.run_until_idle();
    assert_eq!(other_events.try_recv().unwrap(), "exit killed");
}

#[test]
fn trapping_turns_exits_into_messages_and_unlink_disarms() {
    let rt = Runtime::deterministic(3);
    let (w, events) = watcher(&rt, true);
    let a = rt.spawn(counter());
    let b = rt.spawn(counter());
    w.tell(Watch::Link(a.pid())).unwrap();
    w.tell(Watch::Link(b.pid())).unwrap();
    w.tell(Watch::Unlink(b.pid())).unwrap();
    rt.run_until_idle();
    a.tell(Msg::Boom).unwrap();
    b.tell(Msg::Boom).unwrap();
    rt.run_until_idle();
    assert_eq!(events.try_recv().unwrap(), "exit crashed: boom");
    assert!(events.try_recv().is_err(), "unlinked b is silent");
    assert!(w.is_alive());
}

#[test]
fn linking_to_a_dead_pid_is_noproc() {
    let rt = Runtime::deterministic(4);
    let (w, events) = watcher(&rt, true);
    let gone = rt.spawn(counter());
    gone.tell(Msg::Quit).unwrap();
    rt.run_until_idle();
    w.tell(Watch::Link(gone.pid())).unwrap();
    rt.run_until_idle();
    assert_eq!(events.try_recv().unwrap(), "exit noproc");
}

#[test]
fn monitors_report_down_once_and_demonitor_silences() {
    let rt = Runtime::deterministic(5);
    let (w, events) = watcher(&rt, false);
    let a = rt.spawn(counter());
    let b = rt.spawn(counter());
    let _ma = w.ask(|r| Watch::Monitor(a.pid(), r), WAIT).unwrap();
    let mb = w.ask(|r| Watch::Monitor(b.pid(), r), WAIT).unwrap();
    mb.demonitor();
    a.kill();
    b.kill();
    rt.run_until_idle();
    assert_eq!(events.try_recv().unwrap(), "down killed");
    assert!(events.try_recv().is_err());
    assert!(w.is_alive(), "a monitor never kills the watcher");
    let gone = w.ask(|r| Watch::Monitor(a.pid(), r), WAIT).unwrap();
    rt.run_until_idle();
    assert_eq!(events.try_recv().unwrap(), "down noproc");
    drop(gone);
}

#[test]
fn names_resolve_free_on_exit_and_are_typed() {
    let rt = Runtime::deterministic(6);
    let first = rt.spawn(counter());
    let addr = rt.register("counter", &first).unwrap();
    let second = rt.spawn(counter());
    assert_eq!(
        rt.register("counter", &second).unwrap_err(),
        RegisterError::Taken(first.pid())
    );
    assert_eq!(
        rt.addr::<u8>("counter").unwrap_err(),
        RegisterError::WrongType
    );
    addr.tell(Msg::Bump).unwrap();
    assert_eq!(rt.whereis::<Msg>("counter").unwrap().pid(), first.pid());
    first.tell(Msg::Quit).unwrap();
    rt.run_until_idle();
    assert!(rt.whereis::<Msg>("counter").is_none());
    assert!(addr.tell(Msg::Bump).unwrap_err().is_dead());
    rt.register("counter", &second).unwrap();
    assert_eq!(
        addr.ask(Msg::Get, WAIT).unwrap(),
        0,
        "same Addr, new holder"
    );
}

/// Sleeps on request: a handler that blocks.
struct Sleeper {
    peer: Option<ActorRef<Msg>>,
}

enum Nap {
    For(Duration),
    AskPeer(ReplyTo<Result<u64, AskError>>),
    Offload(mpsc::Sender<Result<u32, String>>, bool),
    Done(mpsc::Sender<Result<u32, String>>, Result<u32, String>),
}

impl Actor for Sleeper {
    type Msg = Nap;
    fn handle(&mut self, msg: Nap, ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            Nap::For(d) => std::thread::sleep(d),
            Nap::AskPeer(reply) => {
                let peer = self.peer.as_ref().unwrap();
                reply.reply(peer.ask(Msg::Get, WAIT));
            }
            Nap::Offload(to, panics) => ctx.spawn_blocking(
                move || {
                    std::thread::sleep(Duration::from_millis(5));
                    assert!(!panics, "job blew up");
                    7
                },
                move |outcome| Nap::Done(to, outcome),
            ),
            Nap::Done(to, outcome) => to.send(outcome).unwrap(),
        }
        Flow::Continue
    }
}

#[test]
fn blocking_actors_leave_the_workers_free_and_may_ask() {
    let rt = Runtime::with_config(Config::new().workers(1).watchdog(None));
    let c = rt.spawn(counter());
    let sleeper = rt.spawn_opts(
        Sleeper {
            peer: Some(c.clone()),
        },
        Opts::new().blocking(),
    );
    assert!(sleeper.status().blocking);
    sleeper.tell(Nap::For(Duration::from_millis(300))).unwrap();
    let started = Instant::now();
    for _ in 0..10 {
        c.ask(Msg::Get, WAIT).unwrap();
    }
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "the worker was free"
    );
    assert_eq!(sleeper.ask(Nap::AskPeer, WAIT).unwrap(), Ok(0));
    assert!(rt.stats().blocking_threads >= 1);
}

#[test]
fn spawn_blocking_returns_results_and_panics_as_messages() {
    let rt = Runtime::new();
    let s = rt.spawn(Sleeper { peer: None });
    let (tx, rx) = mpsc::channel();
    s.tell(Nap::Offload(tx.clone(), false)).unwrap();
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Ok(7));
    s.tell(Nap::Offload(tx, true)).unwrap();
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Err("job blew up".to_string())
    );
    assert!(s.is_alive(), "a panicking job does not crash the actor");
}

#[test]
fn spawn_blocking_runs_inline_on_a_deterministic_runtime() {
    let rt = Runtime::deterministic(8);
    let s = rt.spawn(Sleeper { peer: None });
    let (tx, rx) = mpsc::channel();
    s.tell(Nap::Offload(tx, false)).unwrap();
    rt.run_until_idle();
    assert_eq!(rx.try_recv().unwrap(), Ok(7));
}

#[test]
fn the_watchdog_flags_long_turns_and_rescues_actors_behind_them() {
    let rt = Runtime::with_config(
        Config::new()
            .workers(1)
            .watchdog(Some(Duration::from_millis(10))),
    );
    let bad = rt.spawn(Sleeper { peer: None });
    let c = rt.spawn(counter());
    c.ask(Msg::Get, WAIT).unwrap();
    bad.tell(Nap::For(Duration::from_millis(500))).unwrap();
    wait_until(|| bad.status().state == ActorState::Running);
    let started = Instant::now();
    assert_eq!(c.ask(Msg::Get, WAIT).unwrap(), 0);
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "a helper ran the counter while the only worker slept: {:?}",
        started.elapsed()
    );
    wait_until(|| bad.status().long_turns == 1);
    assert!(rt.stats().long_turns >= 1);
}

#[test]
fn shutdown_with_a_blocking_actor_is_prompt() {
    let rt = Runtime::new();
    let (actor, exits) = watched();
    rt.spawn_opts(actor, Opts::new().blocking());
    let started = Instant::now();
    rt.shutdown();
    assert_eq!(exits.recv_timeout(WAIT).unwrap(), ExitReason::Shutdown);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn parked_workers_wake_for_work_without_waiting_out_the_park_timeout() {
    // A lost wake-up would still complete, rescued by the 50 ms park
    // timeout — so assert on latency, not success.
    let rt = Runtime::with_config(Config::new().workers(4).spin(Duration::ZERO));
    let c = rt.spawn(counter());
    let mut took: Vec<Duration> = (0..200)
        .map(|_| {
            std::thread::sleep(Duration::from_millis(1));
            let started = Instant::now();
            c.ask(Msg::Get, WAIT).unwrap();
            started.elapsed()
        })
        .collect();
    took.sort();
    let p90 = took[took.len() * 9 / 10];
    assert!(
        p90 < Duration::from_millis(20),
        "p90 ask after idle: {p90:?}"
    );
}

/// Owns a table and hands out readers.
struct Cache {
    table: Option<Table<String, u64>>,
}

enum CacheMsg {
    Open(ReplyTo<TableReader<String, u64>>),
    Put(String, u64),
}

impl Actor for Cache {
    type Msg = CacheMsg;
    fn started(&mut self, ctx: &mut Ctx<Self>) {
        self.table = Some(ctx.table());
    }
    fn handle(&mut self, msg: CacheMsg, _ctx: &mut Ctx<Self>) -> Flow {
        let table = self.table.as_ref().unwrap();
        match msg {
            CacheMsg::Open(reply) => reply.reply(table.reader()),
            CacheMsg::Put(k, v) => {
                table.insert(k, v);
            }
        }
        Flow::Continue
    }
}

#[test]
fn an_owned_table_is_read_directly_and_dies_with_its_owner() {
    let rt = Runtime::deterministic(12);
    let cache = rt.spawn(Cache { table: None });
    let reader = cache.ask(CacheMsg::Open, WAIT).unwrap();
    cache.tell(CacheMsg::Put("a".into(), 1)).unwrap();
    rt.run_until_idle();
    assert_eq!(reader.get(&"a".to_string()), Some(1));
    assert_eq!(reader.with(&"a".to_string(), |v| v.copied()), Some(1));
    assert!(reader.is_open());
    cache.kill();
    rt.run_until_idle();
    assert!(!reader.is_open());
    assert!(
        reader.is_empty(),
        "ETS ownership: the table goes with its owner"
    );
}

#[test]
fn an_unowned_table_takes_concurrent_writers() {
    let table: Table<u32, u32> = Table::new();
    std::thread::scope(|s| {
        for t in 0..4 {
            let table = table.clone();
            s.spawn(move || {
                for i in 0..1000 {
                    table.insert(t * 1000 + i, i);
                }
            });
        }
    });
    assert_eq!(table.len(), 4000);
    table.update(5, |v| *v.unwrap() += 10);
    assert_eq!(table.get(&5), Some(15));
}

#[test]
fn groups_broadcast_and_drop_members_that_exit() {
    let rt = Runtime::deterministic(13);
    let (sink, got) = mpsc::channel();
    let relay = || Relay {
        next: None,
        sink: sink.clone(),
    };
    let a = rt.spawn(relay());
    let b = rt.spawn(relay());
    rt.join("room", &a).unwrap();
    rt.join("room", &b).unwrap();
    rt.join("room", &b).unwrap();
    assert_eq!(
        rt.join("room", &rt.spawn(Noop)),
        Err(RegisterError::WrongType)
    );
    assert_eq!(rt.members::<u64>("room").len(), 2);

    assert_eq!(rt.broadcast("room", &7u64), 2);
    rt.run_until_idle();
    assert_eq!(got.try_iter().collect::<Vec<_>>(), vec![7, 7]);

    a.kill();
    rt.leave("room", &b);
    rt.run_until_idle();
    assert!(rt.members::<u64>("room").is_empty());
}

struct Noop;

impl Actor for Noop {
    type Msg = u8;
    fn handle(&mut self, _msg: u8, _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }
}
