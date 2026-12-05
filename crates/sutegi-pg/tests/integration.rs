//! Live integration tests against a real PostgreSQL server.
//!
//! They run only when `SUTEGI_PG_TEST_URL` is set, so `cargo test` stays green
//! in environments without a database. Spin one up with:
//!
//! ```text
//! docker run -d --name pg -e POSTGRES_PASSWORD=secret -e POSTGRES_USER=sutegi \
//!     -e POSTGRES_DB=sutegi_test -p 5544:5432 postgres:16
//! export SUTEGI_PG_TEST_URL=postgres://sutegi:secret@localhost:5544/sutegi_test
//! ```

use sutegi_json::Json;
use sutegi_pg::{Client, Config, PgValue, Pool, TxStatus};

fn url() -> Option<String> {
    std::env::var("SUTEGI_PG_TEST_URL").ok()
}

macro_rules! require_db {
    () => {
        match url() {
            Some(u) => u,
            None => {
                eprintln!("skipping: SUTEGI_PG_TEST_URL not set");
                return;
            }
        }
    };
}

#[test]
fn scram_auth_and_roundtrip() {
    let url = require_db!();
    let mut client = Client::connect(&Config::from_url(&url).unwrap())
        .expect("connect + SCRAM-SHA-256 auth should succeed");

    client.batch("DROP TABLE IF EXISTS pg_it_todos").unwrap();
    client
        .batch(
            "CREATE TABLE pg_it_todos (\
                id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
                title TEXT NOT NULL, \
                done BOOLEAN NOT NULL, \
                score DOUBLE PRECISION)",
        )
        .unwrap();

    // Parameterized insert with mixed types, including a NULL.
    let affected = client
        .execute(
            "INSERT INTO pg_it_todos (title, done, score) VALUES ($1, $2, $3)",
            &[
                PgValue::Text("ship pg driver".into()),
                PgValue::Bool(false),
                PgValue::Null,
            ],
        )
        .unwrap();
    assert_eq!(affected, 1);

    client
        .execute(
            "INSERT INTO pg_it_todos (title, done, score) VALUES ($1, $2, $3)",
            &[
                PgValue::Text("write tests".into()),
                PgValue::Bool(true),
                PgValue::Real(9.5),
            ],
        )
        .unwrap();

    // Typed decoding: bool stays bool, bigint stays int, float stays float.
    let rows = client
        .query(
            "SELECT id, title, done, score FROM pg_it_todos ORDER BY id",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].get("title").and_then(Json::as_str),
        Some("ship pg driver")
    );
    assert_eq!(rows[0].get("done").and_then(Json::as_bool), Some(false));
    assert_eq!(rows[0].get("score"), Some(&Json::Null));
    assert_eq!(rows[1].get("done").and_then(Json::as_bool), Some(true));
    assert_eq!(rows[1].get("score").and_then(Json::as_f64), Some(9.5));
    // IDENTITY column produced real integers.
    assert_eq!(rows[0].get("id").and_then(Json::as_i64), Some(1));

    // RETURNING flows back through the same row path.
    let returned = client
        .query(
            "INSERT INTO pg_it_todos (title, done) VALUES ($1, $2) RETURNING id",
            &[PgValue::Text("third".into()), PgValue::Bool(false)],
        )
        .unwrap();
    assert_eq!(returned[0].get("id").and_then(Json::as_i64), Some(3));

    // UPDATE / DELETE affected-row counts.
    let updated = client
        .execute(
            "UPDATE pg_it_todos SET done = $1 WHERE done = $2",
            &[PgValue::Bool(true), PgValue::Bool(false)],
        )
        .unwrap();
    assert_eq!(updated, 2);

    let deleted = client
        .execute("DELETE FROM pg_it_todos WHERE id = $1", &[PgValue::Int(1)])
        .unwrap();
    assert_eq!(deleted, 1);

    client.batch("DROP TABLE pg_it_todos").unwrap();
}

