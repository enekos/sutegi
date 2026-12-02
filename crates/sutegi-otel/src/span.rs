use std::borrow::Cow;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use sutegi_log::Value as LogValue;

use crate::id::{SpanContext, SpanId, TraceId};
use crate::pipeline;

const MAX_ATTRS: usize = 128;
const MAX_EVENTS: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 256;

/// What role a span plays, as OTLP encodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SpanKind {
    #[default]
    Internal,
    Server,
    Client,
    Producer,
    Consumer,
}

/// A span's outcome. `Unset` is the normal case; only mark `Error` when the
/// operation failed, and `Ok` only to override an error a library set.
#[derive(Clone, Debug, PartialEq, Default)]
#[non_exhaustive]
pub enum Status {
    #[default]
    Unset,
    Ok,
    Error(String),
}

/// An attribute value. Arrays are not supported.
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue {
    Str(String),
    Bool(bool),
    Int(i64),
    Float(f64),
}

impl From<&str> for AttrValue {
    fn from(v: &str) -> AttrValue {
        AttrValue::Str(v.to_string())
    }
}

impl From<String> for AttrValue {
    fn from(v: String) -> AttrValue {
        AttrValue::Str(v)
    }
}

impl From<&String> for AttrValue {
    fn from(v: &String) -> AttrValue {
        AttrValue::Str(v.clone())
    }
}

impl From<bool> for AttrValue {
    fn from(v: bool) -> AttrValue {
        AttrValue::Bool(v)
    }
}

impl From<f64> for AttrValue {
    fn from(v: f64) -> AttrValue {
        AttrValue::Float(v)
    }
}

macro_rules! int_attr {
    ($($ty:ty),*) => {$(
        impl From<$ty> for AttrValue {
            fn from(v: $ty) -> AttrValue {
                AttrValue::Int(i64::from(v))
            }
        }
    )*};
}

int_attr!(i8, i16, i32, i64, u8, u16, u32);

macro_rules! wide_attr {
    ($($ty:ty),*) => {$(
        impl From<$ty> for AttrValue {
            fn from(v: $ty) -> AttrValue {
                AttrValue::Int(i64::try_from(v).unwrap_or(i64::MAX))
            }
        }
    )*};
}

wide_attr!(u64, usize, u128, i128);

/// A timestamped annotation on a span.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub name: String,
    pub time_unix_nano: u64,
    pub attrs: Vec<(String, AttrValue)>,
}

/// A finished span, as handed to an [`Exporter`](crate::Exporter).
#[derive(Clone, Debug, PartialEq)]
pub struct SpanData {
    pub name: String,
    pub kind: SpanKind,
    pub context: SpanContext,
    pub parent: Option<SpanId>,
    pub start_unix_nano: u64,
    pub end_unix_nano: u64,
    pub attrs: Vec<(String, AttrValue)>,
    pub events: Vec<Event>,
    pub status: Status,
    pub dropped_attrs: u32,
    pub dropped_events: u32,
}

impl SpanData {
    pub fn attr(&self, key: &str) -> Option<&AttrValue> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn duration_nanos(&self) -> u64 {
        self.end_unix_nano.saturating_sub(self.start_unix_nano)
    }

    fn set_attr(&mut self, key: &str, value: AttrValue) {
        let value = bounded_value(value);
        if let Some(slot) = self.attrs.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else if self.attrs.len() < MAX_ATTRS {
            self.attrs.push((key.to_string(), value));
        } else {
            self.dropped_attrs = self.dropped_attrs.saturating_add(1);
        }
    }

    fn add_event(&mut self, name: &str, attrs: Vec<(String, AttrValue)>) {
        if self.events.len() >= MAX_EVENTS {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return;
        }
        self.events.push(Event {
            name: truncate(name, MAX_NAME_BYTES).to_string(),
            time_unix_nano: now_unix_nano(),
            attrs: attrs
                .into_iter()
                .take(MAX_ATTRS)
                .map(|(k, v)| (k, bounded_value(v)))
                .collect(),
        });
    }
}

