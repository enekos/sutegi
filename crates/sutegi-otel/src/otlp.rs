use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use sutegi_json::Json;

use crate::pipeline::{Exporter, Resource};
use crate::span::{AttrValue, SpanData, SpanKind, Status};

const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

/// Exports batches as OTLP/HTTP JSON (`POST /v1/traces`) over plain HTTP.
///
/// `https` endpoints are refused: there is no TLS in `std`. Point it at a
/// collector on the pod or node (the usual `localhost:4318` agent) and let
/// the collector forward over TLS.
pub struct OtlpHttp {
    host: String,
    port: u16,
    path: String,
    headers: Vec<(String, String)>,
    timeout: Duration,
}

impl std::fmt::Debug for OtlpHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("OtlpHttp")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.path)
            .field("headers", &headers)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl OtlpHttp {
    /// `endpoint` is the full traces URL, e.g.
    /// `http://localhost:4318/v1/traces`.
    ///
    /// # Errors
    /// Not an `http://host[:port][/path]` URL.
    pub fn new(endpoint: &str) -> Result<OtlpHttp, String> {
        let rest = endpoint.strip_prefix("http://").ok_or_else(|| {
            if endpoint.starts_with("https://") {
                format!(
                    "OTLP endpoint {endpoint}: https needs TLS, which sutegi does not ship; \
                     export to a local collector over http"
                )
            } else {
                format!("OTLP endpoint {endpoint}: expected http://host:port/path")
            }
        })?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/v1/traces"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (
                h,
                p.parse::<u16>()
                    .map_err(|_| format!("OTLP endpoint {endpoint}: bad port {p:?}"))?,
            ),
            _ => (authority, 80),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() || host.contains(['@', ' ']) {
            return Err(format!("OTLP endpoint {endpoint}: bad host"));
        }
        if path.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(format!("OTLP endpoint {endpoint}: bad path"));
        }
        Ok(OtlpHttp {
            host: host.to_string(),
            port,
            path: path.to_string(),
            headers: Vec::new(),
            timeout: Duration::from_secs(10),
        })
    }

    /// Add a request header, e.g. a collector API key.
    ///
    /// # Errors
    /// A name that is not a token, or a value with control characters.
    pub fn header(mut self, name: &str, value: &str) -> Result<OtlpHttp, String> {
        let token = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if !token {
            return Err(format!("OTLP header name {name:?} is not a valid token"));
        }
        if value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(format!("OTLP header {name}: value has control characters"));
        }
        self.headers.push((name.to_string(), value.to_string()));
        Ok(self)
    }

    /// Connect, write and read deadline, each. Default 10 s.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> OtlpHttp {
        self.timeout = timeout;
        self
    }

    fn post(&self, body: &[u8]) -> Result<u16, String> {
        let addrs = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve {}: {e}", self.host))?;
        let mut last = format!("resolve {}: no addresses", self.host);
        let mut stream = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = format!("connect {addr}: {e}"),
            }
        }
        let mut stream = stream.ok_or(last)?;
        stream
            .set_write_timeout(Some(self.timeout))
            .and_then(|()| stream.set_read_timeout(Some(self.timeout)))
            .map_err(|e| format!("socket timeout: {e}"))?;
        let host = if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let mut head = format!(
            "POST {} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\nUser-Agent: sutegi-otel/{}\r\n",
            self.path,
            body.len(),
            env!("CARGO_PKG_VERSION"),
        );
        for (k, v) in &self.headers {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body))
            .and_then(|()| stream.flush())
            .map_err(|e| format!("send: {e}"))?;
        let mut response = Vec::new();
        let mut limited = (&mut stream).take(MAX_RESPONSE_BYTES);
        let mut chunk = [0u8; 1024];
        loop {
            match limited.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    response.extend_from_slice(&chunk[..n]);
                    if response.windows(2).any(|w| w == b"\r\n") {
                        break;
                    }
                }
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        status_code(&response).ok_or_else(|| "malformed HTTP response".into())
    }
}

