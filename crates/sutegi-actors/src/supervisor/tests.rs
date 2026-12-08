use super::*;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);

fn wait_for(cond: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "condition not met within {WAIT:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Crashes on `Boom` while `bombs` is armed.
struct Flaky {
    bombs: Arc<AtomicUsize>,
}

enum FlakyMsg {
    Boom,
    Ping(ReplyTo<()>),
}

impl Actor for Flaky {
    type Msg = FlakyMsg;
    fn handle(&mut self, msg: FlakyMsg, _ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            FlakyMsg::Boom => {
                if self.bombs.load(Ordering::SeqCst) > 0 {
                    panic!("flaky boom");
                }
            }
            FlakyMsg::Ping(reply) => reply.reply(()),
        }
        Flow::Continue
    }
}

struct Quiet;

impl Actor for Quiet {
    type Msg = ();
    fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }
}

fn counted_flaky(
    starts: &Arc<AtomicUsize>,
    bombs: &Arc<AtomicUsize>,
) -> impl FnMut() -> Flaky + Send + 'static {
    let (s, b) = (Arc::clone(starts), Arc::clone(bombs));
    move || {
        s.fetch_add(1, Ordering::SeqCst);
        Flaky {
            bombs: Arc::clone(&b),
        }
    }
}

fn counted_quiet(starts: &Arc<AtomicUsize>) -> impl FnMut() -> Quiet + Send + 'static {
    let s = Arc::clone(starts);
    move || {
        s.fetch_add(1, Ordering::SeqCst);
        Quiet
    }
}

#[test]
fn permanent_child_restarts_after_crash_with_clean_state() {
    let rt = Runtime::new();
    let bombs = Arc::new(AtomicUsize::new(1));
    let starts = Arc::new(AtomicUsize::new(0));
    let spec = ChildSpec::new("flaky", counted_flaky(&starts, &bombs));
    let flaky = spec.addr();
    let sup = Supervisor::new("s").child(spec).start(&rt).unwrap();

    let first = flaky.pid().unwrap();
    flaky.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| flaky.pid().is_some_and(|p| p != first));
    flaky
        .ask(FlakyMsg::Ping, WAIT)
        .expect("the address follows the restart");

    let child = &sup.status().children[0];
    assert_eq!(child.restarts, 1);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(
        child.last_exit,
        Some(ExitReason::Crashed("flaky boom".to_string()))
    );
    sup.stop();
}

#[test]
fn transient_child_stays_down_after_clean_stop() {
    let rt = Runtime::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let spec = ChildSpec::new("steady", counted_quiet(&starts)).restart(Restart::Transient);
    let steady = spec.addr();
    let sup = Supervisor::new("t").child(spec).start(&rt).unwrap();

    steady.current().unwrap().stop();
    wait_for(|| sup.status().children[0].last_exit == Some(ExitReason::Shutdown));
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(sup.status().children[0].pid, None);
    assert!(steady.tell(()).unwrap_err().is_dead());
    sup.stop();
}

#[test]
fn one_for_all_restarts_siblings_too() {
    let rt = Runtime::new();
    let starts_a = Arc::new(AtomicUsize::new(0));
    let starts_b = Arc::new(AtomicUsize::new(0));
    let bombs = Arc::new(AtomicUsize::new(1));
    let a = ChildSpec::new("a", counted_flaky(&starts_a, &bombs));
    let a_addr = a.addr();
    let sup = Supervisor::new("all")
        .strategy(Strategy::OneForAll)
        .child(a)
        .child(ChildSpec::new("b", counted_quiet(&starts_b)))
        .start(&rt)
        .unwrap();

    a_addr.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| starts_a.load(Ordering::SeqCst) == 2 && starts_b.load(Ordering::SeqCst) == 2);
    wait_for(|| sup.status().children.iter().all(|c| c.pid.is_some()));
    assert_eq!(
        sup.status().children[1].last_exit,
        Some(ExitReason::Shutdown)
    );
    sup.stop();
}

