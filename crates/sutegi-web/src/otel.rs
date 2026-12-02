use sutegi_http::Request;
use sutegi_json::Json;
use sutegi_otel::{Span, SpanContext, SpanKind, TRACEPARENT_HEADER};

const MAX_USER_AGENT_CHARS: usize = 160;
const MAX_TRACES: usize = 1000;

pub(crate) fn server_span(req: &Request, trust_traceparent: bool) -> Option<Span> {
    if !sutegi_otel::enabled() || matches!(req.path.as_str(), "/__health" | "/__ready") {
        return None;
    }
    let method = req.method.as_str();
    let mut span = sutegi_otel::span(method)
        .kind(SpanKind::Server)
        .attr("http.request.method", method)
        .attr("url.path", req.path.as_str())
        .attr("url.scheme", "http");
    if let Some(version) = req.version.strip_prefix("HTTP/") {
        span = span.attr("network.protocol.version", version);
    }
    if let Some(ip) = req.peer_ip() {
        span = span.attr("client.address", ip);
    }
    if let Some(ua) = req.header("user-agent") {
        let ua: String = ua.chars().take(MAX_USER_AGENT_CHARS).collect();
        span = span.attr("user_agent.original", ua);
    }
    let parent = trust_traceparent
        .then(|| req.header(TRACEPARENT_HEADER))
        .flatten()
        .and_then(SpanContext::from_traceparent);
    span = match parent {
        Some(parent) => span.parent(parent),
        None => span.root(),
    };
    Some(span.start())
}

pub(crate) fn name_route(span: Option<&Span>, req: &Request, pattern: &str) {
    if let Some(span) = span.filter(|s| s.is_recording()) {
        span.set_name(format!("{} {pattern}", req.method.as_str()));
        span.set_attr("http.route", pattern);
    }
}

pub(crate) fn record_status(span: Option<&Span>, status: u16) {
    if let Some(span) = span {
        span.set_attr("http.response.status_code", status);
        if status >= 500 {
            span.set_error(format_args!("HTTP {status}"));
        }
    }
}

pub(crate) fn recent_traces(req: &Request) -> Json {
    let query = crate::query_params(req);
    let limit = query
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(200)
        .min(MAX_TRACES);
    sutegi_otel::recent_json(query.get("trace_id").map(String::as_str), limit)
}

pub(crate) fn metrics() -> String {
    let stats = sutegi_otel::stats();
    format!(
        "# HELP sutegi_otel_spans_total Finished spans by export outcome.\n\
         # TYPE sutegi_otel_spans_total counter\n\
         sutegi_otel_spans_total{{outcome=\"exported\"}} {}\n\
         sutegi_otel_spans_total{{outcome=\"dropped\"}} {}\n\
         sutegi_otel_spans_total{{outcome=\"failed\"}} {}\n",
        stats.exported, stats.dropped, stats.failed
    )
}

#[cfg(test)]
mod tests {
    use crate::{App, Error, text};
    use sutegi_http::{Method, Request, Response};
    use sutegi_otel::{AttrValue, SpanKind, Status};

    fn get(path: &str, headers: Vec<(String, String)>) -> Request {
        Request {
            method: Method::Get,
            path: path.into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers,
            body: vec![],
            peer: None,
        }
    }

    fn app() -> App {
        App::new("t")
            .get("/orders/:id", "one order", |_c| {
                let _db = sutegi_otel::span("SELECT").kind(SpanKind::Client).start();
                sutegi_log::info!("app", "loading");
                text(200, "ok")
            })
            .get("/boom", "fails", |_c| Error::internal("db down"))
            .access_log(crate::AccessLog::new())
            .ops_guard(|_| None)
    }

    #[test]
    fn requests_get_a_server_span_named_by_route() {
        let svc = app().service();
        let ((resp, logs), spans) =
            sutegi_otel::capture(|| sutegi_log::capture(|| svc(get("/orders/42", vec![]))));
        assert_eq!(resp.status, 200);
        let server = spans.iter().find(|s| s.kind == SpanKind::Server).unwrap();
        let db = spans.iter().find(|s| s.name == "SELECT").unwrap();
        assert_eq!(server.name, "GET /orders/:id");
        assert_eq!(
            server.attr("http.route"),
            Some(&AttrValue::from("/orders/:id"))
        );
        assert_eq!(
            server.attr("url.path"),
            Some(&AttrValue::from("/orders/42"))
        );
        assert_eq!(
            server.attr("http.response.status_code"),
            Some(&AttrValue::Int(200))
        );
        assert_eq!(server.status, Status::Unset);
        assert_eq!(db.parent, Some(server.context.span_id));
        let trace_id = server.context.trace_id.to_string();
        assert!(!logs.is_empty());
        for record in &logs {
            assert_eq!(
                record.field("trace_id").and_then(|v| v.as_str()),
                Some(trace_id.as_str()),
                "{}",
                record.msg
            );
        }
    }

    #[test]
    fn inbound_traceparent_is_continued_unless_untrusted() {
        let header = vec![(
            "traceparent".to_string(),
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_string(),
        )];
        let svc = app().service();
        let (_, spans) = sutegi_otel::capture(|| svc(get("/orders/1", header.clone())));
        assert_eq!(
            spans.last().unwrap().context.trace_id.to_string(),
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        let svc = app().trust_traceparent(false).service();
        let (_, spans) = sutegi_otel::capture(|| svc(get("/orders/1", header)));
        let server = spans.last().unwrap();
        assert_ne!(
            server.context.trace_id.to_string(),
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(server.parent, None);
    }

    #[test]
    fn server_errors_mark_the_span_and_probes_are_not_traced() {
        let svc = app().service();
        let (resp, spans) = sutegi_otel::capture(|| svc(get("/boom", vec![])));
        assert_eq!(resp.status, 500);
        assert_eq!(spans[0].status, Status::Error("HTTP 500".into()));
        let (_, spans) = sutegi_otel::capture(|| svc(get("/__health", vec![])));
        assert!(spans.is_empty());
        let (_, spans) = sutegi_otel::capture(|| svc(get("/nope", vec![])));
        assert_eq!(spans[0].name, "GET");
        assert_eq!(spans[0].attr("http.route"), None);
    }

    #[test]
    fn traces_endpoint_is_ops_guarded_and_advertised() {
        let svc = App::new("closed").service();
        let resp: Response = svc(get("/__traces", vec![]));
        assert_eq!(resp.status, 403);
        let svc = app().service();
        let resp = svc(Request {
            query: "limit=5".into(),
            ..get("/__traces", vec![])
        });
        assert_eq!(resp.status, 200);
        let intro = svc(get("/__introspect", vec![]));
        let body = match intro.body {
            sutegi_http::Body::Full(b) => String::from_utf8(b).unwrap(),
            _ => panic!("expected a full body"),
        };
        assert!(body.contains("/__traces"));
        let metrics = svc(get("/__metrics", vec![]));
        let body = match metrics.body {
            sutegi_http::Body::Full(b) => String::from_utf8(b).unwrap(),
            _ => panic!("expected a full body"),
        };
        assert!(body.contains("sutegi_otel_spans_total"));
    }
}