#[test]
fn pool_shares_connections_across_threads() {
    let url = require_db!();
    let pool = Pool::new(Config::from_url(&url).unwrap(), 4);
    pool.batch("DROP TABLE IF EXISTS pg_it_pool").unwrap();
    pool.batch("CREATE TABLE pg_it_pool (n INTEGER NOT NULL)")
        .unwrap();

    let handles: Vec<_> = (0..16)
        .map(|i| {
            let pool = pool.clone();
            std::thread::spawn(move || {
                pool.execute("INSERT INTO pg_it_pool (n) VALUES ($1)", &[PgValue::Int(i)])
                    .unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    let rows = pool
        .query("SELECT COUNT(*) AS c FROM pg_it_pool", &[])
        .unwrap();
    assert_eq!(rows[0].get("c").and_then(Json::as_i64), Some(16));
    pool.batch("DROP TABLE pg_it_pool").unwrap();
}

#[test]
fn prepared_statement_cache_reuse_and_invalidation() {
    let url = require_db!();
    let mut client = Client::connect(&Config::from_url(&url).unwrap()).unwrap();
    client.batch("DROP TABLE IF EXISTS pg_it_cache").unwrap();
    client
        .batch("CREATE TABLE pg_it_cache (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n INTEGER NOT NULL)")
        .unwrap();

    // Same SQL run repeatedly: the second+ calls reuse the cached prepared
    // statement (Bind/Execute only). Results must stay correct.
    let insert = "INSERT INTO pg_it_cache (n) VALUES ($1)";
    for i in 0..5 {
        assert_eq!(client.execute(insert, &[PgValue::Int(i)]).unwrap(), 1);
    }
    let count = "SELECT COUNT(*) AS c FROM pg_it_cache";
    for _ in 0..2 {
        assert_eq!(
            client.query(count, &[]).unwrap()[0]
                .get("c")
                .and_then(Json::as_i64),
            Some(5)
        );
    }

    // Prime a `SELECT *` plan, then change the table shape on the SAME
    // connection. PostgreSQL invalidates the cached plan; the driver must
    // evict and retry transparently rather than surface the error.
    let star = "SELECT * FROM pg_it_cache ORDER BY id LIMIT 1";
    assert!(client.query(star, &[]).unwrap()[0].get("extra").is_none());
    client
        .batch("ALTER TABLE pg_it_cache ADD COLUMN extra TEXT")
        .unwrap();
    let row = client.query(star, &[]).unwrap();
    assert!(
        row[0].get("extra").is_some(),
        "cached-plan invalidation should transparently re-parse and see the new column"
    );

    client.batch("DROP TABLE pg_it_cache").unwrap();
}

#[test]
fn statement_cache_can_be_disabled() {
    let url = require_db!();
    let mut cfg = Config::from_url(&url).unwrap();
    cfg.statement_cache = false;
    let mut client = Client::connect(&cfg).unwrap();
    // With caching off, the same query still works (unnamed statement each time).
    for _ in 0..3 {
        assert_eq!(
            client.query("SELECT 7 AS n", &[]).unwrap()[0]
                .get("n")
                .and_then(Json::as_i64),
            Some(7)
        );
    }
}

#[test]
fn reports_sql_errors() {
    let url = require_db!();
    let mut client = Client::connect(&Config::from_url(&url).unwrap()).unwrap();
    let err = client
        .query("SELECT * FROM table_that_does_not_exist", &[])
        .unwrap_err();
    assert!(err.contains("postgres error"), "got: {err}");
    // Connection must still be usable after a query error (Sync recovers it).
    let ok = client.query("SELECT 1 AS one", &[]).unwrap();
    assert_eq!(ok[0].get("one").and_then(Json::as_i64), Some(1));
}

fn count(client: &mut Client, sql: &str) -> i64 {
    let rows = client.query(sql, &[]).unwrap();
    rows[0].get("c").and_then(Json::as_i64).unwrap()
}

#[test]
fn pool_rolls_back_a_transaction_its_borrower_left_open() {
    let url = require_db!();
    let cfg = Config::from_url(&url).unwrap();
    let pool = Pool::new(cfg.clone(), 1);
    pool.batch("DROP TABLE IF EXISTS pg_it_leftover_tx")
        .unwrap();
    pool.batch("CREATE TABLE pg_it_leftover_tx (n INTEGER NOT NULL)")
        .unwrap();

    // BEGIN, write, then bail out without COMMIT or ROLLBACK.
    let err = pool.with(|c| {
        c.batch("BEGIN")?;
        c.execute("INSERT INTO pg_it_leftover_tx (n) VALUES (1)", &[])?;
        Err::<(), _>("caller gave up".to_string())
    });
    assert!(err.is_err());
    // Same again on the Ok path.
    pool.with(|c| {
        c.batch("BEGIN")?;
        c.execute("INSERT INTO pg_it_leftover_tx (n) VALUES (2)", &[])
    })
    .unwrap();

    // The next borrower's autocommit write must land on its own, not inside
    // the abandoned transaction.
    pool.execute("INSERT INTO pg_it_leftover_tx (n) VALUES (3)", &[])
        .unwrap();
    let mut observer = Client::connect(&cfg).unwrap();
    let rows = observer
        .query("SELECT n FROM pg_it_leftover_tx ORDER BY n", &[])
        .unwrap();
    let seen: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.get("n").and_then(Json::as_i64))
        .collect();
    assert_eq!(seen, vec![3]);
    pool.batch("DROP TABLE pg_it_leftover_tx").unwrap();
}

#[test]
fn failing_executes_do_not_leak_prepared_statements() {
    let url = require_db!();
    let mut client = Client::connect(&Config::from_url(&url).unwrap()).unwrap();
    client
        .batch("CREATE TEMP TABLE pg_it_uniq (n INTEGER PRIMARY KEY); INSERT INTO pg_it_uniq VALUES (1)")
        .unwrap();
    // Parse succeeds, Execute hits the unique violation — every time, so
    // the statement never once round-trips cleanly.
    for _ in 0..20 {
        let err = client
            .execute("INSERT INTO pg_it_uniq (n) VALUES ($1)", &[PgValue::Int(1)])
            .unwrap_err();
        assert!(err.contains("23505"), "{err}");
    }
    let stmts = count(
        &mut client,
        "SELECT COUNT(*) AS c FROM pg_prepared_statements \
         WHERE statement LIKE 'INSERT INTO pg_it_uniq%'",
    );
    assert_eq!(stmts, 1, "one INSERT text, one server-side statement");
}

#[test]
fn a_timed_out_statement_is_cancelled_on_the_server() {
    let url = require_db!();
    let mut cfg = Config::from_url(&url).unwrap();
    let mut observer = Client::connect(&cfg).unwrap();
    cfg.timeout = Some(std::time::Duration::from_millis(500));
    let mut client = Client::connect(&cfg).unwrap();

    let marker = format!("pg_it_cancel_{}", std::process::id());
    let err = client
        .query(&format!("SELECT pg_sleep(60) AS {marker}"), &[])
        .unwrap_err();
    assert!(err.contains("cancel request sent"), "{err}");

    // Closing a socket does not stop a running statement; the CancelRequest
    // does. Give the server a moment to act on it.
    let probe = format!(
        "SELECT COUNT(*) AS c FROM pg_stat_activity \
         WHERE state = 'active' AND query LIKE '%{marker}%' AND pid <> pg_backend_pid()"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while count(&mut observer, &probe) > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "statement still running on the server after the client timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn session_settings_are_pinned_at_startup() {
    let url = require_db!();
    let mut client = Client::connect(&Config::from_url(&url).unwrap()).unwrap();
    let rows = client
        .query(
            "SELECT current_setting('client_encoding') AS enc, \
                    current_setting('DateStyle') AS ds, \
                    current_setting('TimeZone') AS tz",
            &[],
        )
        .unwrap();
    let get = |k: &str| rows[0].get(k).and_then(Json::as_str).unwrap().to_string();
    assert_eq!(get("enc"), "UTF8");
    assert_eq!(get("ds"), "ISO, MDY");
    assert_eq!(get("tz"), "UTC");
}

#[test]
fn commit_of_an_aborted_transaction_is_an_error() {
    let url = require_db!();
    let mut client = Client::connect(&Config::from_url(&url).unwrap()).unwrap();
    assert_eq!(client.tx_status(), TxStatus::Idle);
    client.batch("BEGIN").unwrap();
    assert_eq!(client.tx_status(), TxStatus::InTransaction);
    assert!(client.query("SELECT 1/0 AS boom", &[]).is_err());
    assert_eq!(client.tx_status(), TxStatus::Failed);
    let err = client.commit().unwrap_err();
    assert!(err.contains("rolled back"), "{err}");
    assert_eq!(client.tx_status(), TxStatus::Idle);

    client.batch("BEGIN").unwrap();
    client.commit().expect("a healthy transaction commits");
}
