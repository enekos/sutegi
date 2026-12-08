//! Actor runtime load harness: the macro numbers the aatxe micro suite can't
//! give — how many actors fit, how fast they spawn, and what a message hop
//! costs once thousands of actors share the machine.
//!
//! ```sh
//! actors-load all                     # every scenario at its default size
//! actors-load spawn [n=2000]          # spawn n idle actors: rate + RSS per actor
//! actors-load pingpong [hops=100000]  # two actors bouncing one message
//! actors-load ring [n=1000] [laps=100]
//! actors-load fanin [producers=8] [per=100000]
//! actors-load ask [n=100000]          # sequential ask round trips
//! actors-load skynet [depth=3]        # 10-ary spawn tree summing leaf ids
//! ```
//!
//! Each scenario prints one line: `scenario key=value ...`. RSS comes from
//! `ps`, so it is an approximation of resident memory, not an allocator count.

use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use sutegi_actors::{Actor, ActorRef, Opts, ReplyTo, TellError, spawn, spawn_opts};

const WAIT: Duration = Duration::from_secs(120);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let num = |i: usize, default: usize| -> usize {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or(default)
    };
    match args.get(1).map(String::as_str).unwrap_or("all") {
        "spawn" => spawn_idle(num(2, 2000)),
        "pingpong" => pingpong(num(2, 100_000)),
        "ring" => ring(num(2, 1000), num(3, 100)),
        "fanin" => fanin(num(2, 8), num(3, 100_000)),
        "ask" => ask(num(2, 100_000)),
        "skynet" => skynet(num(2, 3) as u32),
        "all" => {
            spawn_idle(2000);
            pingpong(100_000);
            ring(1000, 100);
            fanin(8, 100_000);
            ask(100_000);
            skynet(3);
        }
        other => {
            eprintln!("unknown scenario {other:?}; see the module docs");
            std::process::exit(2);
        }
    }
}

fn rss_kb() -> u64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output();
    out.ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn tell_retry<M: Send + 'static>(to: &ActorRef<M>, mut msg: M, make: impl Fn() -> M) {
    loop {
        match to.tell(msg) {
            Ok(()) => return,
            Err(TellError::Full) => {
                thread::yield_now();
                msg = make();
            }
            Err(TellError::Dead) => panic!("actor died mid-benchmark"),
        }
    }
}

struct Idle;

impl Actor for Idle {
    type Msg = ReplyTo<()>;
    fn handle(&mut self, reply: ReplyTo<()>) {
        reply.reply(());
    }
}

fn spawn_idle(n: usize) {
    let before = rss_kb();
    let started = Instant::now();
    let refs: Vec<_> = (0..n)
        .map(|_| spawn_opts(Idle, Opts::new().mailbox(16)))
        .collect();
    for r in &refs {
        r.ask(|reply| reply, WAIT).expect("idle actor answers");
    }
    let elapsed = started.elapsed();
    let after = rss_kb();
    let per_actor = (after.saturating_sub(before) * 1024) / n.max(1) as u64;
    println!(
        "spawn n={n} secs={:.3} per_sec={:.0} rss_delta_kb={} bytes_per_actor={per_actor}",
        elapsed.as_secs_f64(),
        n as f64 / elapsed.as_secs_f64(),
        after.saturating_sub(before),
    );
    drop(refs);
}

enum Ball {
    Peer(ActorRef<Ball>),
    Hit(u64),
}

struct Player {
    peer: Option<ActorRef<Ball>>,
    done: mpsc::Sender<()>,
}

impl Actor for Player {
    type Msg = Ball;
    fn handle(&mut self, msg: Ball) {
        match msg {
            Ball::Peer(peer) => self.peer = Some(peer),
            Ball::Hit(0) => {
                let _ = self.done.send(());
            }
            Ball::Hit(left) => {
                let peer = self.peer.as_ref().expect("peer set before serve");
                tell_retry(peer, Ball::Hit(left - 1), || Ball::Hit(left - 1));
            }
        }
    }
}

fn pingpong(hops: usize) {
    let (done_tx, done_rx) = mpsc::channel();
    let a = spawn(Player {
        peer: None,
        done: done_tx.clone(),
    });
    let b = spawn(Player {
        peer: None,
        done: done_tx,
    });
    a.tell(Ball::Peer(b.clone())).unwrap();
    b.tell(Ball::Peer(a.clone())).unwrap();
    let started = Instant::now();
    a.tell(Ball::Hit(hops as u64)).unwrap();
    done_rx.recv_timeout(WAIT).expect("pingpong finishes");
    let elapsed = started.elapsed();
    println!(
        "pingpong hops={hops} secs={:.3} ns_per_hop={:.0}",
        elapsed.as_secs_f64(),
        elapsed.as_nanos() as f64 / hops as f64,
    );
    a.stop();
    b.stop();
}

enum Token {
    Next(ActorRef<Token>),
    Pass(u64),
}

struct Node {
    next: Option<ActorRef<Token>>,
    done: Option<mpsc::Sender<()>>,
}

impl Actor for Node {
    type Msg = Token;
    fn handle(&mut self, msg: Token) {
        match msg {
            Token::Next(next) => self.next = Some(next),
            Token::Pass(0) => {
                if let Some(done) = &self.done {
                    let _ = done.send(());
                }
            }
            Token::Pass(left) => {
                let next = self.next.as_ref().expect("ring closed before start");
                tell_retry(next, Token::Pass(left - 1), || Token::Pass(left - 1));
            }
        }
    }
}

