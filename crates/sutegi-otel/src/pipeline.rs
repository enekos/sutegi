use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::id::{SpanContext, TraceId};
use crate::otlp::OtlpHttp;
use crate::span::{AttrValue, SpanData};

/// Decides whether a new span records. Unsampled spans still propagate their
/// trace id, flagged unsampled, so downstream services agree.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Sampler {
    AlwaysOn,
    AlwaysOff,
    /// Sample this fraction of traces, keyed on the trace id so every service
    /// using the same ratio keeps the same traces.
    Ratio(f64),
    /// Follow the parent's decision; use the inner sampler for root spans.
    ParentBased(Box<Sampler>),
}

impl Default for Sampler {
    fn default() -> Sampler {
        Sampler::ParentBased(Box::new(Sampler::AlwaysOn))
    }
}

impl Sampler {
    pub fn should_sample(&self, parent: Option<&SpanContext>, trace_id: TraceId) -> bool {
        match self {
            Sampler::AlwaysOn => true,
            Sampler::AlwaysOff => false,
            Sampler::Ratio(ratio) => ratio_keeps(*ratio, trace_id),
            Sampler::ParentBased(root) => match parent {
                Some(parent) => parent.sampled,
                None => root.should_sample(None, trace_id),
            },
        }
    }
}

fn ratio_keeps(ratio: f64, trace_id: TraceId) -> bool {
    if ratio.is_nan() || ratio <= 0.0 {
        return false;
    }
    if ratio >= 1.0 {
        return true;
    }
    let threshold = ratio * (u64::MAX as f64);
    (trace_id.low_u64() as f64) < threshold
}

/// Where finished spans go. Runs on the pipeline's export thread, one batch
/// at a time; a panic is caught and counted as a failed batch.
pub trait Exporter: Send + 'static {
    /// # Errors
    /// A description of why the batch was not delivered. The pipeline counts
    /// it and moves on; it does not retry.
    fn export(&mut self, resource: &Resource, batch: &[SpanData]) -> Result<(), String>;
}

/// Keeps nothing beyond the in-process ring behind [`recent`]: tracing for
/// `/__traces` without a collector.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoExport;

impl Exporter for NoExport {
    fn export(&mut self, _: &Resource, _: &[SpanData]) -> Result<(), String> {
        Ok(())
    }
}

/// The attributes that identify this process on every exported span.
#[derive(Clone, Debug, PartialEq)]
pub struct Resource {
    pub attrs: Vec<(String, AttrValue)>,
}

impl Resource {
    pub fn service_name(&self) -> Option<&str> {
        self.attrs.iter().find_map(|(k, v)| match v {
            AttrValue::Str(s) if k == "service.name" => Some(s.as_str()),
            _ => None,
        })
    }
}

/// Pipeline settings. Build with [`Config::new`] or [`Config::from_env`],
/// then [`install`].
pub struct Config {
    resource: Resource,
    sampler: Sampler,
    exporter: Box<dyn Exporter>,
    max_queue: usize,
    max_batch: usize,
    batch_delay: Duration,
    keep_recent: usize,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("resource", &self.resource)
            .field("sampler", &self.sampler)
            .field("max_queue", &self.max_queue)
            .field("max_batch", &self.max_batch)
            .field("batch_delay", &self.batch_delay)
            .field("keep_recent", &self.keep_recent)
            .finish_non_exhaustive()
    }
}

const DEFAULT_ENDPOINT: &str = "http://localhost:4318/v1/traces";

impl Config {
    /// A pipeline that keeps recent spans in memory and exports nothing until
    /// you set an [`exporter`](Config::exporter).
    pub fn new(service_name: &str) -> Config {
        Config {
            resource: Resource {
                attrs: vec![
                    ("service.name".into(), AttrValue::from(service_name)),
                    ("telemetry.sdk.name".into(), AttrValue::from("sutegi")),
                    ("telemetry.sdk.language".into(), AttrValue::from("rust")),
                    (
                        "telemetry.sdk.version".into(),
                        AttrValue::from(env!("CARGO_PKG_VERSION")),
                    ),
                ],
            },
            sampler: Sampler::default(),
            exporter: Box::new(NoExport),
            max_queue: 2048,
            max_batch: 512,
            batch_delay: Duration::from_secs(2),
            keep_recent: 256,
        }
    }