fn status_code(response: &[u8]) -> Option<u16> {
    let line = response.split(|&b| b == b'\r').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split(' ');
    parts.next().filter(|v| v.starts_with("HTTP/"))?;
    parts.next()?.parse().ok()
}

impl Exporter for OtlpHttp {
    fn export(&mut self, resource: &Resource, batch: &[SpanData]) -> Result<(), String> {
        let body = encode(resource, batch);
        match self.post(body.as_bytes())? {
            200..=299 => Ok(()),
            status => Err(format!("collector answered HTTP {status}")),
        }
    }
}

/// The OTLP/JSON `ExportTraceServiceRequest` for one batch: ids as hex,
/// 64-bit integers and timestamps as strings, per the OTLP JSON mapping.
pub fn encode(resource: &Resource, batch: &[SpanData]) -> String {
    let spans = batch.iter().map(encode_span).collect();
    let request = Json::obj(vec![(
        "resourceSpans",
        Json::arr(vec![Json::obj(vec![
            (
                "resource",
                Json::obj(vec![("attributes", encode_attrs(&resource.attrs))]),
            ),
            (
                "scopeSpans",
                Json::arr(vec![Json::obj(vec![
                    (
                        "scope",
                        Json::obj(vec![
                            ("name", Json::str("sutegi")),
                            ("version", Json::str(env!("CARGO_PKG_VERSION"))),
                        ]),
                    ),
                    ("spans", Json::arr(spans)),
                ])]),
            ),
        ])]),
    )]);
    request.to_string()
}

fn encode_span(span: &SpanData) -> Json {
    let kind = match span.kind {
        SpanKind::Internal => 1,
        SpanKind::Server => 2,
        SpanKind::Client => 3,
        SpanKind::Producer => 4,
        SpanKind::Consumer => 5,
    };
    let status = match &span.status {
        Status::Unset => Json::obj(vec![]),
        Status::Ok => Json::obj(vec![("code", Json::int(1))]),
        Status::Error(message) => Json::obj(vec![
            ("code", Json::int(2)),
            ("message", Json::str(message.as_str())),
        ]),
    };
    let events = span
        .events
        .iter()
        .map(|e| {
            Json::obj(vec![
                ("name", Json::str(e.name.as_str())),
                ("timeUnixNano", Json::str(e.time_unix_nano.to_string())),
                ("attributes", encode_attrs(&e.attrs)),
            ])
        })
        .collect();
    let mut fields = vec![
        ("traceId", Json::str(span.context.trace_id.to_string())),
        ("spanId", Json::str(span.context.span_id.to_string())),
        ("name", Json::str(span.name.as_str())),
        ("kind", Json::int(kind)),
        (
            "startTimeUnixNano",
            Json::str(span.start_unix_nano.to_string()),
        ),
        ("endTimeUnixNano", Json::str(span.end_unix_nano.to_string())),
        ("attributes", encode_attrs(&span.attrs)),
        ("events", Json::arr(events)),
        ("status", status),
        (
            "flags",
            Json::int(if span.context.sampled { 0x101 } else { 0x100 }),
        ),
    ];
    if let Some(parent) = span.parent {
        fields.push(("parentSpanId", Json::str(parent.to_string())));
    }
    if span.dropped_attrs > 0 {
        fields.push((
            "droppedAttributesCount",
            Json::int(i64::from(span.dropped_attrs)),
        ));
    }
    if span.dropped_events > 0 {
        fields.push((
            "droppedEventsCount",
            Json::int(i64::from(span.dropped_events)),
        ));
    }
    Json::obj(fields)
}

fn encode_attrs(attrs: &[(String, AttrValue)]) -> Json {
    Json::arr(
        attrs
            .iter()
            .map(|(k, v)| {
                Json::obj(vec![
                    ("key", Json::str(k.as_str())),
                    ("value", encode_value(v)),
                ])
            })
            .collect(),
    )
}