#[test]
fn rest_for_one_restarts_later_siblings_only() {
    let rt = Runtime::new();
    let starts: Vec<_> = (0..3).map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let bombs = Arc::new(AtomicUsize::new(1));
    let middle = ChildSpec::new("middle", counted_flaky(&starts[1], &bombs));
    let middle_addr = middle.addr();
    let sup = Supervisor::new("rest")
        .strategy(Strategy::RestForOne)
        .child(ChildSpec::new("first", counted_quiet(&starts[0])))
        .child(middle)
        .child(ChildSpec::new("last", counted_quiet(&starts[2])))
        .start(&rt)
        .unwrap();
    middle_addr.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| starts[2].load(Ordering::SeqCst) == 2);
    assert_eq!(starts[0].load(Ordering::SeqCst), 1);
    assert_eq!(starts[1].load(Ordering::SeqCst), 2);
    sup.stop();
}

#[test]
fn multibyte_panic_message_at_the_cut_still_restarts() {
    // 239 ASCII bytes then a 2-byte char straddling the 240-byte cut.
    struct Accented {
        bombs: Arc<AtomicUsize>,
    }
    impl Actor for Accented {
        type Msg = ();
        fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
            if self.bombs.swap(0, Ordering::SeqCst) > 0 {
                panic!("{}ñ and more", "x".repeat(239));
            }
            Flow::Continue
        }
    }
    let rt = Runtime::new();
    let bombs = Arc::new(AtomicUsize::new(1));
    let b2 = Arc::clone(&bombs);
    let spec = ChildSpec::new("accented", move || Accented {
        bombs: Arc::clone(&b2),
    });
    let addr = spec.addr();
    let sup = Supervisor::new("utf8").child(spec).start(&rt).unwrap();
    addr.tell(()).unwrap();

    wait_for(|| sup.status().children[0].restarts == 1);
    assert_eq!(
        sup.status().children[0].last_exit,
        Some(ExitReason::Crashed(format!("{}…", "x".repeat(239))))
    );
    sup.stop();
}

#[test]
fn one_for_one_leaves_siblings_running() {
    let rt = Runtime::new();
    let starts_a = Arc::new(AtomicUsize::new(0));
    let bombs = Arc::new(AtomicUsize::new(1));
    let a = ChildSpec::new("a", counted_flaky(&starts_a, &bombs));
    let a_addr = a.addr();
    let sup = Supervisor::new("one")
        .child(a)
        .child(ChildSpec::new("b", || Quiet))
        .start(&rt)
        .unwrap();
    let b_pid = sup.status().children[1].pid;

    a_addr.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| sup.status().children[0].restarts == 1);
    assert_eq!(
        sup.status().children[1].pid,
        b_pid,
        "healthy sibling untouched"
    );
    sup.stop();
}

struct AlwaysBombs;

impl Actor for AlwaysBombs {
    type Msg = ();
    fn started(&mut self, _ctx: &mut Ctx<Self>) {
        panic!("die on start");
    }
    fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }
}

#[test]
fn intensity_exceeded_fails_supervisor_and_stops_children() {
    let rt = Runtime::new();
    let sup = Supervisor::new("doomed")
        .intensity(2, Duration::from_secs(60))
        .child(ChildSpec::new("bystander", || Quiet))
        .child(ChildSpec::new("bomber", || AlwaysBombs))
        .start(&rt)
        .unwrap();
    wait_for(|| sup.status().state == SupervisorState::Failed);
    wait_for(|| rt.stats().actors == 0);
    assert!(sup.status().children.iter().all(|c| c.pid.is_none()));
}

#[test]
fn panicking_factory_on_first_start_fails_start() {
    let rt = Runtime::new();
    let err = Supervisor::new("broken")
        .child(ChildSpec::new("ok", || Quiet))
        .child(ChildSpec::new("bad", || -> Quiet { panic!("no config") }))
        .start(&rt)
        .expect_err("start fails");
    assert_eq!(err.child, "bad");
    assert_eq!(err.reason, "no config");
    // The sibling that did start was stopped again, and the supervisor exited.
    wait_for(|| rt.stats().actors == 0);
}