fn bounded_value(value: AttrValue) -> AttrValue {
    match value {
        AttrValue::Str(s) if s.len() > MAX_VALUE_BYTES => {
            AttrValue::Str(truncate(&s, MAX_VALUE_BYTES).to_string())
        }
        other => other,
    }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn now_unix_nano() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Where a finished recording span goes, decided when it starts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sink {
    Capture,
    Pipeline,
}

struct Recording {
    data: SpanData,
    started: Instant,
    sink: Sink,
}

struct Active {
    context: SpanContext,
    recording: Option<Box<Recording>>,
}

thread_local! {
    static STACK: RefCell<Vec<Active>> = const { RefCell::new(Vec::new()) };
    static CAPTURE: RefCell<Option<Vec<SpanData>>> = const { RefCell::new(None) };
}

enum Parent {
    Current,
    Remote(SpanContext),
    Root,
}

/// Start describing a span. Nothing is recorded until [`SpanBuilder::start`],
/// and nothing at all when no pipeline is installed and no
/// [`capture`] is running on this thread.
pub fn span(name: impl Into<String>) -> SpanBuilder {
    SpanBuilder {
        name: name.into(),
        kind: SpanKind::Internal,
        parent: Parent::Current,
        attrs: Vec::new(),
    }
}

#[must_use = "a span builder does nothing until `start()`"]
pub struct SpanBuilder {
    name: String,
    kind: SpanKind,
    parent: Parent,
    attrs: Vec<(String, AttrValue)>,
}

impl SpanBuilder {
    pub fn kind(mut self, kind: SpanKind) -> SpanBuilder {
        self.kind = kind;
        self
    }

    pub fn attr(mut self, key: &str, value: impl Into<AttrValue>) -> SpanBuilder {
        self.attrs.push((key.to_string(), value.into()));
        self
    }

    /// Continue a trace that started elsewhere, e.g. from an inbound
    /// `traceparent` header. Overrides the thread's current span.
    pub fn parent(mut self, parent: SpanContext) -> SpanBuilder {
        self.parent = Parent::Remote(parent);
        self
    }

    /// Start a new trace even when a span is current on this thread.
    pub fn root(mut self) -> SpanBuilder {
        self.parent = Parent::Root;
        self
    }

    /// Start the span and make it the current span on this thread until the
    /// returned guard drops.
    pub fn start(self) -> Span {
        let capturing = CAPTURE.with(|c| c.borrow().is_some());
        let parent = match self.parent {
            Parent::Current => current(),
            Parent::Remote(ctx) => Some(ctx),
            Parent::Root => None,
        };
        let trace_id = parent.map_or_else(TraceId::random, |p| p.trace_id);
        let sampled = if capturing {
            true
        } else {
            match pipeline::should_sample(parent.as_ref(), trace_id) {
                Some(sampled) => sampled,
                None => return Span::noop(),
            }
        };
        let context = SpanContext {
            trace_id,
            span_id: SpanId::random(),
            sampled,
        };
        let recording = sampled.then(|| {
            let mut data = SpanData {
                name: truncate(&self.name, MAX_NAME_BYTES).to_string(),
                kind: self.kind,
                context,
                parent: parent.map(|p| p.span_id),
                start_unix_nano: now_unix_nano(),
                end_unix_nano: 0,
                attrs: Vec::with_capacity(self.attrs.len()),
                events: Vec::new(),
                status: Status::Unset,
                dropped_attrs: 0,
                dropped_events: 0,
            };
            for (k, v) in self.attrs {
                data.set_attr(&k, v);
            }
            Box::new(Recording {
                data,
                started: Instant::now(),
                sink: if capturing {
                    Sink::Capture
                } else {
                    Sink::Pipeline
                },
            })
        });
        let log = sampled.then(|| {
            let trace = context.trace_id.to_string();
            let span = context.span_id.to_string();
            sutegi_log::scope(&[
                ("trace_id", LogValue::Str(Cow::Owned(trace))),
                ("span_id", LogValue::Str(Cow::Owned(span))),
            ])
        });
        let depth = STACK.with(|s| {
            let mut stack = s.borrow_mut();
            stack.push(Active { context, recording });
            stack.len() - 1
        });
        Span {
            slot: Some(Slot {
                depth,
                span_id: context.span_id,
            }),
            log,
            not_send: PhantomData,
        }
    }
}

#[derive(Clone, Copy)]
struct Slot {
    depth: usize,
    span_id: SpanId,
}

/// A started span. It is the thread's current span until it drops, which
/// ends it. Ending an outer span also ends any inner span still open on this
/// thread. Not `Send`: a span belongs to the thread that started it.
#[must_use = "the span ends as soon as the guard is dropped"]
pub struct Span {
    slot: Option<Slot>,
    log: Option<sutegi_log::Scope>,
    not_send: PhantomData<*const ()>,
}

impl std::fmt::Debug for Span {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Span")
            .field("context", &self.context())
            .finish_non_exhaustive()
    }
}

impl Span {
    fn noop() -> Span {
        Span {
            slot: None,
            log: None,
            not_send: PhantomData,
        }
    }

    fn with_data(&self, f: impl FnOnce(&mut SpanData)) {
        if let Some(slot) = self.slot {
            with_slot(slot, f);
        }
    }

    /// This span's identity, or `None` for a no-op span.
    pub fn context(&self) -> Option<SpanContext> {
        let slot = self.slot?;
        STACK.with(|s| {
            s.borrow()
                .get(slot.depth)
                .filter(|a| a.context.span_id == slot.span_id)
                .map(|a| a.context)
        })
    }

