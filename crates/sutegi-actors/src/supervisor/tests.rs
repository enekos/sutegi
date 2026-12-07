use super::*;
use crate::{Ctx, Flow, ReplyTo};
use std::sync::atomic::AtomicUsize;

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

#[test]
fn permanent_child_restarts_after_crash_with_clean_state() {
    let rt = Runtime::new();
    let bombs = Arc::new(AtomicUsize::new(1));
    let starts = Arc::new(AtomicUsize::new(0));
    let sup = Supervisor::new("s")
        .child(ChildSpec::new("flaky", counted_flaky(&starts, &bombs)))
        .start(&rt)
        .unwrap();

    let first: ActorRef<FlakyMsg> = sup.child_ref("flaky").unwrap();
    first.tell(FlakyMsg::Boom).unwrap();

    wait_for(|| starts.load(Ordering::SeqCst) == 2 && sup.status().children[0].pid.is_some());
    let flaky: ActorRef<FlakyMsg> = sup.child_ref("flaky").unwrap();
    assert_ne!(flaky.pid(), first.pid(), "a restart is a new process");
    flaky
        .ask(FlakyMsg::Ping, WAIT)
        .expect("restarted child answers");

    let child = &sup.status().children[0];
    assert_eq!(child.restarts, 1);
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
    let s2 = Arc::clone(&starts);
    let sup = Supervisor::new("t")
        .child(
            ChildSpec::new("steady", move || {
                s2.fetch_add(1, Ordering::SeqCst);
                Quiet
            })
            .restart(Restart::Transient),
        )
        .start(&rt)
        .unwrap();

    let steady: ActorRef<()> = sup.child_ref("steady").unwrap();
    steady.stop();
    wait_for(|| sup.status().children[0].last_exit == Some(ExitReason::Shutdown));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(sup.status().children[0].restarts, 0);
    assert_eq!(sup.status().children[0].pid, None);
    sup.stop();
}

#[test]
fn one_for_all_restarts_siblings_too() {
    let rt = Runtime::new();
    let starts_a = Arc::new(AtomicUsize::new(0));
    let starts_b = Arc::new(AtomicUsize::new(0));
    let bombs = Arc::new(AtomicUsize::new(1));
    let b2 = Arc::clone(&starts_b);
    let sup = Supervisor::new("all")
        .strategy(Strategy::OneForAll)
        .child(ChildSpec::new("a", counted_flaky(&starts_a, &bombs)))
        .child(ChildSpec::new("b", move || {
            b2.fetch_add(1, Ordering::SeqCst);
            Quiet
        }))
        .start(&rt)
        .unwrap();

    let a: ActorRef<FlakyMsg> = sup.child_ref("a").unwrap();
    a.tell(FlakyMsg::Boom).unwrap();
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
    let starts = [
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ];
    let bombs = Arc::new(AtomicUsize::new(1));
    let quiet = |s: &Arc<AtomicUsize>| {
        let s = Arc::clone(s);
        move || {
            s.fetch_add(1, Ordering::SeqCst);
            Quiet
        }
    };
    let sup = Supervisor::new("rest")
        .strategy(Strategy::RestForOne)
        .child(ChildSpec::new("first", quiet(&starts[0])))
        .child(ChildSpec::new("middle", counted_flaky(&starts[1], &bombs)))
        .child(ChildSpec::new("last", quiet(&starts[2])))
        .start(&rt)
        .unwrap();
    let middle: ActorRef<FlakyMsg> = sup.child_ref("middle").unwrap();
    middle.tell(FlakyMsg::Boom).unwrap();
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
    let sup = Supervisor::new("utf8")
        .child(ChildSpec::new("accented", move || Accented {
            bombs: Arc::clone(&b2),
        }))
        .start(&rt)
        .unwrap();
    let child: ActorRef<()> = sup.child_ref("accented").unwrap();
    child.tell(()).unwrap();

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
    let sup = Supervisor::new("one")
        .child(ChildSpec::new("a", counted_flaky(&starts_a, &bombs)))
        .child(ChildSpec::new("b", || Quiet))
        .start(&rt)
        .unwrap();
    let b_pid = sup.status().children[1].pid;

    let a: ActorRef<FlakyMsg> = sup.child_ref("a").unwrap();
    a.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| sup.status().children[0].restarts == 1);

    assert_eq!(
        sup.status().children[1].pid,
        b_pid,
        "healthy sibling untouched"
    );
    assert_eq!(sup.status().children[1].restarts, 0);
    sup.stop();
}

#[test]
fn intensity_exceeded_fails_supervisor_and_stops_children() {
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
    let rt = Runtime::new();
    let sup = Supervisor::new("doomed")
        .intensity(2, Duration::from_secs(60))
        .child(ChildSpec::new("bomber", || AlwaysBombs))
        .child(ChildSpec::new("bystander", || Quiet))
        .start(&rt)
        .unwrap();
    wait_for(|| sup.status().state == SupervisorState::Failed);
    assert!(sup.status().children.iter().all(|c| c.pid.is_none()));
    wait_for(|| rt.stats().actors == 0);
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
    // The sibling that did start was stopped again.
    wait_for(|| rt.stats().actors == 0);
}

#[test]
fn panicking_factory_on_restart_counts_toward_intensity() {
    let rt = Runtime::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let s2 = Arc::clone(&starts);
    let bombs = Arc::new(AtomicUsize::new(1));
    let b2 = Arc::clone(&bombs);
    let sup = Supervisor::new("refactory")
        .intensity(2, Duration::from_secs(60))
        .child(ChildSpec::new("flaky", move || {
            if s2.fetch_add(1, Ordering::SeqCst) > 0 {
                panic!("factory gave up");
            }
            Flaky {
                bombs: Arc::clone(&b2),
            }
        }))
        .start(&rt)
        .unwrap();
    let flaky: ActorRef<FlakyMsg> = sup.child_ref("flaky").unwrap();
    flaky.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| sup.status().state == SupervisorState::Failed);
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    assert_eq!(
        sup.status().children[0].last_exit,
        Some(ExitReason::Crashed("factory gave up".to_string()))
    );
}

#[test]
fn backoff_delays_the_restart() {
    let rt = Runtime::new();
    let bombs = Arc::new(AtomicUsize::new(1));
    let starts = Arc::new(AtomicUsize::new(0));
    let sup = Supervisor::new("slow")
        .child(
            ChildSpec::new("flaky", counted_flaky(&starts, &bombs))
                .backoff(Duration::from_millis(300)),
        )
        .start(&rt)
        .unwrap();
    let flaky: ActorRef<FlakyMsg> = sup.child_ref("flaky").unwrap();
    let crashed_at = Instant::now();
    flaky.tell(FlakyMsg::Boom).unwrap();
    wait_for(|| starts.load(Ordering::SeqCst) == 2);
    assert!(crashed_at.elapsed() >= Duration::from_millis(300));
    sup.stop();
}

#[test]
fn stop_stops_every_child() {
    let rt = Runtime::new();
    let sup = Supervisor::new("bye")
        .child(ChildSpec::new("a", || Quiet))
        .child(ChildSpec::new("b", || Quiet))
        .start(&rt)
        .unwrap();
    assert_eq!(rt.stats().actors, 2);
    sup.stop();
    assert_eq!(sup.status().state, SupervisorState::Stopped);
    assert_eq!(rt.stats().actors, 0);
}