    /// Read the standard `OTEL_*` variables:
    ///
    /// - `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` (`k=v,k=v`)
    /// - `OTEL_TRACES_SAMPLER` (`always_on`, `always_off`, `traceidratio`,
    ///   `parentbased_*`) and `OTEL_TRACES_SAMPLER_ARG`
    /// - `OTEL_TRACES_EXPORTER` (`otlp`, the default, or `none`)
    /// - `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, or `OTEL_EXPORTER_OTLP_ENDPOINT`
    ///   plus `/v1/traces`; default `http://localhost:4318/v1/traces`
    /// - `OTEL_EXPORTER_OTLP_[TRACES_]HEADERS` and `_TIMEOUT` (ms)
    /// - `OTEL_EXPORTER_OTLP_[TRACES_]PROTOCOL`: `http/json` or
    ///   `http/protobuf` (both are sent as JSON); `grpc` is refused.
    ///
    /// # Errors
    /// A malformed variable, an `https` endpoint, or the `grpc` protocol.
    pub fn from_env(default_service_name: &str) -> Result<Config, String> {
        Config::from_vars(default_service_name, |k| std::env::var(k).ok())
    }

    pub(crate) fn from_vars(
        default_service_name: &str,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Config, String> {
        let var = |k: &str| {
            var(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mut resource_attrs = Vec::new();
        if let Some(raw) = var("OTEL_RESOURCE_ATTRIBUTES") {
            for (k, v) in key_values(&raw, "OTEL_RESOURCE_ATTRIBUTES")? {
                resource_attrs.push((k, AttrValue::Str(v)));
            }
        }
        let service = var("OTEL_SERVICE_NAME")
            .or_else(|| {
                resource_attrs.iter().find_map(|(k, v)| match v {
                    AttrValue::Str(s) if k == "service.name" => Some(s.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| default_service_name.to_string());
        let mut config = Config::new(&service);
        for (k, v) in resource_attrs {
            if k != "service.name" {
                config = config.resource_attr(&k, v);
            }
        }
        let arg = var("OTEL_TRACES_SAMPLER_ARG");
        if let Some(name) = var("OTEL_TRACES_SAMPLER") {
            config.sampler = sampler_from_env(&name, arg.as_deref())?;
        }
        let exporter = var("OTEL_TRACES_EXPORTER").unwrap_or_else(|| "otlp".into());
        match exporter.as_str() {
            "none" => return Ok(config),
            "otlp" => {}
            other => return Err(format!("OTEL_TRACES_EXPORTER={other} is not supported")),
        }
        let protocol = var("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL")
            .or_else(|| var("OTEL_EXPORTER_OTLP_PROTOCOL"));
        if let Some(p) = protocol
            && p != "http/json"
            && p != "http/protobuf"
        {
            return Err(format!(
                "OTLP protocol {p} is not supported: sutegi exports http/json"
            ));
        }
        let endpoint = match var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") {
            Some(e) => e,
            None => match var("OTEL_EXPORTER_OTLP_ENDPOINT") {
                Some(base) => format!("{}/v1/traces", base.trim_end_matches('/')),
                None => DEFAULT_ENDPOINT.into(),
            },
        };
        let mut otlp = OtlpHttp::new(&endpoint)?;
        let headers =
            var("OTEL_EXPORTER_OTLP_TRACES_HEADERS").or_else(|| var("OTEL_EXPORTER_OTLP_HEADERS"));
        if let Some(raw) = headers {
            for (k, v) in key_values(&raw, "OTEL_EXPORTER_OTLP_HEADERS")? {
                otlp = otlp.header(&k, &v)?;
            }
        }
        let timeout =
            var("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT").or_else(|| var("OTEL_EXPORTER_OTLP_TIMEOUT"));
        if let Some(ms) = timeout {
            let ms: u64 = ms
                .parse()
                .map_err(|_| format!("OTEL_EXPORTER_OTLP_TIMEOUT={ms} is not milliseconds"))?;
            otlp = otlp.timeout(Duration::from_millis(ms.max(1)));
        }
        Ok(config.exporter(otlp))
    }

    #[must_use]
    pub fn sampler(mut self, sampler: Sampler) -> Config {
        self.sampler = sampler;
        self
    }

    #[must_use]
    pub fn exporter(mut self, exporter: impl Exporter) -> Config {
        self.exporter = Box::new(exporter);
        self
    }

    #[must_use]
    pub fn resource_attr(mut self, key: &str, value: impl Into<AttrValue>) -> Config {
        let value = value.into();
        match self.resource.attrs.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.resource.attrs.push((key.to_string(), value)),
        }
        self
    }

    /// Spans buffered for export before new ones are dropped (and counted).
    #[must_use]
    pub fn max_queue(mut self, n: usize) -> Config {
        self.max_queue = n.max(1);
        self
    }

    #[must_use]
    pub fn max_batch(mut self, n: usize) -> Config {
        self.max_batch = n.max(1);
        self
    }

    /// How long a partial batch waits before it is exported anyway.
    #[must_use]
    pub fn batch_delay(mut self, delay: Duration) -> Config {
        self.batch_delay = delay.max(Duration::from_millis(1));
        self
    }

    /// Finished spans kept in memory for [`recent`] (`/__traces`). 0 turns
    /// the ring off.
    #[must_use]
    pub fn keep_recent(mut self, n: usize) -> Config {
        self.keep_recent = n;
        self
    }
}

fn sampler_from_env(name: &str, arg: Option<&str>) -> Result<Sampler, String> {
    let ratio = || -> Result<f64, String> {
        match arg {
            None => Ok(1.0),
            Some(a) => a
                .parse::<f64>()
                .ok()
                .filter(|r| (0.0..=1.0).contains(r))
                .ok_or_else(|| format!("OTEL_TRACES_SAMPLER_ARG={a} is not a ratio in [0, 1]")),
        }
    };
    let parent = |root: Sampler| Sampler::ParentBased(Box::new(root));
    Ok(match name {
        "always_on" => Sampler::AlwaysOn,
        "always_off" => Sampler::AlwaysOff,
        "traceidratio" => Sampler::Ratio(ratio()?),
        "parentbased_always_on" => parent(Sampler::AlwaysOn),
        "parentbased_always_off" => parent(Sampler::AlwaysOff),
        "parentbased_traceidratio" => parent(Sampler::Ratio(ratio()?)),
        other => return Err(format!("OTEL_TRACES_SAMPLER={other} is not supported")),
    })
}

fn key_values(raw: &str, var: &str) -> Result<Vec<(String, String)>, String> {
    raw.split(',')
        .filter(|pair| !pair.trim().is_empty())
        .map(|pair| {
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| format!("{var}: expected key=value, got {pair:?}"))?;
            let k = percent_decode(k.trim());
            let v = percent_decode(v.trim());
            if k.is_empty() {
                return Err(format!("{var}: empty key"));
            }
            Ok((k, v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match decoded {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

enum Msg {
    Span(Box<SpanData>),
    Flush(SyncSender<()>),
}

struct Pipeline {
    sampler: Sampler,
    tx: SyncSender<Msg>,
    keep_recent: usize,
}

static PIPELINE: RwLock<Option<Pipeline>> = RwLock::new(None);
static RECENT: Mutex<VecDeque<SpanData>> = Mutex::new(VecDeque::new());
static EXPORTED: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);

/// `None` when no pipeline is installed: the caller makes a no-op span.
pub(crate) fn should_sample(parent: Option<&SpanContext>, trace_id: TraceId) -> Option<bool> {
    let guard = PIPELINE.read().unwrap_or_else(PoisonError::into_inner);
    guard
        .as_ref()
        .map(|p| p.sampler.should_sample(parent, trace_id))
}

pub(crate) fn submit(span: SpanData) {
    let guard = PIPELINE.read().unwrap_or_else(PoisonError::into_inner);
    let Some(pipeline) = guard.as_ref() else {
        return;
    };
    if pipeline.keep_recent > 0 {
        let mut recent = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
        while recent.len() >= pipeline.keep_recent {
            recent.pop_front();
        }
        recent.push_back(span.clone());
    }
    match pipeline.tx.try_send(Msg::Span(Box::new(span))) {
        Ok(()) => {}
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The most recently finished spans, oldest first.
pub fn recent() -> Vec<SpanData> {
    RECENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

/// Lifetime counters for the export pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub exported: u64,
    pub dropped: u64,
    pub failed: u64,
}

pub fn stats() -> Stats {
    Stats {
        exported: EXPORTED.load(Ordering::Relaxed),
        dropped: DROPPED.load(Ordering::Relaxed),
        failed: FAILED.load(Ordering::Relaxed),
    }
}

/// Whether a pipeline is installed in this process.
pub fn installed() -> bool {
    PIPELINE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some()
}

/// Install the process-wide pipeline and start its export thread. Keep the
/// returned [`Provider`] alive for as long as spans should be exported:
/// `let _otel = install(..)?;` — not `let _ = ...`, which drops it at once.
///
/// # Errors
/// A pipeline is already installed, or the export thread cannot spawn.
pub fn install(config: Config) -> Result<Provider, String> {
    let mut slot = PIPELINE.write().unwrap_or_else(PoisonError::into_inner);
    if slot.is_some() {
        return Err("an OpenTelemetry pipeline is already installed".into());
    }
    let (tx, rx) = mpsc::sync_channel(config.max_queue);
    let worker = Worker {
        resource: config.resource,
        exporter: config.exporter,
        max_batch: config.max_batch,
        delay: config.batch_delay,
        failures_logged: 0,
    };
    let handle = std::thread::Builder::new()
        .name("sutegi-otel-export".into())
        .spawn(move || worker.run(&rx))
        .map_err(|e| format!("spawn export thread: {e}"))?;
    *slot = Some(Pipeline {
        sampler: config.sampler,
        tx: tx.clone(),
        keep_recent: config.keep_recent,
    });
    Ok(Provider {
        handle: Some(handle),
        flush: tx,
    })
}

/// [`Config::from_env`] then [`install`]. `Ok(None)` when
/// `OTEL_SDK_DISABLED=true`.
///
/// # Errors
/// As [`Config::from_env`] and [`install`].
pub fn install_from_env(default_service_name: &str) -> Result<Option<Provider>, String> {
    let disabled =
        std::env::var("OTEL_SDK_DISABLED").is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"));
    if disabled {
        return Ok(None);
    }
    install(Config::from_env(default_service_name)?).map(Some)
}

/// Owns the installed pipeline. Dropping it uninstalls the pipeline, exports
/// what is queued and joins the export thread.
#[must_use = "dropping the provider shuts tracing down"]
pub struct Provider {
    handle: Option<JoinHandle<()>>,
    flush: SyncSender<Msg>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("running", &self.handle.is_some())
            .finish_non_exhaustive()
    }
}

impl Provider {
    /// Export everything queued so far. Returns `false` if the export thread
    /// did not confirm within `timeout`.
    pub fn flush(&self, timeout: Duration) -> bool {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + timeout;
        let mut msg = Msg::Flush(done_tx);
        loop {
            match self.flush.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    msg = back;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        done_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }

    /// Uninstall, export what is queued and join the export thread.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let pipeline = PIPELINE
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(pipeline);
        let (closed, _) = mpsc::sync_channel(0);
        drop(std::mem::replace(&mut self.flush, closed));
        if handle.join().is_err() {
            sutegi_log::error!("otel", "export thread panicked");
        }
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Worker {
    resource: Resource,
    exporter: Box<dyn Exporter>,
    max_batch: usize,
    delay: Duration,
    failures_logged: u64,
}

impl Worker {
    fn run(mut self, rx: &mpsc::Receiver<Msg>) {
        let mut batch: Vec<SpanData> = Vec::with_capacity(self.max_batch);
        let mut deadline = Instant::now() + self.delay;
        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Msg::Span(span)) => {
                    batch.push(*span);
                    if batch.len() >= self.max_batch {
                        self.export(&mut batch);
                        deadline = Instant::now() + self.delay;
                    }
                }
                Ok(Msg::Flush(done)) => {
                    self.export(&mut batch);
                    if done.try_send(()).is_err() {
                        sutegi_log::debug!("otel", "flush caller stopped waiting");
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.export(&mut batch);
                    deadline = Instant::now() + self.delay;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.export(&mut batch);
                    return;
                }
            }
        }
    }

    fn export(&mut self, batch: &mut Vec<SpanData>) {
        if batch.is_empty() {
            return;
        }
        let n = batch.len() as u64;
        let exporter = &mut self.exporter;
        let resource = &self.resource;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            exporter.export(resource, batch)
        }))
        .unwrap_or_else(|_| Err("exporter panicked".into()));
        batch.clear();
        match result {
            Ok(()) => {
                EXPORTED.fetch_add(n, Ordering::Relaxed);
            }
            Err(error) => {
                let failed = FAILED.fetch_add(n, Ordering::Relaxed) + n;
                if self.failures_logged == 0 || self.failures_logged.is_power_of_two() {
                    sutegi_log::warn!(
                        "otel",
                        "span export failed",
                        error = error,
                        spans = n,
                        failed_total = failed
                    );
                }
                self.failures_logged += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(low: u64) -> TraceId {
        let mut bytes = [0u8; 16];
        bytes[0] = 1;
        bytes[8..].copy_from_slice(&low.to_be_bytes());
        TraceId::from_bytes(bytes)
    }

    #[test]
    fn ratio_sampler_keys_on_the_trace_id() {
        let half = Sampler::Ratio(0.5);
        assert!(half.should_sample(None, trace(0)));
        assert!(half.should_sample(None, trace(u64::MAX / 4)));
        assert!(!half.should_sample(None, trace(u64::MAX / 4 * 3)));
        assert!(!Sampler::Ratio(0.0).should_sample(None, trace(0)));
        assert!(!Sampler::Ratio(f64::NAN).should_sample(None, trace(0)));
        assert!(Sampler::Ratio(1.0).should_sample(None, trace(u64::MAX)));
    }

    #[test]
    fn parent_based_follows_the_parent() {
        let sampler = Sampler::ParentBased(Box::new(Sampler::AlwaysOff));
        let mut parent = SpanContext {
            trace_id: trace(1),
            span_id: crate::SpanId::from_bytes([1; 8]),
            sampled: true,
        };
        assert!(sampler.should_sample(Some(&parent), parent.trace_id));
        parent.sampled = false;
        assert!(!Sampler::default().should_sample(Some(&parent), parent.trace_id));
        assert!(!sampler.should_sample(None, trace(1)));
    }

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k| owned.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn env_config_reads_the_standard_variables() {
        let config = Config::from_vars(
            "fallback",
            vars(&[
                ("OTEL_SERVICE_NAME", "billing"),
                (
                    "OTEL_RESOURCE_ATTRIBUTES",
                    "deployment.environment=prod, team=a%2Cb",
                ),
                ("OTEL_TRACES_SAMPLER", "parentbased_traceidratio"),
                ("OTEL_TRACES_SAMPLER_ARG", "0.25"),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318/"),
                ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key=s3cret"),
            ]),
        )
        .unwrap();
        assert_eq!(config.resource.service_name(), Some("billing"));
        assert!(
            config
                .resource
                .attrs
                .contains(&("team".into(), AttrValue::from("a,b")))
        );
        assert_eq!(
            config.sampler,
            Sampler::ParentBased(Box::new(Sampler::Ratio(0.25)))
        );
    }

    #[test]
    fn env_config_defaults_and_rejections() {
        let config = Config::from_vars("fallback", vars(&[])).unwrap();
        assert_eq!(config.resource.service_name(), Some("fallback"));
        assert_eq!(config.sampler, Sampler::default());
        let from_resource = Config::from_vars(
            "fallback",
            vars(&[("OTEL_RESOURCE_ATTRIBUTES", "service.name=from-attrs")]),
        )
        .unwrap();
        assert_eq!(from_resource.resource.service_name(), Some("from-attrs"));
        let rejected = [
            ("OTEL_TRACES_SAMPLER", "jaeger_remote"),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector:4318"),
            ("OTEL_TRACES_EXPORTER", "zipkin"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "novalue"),
            ("OTEL_EXPORTER_OTLP_TIMEOUT", "soon"),
        ];
        for (k, v) in rejected {
            assert!(Config::from_vars("x", vars(&[(k, v)])).is_err(), "{k}={v}");
        }
        assert!(
            Config::from_vars(
                "x",
                vars(&[
                    ("OTEL_TRACES_SAMPLER", "traceidratio"),
                    ("OTEL_TRACES_SAMPLER_ARG", "2")
                ])
            )
            .is_err()
        );
    }

    #[test]
    fn percent_decoding_keeps_malformed_escapes() {
        assert_eq!(percent_decode("a%20b%zz%4"), "a b%zz%4");
    }
}