fn ring(n: usize, laps: usize) {
    let (done_tx, done_rx) = mpsc::channel();
    let nodes: Vec<_> = (0..n)
        .map(|i| {
            spawn(Node {
                next: None,
                done: (i == 0).then(|| done_tx.clone()),
            })
        })
        .collect();
    for (i, node) in nodes.iter().enumerate() {
        node.tell(Token::Next(nodes[(i + 1) % n].clone())).unwrap();
    }
    let hops = (n * laps) as u64;
    let started = Instant::now();
    nodes[0].tell(Token::Pass(hops)).unwrap();
    done_rx.recv_timeout(WAIT).expect("ring finishes");
    let elapsed = started.elapsed();
    println!(
        "ring n={n} laps={laps} secs={:.3} hops_per_sec={:.0}",
        elapsed.as_secs_f64(),
        hops as f64 / elapsed.as_secs_f64(),
    );
    for node in &nodes {
        node.stop();
    }
}

enum Count {
    Add,
    Get(ReplyTo<u64>),
}

struct Counter(u64);

impl Actor for Counter {
    type Msg = Count;
    fn handle(&mut self, msg: Count) {
        match msg {
            Count::Add => self.0 += 1,
            Count::Get(reply) => reply.reply(self.0),
        }
    }
}

fn fanin(producers: usize, per: usize) {
    let counter = spawn(Counter(0));
    let started = Instant::now();
    thread::scope(|scope| {
        for _ in 0..producers {
            let counter = counter.clone();
            scope.spawn(move || {
                for _ in 0..per {
                    tell_retry(&counter, Count::Add, || Count::Add);
                }
            });
        }
    });
    let total = counter.ask(Count::Get, WAIT).expect("counter answers");
    let elapsed = started.elapsed();
    assert_eq!(total, (producers * per) as u64);
    println!(
        "fanin producers={producers} per={per} secs={:.3} msgs_per_sec={:.0}",
        elapsed.as_secs_f64(),
        total as f64 / elapsed.as_secs_f64(),
    );
}

fn ask(n: usize) {
    let counter = spawn(Counter(0));
    let started = Instant::now();
    for _ in 0..n {
        counter.ask(Count::Get, WAIT).expect("counter answers");
    }
    let elapsed = started.elapsed();
    println!(
        "ask n={n} secs={:.3} us_per_ask={:.2}",
        elapsed.as_secs_f64(),
        elapsed.as_micros() as f64 / n as f64,
    );
}

enum Parent {
    Root(mpsc::Sender<u64>),
    Node(ActorRef<Sky>),
}

enum Sky {
    Start {
        me: ActorRef<Sky>,
        parent: Parent,
        level: u32,
        num: u64,
    },
    Sum(u64),
}

struct SkyNode {
    parent: Option<Parent>,
    pending: u32,
    sum: u64,
    me: Option<ActorRef<Sky>>,
}

impl SkyNode {
    fn report(&mut self, total: u64) {
        match self.parent.take() {
            Some(Parent::Root(tx)) => {
                let _ = tx.send(total);
            }
            Some(Parent::Node(parent)) => tell_retry(&parent, Sky::Sum(total), || Sky::Sum(total)),
            None => {}
        }
        if let Some(me) = self.me.take() {
            me.stop();
        }
    }
}

impl Actor for SkyNode {
    type Msg = Sky;
    fn handle(&mut self, msg: Sky) {
        match msg {
            Sky::Start {
                me,
                parent,
                level,
                num,
            } => {
                self.parent = Some(parent);
                self.me = Some(me.clone());
                if level == 0 {
                    self.report(num);
                    return;
                }
                self.pending = 10;
                for i in 0..10u64 {
                    let child = spawn_opts(sky_node(), Opts::new().mailbox(16));
                    child
                        .tell(Sky::Start {
                            me: child.clone(),
                            parent: Parent::Node(me.clone()),
                            level: level - 1,
                            num: num * 10 + i,
                        })
                        .expect("fresh child accepts start");
                }
            }
            Sky::Sum(n) => {
                self.sum += n;
                self.pending -= 1;
                if self.pending == 0 {
                    let total = self.sum;
                    self.report(total);
                }
            }
        }
    }
}

fn sky_node() -> SkyNode {
    SkyNode {
        parent: None,
        pending: 0,
        sum: 0,
        me: None,
    }
}

fn skynet(depth: u32) {
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    let root = spawn_opts(sky_node(), Opts::new().mailbox(16));
    root.tell(Sky::Start {
        me: root.clone(),
        parent: Parent::Root(tx),
        level: depth,
        num: 0,
    })
    .unwrap();
    let sum = rx.recv_timeout(WAIT).expect("skynet finishes");
    let elapsed = started.elapsed();
    let actors: u64 = (0..=depth).map(|d| 10u64.pow(d)).sum();
    let leaves = 10u64.pow(depth);
    assert_eq!(sum, leaves * (leaves - 1) / 2);
    println!(
        "skynet depth={depth} actors={actors} secs={:.3} actors_per_sec={:.0}",
        elapsed.as_secs_f64(),
        actors as f64 / elapsed.as_secs_f64(),
    );
}