fn encode_value(value: &AttrValue) -> Json {
    match value {
        AttrValue::Str(s) => Json::obj(vec![("stringValue", Json::str(s.as_str()))]),
        AttrValue::Bool(b) => Json::obj(vec![("boolValue", Json::Bool(*b))]),
        AttrValue::Int(i) => Json::obj(vec![("intValue", Json::str(i.to_string()))]),
        AttrValue::Float(f) if f.is_finite() => Json::obj(vec![("doubleValue", Json::num(*f))]),
        AttrValue::Float(f) => Json::obj(vec![("stringValue", Json::str(f.to_string()))]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{capture, span};

    #[test]
    fn endpoints_parse_or_explain() {
        let e = OtlpHttp::new("http://collector:4318/v1/traces").unwrap();
        assert_eq!(
            (e.host.as_str(), e.port, e.path.as_str()),
            ("collector", 4318, "/v1/traces")
        );
        let e = OtlpHttp::new("http://[::1]:4318").unwrap();
        assert_eq!(
            (e.host.as_str(), e.port, e.path.as_str()),
            ("::1", 4318, "/v1/traces")
        );
        let e = OtlpHttp::new("http://otel").unwrap();
        assert_eq!(e.port, 80);
        assert!(
            OtlpHttp::new("https://collector")
                .unwrap_err()
                .contains("TLS")
        );
        assert!(OtlpHttp::new("collector:4318").is_err());
        assert!(OtlpHttp::new("http://collector:http").is_err());
        assert!(OtlpHttp::new("http://u@collector").is_err());
        assert!(OtlpHttp::new("http://collector/a b").is_err());
    }

    #[test]
    fn header_injection_is_refused_and_values_stay_out_of_debug() {
        let e = OtlpHttp::new("http://c:4318").unwrap();
        assert!(e.header("x-key", "a\r\nInjected: 1").is_err());
        let e = OtlpHttp::new("http://c:4318").unwrap();
        assert!(e.header("bad name", "v").is_err());
        let e = OtlpHttp::new("http://c:4318")
            .unwrap()
            .header("x-key", "s3cret")
            .unwrap();
        assert!(!format!("{e:?}").contains("s3cret"));
    }

    #[test]
    fn encoding_follows_the_otlp_json_mapping() {
        let ((), spans) = capture(|| {
            let parent = span("GET /items").kind(SpanKind::Server).start();
            parent.set_attr("http.response.status_code", 500u16);
            parent.set_attr("ratio", 0.5);
            parent.set_error("HTTP 500");
            let child = span("SELECT").kind(SpanKind::Client).start();
            child.add_event("retry");
        });
        let resource = Resource {
            attrs: vec![("service.name".into(), AttrValue::from("svc"))],
        };
        let doc = Json::parse(&encode(&resource, &spans)).unwrap();
        let rs = &doc["resourceSpans"][0];
        let service = &rs["resource"]["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == Json::str("service.name"))
            .unwrap()["value"]["stringValue"];
        assert_eq!(service, &Json::str("svc"));
        let out = rs["scopeSpans"][0]["spans"].as_array().unwrap();
        let (child, parent) = (&out[0], &out[1]);
        assert_eq!(child["kind"], Json::int(3));
        assert_eq!(child["parentSpanId"], parent["spanId"]);
        assert_eq!(child["events"][0]["name"], Json::str("retry"));
        assert_eq!(parent["kind"], Json::int(2));
        assert_eq!(parent["status"]["code"], Json::int(2));
        assert!(parent.get("parentSpanId").is_none());
        assert_eq!(parent["traceId"].as_str().unwrap().len(), 32);
        let attrs = parent["attributes"].as_array().unwrap();
        assert!(attrs.contains(&Json::obj(vec![
            ("key", Json::str("http.response.status_code")),
            ("value", Json::obj(vec![("intValue", Json::str("500"))])),
        ])));
        assert!(parent["startTimeUnixNano"].as_str().is_some());
    }

    #[test]
    fn status_line_parsing() {
        assert_eq!(status_code(b"HTTP/1.1 200 OK\r\n\r\n"), Some(200));
        assert_eq!(status_code(b"HTTP/1.1 503 Busy\r\n"), Some(503));
        assert_eq!(status_code(b"garbage"), None);
    }
}
