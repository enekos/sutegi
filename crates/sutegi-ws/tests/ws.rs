//! End-to-end reactor tests over real sockets: a raw TCP client speaking
//! masked RFC 6455 frames against an adopted server connection.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sutegi_http::{Method, Request};
use sutegi_ws::{Conn, Handlers, Msg, WsConfig, WsRuntime, broadcast, text_frame};

// ---- client-side wire helpers ----------------------------------------------

fn client_frame(opcode: u8, payload: &[u8], fin: bool) -> Vec<u8> {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut out = vec![if fin { 0x80 } else { 0x00 } | opcode];
    match payload.len() {
        n if n <= 125 => out.push(0x80 | n as u8),
        n if n <= 65535 => {
            out.push(0x80 | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0x80 | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
    out
}

/// Read one server frame (unmasked) off the socket → (opcode, payload).
fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).expect("frame header");
    let opcode = hdr[0] & 0x0F;
    assert_eq!(hdr[1] & 0x80, 0, "server frames must be unmasked");
    let len = match hdr[1] & 0x7F {
        126 => {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).unwrap();
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).unwrap();
            u64::from_be_bytes(b) as usize
        }
        n => n as usize,
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    (opcode, payload)
}

fn upgrade_request() -> Request {
    Request {
        method: Method::Get,
        path: "/ws".into(),
        query: String::new(),
        version: "HTTP/1.1".into(),
        headers: vec![("upgrade".into(), "websocket".into())],
        body: Vec::new(),
        peer: None,
    }
}

/// Bind, adopt one accepted connection into a fresh runtime, return the
/// client socket.
fn connect_pair(handlers: Handlers, cfg: WsConfig) -> (Arc<WsRuntime>, TcpStream) {
    let rt = WsRuntime::start(cfg).expect("runtime");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (server, _) = listener.accept().unwrap();
    rt.adopt(server, Vec::new(), Arc::new(handlers), upgrade_request())
        .expect("adopt");
    (rt, client)
}

fn wait_for<F: Fn() -> bool>(what: &str, cond: F) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn test_config() -> WsConfig {
    WsConfig {
        shards: 1,
        raise_nofile: false,
        ..WsConfig::default()
    }
}

// ---- tests ------------------------------------------------------------------