    /// Whether attributes and events set on this span will be exported.
    pub fn is_recording(&self) -> bool {
        let mut recording = false;
        self.with_data(|_| recording = true);
        recording
    }

    pub fn set_attr(&self, key: &str, value: impl Into<AttrValue>) {
        self.with_data(|d| d.set_attr(key, value.into()));
    }

    pub fn set_name(&self, name: impl Into<String>) {
        self.with_data(|d| d.name = truncate(&name.into(), MAX_NAME_BYTES).to_string());
    }

    pub fn add_event(&self, name: &str) {
        self.with_data(|d| d.add_event(name, Vec::new()));
    }

    pub fn add_event_with(&self, name: &str, attrs: Vec<(&str, AttrValue)>) {
        let attrs = attrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        self.with_data(|d| d.add_event(name, attrs));
    }

    pub fn set_status(&self, status: Status) {
        self.with_data(|d| d.status = status);
    }

    /// Mark the span failed. The message lands in the exported status, so
    /// keep secrets and personal data out of it.
    pub fn set_error(&self, message: impl std::fmt::Display) {
        self.with_data(|d| {
            let message = truncate(&message.to_string(), MAX_VALUE_BYTES).to_string();
            d.status = Status::Error(message);
        });
    }

    /// End the span now. Equivalent to dropping it.
    pub fn end(self) {}
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else { return };
        if std::thread::panicking() {
            with_slot(slot, |d| {
                if d.status == Status::Unset {
                    d.status = Status::Error("panicked".into());
                }
            });
        }
        drop(self.log.take());
        let ended = STACK.with(|s| {
            let mut stack = s.borrow_mut();
            let owned = stack
                .get(slot.depth)
                .is_some_and(|a| a.context.span_id == slot.span_id);
            if owned {
                stack.split_off(slot.depth)
            } else {
                Vec::new()
            }
        });
        for active in ended.into_iter().rev() {
            if let Some(rec) = active.recording {
                finish(*rec);
            }
        }
    }
}

fn with_slot(slot: Slot, f: impl FnOnce(&mut SpanData)) {
    STACK.with(|s| {
        if let Some(active) = s.borrow_mut().get_mut(slot.depth)
            && active.context.span_id == slot.span_id
            && let Some(rec) = active.recording.as_mut()
        {
            f(&mut rec.data);
        }
    });
}

