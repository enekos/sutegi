//! Live integration tests for reactive queries on Postgres: cluster-scoped
//! change delivery over LISTEN/NOTIFY + statement triggers. Two independent
//! `Pg` handles are two sessions — mechanically the same wire path as two
//! pods. Runs only when `SUTEGI_PG_TEST_URL` is set.

#![cfg(feature = "postgres")]

use std::time::Duration;

use sutegi_json::Json;
use sutegi_orm::pg::Pg;
use sutegi_orm::watch::Watcher;
use sutegi_orm::{Backend, QueryBuilder, Transactional, Value};

/// The reconnect test kills every LISTEN session it can see, so the tests in
/// this binary take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn db() -> Option<Pg> {
    let url = std::env::var("SUTEGI_PG_TEST_URL").ok()?;
    Some(Pg::connect(&url, 4).unwrap())
}

#[test]
fn cross_session_writes_push_diffs() {
    let Some(pg) = db() else {
        eprintln!("skipping: SUTEGI_PG_TEST_URL not set");
        return;
    };
    let _serial = serial();
    pg.pool()
        .batch(
            "DROP TABLE IF EXISTS watch_todos; \
             CREATE TABLE watch_todos (id BIGSERIAL PRIMARY KEY, title TEXT, done BOOLEAN)",
        )
        .unwrap();

    // Watch on one handle…
    let watcher = Watcher::postgres(&pg).unwrap();
    let sub = watcher
        .watch(
            QueryBuilder::table("watch_todos").filter("done", "=", Value::Bool(false)),
            "id",
        )
        .unwrap();
    assert!(sub.rows().is_empty());
    // …trigger setup is idempotent across watchers.
    let watcher2 = Watcher::postgres(&pg).unwrap();
    let sub2 = watcher2
        .watch(QueryBuilder::table("watch_todos"), "id")
        .unwrap();

    // Write from an entirely different pool ("another pod").
    let other = db().unwrap();
    let id = other
        .insert(
            "watch_todos",
            &[
                ("title", Value::Text("from another pod".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();
    let change = sub.recv_timeout(Duration::from_secs(5)).expect("added");
    assert_eq!(change.added.len(), 1);
    assert_eq!(
        change.added[0].get("title").and_then(Json::as_str),
        Some("from another pod")
    );
    // Both watchers (≈ both pods) saw it.
    assert!(sub2.recv_timeout(Duration::from_secs(5)).is_some());

    // The "psql from outside" case: a raw SQL write from a third session —
    // no framework code in the write path, the trigger still notifies.
    other
        .pool()
        .batch(&format!(
            "UPDATE watch_todos SET done = true WHERE id = {id}"
        ))
        .unwrap();
    let change = sub.recv_timeout(Duration::from_secs(5)).expect("removed");
    // The row left the watched (done = false) result.
    assert_eq!(change.removed.len(), 1);

    // Triggers/functions stay out of schema introspection (drift-clean).
    let tables: Vec<String> = pg
        .introspect()
        .unwrap()
        .into_iter()
        .map(|t| t.table)
        .collect();
    assert!(tables.contains(&"watch_todos".to_string()));

    // Uncommitted writes never fire: NOTIFY is transactional.
    let miss = other.transact(|tx| {
        tx.execute(
            "INSERT INTO watch_todos (title, done) VALUES (?, ?)",
            &[Value::Text("rolled back".into()), Value::Bool(false)],
        )?;
        Err::<(), String>("abort".into())
    });
    assert!(miss.is_err());
    assert!(sub.recv_timeout(Duration::from_millis(500)).is_none());
}

#[test]
fn listener_reconnects_after_its_session_dies() {
    let Some(pg) = db() else {
        eprintln!("skipping: SUTEGI_PG_TEST_URL not set");
        return;
    };
    let _serial = serial();
    pg.pool()
        .batch(
            "DROP TABLE IF EXISTS watch_reconnect; \
             CREATE TABLE watch_reconnect (id BIGSERIAL PRIMARY KEY, title TEXT)",
        )
        .unwrap();
    let watcher = Watcher::postgres(&pg).unwrap();
    let sub = watcher
        .watch(QueryBuilder::table("watch_reconnect"), "id")
        .unwrap();

    // Kill the LISTEN session from outside (a failover, an idle reaper).
    let killed = pg
        .query(
            "SELECT pg_terminate_backend(pid) AS ok FROM pg_stat_activity \
             WHERE pid <> pg_backend_pid() AND query ILIKE 'LISTEN%'",
            &[],
        )
        .unwrap();
    assert!(!killed.is_empty(), "no LISTEN session found");

    // A write while the pump is down is not lost: the reconnect resyncs.
    let other = db().unwrap();
    other
        .insert(
            "watch_reconnect",
            &[("title", Value::Text("during outage".into()))],
            "id",
        )
        .unwrap();
    let change = sub
        .recv_timeout(Duration::from_secs(10))
        .expect("change after reconnect");
    assert_eq!(change.added.len(), 1);

    // And notifications flow again on the new session.
    other
        .insert(
            "watch_reconnect",
            &[("title", Value::Text("after".into()))],
            "id",
        )
        .unwrap();
    let change = sub
        .recv_timeout(Duration::from_secs(10))
        .expect("change on the new session");
    assert_eq!(change.added.len(), 1);
}

#[test]
fn mixed_case_table_names_route_notifications() {
    let Some(pg) = db() else {
        eprintln!("skipping: SUTEGI_PG_TEST_URL not set");
        return;
    };
    let _serial = serial();
    pg.pool()
        .batch(
            "DROP TABLE IF EXISTS watch_mixed; \
             CREATE TABLE watch_mixed (id BIGSERIAL PRIMARY KEY, title TEXT)",
        )
        .unwrap();
    let watcher = Watcher::postgres(&pg).unwrap();
    // Unquoted identifiers fold to lower case, so this *is* watch_mixed —
    // but TG_TABLE_NAME reports the folded name.
    let sub = watcher
        .watch(QueryBuilder::table("Watch_Mixed"), "id")
        .unwrap();
    pg.insert("watch_mixed", &[("title", Value::Text("x".into()))], "id")
        .unwrap();
    let change = sub.recv_timeout(Duration::from_secs(5)).expect("added");
    assert_eq!(change.added.len(), 1);
}