#[test]
fn panicking_factory_on_restart_counts_toward_intensity() {
    let rt = Runtime::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let s2 = Arc::clone(&starts);
    let bombs = Arc::new(AtomicUsize::new(1));
    let b2 = Arc::clone(&bombs);
    let spec = ChildSpec::new("flaky", move || {
        if s2.fetch_add(1, Ordering::SeqCst) > 0 {
            panic!("factory gave up");
        }
        Flaky {
            bombs: Arc::clone(&b2),
        }
    });
    let flaky = spec.addr();
    let sup = Supervisor::new("refactory")
        .intensity(2, Duration::from_secs(60))
        .child(spec)
        .start(&rt)
        .unwrap();
    flaky.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| sup.status().state == SupervisorState::Failed);
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    assert_eq!(
        sup.status().children[0].last_exit,
        Some(ExitReason::Crashed("factory gave up".to_string()))
    );
}

#[test]
fn backoff_is_a_timer_not_a_sleep() {
    let rt = Runtime::deterministic(1);
    let bombs = Arc::new(AtomicUsize::new(1));
    let starts = Arc::new(AtomicUsize::new(0));
    let spec =
        ChildSpec::new("flaky", counted_flaky(&starts, &bombs)).backoff(Duration::from_secs(10));
    let flaky = spec.addr();
    let sup = Supervisor::new("slow").child(spec).start(&rt).unwrap();
    flaky.tell(FlakyMsg::Boom).unwrap();
    rt.run_until_idle();
    assert_eq!(starts.load(Ordering::SeqCst), 1, "inside the backoff");
    rt.advance(Duration::from_secs(9));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    rt.advance(Duration::from_secs(1));
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    flaky.ask(FlakyMsg::Ping, WAIT).unwrap();
    sup.stop();
}

/// Reports its exit in order.
struct Ordered {
    id: usize,
    log: mpsc::Sender<usize>,
}

impl Actor for Ordered {
    type Msg = ();
    fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }
    fn stopped(&mut self, _reason: &ExitReason, _ctx: &mut Ctx<Self>) {
        self.log.send(self.id).unwrap();
    }
}

#[test]
fn stop_stops_children_in_reverse_order() {
    let rt = Runtime::new();
    let (log_tx, log) = mpsc::channel();
    let mut sup = Supervisor::new("bye");
    for id in 0..4 {
        let log_tx = log_tx.clone();
        sup = sup.child(ChildSpec::new(&format!("c{id}"), move || Ordered {
            id,
            log: log_tx.clone(),
        }));
    }
    let sup = sup.start(&rt).unwrap();
    assert_eq!(rt.stats().actors, 5);
    sup.stop();
    assert_eq!(log.try_iter().collect::<Vec<_>>(), vec![3, 2, 1, 0]);
    assert_eq!(sup.status().state, SupervisorState::Stopped);
    assert_eq!(rt.stats().actors, 0);
}

#[test]
fn nested_supervisor_escalates_when_it_gives_up() {
    let rt = Runtime::new();
    let inner_starts = Arc::new(AtomicUsize::new(0));
    let bombs = Arc::new(AtomicUsize::new(1));
    let flaky: Addr<FlakyMsg> = Addr::new("flaky");
    let (s, b, f) = (Arc::clone(&inner_starts), Arc::clone(&bombs), flaky.clone());
    let sup = Supervisor::new("outer")
        .intensity(5, Duration::from_secs(60))
        .child(ChildSpec::supervisor("inner", move || {
            Supervisor::new("inner")
                .intensity(0, Duration::from_secs(60))
                .child(ChildSpec::new("flaky", counted_flaky(&s, &b)).bind(&f))
        }))
        .start(&rt)
        .unwrap();
    // A nested supervisor starts its own children after `start` returns.
    wait_for(|| flaky.pid().is_some());
    flaky.tell(FlakyMsg::Boom).unwrap();
    // inner gives up at once (intensity 0) and exits abnormally; outer
    // restarts the whole inner tree, which starts a fresh flaky.
    wait_for(|| sup.status().children[0].restarts == 1);
    wait_for(|| inner_starts.load(Ordering::SeqCst) == 2);
    bombs.store(0, Ordering::SeqCst);
    wait_for(|| flaky.ask(FlakyMsg::Ping, WAIT).is_ok());
    assert!(matches!(
        sup.status().children[0].last_exit,
        Some(ExitReason::Error(_))
    ));
    sup.stop();
    wait_for(|| rt.stats().actors == 0);
}

