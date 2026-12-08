//! sutegi performance benchmarks, driven by the aatxe statistical microbench
//! SDK (adaptive sampling, CV-gated, emits an aatxe RunReport on stdout).
//!
//! Covers the real hot paths — JSON codec, HTTP/1.1 request parsing, routing,
//! ORM query building, validation, real SQLite ops — plus **full end-to-end
//! requests** over a live TCP socket, both connection-per-request and
//! keep-alive (10 requests over one connection, reconnecting whenever the
//! server closes — so the same bench name measures honestly before and after
//! keep-alive support lands).
//!
//! Postgres benches run only when `SUTEGI_PG_TEST_URL` is set (same contract
//! as the integration tests), so the suite stays runnable without a database.
//!
//! ```text
//! cargo run --release --bin sutegi-bench            # emits RunReport JSON
//! cargo run --release --bin sutegi-bench | jq .     # pretty
//! ```

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::Duration;

use aatxe_bench::{Suite, bench, keep};

use sutegi::http::{Limits, Method, Response, parse_request, write_response};
use sutegi::json::Json;
use sutegi::orm::db::Db;
use sutegi::orm::{QueryBuilder, UpdateBuilder, Value};
use sutegi::prelude::*;
use sutegi::validate::{Rule, Ruleset, validate_schema};
use sutegi::ws::accept_key;
use sutegi::ws::protocol::{Opcode, decode_frame, encode_frame};

const ADDR: &str = "127.0.0.1:18099";

