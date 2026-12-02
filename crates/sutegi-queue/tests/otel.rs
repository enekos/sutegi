//! Trace propagation from `dispatch` to the worker's run, through the job row.
#![cfg(feature = "otel")]

use sutegi_json::Json;
use sutegi_orm::db::Db;
use sutegi_otel::{SpanKind, Status};
use sutegi_queue::Queue;

fn queue(tag: &str) -> (Queue, String) {
    let path = std::env::temp_dir()
        .join(format!("sutegi-queue-otel-{tag}-{}.db", std::process::id()))
        .to_string_lossy()
        .into_owned();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
    let mut queue = Queue::new(Db::open(&path).unwrap());
    queue.register("mail.send", |_| Ok(()));
    queue.register("mail.fail", |_| Err("smtp down".into()));
    queue.migrate().unwrap();
    (queue, path)
}

#[test]
fn a_job_run_continues_the_trace_that_dispatched_it() {
    let (queue, path) = queue("continue");
    let (_, dispatched) = sutegi_otel::capture(|| {
        let _request = sutegi_otel::span("POST /signup")
            .kind(SpanKind::Server)
            .start();
        queue.dispatch("mail.send", Json::obj(vec![])).unwrap();
    });
    let producer = dispatched
        .iter()
        .find(|s| s.kind == SpanKind::Producer)
        .unwrap();
    let request = dispatched
        .iter()
        .find(|s| s.kind == SpanKind::Server)
        .unwrap();
    assert_eq!(producer.name, "send mail.send");
    assert_eq!(producer.parent, Some(request.context.span_id));

    let (ran, worked) = sutegi_otel::capture(|| queue.run_once().unwrap());
    assert!(ran);
    let consumer = worked
        .iter()
        .find(|s| s.kind == SpanKind::Consumer)
        .unwrap();
    assert_eq!(consumer.name, "process mail.send");
    assert_eq!(consumer.context.trace_id, request.context.trace_id);
    assert_eq!(consumer.parent, Some(producer.context.span_id));
    assert_eq!(consumer.status, Status::Unset);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

#[test]
fn a_failed_run_marks_its_span_and_untraced_dispatches_start_a_trace() {
    let (queue, path) = queue("fail");
    queue.dispatch("mail.fail", Json::obj(vec![])).unwrap();
    let (_, worked) = sutegi_otel::capture(|| queue.run_once().unwrap());
    let consumer = worked
        .iter()
        .find(|s| s.kind == SpanKind::Consumer)
        .unwrap();
    assert_eq!(consumer.parent, None);
    assert_eq!(consumer.status, Status::Error("smtp down".into()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}