fn finish(mut rec: Recording) {
    let elapsed = u64::try_from(rec.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    rec.data.end_unix_nano = rec.data.start_unix_nano.saturating_add(elapsed);
    match rec.sink {
        Sink::Capture => {
            let leftover = CAPTURE.with(|c| match c.borrow_mut().as_mut() {
                Some(spans) => {
                    spans.push(rec.data);
                    None
                }
                None => Some(rec.data),
            });
            if let Some(data) = leftover {
                pipeline::submit(data);
            }
        }
        Sink::Pipeline => pipeline::submit(rec.data),
    }
}

fn with_current(f: impl FnOnce(&mut SpanData)) {
    STACK.with(|s| {
        if let Some(rec) = s.borrow_mut().last_mut().and_then(|a| a.recording.as_mut()) {
            f(&mut rec.data);
        }
    });
}

/// Whether a span started now could record: a pipeline is installed or a
/// [`capture`] is running on this thread. Check it before building span
/// attributes on a hot path.
pub fn enabled() -> bool {
    CAPTURE.with(|c| c.borrow().is_some()) || pipeline::installed()
}

/// The context of the innermost span open on this thread.
pub fn current() -> Option<SpanContext> {
    STACK.with(|s| s.borrow().last().map(|a| a.context))
}

/// The `traceparent` header value to send on an outbound call so the callee
/// joins this thread's current trace.
pub fn traceparent() -> Option<String> {
    current().map(|c| c.traceparent())
}

/// Whether the innermost span on this thread is recording. Check it before
/// building an expensive attribute value.
pub fn is_recording() -> bool {
    STACK.with(|s| s.borrow().last().is_some_and(|a| a.recording.is_some()))
}

/// Set an attribute on the innermost span on this thread, if it records.
pub fn set_attr(key: &str, value: impl Into<AttrValue>) {
    with_current(|d| d.set_attr(key, value.into()));
}

/// Add an event to the innermost span on this thread, if it records.
pub fn add_event(name: &str) {
    with_current(|d| d.add_event(name, Vec::new()));
}

/// Mark the innermost span on this thread failed.
pub fn set_error(message: impl std::fmt::Display) {
    with_current(|d| {
        d.status = Status::Error(truncate(&message.to_string(), MAX_VALUE_BYTES).to_string());
    });
}

/// Run `f` inside an internal span named `name`.
pub fn in_span<R>(name: impl Into<String>, f: impl FnOnce(&Span) -> R) -> R {
    let span = span(name).start();
    f(&span)
}

/// Run `f` with every span it starts on this thread recorded (sampled, no
/// pipeline needed) and returned in end order, instead of exported.
/// The test hook: no global state, so parallel tests do not interfere.
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<SpanData>) {
    let outer = CAPTURE.with(|c| c.borrow_mut().replace(Vec::new()));
    let result = f();
    let spans = CAPTURE.with(|c| std::mem::replace(&mut *c.borrow_mut(), outer));
    (result, spans.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_records_without_a_pipeline_or_capture() {
        let span = span("idle").start();
        assert_eq!(span.context(), None);
        assert!(!span.is_recording());
        assert_eq!(current(), None);
    }

    #[test]
    fn children_join_the_current_trace() {
        let ((), spans) = capture(|| {
            let outer = span("outer").kind(SpanKind::Server).start();
            {
                let inner = span("inner").attr("n", 3).start();
                inner.set_attr("n", 4);
                set_attr("via_current", true);
                assert_eq!(current(), inner.context());
            }
            assert_eq!(current(), outer.context());
        });
        assert_eq!(spans.len(), 2);
        let (inner, outer) = (&spans[0], &spans[1]);
        assert_eq!(inner.name, "inner");
        assert_eq!(inner.context.trace_id, outer.context.trace_id);
        assert_eq!(inner.parent, Some(outer.context.span_id));
        assert_eq!(outer.parent, None);
        assert_eq!(inner.attr("n"), Some(&AttrValue::Int(4)));
        assert_eq!(inner.attr("via_current"), Some(&AttrValue::Bool(true)));
        assert!(outer.end_unix_nano >= outer.start_unix_nano);
        assert_eq!(current(), None);
    }

    #[test]
    fn remote_parent_and_root_override_the_current_span() {
        let remote = SpanContext::from_traceparent(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .unwrap();
        let ((), spans) = capture(|| {
            let _outer = span("outer").start();
            let _child = span("remote child").parent(remote).start();
            let _fresh = span("fresh").root().start();
        });
        let child = spans.iter().find(|s| s.name == "remote child").unwrap();
        assert_eq!(child.context.trace_id, remote.trace_id);
        assert_eq!(child.parent, Some(remote.span_id));
        let fresh = spans.iter().find(|s| s.name == "fresh").unwrap();
        assert_eq!(fresh.parent, None);
        assert_ne!(fresh.context.trace_id, remote.trace_id);
    }

    #[test]
    fn ending_an_outer_span_ends_inner_ones_once() {
        let ((), spans) = capture(|| {
            let outer = span("outer").start();
            let inner = span("inner").start();
            drop(outer);
            assert_eq!(current(), None);
            let replacement = span("replacement").start();
            inner.set_attr("stale", true);
            drop(inner);
            assert_eq!(current(), replacement.context());
        });
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["inner", "outer", "replacement"]);
        assert!(spans.iter().all(|s| s.attr("stale").is_none()));
    }

    #[test]
    fn spans_put_their_ids_in_the_log_context() {
        let (ids, _) = capture(|| {
            let span = span("logged").start();
            let ctx = span.context().unwrap();
            let logged = sutegi_log::get("trace_id").and_then(|v| v.as_str().map(String::from));
            (ctx.trace_id.to_string(), logged)
        });
        assert_eq!(Some(ids.0), ids.1);
        assert!(sutegi_log::get("trace_id").is_none());
    }

    #[test]
    fn limits_bound_attributes_events_and_values() {
        let ((), spans) = capture(|| {
            let span = span("big").start();
            for i in 0..MAX_ATTRS + 5 {
                span.set_attr(&format!("k{i}"), i);
            }
            for _ in 0..MAX_EVENTS + 2 {
                span.add_event("e");
            }
            span.set_error("é".repeat(MAX_VALUE_BYTES));
        });
        let span = &spans[0];
        assert_eq!(span.attrs.len(), MAX_ATTRS);
        assert_eq!(span.dropped_attrs, 5);
        assert_eq!(span.events.len(), MAX_EVENTS);
        assert_eq!(span.dropped_events, 2);
        let Status::Error(message) = &span.status else {
            panic!("status not set")
        };
        assert!(message.len() <= MAX_VALUE_BYTES);
    }

    #[test]
    fn a_panic_marks_the_span_failed() {
        let (result, spans) = capture(|| {
            std::panic::catch_unwind(|| {
                let _span = span("doomed").start();
                panic!("boom");
            })
        });
        assert!(result.is_err());
        assert_eq!(spans[0].status, Status::Error("panicked".into()));
    }
}