fn main() {
    // Spin up a real sutegi server for the end-to-end benches.
    spawn_server();
    wait_ready();

    let mut suite = Suite::new("sutegi");

    // --- JSON codec ---
    let doc = r#"{"name":"sutegi","tags":["a","b","c"],"nested":{"x":1,"y":2.5,"ok":true},"items":[1,2,3,4,5,6,7,8]}"#;
    bench(&mut suite, "json_parse", || {
        keep(Json::parse(doc).unwrap());
    });
    let value = Json::parse(doc).unwrap();
    bench(&mut suite, "json_serialize", || {
        keep(value.to_string());
    });
    bench(&mut suite, "json_pretty", || {
        keep(value.to_pretty());
    });

    // Integer-heavy payload (an id list + paging envelope): isolates the
    // integer path of the serializer from string escaping.
    let ids = Json::parse(&format!(
        "{{\"total\":12345,\"page\":7,\"ids\":[{}]}}",
        (100_000..100_064)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    ))
    .unwrap();
    bench(&mut suite, "json_serialize_ints", || {
        keep(ids.to_string());
    });

    // --- HTTP/1.1 response head + small body, into a reused buffer ---
    let mut sink: Vec<u8> = Vec::with_capacity(1024);
    bench(&mut suite, "http_write_response", || {
        sink.clear();
        let resp = Response::new(200)
            .with_header("content-type", "application/json")
            .with_header("x-request-id", "a1b2c3d400000001")
            .with_body(&br#"{"ok":true}"#[..]);
        write_response(&mut sink, resp, true).unwrap();
        keep(sink.len());
    });

    // --- HTTP/1.1 request parsing ---
    let raw = b"GET /users/42?page=2 HTTP/1.1\r\nHost: localhost\r\nUser-Agent: bench\r\nAccept: */*\r\n\r\n";
    let limits = Limits::default();
    bench(&mut suite, "http_parse_request", || {
        let mut reader = BufReader::new(&raw[..]);
        keep(parse_request(&mut reader, &limits).unwrap());
    });

    // --- Router: match the last of 100 registered routes, in-process ---
    let svc = routing_app(100).service();
    bench(&mut suite, "route_match_100", || {
        keep(svc(bench_request(Method::Get, "/bench99/12345")));
    });

    // --- ORM query builder (parameterized SQL emission) ---
    bench(&mut suite, "query_builder", || {
        let built = QueryBuilder::table("todos")
            .select(&["id", "title", "done"])
            .filter("done", "=", Value::Bool(false))
            .filter_in("id", vec![Value::Int(1), Value::Int(2), Value::Int(3)])
            .order_by("id", true)
            .limit(20)
            .offset(40)
            .build()
            .unwrap();
        keep(built);
    });

    // --- `?` → `$n` placeholder rewrite (every Postgres query goes through it) ---
    #[cfg(feature = "postgres")]
    {
        let sql = QueryBuilder::table("events")
            .filter("kind", "=", Value::Text("x".into()))
            .filter_in("id", (0..12).map(Value::Int).collect())
            .limit(20)
            .build()
            .unwrap()
            .0;
        bench(&mut suite, "pg_placeholders", || {
            keep(sutegi::orm::pg::to_pg_placeholders(&sql));
        });
    }

    // --- ORM update-builder emission ---
    bench(&mut suite, "update_builder", || {
        let built = UpdateBuilder::table("todos")
            .set("title", Value::Text("new".into()))
            .set("done", Value::Bool(true))
            .filter("id", "=", Value::Int(5))
            .build()
            .unwrap();
        keep(built);
    });

    // --- ORM count-query emission ---
    let count_qb = QueryBuilder::table("todos")
        .join("users", "users.id", "todos.user_id")
        .filter("done", "=", Value::Bool(false));
    bench(&mut suite, "count_builder", || {
        keep(count_qb.build_count().unwrap());
    });

    // --- ORM wide builder: stresses the per-setter identifier/operator
    // validation added by the injection guard (~16 identifier + 3 operator
    // checks per build), so the guard's cost is visible under load. ---
    bench(&mut suite, "query_builder_wide", || {
        let built = QueryBuilder::table("events")
            .select(&[
                "id",
                "user_id",
                "kind",
                "payload",
                "created_at",
                "updated_at",
                "status",
                "source",
                "ip",
                "note",
            ])
            .filter("status", "=", Value::Text("active".into()))
            .filter("kind", "!=", Value::Text("noise".into()))
            .filter_in("source", vec![Value::Int(1), Value::Int(2), Value::Int(3)])
            .order_by("created_at", true)
            .order_by("id", true)
            .limit(50)
            .build()
            .unwrap();
        keep(built);
    });

    // --- Validation (Ruleset) ---
    let rules = Ruleset::new()
        .field(
            "title",
            &[
                Rule::Required,
                Rule::Str,
                Rule::MinLen(1),
                Rule::MaxLen(200),
            ],
        )
        .field("email", &[Rule::Required, Rule::Email]);
    let body = Json::parse(r#"{"title":"ship sutegi","email":"a@b.com"}"#).unwrap();
    bench(&mut suite, "validate_ruleset", || {
        keep(rules.validate(&body).is_ok());
    });

    // --- Validation (JSON Schema subset — the AI tool-arg path) ---
    let arg_schema = Json::parse(
        r#"{"type":"object","required":["title"],"properties":{"title":{"type":"string","minLength":1},"count":{"type":"integer","minimum":0}}}"#,
    )
    .unwrap();
    let args = Json::parse(r#"{"title":"ship sutegi","count":3}"#).unwrap();
    bench(&mut suite, "validate_schema", || {
        keep(validate_schema(&arg_schema, &args).is_ok());
    });

    // --- Real SQLite operations (in-memory) ---
    {
        let db = Db::memory().unwrap();
        db.execute(
            "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL, done BOOLEAN NOT NULL)",
            &[],
        )
        .unwrap();
        bench(&mut suite, "sqlite_insert", || {
            keep(
                db.insert(
                    "todos",
                    &[
                        ("title", Value::Text("x".into())),
                        ("done", Value::Bool(false)),
                    ],
                    "id",
                )
                .unwrap(),
            );
        });
        let select = QueryBuilder::table("todos")
            .select(&["id", "title", "done"])
            .limit(20);
        bench(&mut suite, "sqlite_select_20", || {
            keep(db.select(&select).unwrap());
        });
        // Count a fixed-size table: counting `todos` would scan however many
        // rows the adaptive insert bench happened to leave behind.
        db.execute(
            "CREATE TABLE todos_fixed (id INTEGER PRIMARY KEY, title TEXT NOT NULL, done BOOLEAN NOT NULL)",
            &[],
        )
        .unwrap();
        for i in 0..100 {
            db.insert(
                "todos_fixed",
                &[
                    ("title", Value::Text(format!("t{i}"))),
                    ("done", Value::Bool(i % 2 == 0)),
                ],
                "id",
            )
            .unwrap();
        }
        let count_q = QueryBuilder::table("todos_fixed").filter("done", "=", Value::Bool(false));
        bench(&mut suite, "sqlite_count", || {
            keep(db.count(&count_q).unwrap());
        });
    }

    // --- Real Postgres operations (opt-in: SUTEGI_PG_TEST_URL) ---
    #[cfg(feature = "postgres")]
    if let Ok(url) = std::env::var("SUTEGI_PG_TEST_URL") {
        use sutegi::orm::pg::Pg;
        let pg = Pg::connect(&url, 2).expect("pg connect");
        pg.execute("DROP TABLE IF EXISTS bench_todos", &[]).unwrap();
        pg.execute(
            "CREATE TABLE bench_todos (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, done BOOLEAN NOT NULL)",
            &[],
        )
        .unwrap();
        bench(&mut suite, "pg_insert", || {
            keep(
                pg.insert(
                    "bench_todos",
                    &[
                        ("title", Value::Text("x".into())),
                        ("done", Value::Bool(false)),
                    ],
                    "id",
                )
                .unwrap(),
            );
        });
        let select = QueryBuilder::table("bench_todos")
            .select(&["id", "title", "done"])
            .limit(20);
        bench(&mut suite, "pg_select_20", || {
            keep(pg.select(&select).unwrap());
        });
        // Fixed-size table for count, for the same reason as sqlite_count.
        pg.execute("DROP TABLE IF EXISTS bench_todos_fixed", &[])
            .unwrap();
        pg.execute(
            "CREATE TABLE bench_todos_fixed (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, done BOOLEAN NOT NULL)",
            &[],
        )
        .unwrap();
        for i in 0..100 {
            pg.insert(
                "bench_todos_fixed",
                &[
                    ("title", Value::Text(format!("t{i}"))),
                    ("done", Value::Bool(i % 2 == 0)),
                ],
                "id",
            )
            .unwrap();
        }
        let count_q =
            QueryBuilder::table("bench_todos_fixed").filter("done", "=", Value::Bool(false));
        bench(&mut suite, "pg_count", || {
            keep(pg.count(&count_q).unwrap());
        });
        pg.execute("DROP TABLE IF EXISTS bench_todos", &[]).unwrap();
        pg.execute("DROP TABLE IF EXISTS bench_todos_fixed", &[])
            .unwrap();
    } else {
        eprintln!("skipping pg_* benches: SUTEGI_PG_TEST_URL not set");
    }

    // --- End-to-end over a live TCP socket ---
    bench(&mut suite, "e2e_request", || {
        keep(http_get("/bench"));
    });
    bench(&mut suite, "e2e_keepalive_10", || {
        keep(http_get_10_reusing_connection("/bench"));
    });
    bench(&mut suite, "e2e_introspect", || {
        keep(http_get("/__introspect"));
    });
    bench(&mut suite, "e2e_post_echo", || {
        keep(http_post("/echo", r#"{"x":1}"#));
    });
    bench(&mut suite, "e2e_tool_call", || {
        keep(http_post("/__tools/echo", r#"{"msg":"hi"}"#));
    });

    // --- WebSockets: RFC 6455 codec (pure) + full reactor round-trip ---
    let small = masked_ws_frame(0x1, b"hello sutegi ws bench!");
    bench(&mut suite, "ws_decode_small", || {
        keep(decode_frame(&small, 1 << 20).unwrap().unwrap());
    });
    // 16 KiB frame: dominated by the u64-chunk unmask, i.e. memory speed.
    let big = masked_ws_frame(0x2, &vec![0xA7u8; 16 * 1024]);
    bench(&mut suite, "ws_decode_16k", || {
        keep(decode_frame(&big, 1 << 20).unwrap().unwrap());
    });
    bench(&mut suite, "ws_encode_small", || {
        keep(encode_frame(Opcode::Text, b"hello sutegi ws bench!", true));
    });
    bench(&mut suite, "ws_accept_key", || {
        keep(accept_key("dGhlIHNhbXBsZSBub25jZQ=="));
    });
    // Full path: masked frame over a live upgraded socket -> HTTP-detached
    // reactor shard -> decode -> handler -> encode -> write -> read echo.
    // One persistent connection, reused across iterations.
    {
        let mut ws = ws_connect("/ws");
        let payload = b"ping-round-trip";
        let frame = masked_ws_frame(0x1, payload);
        let mut echo = vec![0u8; 2 + payload.len()];
        bench(&mut suite, "e2e_ws_echo", move || {
            ws.write_all(&frame).unwrap();
            ws.read_exact(&mut echo).unwrap();
            keep(echo[0]);
        });
    }

    actor_benches(&mut suite);

    suite.emit_stdout();
}

/// A masked (client-side) WebSocket frame, as a browser would put on the wire.
fn masked_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut out = vec![0x80 | opcode];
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

/// Open a WebSocket against the bench server: TCP connect + RFC 6455 upgrade.
fn ws_connect(path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(ADDR).expect("ws connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: bench\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .unwrap();
    // Read the 101 head byte-wise up to the blank line (no over-read).
    let mut last4 = [0u8; 4];
    let mut b = [0u8; 1];
    loop {
        stream.read_exact(&mut b).expect("ws handshake head");
        last4.rotate_left(1);
        last4[3] = b[0];
        if &last4 == b"\r\n\r\n" {
            return stream;
        }
    }
}

/// An app with `n` distinct parameterized routes, for router benches.
fn routing_app(n: usize) -> App {
    let mut app = App::new("route-bench");
    for i in 0..n {
        app = app.get(
            &format!("/bench{i}/:id"),
            "route-match bench endpoint",
            |c| text(200, c.param("id").unwrap_or("")),
        );
    }
    app
}

/// A synthetic in-process request for service-closure benches.
fn bench_request(method: Method, path: &str) -> Request {
    Request {
        method,
        path: path.to_string(),
        query: String::new(),
        version: "HTTP/1.1".to_string(),
        headers: vec![("host".to_string(), "localhost".to_string())],
        body: Vec::new(),
        peer: None,
    }
}

/// Start a sutegi server on ADDR in a background thread.
fn spawn_server() {
    thread::spawn(|| {
        // ops_public: the e2e_introspect / e2e_tool_call benches measure the
        // real ops endpoints, not the closed-by-default 403.
        let app = App::new("bench-server")
            .ops_public()
            .get("/bench", "Bench endpoint", |_c| text(200, "ok"))
            .post("/echo", "Echo a JSON body back", |c| {
                let body = c.json()?;
                Ok::<_, Error>(json(200, &body))
            })
            // An echo tool so e2e_tool_call exercises the AI invoke + validate path.
            // WS echo endpoint for the e2e_ws_echo reactor round-trip bench.
            .ws(
                "/ws",
                "Echo socket for ws benches.",
                Ws::new().on_message(|conn: &Conn, msg: Msg| {
                    if let Msg::Text(t) = msg {
                        conn.send_text(&t);
                    }
                }),
            )
            .tool(
                "echo",
                "Echo a message back.",
                schema::object(vec![("msg", schema::string("text to echo"))], &["msg"]),
                |_ctx, args| {
                    Ok(Json::obj(vec![(
                        "echo",
                        Json::str(args.get("msg").and_then(Json::as_str).unwrap_or("")),
                    )]))
                },
            );
        let _ = app.run(ADDR);
    });
}

/// Block until the server accepts connections (or give up after ~2s).
fn wait_ready() {
    for _ in 0..200 {
        if TcpStream::connect(ADDR).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    eprintln!("warning: bench server did not become ready");
}

/// One full HTTP/1.1 round-trip (connection-per-request).
fn http_get(path: &str) -> usize {
    let mut stream = TcpStream::connect(ADDR).expect("connect");
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        path
    );
    stream.write_all(req.as_bytes()).expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read");
    buf.len()
}

/// Ten GETs that *try* to reuse one connection: each response is framed by
/// content-length, and the client reconnects whenever the server signals (or
/// enforces) connection-close. Before keep-alive support this degenerates to
/// ten connects; after, it's one — the same bench measures both worlds.
fn http_get_10_reusing_connection(path: &str) -> usize {
    let mut total = 0;
    let mut conn: Option<BufReader<TcpStream>> = None;
    for _ in 0..10 {
        let mut reader = match conn.take() {
            Some(r) => r,
            None => BufReader::new(TcpStream::connect(ADDR).expect("connect")),
        };
        let req = format!("GET {} HTTP/1.1\r\nHost: localhost\r\n\r\n", path);
        reader.get_mut().write_all(req.as_bytes()).expect("write");

        // Read the status line + headers.
        let mut content_length = 0usize;
        let mut close = false;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).expect("read headers") == 0 {
                panic!("connection closed mid-response");
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let lower = l.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
            if lower.starts_with("connection:") && lower.contains("close") {
                close = true;
            }
            total += l.len();
        }

        // Read the body by content-length.
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).expect("read body");
        total += body.len();

        if !close {
            conn = Some(reader);
        }
    }
    total
}

/// One full HTTP/1.1 POST round-trip with a JSON body.
fn http_post(path: &str, body: &str) -> usize {
    let mut stream = TcpStream::connect(ADDR).expect("connect");
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        path,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read");
    buf.len()
}

// --- Actors: one hop, a burst, a round trip, a spawn. Per-iteration work is
// fixed so the same names compare across runtime rewrites. ---

enum ActorBenchMsg {
    Add,
    Get(sutegi::actors::ReplyTo<u64>),
    Hit(u32, std::sync::mpsc::Sender<()>),
    Peer(sutegi::actors::ActorRef<ActorBenchMsg>),
}

struct ActorBench {
    n: u64,
    peer: Option<sutegi::actors::ActorRef<ActorBenchMsg>>,
}

impl sutegi::actors::Actor for ActorBench {
    type Msg = ActorBenchMsg;
    fn handle(
        &mut self,
        msg: ActorBenchMsg,
        _ctx: &mut sutegi::actors::Ctx<Self>,
    ) -> sutegi::actors::Flow {
        match msg {
            ActorBenchMsg::Add => self.n += 1,
            ActorBenchMsg::Get(reply) => reply.reply(self.n),
            ActorBenchMsg::Peer(peer) => self.peer = Some(peer),
            ActorBenchMsg::Hit(0, done) => done.send(()).unwrap(),
            ActorBenchMsg::Hit(left, done) => {
                let peer = self.peer.as_ref().unwrap();
                peer.tell(ActorBenchMsg::Hit(left - 1, done)).unwrap();
            }
        }
        sutegi::actors::Flow::Continue
    }
}

fn actor_bench() -> ActorBench {
    ActorBench { n: 0, peer: None }
}

fn actor_benches(suite: &mut Suite) {
    use sutegi::actors::{Opts, Runtime};
    let wait = Duration::from_secs(10);
    let rt = Runtime::new();

    let counter = rt.spawn(actor_bench());
    bench(suite, "actors_ask", || {
        keep(counter.ask(ActorBenchMsg::Get, wait).unwrap());
    });

    let burst = rt.spawn_opts(actor_bench(), Opts::new().mailbox(2048));
    bench(suite, "actors_tell_1k", || {
        for _ in 0..1000 {
            burst.tell(ActorBenchMsg::Add).unwrap();
        }
        keep(burst.ask(ActorBenchMsg::Get, wait).unwrap());
    });

    let a = rt.spawn(actor_bench());
    let b = rt.spawn(actor_bench());
    a.tell(ActorBenchMsg::Peer(b.clone())).unwrap();
    b.tell(ActorBenchMsg::Peer(a.clone())).unwrap();
    bench(suite, "actors_pingpong_100", || {
        let (tx, rx) = std::sync::mpsc::channel();
        a.tell(ActorBenchMsg::Hit(100, tx)).unwrap();
        rx.recv_timeout(wait).unwrap();
    });

    bench(suite, "actors_spawn_ask", || {
        let fresh = rt.spawn_opts(actor_bench(), Opts::new().mailbox(4));
        keep(fresh.ask(ActorBenchMsg::Get, wait).unwrap());
        fresh.stop();
    });
    rt.shutdown();
}