#[test]
fn echo_roundtrip_and_open_close_callbacks() {
    let opened = Arc::new(AtomicUsize::new(0));
    let closed_code = Arc::new(AtomicU16::new(0));
    let handlers = Handlers {
        on_open: Some(Arc::new({
            let opened = Arc::clone(&opened);
            move |_conn: &Conn, req: &Request| {
                assert_eq!(req.path, "/ws");
                opened.fetch_add(1, Ordering::SeqCst);
            }
        })),
        on_message: Some(Arc::new(|conn: &Conn, msg: Msg| {
            if let Msg::Text(t) = msg {
                conn.send_text(&format!("echo:{t}"));
            }
        })),
        on_close: Some(Arc::new({
            let closed = Arc::clone(&closed_code);
            move |_conn: &Conn, code: u16| closed.store(code, Ordering::SeqCst)
        })),
        ..Handlers::default()
    };
    let (rt, mut client) = connect_pair(handlers, test_config());
    wait_for("open", || opened.load(Ordering::SeqCst) == 1);
    assert_eq!(rt.connections(), 1);

    client
        .write_all(&client_frame(0x1, b"kaixo", true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x1);
    assert_eq!(payload, b"echo:kaixo");

    // Clean close handshake: we send close, server echoes it, socket dies.
    client
        .write_all(&client_frame(0x8, &1000u16.to_be_bytes(), true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x8);
    assert_eq!(&payload[..2], &1000u16.to_be_bytes());

    wait_for("close callback", || {
        closed_code.load(Ordering::SeqCst) == 1000
    });
    wait_for("conn count zero", || rt.connections() == 0);
}

#[test]
fn fragmented_message_reassembles() {
    let handlers = Handlers {
        on_message: Some(Arc::new(|conn: &Conn, msg: Msg| {
            if let Msg::Text(t) = msg {
                conn.send_text(&t);
            }
        })),
        ..Handlers::default()
    };
    let (_rt, mut client) = connect_pair(handlers, test_config());

    client
        .write_all(&client_frame(0x1, b"one ", false))
        .unwrap();
    client
        .write_all(&client_frame(0x0, b"two ", false))
        .unwrap();
    client
        .write_all(&client_frame(0x0, b"three", true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x1);
    assert_eq!(payload, b"one two three");
}

#[test]
fn ping_gets_pong_with_payload() {
    let (_rt, mut client) = connect_pair(Handlers::default(), test_config());
    client
        .write_all(&client_frame(0x9, b"marco", true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0xA);
    assert_eq!(payload, b"marco");
}

#[test]
fn protocol_violation_closes_with_1002() {
    let (_rt, mut client) = connect_pair(Handlers::default(), test_config());
    // Continuation frame with no message in flight.
    client
        .write_all(&client_frame(0x0, b"orphan", true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x8);
    assert_eq!(&payload[..2], &1002u16.to_be_bytes());
}

#[test]
fn invalid_utf8_text_closes_with_1007() {
    let (_rt, mut client) = connect_pair(Handlers::default(), test_config());
    client
        .write_all(&client_frame(0x1, &[0xFF, 0xFE, 0xFD], true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x8);
    assert_eq!(&payload[..2], &1007u16.to_be_bytes());
}

#[test]
fn oversized_frame_closes_with_1009() {
    let cfg = WsConfig {
        max_frame: 1024,
        ..test_config()
    };
    let (_rt, mut client) = connect_pair(Handlers::default(), cfg);
    client
        .write_all(&client_frame(0x2, &vec![0u8; 4096], true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x8);
    assert_eq!(&payload[..2], &1009u16.to_be_bytes());
}

#[test]
fn pipelined_leftover_bytes_are_processed() {
    // Frames that arrived glued to the HTTP upgrade request reach the
    // handler without waiting for new socket activity.
    let handlers = Handlers {
        on_message: Some(Arc::new(|conn: &Conn, msg: Msg| {
            if let Msg::Text(t) = msg {
                conn.send_text(&format!("got:{t}"));
            }
        })),
        ..Handlers::default()
    };
    let rt = WsRuntime::start(test_config()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (server, _) = listener.accept().unwrap();
    rt.adopt(
        server,
        client_frame(0x1, b"early", true),
        Arc::new(handlers),
        upgrade_request(),
    )
    .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x1);
    assert_eq!(payload, b"got:early");
}

#[test]
fn broadcast_shares_one_encoded_frame() {
    let roster: Arc<Mutex<Vec<Conn>>> = Arc::new(Mutex::new(Vec::new()));
    let handlers = Handlers {
        on_open: Some(Arc::new({
            let roster = Arc::clone(&roster);
            move |conn: &Conn, _req: &Request| roster.lock().unwrap().push(conn.clone())
        })),
        ..Handlers::default()
    };
    let rt = WsRuntime::start(WsConfig {
        shards: 2,
        raise_nofile: false,
        ..WsConfig::default()
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handlers = Arc::new(handlers);

    let mut clients = Vec::new();
    for _ in 0..10 {
        let client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        rt.adopt(server, Vec::new(), Arc::clone(&handlers), upgrade_request())
            .unwrap();
        clients.push(client);
    }
    wait_for("all opened", || roster.lock().unwrap().len() == 10);

    let frame = text_frame("fan-out");
    for conn in roster.lock().unwrap().iter() {
        conn.send_shared(&frame);
    }
    for client in &mut clients {
        let (op, payload) = read_frame(client);
        assert_eq!(op, 0x1);
        assert_eq!(payload, b"fan-out");
    }
}

#[test]
fn server_initiated_close_completes_handshake() {
    let roster: Arc<Mutex<Vec<Conn>>> = Arc::new(Mutex::new(Vec::new()));
    let handlers = Handlers {
        on_open: Some(Arc::new({
            let roster = Arc::clone(&roster);
            move |conn: &Conn, _req: &Request| roster.lock().unwrap().push(conn.clone())
        })),
        ..Handlers::default()
    };
    let (rt, mut client) = connect_pair(handlers, test_config());
    wait_for("open", || !roster.lock().unwrap().is_empty());

    roster.lock().unwrap()[0].close(1001, "going away");
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x8);
    assert_eq!(&payload[..2], &1001u16.to_be_bytes());
    assert_eq!(&payload[2..], b"going away");
    // Acknowledge; the server should then drop the socket entirely.
    client
        .write_all(&client_frame(0x8, &1001u16.to_be_bytes(), true))
        .unwrap();
    wait_for("conn gone", || rt.connections() == 0);

    // A stale handle is harmless after the slot is gone.
    roster.lock().unwrap()[0].send_text("into the void");
}

#[test]
fn slow_consumer_is_dropped_at_buffer_cap() {
    let roster: Arc<Mutex<Vec<Conn>>> = Arc::new(Mutex::new(Vec::new()));
    let handlers = Handlers {
        on_open: Some(Arc::new({
            let roster = Arc::clone(&roster);
            move |conn: &Conn, _req: &Request| roster.lock().unwrap().push(conn.clone())
        })),
        ..Handlers::default()
    };
    let cfg = WsConfig {
        max_buffered: 64 * 1024,
        ..test_config()
    };
    let (rt, client) = connect_pair(handlers, cfg);
    wait_for("open", || !roster.lock().unwrap().is_empty());

    // Never read from `client`; pump until the kernel buffers fill and the
    // server-side queue passes the cap.
    let conn = roster.lock().unwrap()[0].clone();
    let chunk = "x".repeat(16 * 1024);
    for _ in 0..200 {
        conn.send_text(&chunk);
        if rt.connections() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    wait_for("slow consumer dropped", || rt.connections() == 0);
    drop(client);
}

#[test]
fn handler_panic_does_not_kill_the_shard() {
    let handlers = Handlers {
        on_message: Some(Arc::new(|conn: &Conn, msg: Msg| {
            if let Msg::Text(t) = msg {
                if t == "boom" {
                    panic!("handler exploded");
                }
                conn.send_text(&format!("ok:{t}"));
            }
        })),
        ..Handlers::default()
    };
    let (_rt, mut client) = connect_pair(handlers, test_config());
    client.write_all(&client_frame(0x1, b"boom", true)).unwrap();
    // The shard survives and keeps serving the same connection.
    client
        .write_all(&client_frame(0x1, b"still here", true))
        .unwrap();
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 0x1);
    assert_eq!(payload, b"ok:still here");
}

/// An upgrade request carrying a source address (`ip:port`), so admission can
/// enforce the per-IP cap.
fn upgrade_request_from(peer: &str) -> Request {
    Request {
        peer: Some(peer.to_string()),
        ..upgrade_request()
    }
}

#[test]
fn broadcast_batches_across_a_shard() {
    // The batched `broadcast` free fn must reach every connection (this is the
    // shard-lock-once fan-out path, distinct from per-conn send_shared).
    let roster: Arc<Mutex<Vec<Conn>>> = Arc::new(Mutex::new(Vec::new()));
    let handlers = Handlers {
        on_open: Some(Arc::new({
            let roster = Arc::clone(&roster);
            move |conn: &Conn, _req: &Request| roster.lock().unwrap().push(conn.clone())
        })),
        ..Handlers::default()
    };
    let rt = WsRuntime::start(WsConfig {
        shards: 2,
        raise_nofile: false,
        ..WsConfig::default()
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handlers = Arc::new(handlers);
    let mut clients = Vec::new();
    for _ in 0..12 {
        let client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        rt.adopt(server, Vec::new(), Arc::clone(&handlers), upgrade_request())
            .unwrap();
        clients.push(client);
    }
    wait_for("all opened", || roster.lock().unwrap().len() == 12);

    let frame = text_frame("all-shards");
    broadcast(roster.lock().unwrap().iter(), &frame);
    for client in &mut clients {
        let (op, payload) = read_frame(client);
        assert_eq!(op, 0x1);
        assert_eq!(payload, b"all-shards");
    }
}

#[test]
fn per_ip_cap_refuses_beyond_limit() {
    let rt = WsRuntime::start(WsConfig {
        shards: 1,
        raise_nofile: false,
        max_connections_per_ip: 2,
        ..WsConfig::default()
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handlers = Arc::new(Handlers::default());

    // Keep the client sockets alive: dropping one would tear the connection
    // down and release its reservation, hiding the cap.
    let mut clients = Vec::new();
    let mut adopt_from = |peer: &str| {
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        let r = rt.adopt(
            server,
            Vec::new(),
            Arc::clone(&handlers),
            upgrade_request_from(peer),
        );
        clients.push(client);
        r
    };

    // Two from the same IP are admitted; the third is refused.
    assert!(adopt_from("10.0.0.1:1000").is_ok());
    assert!(adopt_from("10.0.0.1:1001").is_ok());
    assert!(adopt_from("10.0.0.1:1002").is_err());
    // A different IP is unaffected.
    assert!(adopt_from("10.0.0.2:1000").is_ok());
}

#[test]
fn global_cap_reserved_before_adopt() {
    let rt = WsRuntime::start(WsConfig {
        shards: 1,
        raise_nofile: false,
        max_connections: 1,
        ..WsConfig::default()
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handlers = Arc::new(Handlers::default());
    let mut clients = Vec::new();
    let mut adopt = || {
        let c = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        let r = rt.adopt(server, Vec::new(), Arc::clone(&handlers), upgrade_request());
        clients.push(c);
        r
    };
    // The reservation is synchronous with adopt, so the cap is exact — no
    // dependence on shard-drain timing.
    assert!(adopt().is_ok());
    assert!(adopt().is_err());
}

#[test]
fn frame_cap_does_not_drop_frames() {
    // Far more frames than FRAMES_PER_WAKE (256) in one burst: the shard
    // parks the connection mid-parse and resumes it, so every frame is still
    // delivered — nothing is lost to the fairness cap.
    let count = Arc::new(AtomicUsize::new(0));
    let handlers = Handlers {
        on_message: Some(Arc::new({
            let count = Arc::clone(&count);
            move |_conn: &Conn, _msg: Msg| {
                count.fetch_add(1, Ordering::SeqCst);
            }
        })),
        ..Handlers::default()
    };
    let (_rt, mut client) = connect_pair(handlers, test_config());
    let n = 1000;
    let mut burst = Vec::new();
    for i in 0..n {
        burst.extend_from_slice(&client_frame(0x1, format!("f{i}").as_bytes(), true));
    }
    client.write_all(&burst).unwrap();
    wait_for("all frames processed", || count.load(Ordering::SeqCst) == n);
}

#[test]
fn stale_handle_never_reaches_the_next_occupant_of_its_slot() {
    // A connects (token 0); the app keeps its Conn. A leaves, the shard's
    // sweep reclaims the free slab tail, B connects and lands on token 0
    // again. A send through A's stale handle must not reach B.
    let opened: Arc<Mutex<Vec<Conn>>> = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicUsize::new(0));
    let handlers = Arc::new(Handlers {
        on_open: Some(Arc::new({
            let opened = Arc::clone(&opened);
            move |conn: &Conn, _req: &Request| opened.lock().unwrap().push(conn.clone())
        })),
        on_close: Some(Arc::new({
            let closed = Arc::clone(&closed);
            move |_conn: &Conn, _code: u16| {
                closed.fetch_add(1, Ordering::SeqCst);
            }
        })),
        ..Handlers::default()
    });
    let rt = WsRuntime::start(test_config()).expect("runtime");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let connect = || {
        let client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        rt.adopt(server, Vec::new(), Arc::clone(&handlers), upgrade_request())
            .expect("adopt");
        client
    };

    let client_a = connect();
    wait_for("A open", || opened.lock().unwrap().len() == 1);
    let stale = opened.lock().unwrap()[0].clone();
    drop(client_a);
    wait_for("A close", || closed.load(Ordering::SeqCst) == 1);
    // The sweep (which reclaims the slab tail) runs once a second.
    std::thread::sleep(Duration::from_millis(2200));

    let mut client_b = connect();
    wait_for("B open", || opened.lock().unwrap().len() == 2);
    let fresh = opened.lock().unwrap()[1].clone();
    assert_ne!(stale.id(), fresh.id());

    // Both commands go through the same shard inbox, in order: if the stale
    // send leaked, B would read it first.
    stale.send_text("leaked");
    stale.close(1000, "");
    fresh.send_text("mine");
    let (op, payload) = read_frame(&mut client_b);
    assert_eq!(op, 0x1);
    assert_eq!(payload, b"mine");
    broadcast([&stale], &text_frame("leaked"));
    fresh.send_text("still-mine");
    let (_, payload) = read_frame(&mut client_b);
    assert_eq!(payload, b"still-mine");
}

#[test]
fn fallible_sends_bound_inbox_and_release_reservations() {
    use sutegi_ws::SendStatus;
    let (tx, rx) = std::sync::mpsc::channel();
    let handlers = Handlers {
        on_open: Some(Arc::new(move |conn, _| {
            let first = conn.try_send_text("hello");
            let second = conn.try_send_text("again");
            tx.send((conn.clone(), first, second, conn.buffered_bytes()))
                .unwrap();
        })),
        ..Handlers::default()
    };
    let (rt, mut client) = connect_pair(
        handlers,
        WsConfig {
            max_pending_commands: 1,
            max_pending_bytes: 32,
            ..test_config()
        },
    );
    let (conn, first, second, bytes) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        (first, second, bytes),
        (SendStatus::Queued, SendStatus::Full, 7)
    );
    assert_eq!(read_frame(&mut client).1, b"hello");
    wait_for("reservation release", || conn.buffered_bytes() == 0);
    assert_eq!(rt.stats().rejected_sends, 1);
    drop(client);
    wait_for("closed handle", || conn.is_closed());
    assert_eq!(conn.try_send_text("late"), SendStatus::Closed);
}

#[test]
fn graceful_close_is_accepted_by_a_full_inbox_and_follows_queued_frames() {
    use sutegi_ws::SendStatus;
    let (tx, rx) = std::sync::mpsc::channel();
    let handlers = Handlers {
        on_open: Some(Arc::new(move |conn, _| {
            let first = conn.try_send_text("123456"); // eight encoded bytes
            let second = conn.try_send_text("x");
            conn.close(1000, "bye");
            conn.close(1000, "duplicate");
            tx.send((conn.clone(), first, second)).unwrap();
        })),
        ..Handlers::default()
    };
    let (rt, mut client) = connect_pair(
        handlers,
        WsConfig {
            max_pending_bytes: 8,
            ..test_config()
        },
    );
    let (conn, first, second) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!((first, second), (SendStatus::Queued, SendStatus::Full));
    assert_eq!(read_frame(&mut client), (1, b"123456".to_vec()));
    let (opcode, payload) = read_frame(&mut client);
    assert_eq!(opcode, 8);
    assert_eq!(&payload[..2], &1000u16.to_be_bytes());
    client
        .write_all(&client_frame(8, &1000u16.to_be_bytes(), true))
        .unwrap();
    wait_for("close", || rt.connections() == 0);
    wait_for("released reservation", || conn.buffered_bytes() == 0);
}

#[test]
fn overload_close_jumps_ahead_of_the_backlog_it_caused() {
    let (tx, rx) = std::sync::mpsc::channel();
    let handlers = Handlers {
        on_open: Some(Arc::new(move |conn, _| {
            conn.send_text("123456"); // fills the eight-byte inbox
            conn.send_text("x"); // overload: 1013
            tx.send(conn.clone()).unwrap();
        })),
        ..Handlers::default()
    };
    let (rt, mut client) = connect_pair(
        handlers,
        WsConfig {
            max_pending_bytes: 8,
            ..test_config()
        },
    );
    let conn = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (opcode, payload) = read_frame(&mut client);
    assert_eq!(opcode, 8);
    assert_eq!(&payload[..2], &1013u16.to_be_bytes());
    client
        .write_all(&client_frame(8, &1013u16.to_be_bytes(), true))
        .unwrap();
    wait_for("close", || rt.connections() == 0);
    wait_for("discarded reservation", || conn.buffered_bytes() == 0);
}

#[test]
fn dispatched_handler_does_not_block_reactor_or_other_connections() {
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let closed = Arc::new(AtomicUsize::new(0));
    let handlers = Handlers {
        on_message: Some(Arc::new({
            let gate = gate.clone();
            move |conn, msg| {
                if let Msg::Text(text) = msg {
                    if text == "block" {
                        started_tx.send(()).unwrap();
                        let (lock, wake) = &*gate;
                        let mut ready = lock.lock().unwrap();
                        while !*ready {
                            ready = wake.wait(ready).unwrap();
                        }
                    }
                    conn.send_text(&text);
                }
            }
        })),
        on_close: Some(Arc::new({
            let closed = closed.clone();
            move |_, _| {
                closed.fetch_add(1, Ordering::SeqCst);
            }
        })),
        ..Handlers::default()
    }
    .dispatched(sutegi_ws::DispatchConfig {
        workers: 2,
        ..Default::default()
    })
    .unwrap();
    let (rt, mut a) = connect_pair(handlers.clone(), test_config());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut b = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    rt.adopt(
        listener.accept().unwrap().0,
        vec![],
        Arc::new(handlers),
        upgrade_request(),
    )
    .unwrap();
    a.write_all(&client_frame(1, b"block", true)).unwrap();
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    b.write_all(&client_frame(1, b"responsive", true)).unwrap();
    assert_eq!(read_frame(&mut b).1, b"responsive");
    // Even this connection's ping stays on the reactor, despite its blocked callback.
    a.write_all(&client_frame(9, b"ping", true)).unwrap();
    assert_eq!(read_frame(&mut a), (10, b"ping".to_vec()));
    a.write_all(&client_frame(1, b"cancel-me", true)).unwrap();
    drop(a);
    wait_for("transport removed", || rt.connections() == 1);
    {
        let (lock, wake) = &*gate;
        *lock.lock().unwrap() = true;
        wake.notify_all();
    }
    wait_for("ordered close callback", || {
        closed.load(Ordering::SeqCst) == 1
    });
}

#[test]
fn dispatch_overload_closes_and_cleans_up_once() {
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let closed = Arc::new(AtomicUsize::new(0));
    let handlers = Handlers {
        on_open: Some(Arc::new({
            let gate = gate.clone();
            move |_, _| {
                tx.send(()).unwrap();
                let (lock, wake) = &*gate;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = wake.wait(ready).unwrap();
                }
            }
        })),
        on_close: Some(Arc::new({
            let closed = closed.clone();
            move |_, _| {
                closed.fetch_add(1, Ordering::SeqCst);
            }
        })),
        ..Handlers::default()
    }
    .dispatched(sutegi_ws::DispatchConfig {
        workers: 1,
        max_pending_per_connection: 1,
        ..Default::default()
    })
    .unwrap();
    let (rt, mut client) = connect_pair(handlers, test_config());
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    client.write_all(&client_frame(1, b"one", true)).unwrap();
    client.write_all(&client_frame(1, b"two", true)).unwrap();
    assert_eq!(&read_frame(&mut client).1[..2], &1013u16.to_be_bytes());
    drop(client);
    wait_for("transport removed", || rt.connections() == 0);
    {
        let (lock, wake) = &*gate;
        *lock.lock().unwrap() = true;
        wake.notify_all();
    }
    wait_for("cleanup", || closed.load(Ordering::SeqCst) == 1);
}

#[test]
fn draining_preserves_existing_socket_until_deadline_then_cleans_up() {
    let closed = Arc::new(AtomicUsize::new(0));
    let handlers = Handlers {
        on_message: Some(Arc::new(|conn, msg| {
            if let Msg::Text(text) = msg {
                conn.send_text(&text);
            }
        })),
        on_close: Some(Arc::new({
            let closed = closed.clone();
            move |_, _| {
                closed.fetch_add(1, Ordering::SeqCst);
            }
        })),
        ..Handlers::default()
    };
    let (rt, mut client) = connect_pair(handlers, test_config());
    wait_for("adoption", || rt.connections() == 1);
    rt.lifecycle().drain(Duration::from_millis(150));
    assert_eq!(rt.lifecycle().phase(), sutegi_http::Phase::Draining);
    client
        .write_all(&client_frame(1, b"still live", true))
        .unwrap();
    assert_eq!(read_frame(&mut client).1, b"still live");
    let (op, payload) = read_frame(&mut client);
    assert_eq!(op, 8);
    assert_eq!(&payload[..2], &1001u16.to_be_bytes());
    wait_for("runtime stopped", || {
        rt.connections() == 0 && closed.load(Ordering::SeqCst) == 1
    });
    assert_eq!(rt.lifecycle().phase(), sutegi_http::Phase::Stopped);
}

#[test]
fn pings_are_not_answered_once_the_server_is_closing() {
    let handlers = Handlers {
        on_open: Some(Arc::new(|conn: &Conn, _req: &Request| {
            conn.close(1000, "bye")
        })),
        ..Handlers::default()
    };
    let (_rt, mut client) = connect_pair(handlers, test_config());
    let (op, _) = read_frame(&mut client);
    assert_eq!(op, 0x8);
    // RFC 6455 §5.5.1: after sending a Close the endpoint sends no more data.
    client.write_all(&client_frame(0x9, b"late", true)).unwrap();
    client
        .write_all(&client_frame(0x8, &1000u16.to_be_bytes(), true))
        .unwrap();
    let mut rest = Vec::new();
    let _ = client.read_to_end(&mut rest);
    assert!(rest.is_empty(), "server wrote {rest:?} after its close");
}

#[test]
fn message_over_max_message_closes_with_1009_even_unfragmented() {
    for fin in [true, false] {
        let delivered = Arc::new(AtomicUsize::new(0));
        let handlers = Handlers {
            on_message: Some(Arc::new({
                let delivered = Arc::clone(&delivered);
                move |_c: &Conn, _m: Msg| {
                    delivered.fetch_add(1, Ordering::SeqCst);
                }
            })),
            ..Handlers::default()
        };
        let cfg = WsConfig {
            max_frame: 4096,
            max_message: 1024,
            ..test_config()
        };
        let (_rt, mut client) = connect_pair(handlers, cfg);
        client
            .write_all(&client_frame(0x2, &vec![7u8; 2000], fin))
            .unwrap();
        client
            .write_all(&client_frame(0x9, b"after", true))
            .unwrap();
        let (op, payload) = read_frame(&mut client);
        assert_eq!(op, 0x8, "fin={fin}");
        assert_eq!(&payload[..2], &1009u16.to_be_bytes());
        assert_eq!(delivered.load(Ordering::SeqCst), 0);
    }
}
