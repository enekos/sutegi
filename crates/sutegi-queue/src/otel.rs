use sutegi_log::Value as LogValue;
use sutegi_otel::{Span, SpanContext, SpanKind};

pub(crate) fn producer(name: &str, queue: &str) -> Option<Span> {
    if !sutegi_otel::enabled() {
        return None;
    }
    let span = sutegi_otel::span(format!("send {name}"))
        .kind(SpanKind::Producer)
        .attr("messaging.system", "sutegi")
        .attr("messaging.operation.type", "send")
        .attr("messaging.destination.name", queue)
        .attr("sutegi.job.name", name)
        .start();
    Some(span)
}

/// The span for one run of a job. `inherited` is the log context the
/// dispatcher stored with the row; when it carries the producer span's ids,
/// the run joins that trace.
pub(crate) fn consumer(
    name: &str,
    queue: &str,
    id: i64,
    attempt: i64,
    inherited: &[(String, LogValue<'static>)],
) -> Option<Span> {
    if !sutegi_otel::enabled() {
        return None;
    }
    let field = |key: &str| {
        inherited
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.as_str())
    };
    let parent = match (field("trace_id"), field("span_id")) {
        (Some(trace), Some(span)) => trace.parse().ok().zip(span.parse().ok()),
        _ => None,
    }
    .map(|(trace_id, span_id)| SpanContext {
        trace_id,
        span_id,
        sampled: true,
    });
    let span = sutegi_otel::span(format!("process {name}"))
        .kind(SpanKind::Consumer)
        .attr("messaging.system", "sutegi")
        .attr("messaging.operation.type", "process")
        .attr("messaging.destination.name", queue)
        .attr("messaging.message.id", id.to_string())
        .attr("sutegi.job.name", name)
        .attr("sutegi.job.attempt", attempt);
    let span = match parent {
        Some(parent) => span.parent(parent),
        None => span.root(),
    };
    Some(span.start())
}

pub(crate) fn record_result(span: Option<&Span>, result: &Result<(), String>) {
    if let (Some(span), Err(e)) = (span, result) {
        span.set_error(e);
    }
}
