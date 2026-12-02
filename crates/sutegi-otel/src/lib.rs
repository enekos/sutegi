//! OpenTelemetry tracing for sutegi, on `std` only.
//!
//! - [`span`] starts a span that is current on its thread until the guard
//!   drops; children started meanwhile join its trace. Sampled spans add
//!   `trace_id` and `span_id` to the [`sutegi_log`] context, so every log line
//!   written inside one carries the ids.
//! - [`SpanContext::from_traceparent`] and [`traceparent`] carry a trace
//!   across processes in the W3C `traceparent` header.
//! - [`install`] (or [`install_from_env`], which reads the standard `OTEL_*`
//!   variables) starts the process-wide pipeline: a [`Sampler`], a bounded
//!   queue, and a background thread that exports batches with an
//!   [`Exporter`] — [`OtlpHttp`] speaks OTLP/HTTP JSON to a collector.
//! - [`capture`] records the spans a closure starts without any pipeline: the
//!   test hook.
//!
//! With no pipeline installed and no capture running, starting a span costs
//! one lock read and records nothing.
//!
//! ```
//! let ((), spans) = sutegi_otel::capture(|| {
//!     let span = sutegi_otel::span("charge card").start();
//!     span.set_attr("amount_cents", 1299);
//! });
//! assert_eq!(spans[0].name, "charge card");
//! ```

mod id;
mod otlp;
mod pipeline;
mod span;

pub use id::{SpanContext, SpanId, TRACEPARENT_HEADER, TraceId};
pub use otlp::{OtlpHttp, encode};
pub use pipeline::{
    Config, Exporter, NoExport, Provider, Resource, Sampler, Stats, install, install_from_env,
    installed, recent, stats,
};
pub use span::{
    AttrValue, Event, Span, SpanBuilder, SpanData, SpanKind, Status, add_event, capture, current,
    enabled, in_span, is_recording, set_attr, set_error, span, traceparent,
};

/// Recent finished spans as JSON, newest last: what `/__traces` serves.
/// `trace_id` keeps one trace; `limit` caps the count from the newest end.
pub fn recent_json(trace_id: Option<&str>, limit: usize) -> sutegi_json::Json {
    use sutegi_json::Json;
    let spans = recent();
    let matching: Vec<&SpanData> = spans
        .iter()
        .rev()
        .filter(|s| trace_id.is_none_or(|t| s.context.trace_id.to_string() == t))
        .take(limit)
        .collect();
    let attr = |v: &AttrValue| match v {
        AttrValue::Str(s) => Json::str(s.as_str()),
        AttrValue::Bool(b) => Json::Bool(*b),
        AttrValue::Int(i) => Json::int(*i),
        AttrValue::Float(f) => Json::num(*f),
    };
    let items = matching
        .into_iter()
        .rev()
        .map(|s| {
            let attrs = s.attrs.iter().map(|(k, v)| (k.as_str(), attr(v))).collect();
            let (status, error) = match &s.status {
                Status::Unset => ("unset", None),
                Status::Ok => ("ok", None),
                Status::Error(m) => ("error", Some(m.as_str())),
            };
            let mut fields = vec![
                ("trace_id", Json::str(s.context.trace_id.to_string())),
                ("span_id", Json::str(s.context.span_id.to_string())),
                ("name", Json::str(s.name.as_str())),
                ("kind", Json::str(format!("{:?}", s.kind).to_lowercase())),
                ("start_unix_nano", Json::str(s.start_unix_nano.to_string())),
                (
                    "duration_us",
                    Json::int(i64::try_from(s.duration_nanos() / 1000).unwrap_or(i64::MAX)),
                ),
                ("status", Json::str(status)),
                ("attributes", Json::obj(attrs)),
                (
                    "events",
                    Json::arr(
                        s.events
                            .iter()
                            .map(|e| Json::str(e.name.as_str()))
                            .collect(),
                    ),
                ),
            ];
            if let Some(parent) = s.parent {
                fields.push(("parent_span_id", Json::str(parent.to_string())));
            }
            if let Some(error) = error {
                fields.push(("error", Json::str(error)));
            }
            Json::obj(fields)
        })
        .collect();
    Json::arr(items)
}
