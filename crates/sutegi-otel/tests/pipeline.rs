use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use sutegi_json::Json;
use sutegi_otel::{Config, OtlpHttp, Sampler, SpanContext, SpanKind};

type Received = (String, Vec<(String, String)>, Json);

fn fake_collector() -> (String, mpsc::Receiver<Received>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                let (k, v) = line.split_once(": ").unwrap();
                headers.push((k.to_ascii_lowercase(), v.to_string()));
            }
            let len: usize = headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .unwrap()
                .1
                .parse()
                .unwrap();
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            let doc = Json::parse(std::str::from_utf8(&body).unwrap()).unwrap();
            if tx.send((request_line, headers, doc)).is_err() {
                return;
            }
        }
    });
    (url, rx)
}

fn exported_spans(doc: &Json) -> Vec<Json> {
    doc["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn the_installed_pipeline_samples_batches_and_exports_to_a_collector() {
    let (url, rx) = fake_collector();
    let exporter = OtlpHttp::new(&url)
        .unwrap()
        .header("x-api-key", "k")
        .unwrap()
        .timeout(Duration::from_secs(5));
    let config = Config::new("pipeline-test")
        .exporter(exporter)
        .batch_delay(Duration::from_secs(60))
        .resource_attr("deployment.environment", "test");
    assert!(!sutegi_otel::installed());
    let provider = sutegi_otel::install(config).unwrap();
    assert!(sutegi_otel::install(Config::new("second")).is_err());

    let remote =
        SpanContext::from_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
            .unwrap();
    {
        let server = sutegi_otel::span("GET /orders/:id")
            .kind(SpanKind::Server)
            .parent(remote)
            .start();
        server.set_attr("http.route", "/orders/:id");
        let _db = sutegi_otel::span("SELECT").kind(SpanKind::Client).start();
        let outbound = sutegi_otel::traceparent().unwrap();
        assert!(outbound.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"));
    }
    let unsampled = SpanContext {
        sampled: false,
        ..remote
    };
    {
        let span = sutegi_otel::span("ignored").parent(unsampled).start();
        assert!(!span.is_recording());
        assert!(span.context().is_some_and(|c| !c.sampled));
    }

    assert!(provider.flush(Duration::from_secs(5)));
    let (request_line, headers, doc) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(request_line.starts_with("POST /v1/traces HTTP/1.1"));
    assert!(headers.contains(&("content-type".into(), "application/json".into())));
    assert!(headers.contains(&("x-api-key".into(), "k".into())));
    let spans = exported_spans(&doc);
    let names: Vec<&str> = spans.iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(names, ["SELECT", "GET /orders/:id"]);
    assert_eq!(
        spans[1]["parentSpanId"],
        Json::str("00f067aa0ba902b7"),
        "server span continues the remote parent"
    );
    assert_eq!(sutegi_otel::stats().exported, 2);
    assert_eq!(sutegi_otel::recent().len(), 2);
    let listed = sutegi_otel::recent_json(Some("4bf92f3577b34da6a3ce929d0e0e4736"), 1);
    assert_eq!(listed[0]["name"], Json::str("GET /orders/:id"));

    {
        let _late = sutegi_otel::span("exported at shutdown").start();
    }
    provider.shutdown();
    let (_, _, doc) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        exported_spans(&doc)[0]["name"],
        Json::str("exported at shutdown")
    );
    assert!(!sutegi_otel::installed());
    assert!(!sutegi_otel::span("after shutdown").start().is_recording());

    let off = sutegi_otel::install(Config::new("off").sampler(Sampler::AlwaysOff)).unwrap();
    assert!(!sutegi_otel::span("never").start().is_recording());
    drop(off);
}