#[test]
fn dynamic_supervisor_adds_restarts_and_forgets_children() {
    let rt = Runtime::new();
    let sup = DynamicSupervisor::new("rooms")
        .max_children(2)
        .start(&rt)
        .unwrap();
    let bombs = Arc::new(AtomicUsize::new(1));
    let starts = Arc::new(AtomicUsize::new(0));
    let room = sup
        .start_child(ChildSpec::new("room-1", counted_flaky(&starts, &bombs)))
        .unwrap();
    let temp = sup
        .start_child(ChildSpec::new("temp", || Quiet).restart(Restart::Temporary))
        .unwrap();
    wait_for(|| room.pid().is_some() && temp.pid().is_some());
    assert!(
        sup.start_child(ChildSpec::new("over", || Quiet))
            .is_some_and(|over| {
                std::thread::sleep(Duration::from_millis(20));
                over.pid().is_none()
            }),
        "max_children refuses the third"
    );

    room.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| starts.load(Ordering::SeqCst) == 2);
    room.ask(FlakyMsg::Ping, WAIT).unwrap();

    temp.current().unwrap().stop();
    wait_for(|| sup.status().children.len() == 1);
    assert_eq!(sup.status().children[0].name, "room-1");
    assert!(
        Supervisor::new("static")
            .start(&rt)
            .unwrap()
            .start_child(ChildSpec::new("x", || Quiet))
            .is_none()
    );
    sup.stop();
}

/// Counts messages per partition.
struct Shard {
    id: usize,
    seen: u64,
}

enum ShardMsg {
    Hit,
    Who(ReplyTo<(usize, u64)>),
}

impl Actor for Shard {
    type Msg = ShardMsg;
    fn handle(&mut self, msg: ShardMsg, _ctx: &mut Ctx<Self>) -> Flow {
        match msg {
            ShardMsg::Hit => self.seen += 1,
            ShardMsg::Who(reply) => reply.reply((self.id, self.seen)),
        }
        Flow::Continue
    }
}

#[test]
fn partitions_route_a_key_to_one_actor() {
    let rt = Runtime::new();
    let parts = PartitionSupervisor::new("shards", 8, |id| Shard { id, seen: 0 })
        .start(&rt)
        .unwrap();
    assert_eq!(parts.len(), 8);
    for _ in 0..10 {
        parts.tell("user:42", ShardMsg::Hit).unwrap();
    }
    let (id, seen) = parts.ask("user:42", ShardMsg::Who, WAIT).unwrap();
    assert_eq!(seen, 10);
    assert_eq!(parts.ask("user:42", ShardMsg::Who, WAIT).unwrap().0, id);
    let spread: std::collections::HashSet<usize> = (0..200)
        .map(|k| parts.ask(&k, ShardMsg::Who, WAIT).unwrap().0)
        .collect();
    assert!(spread.len() > 4, "keys spread over partitions: {spread:?}");
    parts.handle().stop();
}

#[test]
fn start_inside_a_handler_is_refused() {
    struct Starter(mpsc::Sender<Result<(), StartError>>, Runtime);
    impl Actor for Starter {
        type Msg = ();
        fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
            let started = Supervisor::new("inner").start(&self.1).map(|_| ());
            self.0.send(started).unwrap();
            Flow::Continue
        }
    }
    let rt = Runtime::new();
    let (tx, rx) = mpsc::channel();
    rt.spawn(Starter(tx, rt.clone())).tell(()).unwrap();
    assert!(rx.recv_timeout(WAIT).unwrap().is_err());
}
