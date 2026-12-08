//! The web spine: a route table, middleware chain, ergonomic extractors, and
//! the runtime **introspection registry** that makes a sutegi app
//! self-describing.
//!
//! Every route is registered with a human/agent-readable doc string. Models
//! and tools register their schemas. At runtime, `GET /__introspect` returns
//! the full surface of the application as JSON — so an AI agent can discover
//! what the app can do without ever reading the source.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use std::time::Duration;
pub use sutegi_http::{
    Body, Limits, Method, Request, RequestBody, Response, SseSink, StreamSink, UploadLimits,
};
use sutegi_json::{Json, Number};

mod access;
mod download;
mod files;
#[cfg(feature = "otel")]
mod otel;
pub use access::{AccessLog, REQUEST_ID_HEADER};
pub use download::{Disposition, download, download_with};
mod rate_limit;
pub use rate_limit::{RateLimit, rate_limit};
mod respond;
pub use respond::{Error, IntoResponse};

pub mod schema;

#[cfg(feature = "ws")]
pub mod ws;
#[cfg(feature = "ws")]
pub use ws::Ws;

/// Path parameters captured from a route pattern (`:name` segments).
pub type Params = BTreeMap<String, String>;

/// A type-indexed bag of shared application state, populated by [`App::state`]
/// and read back with [`Ctx::state`].
type StateMap = HashMap<TypeId, Arc<dyn Any + Send + Sync>>;

fn state_ref<T: Any + Send + Sync>(map: &StateMap) -> Option<&T> {
    map.get(&TypeId::of::<T>())
        .and_then(|a| a.downcast_ref::<T>())
}

fn state_or_panic<T: Any + Send + Sync>(map: &StateMap) -> &T {
    state_ref(map).unwrap_or_else(|| {
        panic!(
            "no state of type `{}` registered — add it with `App::state(...)`",
            std::any::type_name::<T>()
        )
    })
}

/// Everything a request handler needs: the [`Request`], the captured path
/// [`Params`], and typed access to shared application state.
///
/// Handlers take a single `&Ctx` and return anything that is [`IntoResponse`]
/// — including `Result<_, Error>`, so `?` works:
///
/// ```ignore
/// app.post("/todos", "create", |c| {
///     let todo: Todo = c.validated()?;      // parse + validate the body
///     let id = todo.save(c.db::<Db>())?;    // shared state, no Arc/Mutex
///     Ok((201, Todo { id, ..todo }.to_json()))
/// });
/// ```
pub struct Ctx<'a> {
    /// The raw request.
    pub req: &'a Request,
    /// Path parameters captured from the route pattern.
    pub params: Params,
    state: Arc<StateMap>,
}

impl Ctx<'_> {
    /// A captured path parameter (`:name`), if present.
    pub fn param(&self, key: &str) -> Option<&str> {
        self.params.get(key).map(String::as_str)
    }

    /// A request header, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.req.header(name)
    }

    /// The query string parsed into a map.
    pub fn query(&self) -> BTreeMap<String, String> {
        query_params(self.req)
    }

    /// A form-encoded body parsed into a map.
    pub fn form(&self) -> BTreeMap<String, String> {
        form_body(self.req)
    }

    /// The request body parsed as JSON (empty body → empty object; malformed
    /// body → a `400` [`Error`]; a body that is not declared JSON → `415`, see
    /// [`json_body`]).
    pub fn json(&self) -> Result<Json, Error> {
        if !is_json_request(self.req) {
            return Err(Error::new(415, UNSUPPORTED_JSON_TYPE));
        }
        parse_json(self.req).map_err(Error::bad_request)
    }

    /// Shared state of type `T`, registered via [`App::state`].
    ///
    /// Panics if no state of that type was registered — a wiring bug, caught on
    /// the first request. Use [`Ctx::try_state`] for the fallible form.
    pub fn state<T: Any + Send + Sync>(&self) -> &T {
        state_or_panic(&self.state)
    }

    /// Shared state of type `T`, or `None` if it was never registered.
    pub fn try_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        state_ref(&self.state)
    }

    /// The database backend held in state — sugar for [`Ctx::state`] pinned to a
    /// [`Backend`](sutegi_orm::Backend) type. `c.db::<Db>()` / `c.db::<Pg>()`.
    #[cfg(feature = "orm")]
    pub fn db<B: sutegi_orm::Backend + Any + Send + Sync>(&self) -> &B {
        self.state::<B>()
    }

    /// Route-model binding: hydrate model `T` from the `key` path parameter over
    /// the backend `B` held in state, or return a ready `404`/`500` [`Error`].
    /// `c.model::<Todo, Db>("id")?`.
    #[cfg(feature = "orm")]
    pub fn model<T, B>(&self, key: &str) -> Result<T, Error>
    where
        T: sutegi_orm::Model + sutegi_orm::row::FromRow,
        B: sutegi_orm::Backend + Any + Send + Sync,
    {
        let raw = self
            .param(key)
            .ok_or_else(|| Error::not_found("not found"))?;
        let id = match raw.parse::<i64>() {
            Ok(n) => sutegi_orm::Value::Int(n),
            Err(_) => sutegi_orm::Value::Text(raw.to_string()),
        };
        match T::find_typed(self.db::<B>(), id) {
            Ok(Some(m)) => Ok(m),
            Ok(None) => Err(Error::not_found("not found")),
            Err(e) => Err(Error::internal(e)),
        }
    }

    /// Parse the JSON body and validate it against `rules`, returning the parsed
    /// [`Json`] on success or a `422` [`Error`] carrying the field errors.
    #[cfg(feature = "validate")]
    pub fn validate(&self, rules: &sutegi_validate::Ruleset) -> Result<Json, Error> {
        let body = self.json()?;
        if let Err(errs) = rules.validate(&body) {
            return Err(Error::unprocessable("validation failed").with_fields(errs.to_json()));
        }
        Ok(body)
    }

    /// Parse **and** validate the JSON body into a typed model in one step,
    /// using the model's own [`Validate`](sutegi_validate::Validate) rules and
    /// the lenient [`FromInput`](sutegi_orm::FromInput) hydrator (so a partial
    /// create payload — no `id`, no defaulted flags — still works).
    /// `let todo: Todo = c.validated()?;`
    #[cfg(all(feature = "validate", feature = "orm"))]
    pub fn validated<T>(&self) -> Result<T, Error>
    where
        T: sutegi_orm::FromInput + sutegi_validate::Validate,
    {
        let body = self.json()?;
        if let Err(errs) = T::rules().validate(&body) {
            return Err(Error::unprocessable("validation failed").with_fields(errs.to_json()));
        }
        T::from_input(&body).map_err(Error::unprocessable)
    }

    /// Parse **and** validate a URL-encoded form body into a typed model.
    /// Arrays (e.g. `tags[]=a&tags[]=b`) and booleans/numbers are inferred
    /// automatically so validation rules like `integer` and `bool` work correctly.
    #[cfg(all(feature = "validate", feature = "orm"))]
    pub fn validated_form<T>(&self) -> Result<T, Error>
    where
        T: sutegi_orm::FromInput + sutegi_validate::Validate,
    {
        let body_str = std::str::from_utf8(&self.req.body)
            .map_err(|_| Error::bad_request("body is not valid UTF-8"))?;
        let body = form_to_json(body_str);
        if let Err(errs) = T::rules().validate(&body) {
            return Err(Error::unprocessable("validation failed").with_fields(errs.to_json()));
        }
        T::from_input(&body).map_err(Error::unprocessable)
    }

    /// Parse **and** validate the query string into a typed model.
    #[cfg(all(feature = "validate", feature = "orm"))]
    pub fn validated_query<T>(&self) -> Result<T, Error>
    where
        T: sutegi_orm::FromInput + sutegi_validate::Validate,
    {
        let body = form_to_json(&self.req.query);
        if let Err(errs) = T::rules().validate(&body) {
            return Err(Error::unprocessable("validation failed").with_fields(errs.to_json()));
        }
        T::from_input(&body).map_err(Error::unprocessable)
    }

    /// Parse **and** validate the path parameters (e.g. `/users/:id`) into a typed model.
    #[cfg(all(feature = "validate", feature = "orm"))]
    pub fn validated_path<T>(&self) -> Result<T, Error>
    where
        T: sutegi_orm::FromInput + sutegi_validate::Validate,
    {
        let mut map = BTreeMap::new();
        for (k, v) in &self.params {
            map.insert(k.clone(), infer_json_type(v));
        }
        let body = Json::Obj(map);
        if let Err(errs) = T::rules().validate(&body) {
            return Err(Error::unprocessable("validation failed").with_fields(errs.to_json()));
        }
        T::from_input(&body).map_err(Error::unprocessable)
    }
}

/// The owned context handed to AI tool closures ([`App::tool`] /
/// [`App::stream_tool`]). Like [`Ctx`] it exposes typed state, but it owns its
/// data so a streaming tool can keep using it after the response has begun.
pub struct ToolCtx {
    state: Arc<StateMap>,
    /// Path parameters (always empty for `/__tools/:name` beyond `name`).
    pub params: Params,
}

impl ToolCtx {
    /// Shared state of type `T`, registered via [`App::state`].
    pub fn state<T: Any + Send + Sync>(&self) -> &T {
        state_or_panic(&self.state)
    }

    /// Shared state of type `T`, or `None` if it was never registered.
    pub fn try_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        state_ref(&self.state)
    }

    /// The database backend held in state (see [`Ctx::db`]).
    #[cfg(feature = "orm")]
    pub fn db<B: sutegi_orm::Backend + Any + Send + Sync>(&self) -> &B {
        self.state::<B>()
    }
}

pub use sutegi_http::{Lifecycle, Phase};

pub struct ListenerCtx {
    lifecycle: Lifecycle,
    name: String,
    state: Arc<StateMap>,
    shutdown: Arc<AtomicBool>,
}

impl ListenerCtx {
    pub fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn should_stop(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    pub fn state<T: Any + Send + Sync>(&self) -> &T {
        state_or_panic(&self.state)
    }

    pub fn try_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        state_ref(&self.state)
    }

    #[cfg(feature = "orm")]
    pub fn db<B: sutegi_orm::Backend + Any + Send + Sync>(&self) -> &B {
        self.state::<B>()
    }
}

struct ListenerDef {
    name: String,
    doc: String,
    run: Box<dyn FnOnce(ListenerCtx) + Send + 'static>,
}

/// A request handler: takes a [`Ctx`], returns a [`Response`]. Registered forms
/// accept any [`IntoResponse`]; this is the boxed, erased form the router runs.
pub type Handler = Box<dyn Fn(&Ctx) -> Response + Send + Sync + 'static>;

/// A middleware: inspects a request before routing. Returning `Some(resp)`
/// short-circuits (e.g. auth rejection); `None` lets the request continue.
pub type Middleware = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync + 'static>;

/// The shareable form of a middleware, used by route groups.
pub type MwFn = dyn Fn(&Request) -> Option<Response> + Send + Sync + 'static;

/// A reference-counted, shareable middleware (build with [`mw`]).
pub type Mw = std::sync::Arc<MwFn>;

/// An after-middleware: transforms the outgoing response (e.g. adds headers).
pub type AfterMiddleware = Box<dyn Fn(&Request, Response) -> Response + Send + Sync + 'static>;

/// Wrap a closure as a shareable group middleware.
pub fn mw(f: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static) -> Mw {
    std::sync::Arc::new(f)
}

/// A non-streaming tool body: validated JSON args in, JSON (or [`Error`]) out.
type UnaryToolFn = Box<dyn Fn(&ToolCtx, Json) -> Result<Json, Error> + Send + Sync + 'static>;

/// A streaming tool body: emits Server-Sent Events through the [`SseSink`].
type StreamToolFn =
    Box<dyn Fn(&ToolCtx, Json, &mut SseSink) -> std::io::Result<()> + Send + Sync + 'static>;

/// The callable body of an AI tool.
enum ToolBody {
    Unary(UnaryToolFn),
    Stream(StreamToolFn),
}

/// A registered AI tool: name, description, JSON-Schema parameters, and body.
struct ToolDef {
    name: String,
    description: String,
    schema: Json,
    body: ToolBody,
}

impl ToolDef {
    fn is_stream(&self) -> bool {
        matches!(self.body, ToolBody::Stream(_))
    }
}

/// One compiled segment of a route pattern: a literal to compare, a `:name`
/// parameter to capture, or a trailing `*name` rest segment that captures
/// everything remaining (zero or more segments, slashes included) — what
/// static file serving needs for nested paths like `/assets/img/logo.png`.
enum Seg {
    Lit(String),
    Param(String),
    Rest(String),
}

/// Compile a `/users/:id`-style pattern once, at registration time, so
/// matching never re-splits (or re-allocates) the pattern per request.
fn compile_pattern(pattern: &str) -> Vec<Seg> {
    pattern
        .trim_matches('/')
        .split('/')
        .map(|s| {
            if let Some(name) = s.strip_prefix(':') {
                Seg::Param(name.to_string())
            } else if let Some(name) = s.strip_prefix('*') {
                Seg::Rest(name.to_string())
            } else {
                Seg::Lit(s.to_string())
            }
        })
        .collect()
}

type UploadHandler = dyn Fn(&Ctx, &mut RequestBody<'_>) -> Response + Send + Sync;
type ServiceCall = dyn Fn(Request, Option<&mut RequestBody<'_>>) -> Response + Send + Sync;
struct BuiltService {
    call: Box<ServiceCall>,
    routes: Arc<Vec<Route>>,
}
impl sutegi_http::Service for BuiltService {
    fn handle(&self, req: Request) -> Response {
        (self.call)(req, None)
    }
    fn upload_limits(&self, req: &Request) -> Option<UploadLimits> {
        match_route(&self.routes, req.method, &split_segments(&req.path))
            .and_then(|(r, _)| r.upload.as_ref().map(|(limits, _)| *limits))
    }
    fn handle_upload(&self, req: Request, body: &mut RequestBody<'_>) -> Response {
        (self.call)(req, Some(body))
    }
}

struct Route {
    upload: Option<(UploadLimits, Arc<UploadHandler>)>,
    method: Method,
    pattern: String,
    /// `pattern`, compiled by [`compile_pattern`].
    segs: Vec<Seg>,
    doc: String,
    handler: Handler,
    /// Group-scoped middleware run before this route's handler.
    middleware: Vec<Mw>,
}

/// The application: a builder you configure with routes, state, tools, and
/// middleware, then `serve()` (or `run()`).
pub struct App {
    lifecycle: Lifecycle,
    drain_timeout: std::time::Duration,
    name: String,
    routes: Vec<Route>,
    middleware: Vec<Middleware>,
    ops_guard: Option<Middleware>,
    /// Explicit opt-in to serving the ops surface with no guard. Off by
    /// default: no guard and no opt-in means the surface is closed (403).
    ops_public: bool,
    /// Extra `Host` names an [`ops_public`](App::ops_public) surface answers
    /// to, beyond loopback.
    ops_hosts: Vec<String>,
    models: Vec<Json>,
    capabilities: Option<Json>,
    search: Vec<Json>,
    tools: Vec<Json>,
    tool_defs: Vec<ToolDef>,
    state: StateMap,
    listeners: Vec<ListenerDef>,
    workers: usize,
    readiness: Option<Box<dyn Fn() -> bool + Send + Sync + 'static>>,
    after: Vec<AfterMiddleware>,
    access_log: Option<AccessLog>,
    limits: Limits,
    #[cfg(feature = "otel")]
    trust_traceparent: bool,
    #[cfg(feature = "ws")]
    ws_config: sutegi_ws::WsConfig,
    #[cfg(feature = "ws")]
    ws_runtime: Option<Arc<sutegi_ws::WsRuntime>>,
}

/// Process-wide request counters, exposed at `/__metrics` in Prometheus text
/// format for pod scraping.
#[derive(Default)]
struct Metrics {
    total: AtomicU64,
    in_flight: AtomicI64,
    c2xx: AtomicU64,
    c4xx: AtomicU64,
    c5xx: AtomicU64,
    other: AtomicU64,
}

impl Metrics {
    fn record(&self, status: u16) {
        self.total.fetch_add(1, Ordering::Relaxed);
        let bucket = match status / 100 {
            2 => &self.c2xx,
            4 => &self.c4xx,
            5 => &self.c5xx,
            _ => &self.other,
        };
        bucket.fetch_add(1, Ordering::Relaxed);
    }

    fn prometheus(&self) -> String {
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "# HELP sutegi_requests_total Total HTTP requests handled.\n\
             # TYPE sutegi_requests_total counter\n\
             sutegi_requests_total {}\n\
             # HELP sutegi_requests_in_flight Requests currently being handled.\n\
             # TYPE sutegi_requests_in_flight gauge\n\
             sutegi_requests_in_flight {}\n\
             # HELP sutegi_responses_total Responses by status class.\n\
             # TYPE sutegi_responses_total counter\n\
             sutegi_responses_total{{class=\"2xx\"}} {}\n\
             sutegi_responses_total{{class=\"4xx\"}} {}\n\
             sutegi_responses_total{{class=\"5xx\"}} {}\n\
             sutegi_responses_total{{class=\"other\"}} {}\n",
            load(&self.total),
            self.in_flight.load(Ordering::Relaxed),
            load(&self.c2xx),
            load(&self.c4xx),
            load(&self.c5xx),
            load(&self.other),
        )
    }
}

/// Counts one request in flight for as long as it lives — so an unwinding
/// after-hook or access logger cannot leave the gauge permanently raised.
struct InFlight<'a>(&'a AtomicI64);

impl<'a> InFlight<'a> {
    fn enter(metrics: &'a Metrics) -> InFlight<'a> {
        metrics.in_flight.fetch_add(1, Ordering::Relaxed);
        InFlight(&metrics.in_flight)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The response for a handler that panicked: a 500 rendered through
/// [`Error`], so the panic message is logged but never sent to the client.
fn panic_response(payload: &(dyn Any + Send)) -> Response {
    let detail = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    Error::internal(format!("handler panicked: {detail}")).into_response()
}

impl App {
    pub fn new(name: &str) -> App {
        App {
            lifecycle: Lifecycle::new(),
            drain_timeout: std::time::Duration::from_secs(5),
            name: name.to_string(),
            routes: Vec::new(),
            middleware: Vec::new(),
            ops_guard: None,
            ops_public: false,
            ops_hosts: Vec::new(),
            models: Vec::new(),
            capabilities: None,
            search: Vec::new(),
            tools: Vec::new(),
            tool_defs: Vec::new(),
            state: StateMap::new(),
            listeners: Vec::new(),
            workers: 8,
            readiness: None,
            after: Vec::new(),
            access_log: None,
            limits: Limits::default(),
            #[cfg(feature = "otel")]
            trust_traceparent: true,
            #[cfg(feature = "ws")]
            ws_config: sutegi_ws::WsConfig::default(),
            #[cfg(feature = "ws")]
            ws_runtime: None,
        }
    }

    /// Register a piece of shared application state, retrievable in any handler
    /// via [`Ctx::state`] (or [`Ctx::db`] for a database backend). One value per
    /// type; registering the same type again replaces it. The value must be
    /// `Send + Sync` (e.g. a pooled [`Db`](sutegi_orm::db::Db) or
    /// [`Pg`](sutegi_orm::pg::Pg), or your own `AppState` struct).
    pub fn state<T: Any + Send + Sync>(mut self, value: T) -> App {
        self.state.insert(TypeId::of::<T>(), Arc::new(value));
        self
    }

    /// Replace the server resource limits (body/header caps, socket timeout).
    pub fn limits(mut self, limits: Limits) -> App {
        self.limits = limits;
        self
    }

    /// Max accepted request-body size in bytes (HTTP 413 above it).
    pub fn max_body(mut self, bytes: usize) -> App {
        self.limits.max_body = bytes;
        self
    }

    /// Per-socket read/write timeout (slowloris protection); `None` disables it.
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> App {
        self.limits.timeout = timeout;
        self
    }

    /// Register an after-middleware that transforms every outgoing response
    /// (e.g. [`cors`] to add CORS headers). Applied in registration order.
    pub fn after(
        mut self,
        transform: impl Fn(&Request, Response) -> Response + Send + Sync + 'static,
    ) -> App {
        self.after.push(Box::new(transform));
        self
    }

    pub fn access_log(mut self, log: AccessLog) -> App {
        self.access_log = Some(log);
        self
    }

    /// Set the worker thread count (default 8).
    /// Whether a request's server span continues the caller's trace from an
    /// inbound `traceparent` header (the default), or always starts a new
    /// one. Turn it off on an edge facing untrusted clients, who could
    /// otherwise pick trace ids and force sampling.
    #[cfg(feature = "otel")]
    pub fn trust_traceparent(mut self, trust: bool) -> App {
        self.trust_traceparent = trust;
        self
    }

    pub fn workers(mut self, n: usize) -> App {
        self.workers = n;
        self
    }

    /// A streamed request route. Header middleware and `authorize` run before
    /// the handler reads any body bytes. Uploads always close their HTTP connection.
    pub fn upload<R: IntoResponse>(
        mut self,
        method: Method,
        pattern: &str,
        doc: &str,
        limits: UploadLimits,
        authorize: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
        handler: impl Fn(&Ctx, &mut RequestBody<'_>) -> R + Send + Sync + 'static,
    ) -> App {
        self.routes.push(Route {
            method,
            pattern: pattern.to_owned(),
            segs: compile_pattern(pattern),
            doc: doc.to_owned(),
            middleware: vec![Arc::new(authorize)],
            handler: Box::new(|_| text(400, "this route requires a streaming HTTP body")),
            upload: Some((
                limits,
                Arc::new(move |ctx, body| handler(ctx, body).into_response()),
            )),
        });
        self
    }

    /// Register a readiness probe used by `GET /__ready` (returns 503 when it
    /// yields `false`). Use it to gate traffic on dependencies — e.g. a live DB
    /// connection — so Kubernetes won't route to a pod that isn't ready.
    pub fn readiness(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> App {
        self.readiness = Some(Box::new(check));
        self
    }

    /// Register a route for any method, with a doc string surfaced via
    /// `/__introspect`. The handler takes a [`Ctx`] and returns any
    /// [`IntoResponse`].
    pub fn route<R: IntoResponse>(
        mut self,
        method: Method,
        pattern: &str,
        doc: &str,
        handler: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> App {
        self.routes.push(Route {
            upload: None,
            method,
            pattern: pattern.to_string(),
            segs: compile_pattern(pattern),
            doc: doc.to_string(),
            handler: Box::new(move |c: &Ctx| handler(c).into_response()),
            middleware: Vec::new(),
        });
        self
    }

    /// Tune the WebSocket engine (shard count, frame/message caps, ping and
    /// idle timers, buffering, connection cap). Call **before** the first
    /// [`App::ws`] registration — that's what starts the reactor.
    #[cfg(feature = "ws")]
    pub fn ws_config(mut self, config: sutegi_ws::WsConfig) -> App {
        debug_assert!(
            self.ws_runtime.is_none(),
            "ws_config must come before the first .ws(...) route"
        );
        self.ws_config = config;
        self
    }

    /// Register a WebSocket endpoint. `GET pattern` answers the RFC 6455
    /// handshake, hands the socket to the shared reactor, and frees the HTTP
    /// worker; `ws` holds the endpoint's callbacks (see [`Ws`]).
    ///
    /// The first registration starts the reactor threads (configure them
    /// first via [`App::ws_config`]).
    #[cfg(feature = "ws")]
    pub fn ws(mut self, pattern: &str, doc: &str, ws: Ws) -> App {
        let runtime = match &self.ws_runtime {
            Some(rt) => Arc::clone(rt),
            None => {
                let rt = sutegi_ws::WsRuntime::start_with_lifecycle(
                    self.ws_config.clone(),
                    self.lifecycle.clone(),
                )
                .expect("sutegi-ws: failed to start reactor (kqueue/epoll/pipe unavailable)");
                self.ws_runtime = Some(Arc::clone(&rt));
                let monitor = Arc::clone(&rt);
                self = self.get(
                    "/__ws",
                    "WebSocket queue and connection statistics.",
                    move |_| {
                        let stats = monitor.stats();
                        json(
                            200,
                            &Json::obj(vec![
                                ("connections", Json::int(stats.connections as i64)),
                                ("pending_commands", Json::int(stats.pending_commands as i64)),
                                ("pending_bytes", Json::int(stats.pending_bytes as i64)),
                                ("rejected_sends", Json::int(stats.rejected_sends as i64)),
                            ]),
                        )
                    },
                );
                rt
            }
        };
        let handlers = Arc::new(ws.handlers);
        self.route(Method::Get, pattern, doc, move |c: &Ctx| {
            ws::upgrade_response(c.req, &runtime, &handlers)
        })
    }

    /// Mount a channel hub: `GET pattern` becomes the WebSocket endpoint
    /// speaking the channel protocol, and `GET /__channels` serves the
    /// agent manifest (protocol description + every channel's patterns,
    /// docs, and schemas — gated by [`App::ops_guard`] like the rest of the
    /// `/__` surface).
    ///
    /// The hub's [`check_origin`](sutegi_channels::Channels::check_origin) /
    /// [`allow_any_origin`](sutegi_channels::Channels::allow_any_origin) /
    /// [`authorize`](sutegi_channels::Channels::authorize) gates are applied
    /// to the handshake (same-origin by default). Keep a `hub.clone()` to broadcast from HTTP
    /// handlers or background threads.
    #[cfg(feature = "channels")]
    pub fn channels(mut self, pattern: &str, doc: &str, hub: sutegi_channels::ChannelHub) -> App {
        let manifest = hub.manifest(pattern);
        self = self.get(
            "/__channels",
            "The channel manifest: envelope protocol, topics, event schemas.",
            move |_c: &Ctx| json(200, &manifest),
        );
        let (origins, authorize) = hub.upgrade_gates();
        let mut ws = Ws::new();
        if let Some(origins) = origins {
            ws = ws.check_origin(origins);
        }
        if hub.allows_any_origin() {
            ws = ws.allow_any_origin();
        }
        if let Some(gate) = authorize {
            ws = ws.authorize(move |req: &Request| gate(req));
        }
        let dispatch = hub.dispatch_config();
        let (open, message, close) = (hub.clone(), hub.clone(), hub);
        ws = ws
            .on_open(move |conn, req| open.on_open(conn, req))
            .on_message(move |conn, msg| message.on_message(conn, msg))
            .on_close(move |conn, code| close.on_close(conn, code));
        if let Some(config) = dispatch {
            ws = ws
                .dispatch(config)
                .expect("invalid channel dispatch configuration");
        }
        self.ws(pattern, doc, ws)
    }

    /// Mount an actor runtime at `GET /__actors`: scheduler counters plus
    /// state, mailbox depth, and message count for every live actor — the
    /// Observer-lite half of the agent contract, gated by
    /// [`App::ops_guard`] like the rest of the `/__` surface.
    #[cfg(feature = "actors")]
    pub fn actors(self, runtime: sutegi_actors::Runtime) -> App {
        self.get(
            "/__actors",
            "Live actors: scheduler counters, state, mailbox depth, messages.",
            move |_c: &Ctx| json(200, &runtime.snapshot_json()),
        )
    }

    /// Register a non-streaming AI tool: a `name`, a `description`, its JSON
    /// Schema `parameters` (build with [`schema`]), and a closure that receives
    /// the shared state via [`ToolCtx`] and the validated JSON `args`. Mounted
    /// automatically at `POST /__tools/:name` and listed in the `/__tools`
    /// manifest + `/__introspect`.
    ///
    /// # Panics
    /// With the `validate` feature, when `parameters` uses a JSON Schema
    /// keyword the validator cannot enforce (see
    /// `sutegi_validate::check_schema`) — refused at startup rather than
    /// silently skipped on every call.
    pub fn tool<F>(mut self, name: &str, description: &str, parameters: Json, call: F) -> App
    where
        F: Fn(&ToolCtx, Json) -> Result<Json, Error> + Send + Sync + 'static,
    {
        assert_enforceable_schema(name, &parameters);
        self.tool_defs.push(ToolDef {
            name: name.to_string(),
            description: description.to_string(),
            schema: parameters,
            body: ToolBody::Unary(Box::new(call)),
        });
        self
    }

    /// Register a streaming AI tool, invoked at `POST /__tools/:name/stream` and
    /// answered as Server-Sent Events. The closure emits tokens through the
    /// [`SseSink`]; it owns its [`ToolCtx`], so it may keep streaming after the
    /// response has begun.
    ///
    /// # Panics
    /// As [`App::tool`], on a schema the validator cannot enforce.
    pub fn stream_tool<F>(mut self, name: &str, description: &str, parameters: Json, run: F) -> App
    where
        F: Fn(&ToolCtx, Json, &mut SseSink) -> std::io::Result<()> + Send + Sync + 'static,
    {
        assert_enforceable_schema(name, &parameters);
        self.tool_defs.push(ToolDef {
            name: name.to_string(),
            description: description.to_string(),
            schema: parameters,
            body: ToolBody::Stream(Box::new(run)),
        });
        self
    }

    pub fn listener<F>(mut self, name: &str, doc: &str, run: F) -> App
    where
        F: FnOnce(ListenerCtx) + Send + 'static,
    {
        self.listeners.push(ListenerDef {
            name: name.to_string(),
            doc: doc.to_string(),
            run: Box::new(run),
        });
        self
    }

    /// Register a group of routes sharing a path `prefix` and group-scoped
    /// `middleware`: `app.group("/api", vec![mw(auth)], |g| g.get(...))`.
    pub fn group(
        mut self,
        prefix: &str,
        middleware: Vec<Mw>,
        build: impl FnOnce(Group) -> Group,
    ) -> App {
        let group = build(Group {
            prefix: prefix.to_string(),
            middleware,
            routes: Vec::new(),
        });
        self.routes.extend(group.routes);
        self
    }

    pub fn get<R: IntoResponse>(
        self,
        pattern: &str,
        doc: &str,
        handler: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> App {
        self.route(Method::Get, pattern, doc, handler)
    }

    /// Serve a directory of static files under `prefix` (a trailing `*path`
    /// rest route). `prefix = "/"` makes `dir` the site root; a directory
    /// (or the bare prefix) serves its `index.html`. Traversal, dotfiles,
    /// backslashes and symlinks resolving outside `dir` are 404s. Files are
    /// streamed (GET/HEAD, single byte ranges) with `nosniff`, never read
    /// whole into memory. Routes match in registration order, so
    /// register API routes first and `static_dir` last.
    pub fn static_dir(self, prefix: &str, dir: impl Into<std::path::PathBuf>) -> App {
        let root: std::path::PathBuf = dir.into();
        let pattern = format!("{}/*path", prefix.trim_end_matches('/'));
        let doc = format!("Static files from {}.", root.display());
        self.get(&pattern, &doc, move |c: &Ctx| {
            files::serve(c.req, &root, c.param("path").unwrap_or(""))
        })
    }

    pub fn post<R: IntoResponse>(
        self,
        pattern: &str,
        doc: &str,
        handler: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> App {
        self.route(Method::Post, pattern, doc, handler)
    }

    pub fn put<R: IntoResponse>(
        self,
        pattern: &str,
        doc: &str,
        handler: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> App {
        self.route(Method::Put, pattern, doc, handler)
    }

    pub fn delete<R: IntoResponse>(
        self,
        pattern: &str,
        doc: &str,
        handler: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> App {
        self.route(Method::Delete, pattern, doc, handler)
    }

    /// Add a middleware to the front-of-request chain.
    pub fn middleware(
        mut self,
        mw: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
    ) -> App {
        self.middleware.push(Box::new(mw));
        self
    }

    /// Guard the agent/ops surface. The closure runs for every `/__`-prefixed
    /// request *except* the `/__health`/`/__ready` probes — i.e. for
    /// `/__introspect`, `/__metrics`, `/__tools*` (tool invocation) and any
    /// `/__`-mounted route such as `/__migrations`. Returning `Some(resp)`
    /// denies the request with that response; `None` lets it through.
    ///
    /// The surface is **closed by default**: with neither a guard nor
    /// [`ops_public`](Self::ops_public), every guarded `/__` request answers
    /// `403 Forbidden` — tool invocation runs arbitrary app code against shared
    /// state and introspection discloses the whole route/model map, so they
    /// must never be reachable by accident. Set a guard here — e.g. require a
    /// shared token or an internal network. This runs ahead of the global
    /// [`middleware`](Self::middleware) chain, and unlike the probes and
    /// pre-`0.5.2` behaviour, it *can* gate `/__introspect` and `/__metrics`.
    /// ```ignore
    /// let expected = format!("Bearer {token}");
    /// app.ops_guard(move |req| match req.header("authorization") {
    ///     Some(h) if sutegi_crypto::constant_time_eq(h.as_bytes(), expected.as_bytes()) => None,
    ///     _ => Some(Response::new(401).with_body(&b"unauthorized"[..])),
    /// })
    /// ```
    /// [`bearer`] builds exactly this guard: `app.ops_guard(bearer(&token))`.
    pub fn ops_guard(
        mut self,
        guard: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
    ) -> App {
        self.ops_guard = Some(Box::new(guard));
        self
    }

    /// Serve the ops/agent surface (`/__introspect`, `/__metrics`, `/__tools*`
    /// and every other `/__`-mounted route) **without any guard**. Only for
    /// local development or a listener that is unreachable from outside; a
    /// set [`ops_guard`](Self::ops_guard) still takes precedence. [`App::serve`]
    /// prints a warning when this is on.
    ///
    /// The unguarded surface only answers requests whose `Host` is a loopback
    /// name (`localhost`, `*.localhost`, `127.0.0.0/8`, `[::1]`) or one listed
    /// with [`ops_hosts`](Self::ops_hosts); anything else gets `403`. That
    /// closes DNS rebinding: a page on `evil.example` re-pointed at
    /// `127.0.0.1` still sends `Host: evil.example`.
    pub fn ops_public(mut self) -> App {
        self.ops_public = true;
        self
    }

    /// Additional `Host` names (port ignored, case-insensitive) an
    /// [`ops_public`](Self::ops_public) surface answers to, e.g. a dev
    /// container's `app` or `app.internal`. Has no effect under an
    /// [`ops_guard`](Self::ops_guard).
    pub fn ops_hosts<S: Into<String>>(mut self, hosts: impl IntoIterator<Item = S>) -> App {
        self.ops_hosts
            .extend(hosts.into_iter().map(|h| h.into().to_ascii_lowercase()));
        self
    }

    /// Record a model schema (see `sutegi_orm::schema_json`) for introspection.
    pub fn register_model(mut self, schema: Json) -> App {
        self.models.push(schema);
        self
    }

    /// Record a tool schema for introspection.
    pub fn register_tool(mut self, schema: Json) -> App {
        self.tools.push(schema);
        self
    }

    /// Record the backend's [capability
    /// descriptor](sutegi_orm::BackendCaps) for introspection:
    /// `app.register_capabilities(db.capabilities())`. `/__introspect` gains a
    /// `capabilities` block agents read before reaching for a feature.
    #[cfg(feature = "orm")]
    pub fn register_capabilities(mut self, caps: sutegi_orm::BackendCaps) -> App {
        self.capabilities = Some(caps.to_json());
        self
    }

    /// Record a full-text-searchable table for introspection: `/__introspect`
    /// gains a `search` entry naming the table and its searched columns, so an
    /// agent can discover what's searchable without source access.
    pub fn register_search(mut self, table: &str, cols: &[&str]) -> App {
        self.search.push(Json::obj(vec![
            ("table", Json::str(table)),
            (
                "columns",
                Json::arr(cols.iter().map(|c| Json::str(*c)).collect()),
            ),
        ]));
        self
    }

    /// Build the JSON description of the entire application surface.
    fn introspection(&self) -> Json {
        let routes = self
            .routes
            .iter()
            .map(|r| {
                Json::obj(vec![
                    ("method", Json::str(r.method.as_str())),
                    ("pattern", Json::str(r.pattern.clone())),
                    ("doc", Json::str(r.doc.clone())),
                    ("streaming_upload", Json::Bool(r.upload.is_some())),
                ])
            })
            .collect();
        let mut doc = vec![
            ("name", Json::str(self.name.clone())),
            ("framework", Json::str("sutegi")),
            ("version", Json::str(env!("CARGO_PKG_VERSION"))),
            ("routes", Json::arr(routes)),
            ("models", Json::arr(self.models.clone())),
            ("tools", Json::arr(self.tools.clone())),
            (
                "endpoints",
                Json::obj(vec![
                    ("introspect", Json::str("/__introspect")),
                    ("health", Json::str("/__health")),
                    ("ready", Json::str("/__ready")),
                    ("metrics", Json::str("/__metrics")),
                    #[cfg(feature = "otel")]
                    ("traces", Json::str("/__traces")),
                ]),
            ),
        ];
        let mut caps = self
            .capabilities
            .clone()
            .unwrap_or_else(|| Json::obj(vec![]));
        #[cfg(feature = "ws")]
        if self.ws_runtime.is_some()
            && let Json::Obj(ref mut values) = caps
        {
            values.insert("ws_backpressure".into(), Json::Bool(true));
            values.insert("ws_handler_dispatch".into(), Json::str("opt-in"));
            values.insert("ws_draining".into(), Json::Bool(true));
        }
        if self.routes.iter().any(|r| r.upload.is_some())
            && let Json::Obj(ref mut values) = caps
        {
            values.insert("streaming_uploads".into(), Json::Bool(true));
        }
        if caps.as_object().is_some_and(|values| !values.is_empty()) {
            doc.push(("capabilities", caps));
        }
        if !self.search.is_empty() {
            doc.push(("search", Json::arr(self.search.clone())));
        }
        if !self.listeners.is_empty() {
            let listeners = self
                .listeners
                .iter()
                .map(|l| {
                    Json::obj(vec![
                        ("name", Json::str(l.name.clone())),
                        ("doc", Json::str(l.doc.clone())),
                    ])
                })
                .collect();
            doc.push(("listeners", Json::arr(listeners)));
        }
        Json::obj(doc)
    }

    /// Build the request service closure (shared by every `run*` variant).
    fn into_service(mut self) -> (usize, Limits, Vec<ListenerDef>, Arc<StateMap>, BuiltService) {
        // Mount any registered AI tools as routes + introspection entries.
        if !self.tool_defs.is_empty() {
            self = self.mount_tools();
        }
        let limits = self.limits;
        let introspect = self.introspection();
        let listeners = std::mem::take(&mut self.listeners);
        // Framework `/__` routes (tools, channels, actors, …) match ahead of the
        // app's own: they are mounted last, so a catch-all like
        // `static_dir("/")` registered earlier would otherwise shadow
        // `GET /__tools`. Stable, so relative order within each half holds.
        // Sorted after `introspection()` so the advertised order is unchanged.
        self.routes
            .sort_by_key(|r| !matches!(r.segs.first(), Some(Seg::Lit(s)) if s.starts_with("__")));
        let routes = Arc::new(self.routes);
        let middleware = Arc::new(self.middleware);
        let after = Arc::new(self.after);
        let access_log = Arc::new(self.access_log);
        let logs_exposed = self.ops_guard.is_some();
        let ops_public = self.ops_public;
        let ops_hosts = std::mem::take(&mut self.ops_hosts);
        let ops_guard = Arc::new(self.ops_guard);
        let ops_failures = rate_limit::Buckets::new(
            OPS_GUARD_FAILURES,
            OPS_GUARD_FAILURE_WINDOW,
            OPS_GUARD_MAX_CLIENTS,
        );
        let readiness = Arc::new(self.readiness);
        let lifecycle = self.lifecycle.clone();
        let state = Arc::new(self.state);
        let listener_state = Arc::clone(&state);
        let metrics = Arc::new(Metrics::default());
        let workers = self.workers;
        #[cfg(feature = "otel")]
        let trust_traceparent = self.trust_traceparent;

        let streaming_routes = Arc::clone(&routes);
        let service = move |req: Request, mut body: Option<&mut RequestBody<'_>>| -> Response {
            let _in_flight = InFlight::enter(&metrics);
            #[cfg(feature = "otel")]
            let server_span = otel::server_span(&req, trust_traceparent);
            let flight = access_log.as_ref().as_ref().map(|log| log.begin(&req));

            // Inner closure so we can post-process (record metrics) on every
            // path — a panicking handler included: it becomes a logged,
            // redacted 500 that still passes through the after-middleware
            // (secure headers, CORS), the access log and the metrics below.
            let resp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Routed segments, computed once. The router trims leading and
                // trailing slashes before splitting, so `//__tools/x` and
                // `/__tools/x/` reach exactly the same route as `/__tools/x` —
                // which means a gate keyed on the raw path string (`starts_with
                // ("/__")`) is bypassable with one extra slash, leaving tool
                // invocation and every other `/__`-mounted route reachable
                // unauthenticated (CWE-288). Gate on the segments the router
                // actually matches instead.
                let segs = split_segments(&req.path);
                let ops_surface = segs.first().is_some_and(|s| s.starts_with("__"));

                // Liveness/readiness probes: always open and matched before any
                // guard — orchestrator probes must not need app credentials and
                // they disclose nothing sensitive.
                match req.path.as_str() {
                    "/__health" => return json(200, &Json::obj(vec![("status", Json::str("ok"))])),
                    "/__ready" => {
                        let ready = lifecycle.phase() == Phase::Running
                            && readiness.as_ref().as_ref().map(|f| f()).unwrap_or(true);
                        let body = Json::obj(vec![(
                            "status",
                            Json::str(if ready { "ready" } else { "not ready" }),
                        )]);
                        return json(if ready { 200 } else { 503 }, &body);
                    }
                    _ => {}
                }

                // Agent/ops surface guard. Gates every other `__`-prefixed
                // endpoint — `/__introspect`, `/__metrics`, `/__tools*` (tool
                // invocation) and any `/__`-mounted route like `/__migrations`.
                // Runs before the global middleware chain AND before routing, so
                // it protects the internal surface (tool routes live in the
                // route table; introspect/metrics are matched below). Unset =
                // closed (403) unless the app opted in with `ops_public()`.
                if ops_surface {
                    match &*ops_guard {
                        Some(guard) => {
                            // The guard runs before the middleware chain, so
                            // an app-wide rate limit never sees these: throttle
                            // failed credentials here, per client, or the
                            // token is open to online brute force.
                            let client = rate_limit::peer_addr(&req).map(rate_limit::client_key);
                            let client = client
                                .unwrap_or(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED));
                            if !ops_failures.has_token(client) {
                                return text(429, "429 Too Many Requests")
                                    .with_header("retry-after", OPS_GUARD_RETRY_AFTER);
                            }
                            if let Some(resp) = guard(&req) {
                                if matches!(resp.status, 401 | 403) {
                                    ops_failures.take(client);
                                }
                                return resp;
                            }
                        }
                        None if ops_public => {
                            if !ops_host_allowed(&req, &ops_hosts) {
                                return Error::forbidden(
                                    "ops surface: Host is not loopback or an App::ops_hosts entry",
                                )
                                .into_response();
                            }
                        }
                        None => {
                            return Error::forbidden(
                                "ops surface is closed: configure App::ops_guard \
                                 (or App::ops_public for local development)",
                            )
                            .into_response();
                        }
                    }
                }

                // Global middleware chain — first responder wins. Now runs
                // ahead of `/__metrics` and `/__introspect` (matched just
                // below), so an app-wide auth / rate-limit guard covers them —
                // previously they were dispatched before this loop and could
                // not be protected by middleware at all.
                for mw in middleware.iter() {
                    if let Some(resp) = mw(&req) {
                        return resp;
                    }
                }

                // Sensitive operational endpoints: reachable only past the ops
                // guard and the global middleware chain above.
                match req.path.as_str() {
                    "/__metrics" => {
                        let mut body = metrics.prometheus();
                        body.push_str(&access::log_metrics());
                        #[cfg(feature = "otel")]
                        body.push_str(&otel::metrics());
                        return Response::new(200)
                            .with_header("content-type", "text/plain; version=0.0.4")
                            .with_body(body.into_bytes());
                    }
                    "/__logs" if logs_exposed => {
                        return json(200, &access::recent_logs(&req));
                    }
                    #[cfg(feature = "otel")]
                    "/__traces" if logs_exposed => {
                        return json(200, &otel::recent_traces(&req));
                    }
                    "/__introspect" => return json(200, &introspect),
                    _ => {}
                }

                // Route table (run group-scoped middleware before the handler).
                if let Some((route, params)) = match_route(&routes, req.method, &segs) {
                    #[cfg(feature = "otel")]
                    otel::name_route(server_span.as_ref(), &req, &route.pattern);
                    for mw in &route.middleware {
                        if let Some(resp) = mw(&req) {
                            return resp;
                        }
                    }
                    let ctx = Ctx {
                        req: &req,
                        params,
                        state: Arc::clone(&state),
                    };
                    if let (Some((_, upload)), Some(body)) = (&route.upload, body.as_deref_mut()) {
                        return upload(&ctx, body);
                    }
                    return (route.handler)(&ctx);
                }

                // Distinguish "no such path" from "wrong method"; a 405 must
                // say what is allowed (RFC 9110 §15.5.6).
                if let Some(allow) = allowed_methods(&routes, &segs) {
                    return text(405, "405 Method Not Allowed").with_header("allow", &allow);
                }
                not_found()
            }))
            .unwrap_or_else(|payload| panic_response(payload.as_ref()));

            let resp = match body {
                Some(body) if body.failure().is_some() => Response::new(body.failure().unwrap()),
                Some(body) if (200..300).contains(&resp.status) && body.remaining() != 0 => {
                    Response::new(400)
                }
                _ => resp,
            };
            // After-middleware: transform the outgoing response (CORS, etc.).
            let resp = after.iter().fold(resp, |r, hook| hook(&req, r));
            #[cfg(feature = "otel")]
            otel::record_status(server_span.as_ref(), resp.status);
            let resp = match (flight, access_log.as_ref()) {
                (Some(flight), Some(log)) => log.finish(flight, &req, resp),
                _ => resp,
            };
            #[cfg(feature = "otel")]
            drop(server_span);

            metrics.record(resp.status);
            resp
        };

        (
            workers,
            limits,
            listeners,
            listener_state,
            BuiltService {
                call: Box::new(service),
                routes: streaming_routes,
            },
        )
    }

    /// The app as its bare request-service closure — the same function every
    /// `run*` variant serves over TCP, minus the socket. Feed it a [`Request`]
    /// and get the [`Response`] back: in-process tests and benchmarks without
    /// binding a port. Registered listeners are not spawned.
    pub fn service(self) -> impl Fn(Request) -> Response + Send + Sync + 'static {
        let (_, _, _, _, service) = self.into_service();
        move |req| sutegi_http::Service::handle(&service, req)
    }

    /// Shared lifecycle for admission, listeners and cooperative request cancellation.
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle.clone()
    }

    /// Grace after SIGTERM or the `run_until` flag is set. Default five seconds.
    pub fn drain_timeout(mut self, grace: std::time::Duration) -> Self {
        self.drain_timeout = grace;
        self
    }

    /// Bind to `addr` and serve forever.
    pub fn run(self, addr: &str) -> std::io::Result<()> {
        self.run_until(addr, Arc::new(AtomicBool::new(false)))
    }

    /// The flag starts draining. Readiness fails immediately, existing sockets
    /// keep running until the configured deadline, then transports are stopped.
    /// Uncooperative callbacks are detached; they cannot be killed by Rust.
    pub fn run_until(self, addr: &str, shutdown: Arc<AtomicBool>) -> std::io::Result<()> {
        let lifecycle = self.lifecycle.clone();
        let grace = self.drain_timeout;
        let (workers, limits, listeners, state, service) = self.into_service();
        let listener_stop = Arc::new(AtomicBool::new(false));
        let handles = spawn_listeners(listeners, &state, &listener_stop, &lifecycle);
        let control = lifecycle.clone();
        let monitor = std::thread::spawn(move || {
            while control.phase() != Phase::Stopped {
                if shutdown.load(Ordering::Acquire) {
                    control.drain(grace);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let result =
            sutegi_http::serve_lifecycle(addr, workers, limits, service, lifecycle.clone());
        lifecycle.stop();
        listener_stop.store(true, Ordering::Release);
        let _ = monitor.join();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        for handle in handles {
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        result
    }

    /// Serve until SIGTERM/SIGINT (what Kubernetes sends on pod termination),
    /// then gracefully drain. Requires the `graceful` feature.
    #[cfg(feature = "graceful")]
    pub fn run_graceful(self, addr: &str) -> std::io::Result<()> {
        let flag = Arc::new(AtomicBool::new(false));
        crate::signal::install(Arc::clone(&flag));
        self.run_until(addr, flag)
    }

    /// The one-call production entrypoint. Resolves the bind address from
    /// `argv[1]`, else `HOST:PORT` (defaults `0.0.0.0:8080`); honours a `WORKERS`
    /// env override; prints a short banner; and drains gracefully on SIGTERM
    /// when the `graceful` feature is on (falling back to [`App::run`]).
    pub fn serve(mut self) -> std::io::Result<()> {
        if let Some(n) = std::env::var("WORKERS").ok().and_then(|w| w.parse().ok()) {
            self.workers = n;
        }
        let addr = std::env::args().nth(1).unwrap_or_else(|| {
            let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
            let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
            format!("{host}:{port}")
        });
        println!("sutegi · {} on http://{addr}", self.name);
        println!("  ops: /__health /__ready /__metrics /__introspect");
        if self.ops_guard.is_none() {
            if self.ops_public {
                println!(
                    "  WARNING: ops surface (/__introspect /__metrics /__tools*) is PUBLIC — ops_public() with no ops_guard"
                );
            } else {
                println!(
                    "  ops surface closed (403) — no ops_guard set; only /__health /__ready are served"
                );
            }
        }
        if !self.listeners.is_empty() {
            let names: Vec<&str> = self.listeners.iter().map(|l| l.name.as_str()).collect();
            println!("  listeners: {}", names.join(" "));
        }
        #[cfg(feature = "graceful")]
        {
            self.run_graceful(&addr)
        }
        #[cfg(not(feature = "graceful"))]
        {
            self.run(&addr)
        }
    }

    /// Turn registered [`ToolDef`]s into `/__tools*` routes + introspection
    /// entries. Called once from [`App::into_service`].
    fn mount_tools(mut self) -> App {
        let defs = Arc::new(std::mem::take(&mut self.tool_defs));
        for d in defs.iter() {
            self = self.register_tool(manifest_entry(
                &d.name,
                &d.description,
                d.schema.clone(),
                d.is_stream(),
            ));
        }
        let manifest = Json::arr(
            defs.iter()
                .map(|d| manifest_entry(&d.name, &d.description, d.schema.clone(), d.is_stream()))
                .collect(),
        );
        self = self.get(
            "/__tools",
            "List callable AI tools as an LLM tool-calling manifest.",
            move |_c| json(200, &manifest),
        );
        let invoke = Arc::clone(&defs);
        self = self.post(
            "/__tools/:name",
            "Invoke an AI tool by name with a JSON argument object.",
            move |c: &Ctx| tool_invoke(&invoke, c),
        );
        let stream = Arc::clone(&defs);
        self = self.post(
            "/__tools/:name/stream",
            "Invoke a streaming AI tool by name; response is text/event-stream (SSE).",
            move |c: &Ctx| tool_stream(&stream, c),
        );
        self
    }
}

fn spawn_listeners(
    listeners: Vec<ListenerDef>,
    state: &Arc<StateMap>,
    shutdown: &Arc<AtomicBool>,
    lifecycle: &Lifecycle,
) -> Vec<std::thread::JoinHandle<()>> {
    listeners
        .into_iter()
        .map(|def| {
            let ctx = ListenerCtx {
                lifecycle: lifecycle.clone(),
                name: def.name.clone(),
                state: Arc::clone(state),
                shutdown: Arc::clone(shutdown),
            };
            let run = def.run;
            std::thread::Builder::new()
                .name(format!("sutegi-listener-{}", def.name))
                .spawn(move || {
                    let name = ctx.name.clone();
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(ctx))).is_err()
                    {
                        sutegi_log::error!(
                            "sutegi.listener",
                            "listener panicked and stopped",
                            listener = name
                        );
                    }
                })
                .expect("sutegi: failed to spawn listener thread")
        })
        .collect()
}

fn manifest_entry(name: &str, description: &str, parameters: Json, streaming: bool) -> Json {
    Json::obj(vec![
        ("name", Json::str(name)),
        ("description", Json::str(description)),
        ("input_schema", parameters),
        ("streaming", Json::Bool(streaming)),
    ])
}

/// A tool schema with a keyword the validator would skip is a constraint the
/// author believes holds and does not: refuse it at registration.
#[cfg_attr(
    not(feature = "validate"),
    expect(
        unused_variables,
        reason = "schemas are only checked when the validator is compiled in"
    )
)]
fn assert_enforceable_schema(name: &str, schema: &Json) {
    #[cfg(feature = "validate")]
    if let Err(e) = sutegi_validate::check_schema(schema) {
        panic!("tool `{name}`: {e}");
    }
}

/// Validate `args` against a tool's declared schema (when the `validate` feature
/// is on); returns a ready `422` [`Error`] on failure.
#[cfg_attr(
    not(feature = "validate"),
    expect(
        unused_variables,
        reason = "the arguments are read only by the validator"
    )
)]
fn validate_tool_args(schema: &Json, args: &Json) -> Result<(), Error> {
    #[cfg(feature = "validate")]
    if let Err(errs) = sutegi_validate::validate_schema(schema, args) {
        return Err(Error::unprocessable("validation failed").with_fields(errs.to_json()));
    }
    Ok(())
}

/// A tool call's argument object. The JSON content type is mandatory even
/// for an empty body: without it a web page could fire a `no-cors` POST at
/// `/__tools/x` (see [`declares_json`]) — on an unguarded local surface
/// that is any site the developer visits invoking app code.
fn tool_args(c: &Ctx) -> Result<Json, Error> {
    if !declares_json(c.req) {
        return Err(Error::new(415, UNSUPPORTED_JSON_TYPE));
    }
    parse_json(c.req).map_err(Error::bad_request)
}

/// Failed ops-guard credentials allowed per client before `429`…
const OPS_GUARD_FAILURES: u32 = 10;
/// …refilled over this window.
const OPS_GUARD_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// `retry-after` seconds on a throttled ops request (one refill step).
const OPS_GUARD_RETRY_AFTER: &str = "6";
/// Clients the ops failure throttle tracks at once.
const OPS_GUARD_MAX_CLIENTS: usize = 4096;

/// May an unguarded ([`App::ops_public`]) ops surface answer this request?
/// Yes for a loopback `Host` or one listed in `extra`. A request with no
/// `Host` at all is not from a browser (HTTP/1.1 requires it on the wire,
/// enforced by the parser), so in-process callers pass.
fn ops_host_allowed(req: &Request, extra: &[String]) -> bool {
    let Some(host) = req.header("host") else {
        return true;
    };
    let host = host.trim().to_ascii_lowercase();
    // Strip the port: `[v6]:port`, `name:port`, or a bare name / `[v6]`.
    let name = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((v6, _)) => v6,
            None => return false,
        },
        None => host.split_once(':').map_or(host.as_str(), |(n, _)| n),
    };
    let name = name.trim_end_matches('.');
    if name == "localhost" || name.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = name.parse::<std::net::IpAddr>() {
        return ip.is_loopback() || extra.iter().any(|h| h == name);
    }
    extra.iter().any(|h| h.trim_end_matches('.') == name)
}

fn tool_invoke(defs: &[ToolDef], c: &Ctx) -> Response {
    let name = c.param("name").unwrap_or("").to_string();
    let args = match tool_args(c) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let def = match defs.iter().find(|d| d.name == name && !d.is_stream()) {
        Some(d) => d,
        None => return Error::not_found(format!("unknown tool '{name}'")).into_response(),
    };
    if let Err(e) = validate_tool_args(&def.schema, &args) {
        return e.into_response();
    }
    let tctx = ToolCtx {
        state: Arc::clone(&c.state),
        params: c.params.clone(),
    };
    match &def.body {
        ToolBody::Unary(f) => match f(&tctx, args) {
            Ok(out) => json(200, &out),
            Err(e) => e.into_response(),
        },
        ToolBody::Stream(_) => Error::bad_request(format!(
            "'{name}' is a streaming tool; POST /__tools/{name}/stream"
        ))
        .into_response(),
    }
}

fn tool_stream(defs: &Arc<Vec<ToolDef>>, c: &Ctx) -> Response {
    let name = c.param("name").unwrap_or("").to_string();
    let args = match tool_args(c) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let def = match defs.iter().find(|d| d.name == name && d.is_stream()) {
        Some(d) => d,
        None => {
            return Error::not_found(format!("unknown streaming tool '{name}'")).into_response();
        }
    };
    if let Err(e) = validate_tool_args(&def.schema, &args) {
        return e.into_response();
    }
    // Everything the SSE producer needs must be owned (it runs after we return).
    let tctx = ToolCtx {
        state: Arc::clone(&c.state),
        params: c.params.clone(),
    };
    let defs = Arc::clone(defs);
    sse(move |sink| {
        if let Some(def) = defs.iter().find(|d| d.name == name && d.is_stream())
            && let ToolBody::Stream(f) = &def.body
        {
            return f(&tctx, args, sink);
        }
        Ok(())
    })
}

/// SIGTERM/SIGINT handling for graceful shutdown (only with the `graceful` feature).
#[cfg(feature = "graceful")]
#[expect(unsafe_code, reason = "installing a signal handler is a libc call")]
mod signal {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

    extern "C" fn on_signal(_sig: libc::c_int) {
        // Signal-handler-safe: only an atomic store on an already-published Arc.
        if let Some(flag) = FLAG.get() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn install(flag: Arc<AtomicBool>) {
        let _ = FLAG.set(flag);
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // SAFETY: `on_signal` is async-signal-safe: it only reads an
        // already-initialised OnceLock and does an atomic store.
        unsafe { libc::signal(libc::SIGTERM, handler) };
        // SAFETY: as above.
        unsafe { libc::signal(libc::SIGINT, handler) };
    }
}

/// A builder for a group of routes sharing a prefix and middleware. Created via
/// [`App::group`]. Patterns added here are prefixed; group middleware runs
/// before each route's handler.
pub struct Group {
    prefix: String,
    middleware: Vec<Mw>,
    routes: Vec<Route>,
}

impl Group {
    pub fn route<R: IntoResponse>(
        mut self,
        method: Method,
        pattern: &str,
        doc: &str,
        handler: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> Group {
        let pattern = join_prefix(&self.prefix, pattern);
        self.routes.push(Route {
            upload: None,
            method,
            segs: compile_pattern(&pattern),
            pattern,
            doc: doc.to_string(),
            handler: Box::new(move |c: &Ctx| handler(c).into_response()),
            middleware: self.middleware.clone(),
        });
        self
    }

    pub fn get<R: IntoResponse>(
        self,
        p: &str,
        doc: &str,
        h: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> Group {
        self.route(Method::Get, p, doc, h)
    }
    pub fn post<R: IntoResponse>(
        self,
        p: &str,
        doc: &str,
        h: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> Group {
        self.route(Method::Post, p, doc, h)
    }
    pub fn put<R: IntoResponse>(
        self,
        p: &str,
        doc: &str,
        h: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> Group {
        self.route(Method::Put, p, doc, h)
    }
    pub fn delete<R: IntoResponse>(
        self,
        p: &str,
        doc: &str,
        h: impl Fn(&Ctx) -> R + Send + Sync + 'static,
    ) -> Group {
        self.route(Method::Delete, p, doc, h)
    }
}

/// Join a group prefix and a route pattern into a single normalized path.
fn join_prefix(prefix: &str, pattern: &str) -> String {
    let p = prefix.trim_end_matches('/');
    let s = pattern.trim_start_matches('/');
    if p.is_empty() {
        format!("/{}", s)
    } else if s.is_empty() {
        p.to_string()
    } else {
        format!("{}/{}", p, s)
    }
}

/// Split a request path into segments — once per request, shared by route
/// matching and the 405 method check.
fn split_segments(path: &str) -> Vec<&str> {
    path.trim_matches('/').split('/').collect()
}

/// The route for `method` on `segs`. `HEAD` falls back to the `GET` route
/// (RFC 9110 §9.3.2): the server writes the same head and drops the body.
fn match_route<'a>(
    routes: &'a [Route],
    method: Method,
    segs: &[&str],
) -> Option<(&'a Route, Params)> {
    match_method(routes, method, segs).or_else(|| {
        (method == Method::Head)
            .then(|| match_method(routes, Method::Get, segs))
            .flatten()
    })
}

/// The `Allow` value for a path some route matches, or `None` if none does.
fn allowed_methods(routes: &[Route], segs: &[&str]) -> Option<String> {
    let routed: Vec<Method> = routes
        .iter()
        .filter(|r| match_segs(&r.segs, segs).is_some())
        .map(|r| r.method)
        .collect();
    if routed.is_empty() {
        return None;
    }
    let order = [
        Method::Get,
        Method::Head,
        Method::Post,
        Method::Put,
        Method::Patch,
        Method::Delete,
        Method::Options,
    ];
    let allow: Vec<&str> = order
        .iter()
        .filter(|m| routed.contains(m) || (**m == Method::Head && routed.contains(&Method::Get)))
        .map(Method::as_str)
        .collect();
    Some(allow.join(", "))
}

fn match_method<'a>(
    routes: &'a [Route],
    method: Method,
    segs: &[&str],
) -> Option<(&'a Route, Params)> {
    for r in routes {
        if r.method != method {
            continue;
        }
        if let Some(params) = match_segs(&r.segs, segs) {
            return Some((r, params));
        }
    }
    None
}

/// Match pre-split path segments against a compiled pattern, capturing params.
/// A trailing `Rest` segment absorbs everything left (possibly nothing).
fn match_segs(pattern: &[Seg], path: &[&str]) -> Option<Params> {
    let has_rest = matches!(pattern.last(), Some(Seg::Rest(_)));
    if has_rest {
        if path.len() + 1 < pattern.len() {
            return None;
        }
    } else if pattern.len() != path.len() {
        return None;
    }
    let mut params = Params::new();
    for (i, seg) in pattern.iter().enumerate() {
        match seg {
            Seg::Lit(lit) => {
                if lit != path[i] {
                    return None;
                }
            }
            Seg::Param(name) => {
                params.insert(name.clone(), path[i].to_string());
            }
            Seg::Rest(name) => {
                params.insert(name.clone(), path.get(i..).unwrap_or(&[]).join("/"));
                break;
            }
        }
    }
    Some(params)
}

// ---- response helpers -----------------------------------------------------

/// A `text/plain` response.
pub fn text(status: u16, body: &str) -> Response {
    Response::new(status).with_body(body.as_bytes().to_vec())
}

/// An `application/json` response from a `Json` value. Serializes straight
/// into one buffer via [`Json::write_to`] — `to_string()` would build that
/// buffer inside `Display` and then copy it again.
pub fn json(status: u16, value: &Json) -> Response {
    let mut body = String::with_capacity(128);
    value.write_to(&mut body);
    Response::new(status)
        .with_header("content-type", "application/json; charset=utf-8")
        .with_body(body.into_bytes())
}

/// A canned 404.
pub fn not_found() -> Response {
    text(404, "404 Not Found")
}

/// A `text/html` response.
pub fn html(status: u16, body: &str) -> Response {
    Response::new(status)
        .with_header("content-type", "text/html; charset=utf-8")
        .with_body(body.as_bytes().to_vec())
}

/// A `302 Found` redirect to `location`.
pub fn redirect(location: &str) -> Response {
    Response::new(302).with_header("location", location)
}

/// An empty response with just a status code.
pub fn status(code: u16) -> Response {
    Response::new(code)
}

/// A `204 No Content`.
pub fn no_content() -> Response {
    Response::new(204)
}

/// A pre-middleware that logs `METHOD /path` for each request and continues.
pub fn logger() -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static {
    |req: &Request| {
        sutegi_log::info!(
            "http",
            "request",
            method = req.method.as_str(),
            path = req.path
        );
        None
    }
}

/// A pre-middleware that answers CORS preflight (`OPTIONS`) with `204` and the
/// permitted origin. Pair with [`cors`] (an after-middleware) for full CORS.
pub fn cors_preflight(origin: &str) -> impl Fn(&Request) -> Option<Response> + Send + Sync + use<> {
    let origin = origin.to_string();
    move |req: &Request| {
        if req.method == Method::Options {
            Some(
                Response::new(204)
                    .with_header("access-control-allow-origin", &origin)
                    .with_header(
                        "access-control-allow-methods",
                        "GET,POST,PUT,DELETE,OPTIONS",
                    )
                    .with_header("access-control-allow-headers", "*"),
            )
        } else {
            None
        }
    }
}

/// An after-middleware that stamps `Access-Control-Allow-Origin` onto every
/// response. Register with [`App::after`].
pub fn cors(origin: &str) -> impl Fn(&Request, Response) -> Response + Send + Sync + use<> {
    let origin = origin.to_string();
    move |_req: &Request, resp: Response| resp.with_header("access-control-allow-origin", &origin)
}

/// A pre-middleware answering CORS preflight for a **credentialed** frontend —
/// one whose `fetch` carries `credentials: 'include'` so a session cookie
/// reaches an API on another origin.
///
/// This is not [`cors_preflight`] with one extra header. Three things differ,
/// and each is a way a credentialed setup fails while looking configured:
///
///   * **The origin must be exact.** `*` is illegal once credentials are in
///     play, and the browser's response is to drop the reply — not to report a
///     CORS error anyone will see in the network tab. There is deliberately no
///     wildcard path through this function.
///   * **`Allow-Headers: *` stops being a wildcard.** With credentials it is
///     matched literally, so the very first JSON `POST` — `content-type:
///     application/json`, which is not a safelisted value — is refused by a
///     server that believes it allows everything. The requested headers are
///     echoed back instead.
///   * **A preflight is either cached or paid for on every mutating call.**
///     Without `Max-Age` each `POST` costs two round trips.
///
/// Pair with [`cors_credentialed`], which stamps the same pair of headers onto
/// the real response; a preflight that passes and a reply the browser then
/// discards is the confusing half-configured state.
pub fn cors_preflight_credentialed(
    origin: &str,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + use<> {
    let origin = origin.to_string();
    move |req: &Request| {
        if req.method != Method::Options {
            return None;
        }
        // Echoing what was asked for keeps this correct as the client grows new
        // headers; the origin check above is what actually gates access.
        let requested = req
            .header("access-control-request-headers")
            .unwrap_or("content-type");
        Some(
            Response::new(204)
                .with_header("access-control-allow-origin", &origin)
                .with_header("access-control-allow-credentials", "true")
                .with_header(
                    "access-control-allow-methods",
                    "GET,POST,PUT,DELETE,OPTIONS",
                )
                .with_header("access-control-allow-headers", requested)
                .with_header("access-control-max-age", "86400")
                .with_header("vary", "origin, access-control-request-headers"),
        )
    }
}

/// An after-middleware pairing with [`cors_preflight_credentialed`]: the exact
/// origin plus `Access-Control-Allow-Credentials`, on every response.
///
/// Both headers are required on the *real* response, not just the preflight.
/// Omitting them here is the failure that reads as "CORS works, but every
/// request returns nothing": the preflight passes, the request is made, the
/// server answers, and the browser refuses to hand the body to the page.
pub fn cors_credentialed(
    origin: &str,
) -> impl Fn(&Request, Response) -> Response + Send + Sync + use<> {
    let origin = origin.to_string();
    move |_req: &Request, resp: Response| {
        // Idempotent, because this also runs over the responses the preflight
        // middleware already finished. Two `Access-Control-Allow-Origin`
        // headers is not a lenient version of one — the browser fails the
        // request outright — and `curl` reports a perfectly good `204` either
        // way, so the mistake survives every check that is not a real browser.
        if resp
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("access-control-allow-origin"))
        {
            return resp;
        }
        resp.with_header("access-control-allow-origin", &origin)
            .with_header("access-control-allow-credentials", "true")
            .with_header("vary", "origin")
    }
}

/// A pre-middleware requiring `Authorization: Bearer <token>`; else `401`.
/// The header is compared in constant time (no early exit on a mismatch).
pub fn bearer(token: &str) -> impl Fn(&Request) -> Option<Response> + Send + Sync + use<> {
    let expected = format!("Bearer {}", token);
    move |req: &Request| match req.header("authorization") {
        Some(h) if sutegi_crypto::constant_time_eq(h.as_bytes(), expected.as_bytes()) => None,
        _ => Some(text(401, "401 Unauthorized").with_header("www-authenticate", "Bearer")),
    }
}

/// A pre-middleware requiring HTTP Basic auth for `user`/`pass`; else `401`.
pub fn basic(
    user: &str,
    pass: &str,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + use<> {
    let expected = format!(
        "Basic {}",
        sutegi_crypto::base64_encode(format!("{}:{}", user, pass).as_bytes())
    );
    move |req: &Request| match req.header("authorization") {
        Some(h) if sutegi_crypto::constant_time_eq(h.as_bytes(), expected.as_bytes()) => None,
        _ => Some(
            text(401, "401 Unauthorized").with_header("www-authenticate", "Basic realm=\"sutegi\""),
        ),
    }
}

/// An after-middleware adding a baseline set of security headers (nosniff,
/// frame-deny, referrer-policy, HSTS). Register with [`App::after`].
pub fn secure_headers() -> impl Fn(&Request, Response) -> Response + Send + Sync + 'static {
    |_req: &Request, resp: Response| {
        resp.with_header("x-content-type-options", "nosniff")
            .with_header("x-frame-options", "DENY")
            .with_header("referrer-policy", "no-referrer")
            .with_header(
                "strict-transport-security",
                "max-age=31536000; includeSubDomains",
            )
    }
}

/// A streaming response: `producer` writes (and flushes) bytes over time via a
/// [`StreamSink`]. Sets the given `content_type`; no `Content-Length`.
pub fn stream(
    status: u16,
    content_type: &str,
    producer: impl FnOnce(&mut StreamSink) -> std::io::Result<()> + Send + 'static,
) -> Response {
    Response::new(status)
        .with_header("content-type", content_type)
        .with_stream(move |w| {
            let mut sink = StreamSink::new(w);
            producer(&mut sink)
        })
}

/// A Server-Sent Events response. `producer` pushes events through an
/// [`SseSink`] (`data` / `event` / `comment`), each flushed immediately — the
/// natural transport for streaming LLM tokens to a browser or agent.
pub fn sse(
    producer: impl FnOnce(&mut SseSink) -> std::io::Result<()> + Send + 'static,
) -> Response {
    Response::new(200)
        .with_header("content-type", "text/event-stream")
        .with_header("cache-control", "no-cache")
        .with_stream(move |w| {
            let mut sink = SseSink::new(w);
            producer(&mut sink)
        })
}

// ---- extractors -----------------------------------------------------------

const UNSUPPORTED_JSON_TYPE: &str = "expected content-type: application/json";

/// Is this request's body declared as JSON? `application/json` or any
/// `application/*+json`, parameters ignored. A request with *no* body and no
/// content type also passes (an argument-less call). Anything else — notably
/// the `text/plain`, form and multipart types a cross-site HTML form can send
/// without a CORS preflight — does not, which is what makes JSON endpoints
/// (and `/__tools`) immune to form-based CSRF.
fn is_json_request(req: &Request) -> bool {
    match req.header("content-type") {
        Some(_) => declares_json(req),
        None => req.body.is_empty(),
    }
}

/// Does the request carry a JSON `Content-Type`? Unlike [`is_json_request`],
/// a missing header fails even with an empty body: a JSON content type is not
/// CORS-safelisted, so demanding it forces any cross-site `fetch` through a
/// preflight the server never approves — a `no-cors` POST from a web page
/// cannot reach the endpoint at all.
fn declares_json(req: &Request) -> bool {
    let Some(ct) = req.header("content-type") else {
        return false;
    };
    let essence = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    essence == "application/json"
        || (essence.starts_with("application/") && essence.ends_with("+json"))
}

/// Parse the request body as JSON. Errors (without parsing) when the body is
/// not declared JSON — see [`Ctx::json`], which maps that case to `415`.
pub fn json_body(req: &Request) -> Result<Json, String> {
    if !is_json_request(req) {
        return Err(UNSUPPORTED_JSON_TYPE.to_string());
    }
    parse_json(req)
}

fn parse_json(req: &Request) -> Result<Json, String> {
    let s = std::str::from_utf8(&req.body).map_err(|_| "body is not valid UTF-8".to_string())?;
    if s.trim().is_empty() {
        return Ok(Json::Obj(BTreeMap::new()));
    }
    Json::parse(s)
}

/// Parse the query string into a map (`a=1&b=2` → `{a:1, b:2}`).
pub fn query_params(req: &Request) -> BTreeMap<String, String> {
    parse_urlencoded(&req.query)
}

/// Parse an `application/x-www-form-urlencoded` request body into a map.
pub fn form_body(req: &Request) -> BTreeMap<String, String> {
    match std::str::from_utf8(&req.body) {
        Ok(s) => parse_urlencoded(s),
        Err(_) => BTreeMap::new(),
    }
}

/// Shared `key=value&...` parser used by query strings and form bodies.
fn parse_urlencoded(input: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(url_decode(k), url_decode(v));
            }
            None => {
                map.insert(url_decode(pair), String::new());
            }
        }
    }
    map
}

/// Minimal `%`-decoding plus `+` → space.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]));
                if let (Some(hi), Some(lo)) = h {
                    out.push(hi * 16 + lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy_owned(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Helper for form_to_json to infer scalar types from form strings.
///
/// Only a value that is already a canonical JSON number becomes a number:
/// `NaN`, `inf` and `007` stay strings, and a 19-digit id stays exact.
fn infer_json_type(s: &str) -> Json {
    if s == "true" {
        Json::Bool(true)
    } else if s == "false" {
        Json::Bool(false)
    } else if let Ok(n) = s.parse::<Number>() {
        // Strict JSON grammar and exact: `007` and `1e` stay strings, and a
        // 19-digit id is not rounded through f64.
        Json::Num(n)
    } else {
        Json::Str(s.to_string())
    }
}

/// Parse a URL-encoded string (form body or query) into a typed `Json` object.
/// Supports `key=value`, `key[]=a&key[]=b`, and automatically infers numbers/booleans.
pub fn form_to_json(input: &str) -> Json {
    let mut map: BTreeMap<String, Json> = BTreeMap::new();
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(pair), String::new()),
        };
        let val = infer_json_type(&v);

        if let Some(stripped) = k.strip_suffix("[]") {
            let key = stripped.to_string();
            match map.get_mut(&key) {
                Some(Json::Arr(arr)) => {
                    arr.push(val);
                }
                Some(_) => {} // skip if it was previously not an array (type clash)
                None => {
                    map.insert(key, Json::Arr(vec![val]));
                }
            }
        } else {
            map.insert(k, val);
        }
    }
    Json::Obj(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compile-then-match, the way the service closure does it.
    fn match_pattern(pattern: &str, path: &str) -> Option<Params> {
        match_segs(&compile_pattern(pattern), &split_segments(path))
    }

    #[test]
    fn form_numbers_are_exact_json_numbers() {
        let form = form_to_json("id=9007199254740993&zip=007&n=1.5&x=inf");
        assert_eq!(form["id"].as_i64(), Some(9_007_199_254_740_993));
        assert_eq!(form["zip"].as_str(), Some("007"));
        assert_eq!(form["n"].as_f64(), Some(1.5));
        assert_eq!(form["x"].as_str(), Some("inf"));
    }

    #[test]
    fn pattern_matches_and_captures() {
        let params = match_pattern("/users/:id/posts/:slug", "/users/42/posts/hello").unwrap();
        assert_eq!(params.get("id").map(String::as_str), Some("42"));
        assert_eq!(params.get("slug").map(String::as_str), Some("hello"));
    }

    #[test]
    fn pattern_rejects_length_mismatch() {
        assert!(match_pattern("/users/:id", "/users/42/extra").is_none());
    }

    #[test]
    fn rest_segment_captures_remainder() {
        let p = match_pattern("/assets/*path", "/assets/img/logo.png").unwrap();
        assert_eq!(p.get("path").map(String::as_str), Some("img/logo.png"));
        // zero remaining segments is a valid (empty) rest
        let p = match_pattern("/assets/*path", "/assets").unwrap();
        assert_eq!(p.get("path").map(String::as_str), Some(""));
        // a root-level rest matches everything, "/" included
        let p = match_pattern("/*path", "/pkg/app.wasm").unwrap();
        assert_eq!(p.get("path").map(String::as_str), Some("pkg/app.wasm"));
        assert_eq!(
            match_pattern("/*path", "/")
                .unwrap()
                .get("path")
                .map(String::as_str),
            Some("")
        );
        // literals before the rest still gate the match
        assert!(match_pattern("/assets/*path", "/api/x").is_none());
    }

    #[test]
    fn root_matches() {
        assert!(match_pattern("/", "/").is_some());
    }

    #[test]
    fn literal_segments_must_match_exactly() {
        assert!(match_pattern("/users/:id", "/teams/42").is_none());
        assert!(match_pattern("/a/b", "/a/b").is_some());
    }

    #[test]
    fn parses_form_body() {
        let req = Request {
            method: Method::Post,
            path: "/x".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: b"title=hello+world&done=true".to_vec(),
            peer: None,
        };
        let form = form_body(&req);
        assert_eq!(form.get("title").map(String::as_str), Some("hello world"));
        assert_eq!(form.get("done").map(String::as_str), Some("true"));
    }

    #[test]
    fn security_middleware() {
        let mut req = Request {
            method: Method::Get,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: vec![],
            peer: Some("1.2.3.4:55000".into()),
        };
        let guard = bearer("s3cr3t");
        assert_eq!(guard(&req).map(|r| r.status), Some(401)); // no header
        req.headers
            .push(("Authorization".into(), "Bearer s3cr3t".into()));
        assert!(guard(&req).is_none()); // authorized

        // Rate limit: 2 requests allowed, 3rd blocked.
        let rl = rate_limit(2, std::time::Duration::from_secs(60));
        assert!(rl(&req).is_none());
        assert!(rl(&req).is_none());
        assert_eq!(rl(&req).map(|r| r.status), Some(429));

        assert_eq!(req.peer_ip().as_deref(), Some("1.2.3.4"));
    }

    #[test]
    fn response_helpers() {
        assert_eq!(redirect("/login").status, 302);
        assert_eq!(no_content().status, 204);
        let h = html(200, "<p>hi</p>");
        assert!(
            h.headers
                .iter()
                .any(|(k, v)| k == "content-type" && v.contains("text/html"))
        );
    }

    #[test]
    fn decodes_query() {
        let req = Request {
            method: Method::Get,
            path: "/s".into(),
            query: "q=hello+world&page=2".into(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: vec![],
            peer: None,
        };
        let q = query_params(&req);
        assert_eq!(q.get("q").map(String::as_str), Some("hello world"));
        assert_eq!(q.get("page").map(String::as_str), Some("2"));
    }

    fn req(method: Method, body: &[u8]) -> Request {
        Request {
            method,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: body.to_vec(),
            peer: Some("9.9.9.9:1".into()),
        }
    }

    #[test]
    fn json_body_parses_and_defaults_empty() {
        let mut r = req(Method::Post, br#"{"a":1}"#);
        r.headers
            .push(("content-type".into(), "application/json".into()));
        assert_eq!(
            json_body(&r).unwrap().get("a").and_then(Json::as_i64),
            Some(1)
        );
        // Empty body → empty object, not an error.
        assert_eq!(
            json_body(&req(Method::Post, b"")).unwrap(),
            Json::Obj(BTreeMap::new())
        );
        // Malformed JSON is an error.
        assert!(json_body(&req(Method::Post, b"{not json")).is_err());
    }

    #[test]
    fn bearer_and_basic_accept_only_the_exact_credential() {
        let with = |v: &str| {
            let mut r = req(Method::Get, b"");
            r.headers.push(("authorization".into(), v.into()));
            r
        };
        let b = bearer("s3cret");
        assert!(b(&with("Bearer s3cret")).is_none());
        for bad in ["Bearer s3cre", "Bearer s3cretX", "Bearer S3cret", ""] {
            assert_eq!(b(&with(bad)).map(|r| r.status), Some(401));
        }
        assert_eq!(b(&req(Method::Get, b"")).map(|r| r.status), Some(401));
        let auth = basic("u", "p");
        let good = format!("Basic {}", sutegi_crypto::base64_encode(b"u:p"));
        assert!(auth(&with(&good)).is_none());
        let bad = format!("Basic {}", sutegi_crypto::base64_encode(b"u:q"));
        assert_eq!(auth(&with(&bad)).map(|r| r.status), Some(401));
    }

    #[test]
    fn ops_guard_failures_are_throttled_per_client() {
        let svc = App::new("t").ops_guard(bearer("s3cr3t")).service();
        let intro = |peer: &str, token: &str| {
            svc(Request {
                path: "/__introspect".into(),
                headers: vec![("authorization".into(), format!("Bearer {token}"))],
                peer: Some(peer.into()),
                ..req(Method::Get, b"")
            })
            .status
        };
        for _ in 0..OPS_GUARD_FAILURES {
            assert_eq!(intro("6.6.6.6:1", "guess"), 401);
        }
        assert_eq!(intro("6.6.6.6:1", "guess"), 429);
        // Another client is unaffected.
        assert_eq!(intro("7.7.7.7:1", "s3cr3t"), 200);
        assert_eq!(intro("7.7.7.7:1", "guess"), 401);
    }

    #[test]
    fn ops_public_answers_only_loopback_or_listed_hosts() {
        let svc = App::new("t")
            .ops_public()
            .ops_hosts(["App.Internal"])
            .service();
        let intro = |host: Option<&str>| {
            svc(Request {
                path: "/__introspect".into(),
                headers: host
                    .map(|h| vec![("host".to_string(), h.to_string())])
                    .unwrap_or_default(),
                ..req(Method::Get, b"")
            })
            .status
        };
        // DNS rebinding: the browser still sends the attacker's name.
        assert_eq!(intro(Some("evil.example")), 403);
        assert_eq!(intro(Some("evil.example:8080")), 403);
        assert_eq!(intro(Some("localhost.evil.example")), 403);
        assert_eq!(intro(Some("10.0.0.1:8080")), 403);
        for ok in [
            "localhost:3000",
            "LOCALHOST",
            "app.localhost",
            "127.0.0.1:8080",
            "127.1.2.3",
            "[::1]:80",
            "app.internal:8080",
        ] {
            assert_eq!(intro(Some(ok)), 200, "{ok}");
        }
        // In-process callers send no Host.
        assert_eq!(intro(None), 200);
    }

    #[test]
    fn head_uses_the_get_route_and_405_lists_allow() {
        let svc = App::new("t")
            .get("/x", "x", |_c| text(200, "body"))
            .post("/x", "x", |_c| text(201, "made"))
            .service();
        let call = |method| {
            svc(Request {
                path: "/x".into(),
                ..req(method, b"")
            })
        };
        assert_eq!(call(Method::Head).status, 200);
        let denied = call(Method::Delete);
        assert_eq!(denied.status, 405);
        let allow = denied
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("allow"))
            .map(|(_, v)| v.as_str());
        assert_eq!(allow, Some("GET, HEAD, POST"));
    }

    #[test]
    fn json_requires_a_json_content_type() {
        let svc = App::new("t")
            .ops_public()
            .post("/echo", "echo", |c| Ok::<_, Error>(json(200, &c.json()?)))
            .tool("t", "a tool", schema::object(vec![], &[]), |_c, _a| {
                Ok(Json::Null)
            })
            .service();
        let call = |path: &str, ct: Option<&str>, body: &[u8]| {
            let mut r = Request {
                path: path.into(),
                ..req(Method::Post, body)
            };
            if let Some(ct) = ct {
                r.headers.push(("Content-Type".into(), ct.into()));
            }
            svc(r).status
        };
        let body = br#"{"a":1}"#;
        // The cross-site-form content types (no CORS preflight) are refused.
        assert_eq!(call("/echo", Some("text/plain"), body), 415);
        assert_eq!(
            call("/echo", Some("application/x-www-form-urlencoded"), body),
            415
        );
        assert_eq!(
            call("/echo", Some("multipart/form-data; boundary=x"), body),
            415
        );
        assert_eq!(call("/__tools/t", Some("text/plain"), body), 415);
        // A body with no declared type is refused too.
        assert_eq!(call("/echo", None, body), 415);
        // JSON, with parameters and `+json` suffixes, case-insensitive.
        assert_eq!(call("/echo", Some("application/json"), body), 200);
        assert_eq!(
            call("/echo", Some("Application/JSON; charset=utf-8"), body),
            200
        );
        assert_eq!(
            call("/echo", Some("application/merge-patch+json"), body),
            200
        );
        assert_eq!(call("/__tools/t", Some("application/json"), body), 200);
        // An argument-less call to a plain JSON route needs no type...
        assert_eq!(call("/echo", None, b""), 200);
        // ...but a tool call must declare JSON even when empty: a `no-cors`
        // cross-site POST (no type, no body) must not reach the tool.
        assert_eq!(call("/__tools/t", None, b""), 415);
        assert_eq!(call("/__tools/t", Some("application/json"), b""), 200);
        assert_eq!(call("/echo", Some("text/plain"), b""), 415);
    }

    #[test]
    fn url_decode_percent_and_plus() {
        let r = Request {
            query: "name=a%20b%2Bc&plus=x+y".into(),
            ..req(Method::Get, b"")
        };
        let q = query_params(&r);
        assert_eq!(q.get("name").map(String::as_str), Some("a b+c"));
        assert_eq!(q.get("plus").map(String::as_str), Some("x y"));
    }

    #[test]
    fn json_and_text_helpers_set_content_type() {
        let j = json(201, &Json::obj(vec![("ok", Json::Bool(true))]));
        assert_eq!(j.status, 201);
        assert!(
            j.headers
                .iter()
                .any(|(k, v)| k == "content-type" && v.contains("application/json"))
        );
        assert_eq!(status(204).status, 204);
        assert_eq!(not_found().status, 404);
    }

    #[test]
    fn cors_preflight_and_after_middleware() {
        let pre = cors_preflight("https://join.com");
        // OPTIONS is answered with 204 + allow-origin.
        let resp = pre(&req(Method::Options, b"")).unwrap();
        assert_eq!(resp.status, 204);
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "access-control-allow-origin" && v == "https://join.com")
        );
        // Non-OPTIONS passes through.
        assert!(pre(&req(Method::Get, b"")).is_none());
        // The after-middleware stamps the header on any response.
        let after = cors("*");
        let stamped = after(&req(Method::Get, b""), Response::new(200));
        assert!(
            stamped
                .headers
                .iter()
                .any(|(k, v)| k == "access-control-allow-origin" && v == "*")
        );
    }

    /// The header a credentialed frontend cannot work without, on **both**
    /// halves. Missing it on the real response is the failure that looks like
    /// success: preflight passes, the server answers, the browser bins the body.
    #[test]
    fn credentialed_cors_allows_credentials_on_both_halves() {
        let has = |resp: &Response, k: &str, v: &str| {
            resp.headers.iter().any(|(hk, hv)| hk == k && hv == v)
        };

        let pre = cors_preflight_credentialed("https://app.hirusta.io");
        let resp = pre(&req(Method::Options, b"")).unwrap();
        assert_eq!(resp.status, 204);
        assert!(has(
            &resp,
            "access-control-allow-origin",
            "https://app.hirusta.io"
        ));
        assert!(has(&resp, "access-control-allow-credentials", "true"));
        // Non-OPTIONS is not this middleware's business.
        assert!(pre(&req(Method::Get, b"")).is_none());

        let after = cors_credentialed("https://app.hirusta.io");
        let stamped = after(&req(Method::Get, b""), Response::new(200));
        assert!(has(
            &stamped,
            "access-control-allow-origin",
            "https://app.hirusta.io"
        ));
        assert!(has(&stamped, "access-control-allow-credentials", "true"));
    }

    /// Both middlewares run over a preflight, and a response carrying
    /// `Access-Control-Allow-Origin` twice is one the browser refuses. This is
    /// the whole pairing working as deployed, so it is asserted as a count.
    #[test]
    fn credentialed_cors_never_doubles_the_origin_header() {
        let pre = cors_preflight_credentialed("https://app.hirusta.io");
        let after = cors_credentialed("https://app.hirusta.io");
        // Exactly what the server does: preflight answers, after-middleware
        // then stamps every response on the way out.
        let preflight = pre(&req(Method::Options, b"")).unwrap();
        let stamped = after(&req(Method::Options, b""), preflight);
        let origins = stamped
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("access-control-allow-origin"))
            .count();
        assert_eq!(origins, 1, "a duplicated allow-origin fails the request");
    }

    /// `Allow-Headers: *` is a literal once credentials are in play, so a
    /// JSON `POST` — the ordinary case — must come back explicitly allowed.
    #[test]
    fn credentialed_preflight_echoes_the_requested_headers() {
        let mut r = req(Method::Options, b"");
        r.headers.push((
            "access-control-request-headers".into(),
            "content-type".into(),
        ));
        let resp = cors_preflight_credentialed("https://app.hirusta.io")(&r).unwrap();
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "access-control-allow-headers" && v == "content-type")
        );
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "access-control-allow-headers" && v != "*")
        );
    }

    #[test]
    fn secure_headers_added() {
        let resp = secure_headers()(&req(Method::Get, b""), Response::new(200));
        for h in [
            "x-content-type-options",
            "x-frame-options",
            "referrer-policy",
            "strict-transport-security",
        ] {
            assert!(resp.headers.iter().any(|(k, _)| k == h), "missing {h}");
        }
    }

    #[test]
    fn basic_auth_checks_base64_credentials() {
        let guard = basic("user", "pass");
        // Wrong / missing creds → 401 with a Basic challenge.
        let denied = guard(&req(Method::Get, b"")).unwrap();
        assert_eq!(denied.status, 401);
        assert!(
            denied
                .headers
                .iter()
                .any(|(k, v)| k == "www-authenticate" && v.contains("Basic"))
        );
        // base64("user:pass") == "dXNlcjpwYXNz".
        let mut r = req(Method::Get, b"");
        r.headers
            .push(("Authorization".into(), "Basic dXNlcjpwYXNz".into()));
        assert!(guard(&r).is_none());
    }

    #[test]
    fn rate_limit_refills_over_time() {
        let rl = rate_limit(1, std::time::Duration::from_millis(20));
        let r = req(Method::Get, b"");
        assert!(rl(&r).is_none()); // first allowed
        assert_eq!(rl(&r).map(|x| x.status), Some(429)); // bucket empty
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(rl(&r).is_none()); // refilled
    }

    #[test]
    fn group_prefixes_routes_and_introspects() {
        // Build an app with a prefixed group; introspection reflects the joined paths.
        let app = App::new("t").group("/api", vec![], |g| {
            g.get("/users", "list", |_c| text(200, "ok"))
                .post("/users/:id", "update", |_c| text(200, "ok"))
        });
        let intro = app.introspection();
        let routes = intro.get("routes").and_then(Json::as_array).unwrap();
        let patterns: Vec<&str> = routes
            .iter()
            .filter_map(|r| r.get("pattern").and_then(Json::as_str))
            .collect();
        assert!(patterns.contains(&"/api/users"));
        assert!(patterns.contains(&"/api/users/:id"));
    }

    fn header_of(resp: &Response, name: &str) -> Option<String> {
        resp.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    fn full_body(resp: Response) -> String {
        match resp.body {
            Body::Full(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected a full body"),
        }
    }

    #[test]
    fn access_log_tags_every_line_of_a_request_with_one_id() {
        let app = App::new("t")
            .get("/work", "work", |_c| {
                sutegi_log::info!("app", "working");
                text(200, "ok")
            })
            .get("/boom", "boom", |_c| Error::internal("db down"))
            .access_log(AccessLog::new());
        let svc = app.service();
        let (resp, records) = sutegi_log::capture(|| {
            svc(Request {
                path: "/work".into(),
                ..req(Method::Get, b"")
            })
        });
        let rid = header_of(&resp, REQUEST_ID_HEADER).expect("rid stamped");
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|r| r.field("rid").map(|v| v.to_string()) == Some(rid.clone()))
        );
        let access = &records[1];
        assert_eq!(
            (access.target.as_str(), access.msg.as_str()),
            ("http", "request")
        );
        assert_eq!(access.level, sutegi_log::Level::Info);
        assert_eq!(access.field("status"), Some(&sutegi_log::Value::Uint(200)));
        assert_eq!(access.field("ip").and_then(|v| v.as_str()), Some("9.9.9.9"));

        let (resp, records) = sutegi_log::capture(|| {
            let mut r = Request {
                path: "/boom".into(),
                ..req(Method::Get, b"")
            };
            r.headers.push(("x-request-id".into(), "edge-7".into()));
            svc(r)
        });
        assert_eq!(
            header_of(&resp, REQUEST_ID_HEADER).as_deref(),
            Some("edge-7")
        );
        let failed = records
            .iter()
            .find(|r| r.msg == "request failed")
            .expect("the 5xx cause is logged");
        assert_eq!(failed.field("rid").and_then(|v| v.as_str()), Some("edge-7"));
        assert_eq!(
            failed.field("error").and_then(|v| v.as_str()),
            Some("db down")
        );
        assert_eq!(
            records.last().map(|r| r.level),
            Some(sutegi_log::Level::Error)
        );
        assert!(sutegi_log::get("rid").is_none());
    }

    #[test]
    fn access_log_keeps_probes_at_debug() {
        let svc = App::new("t").access_log(AccessLog::new()).service();
        let (_, records) = sutegi_log::capture(|| {
            svc(Request {
                path: "/__health".into(),
                ..req(Method::Get, b"")
            })
        });
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].level, sutegi_log::Level::Debug);
    }

    #[test]
    fn recent_logs_are_served_only_behind_an_ops_guard() {
        // Even an explicitly public ops surface does not expose the log tail.
        let open = App::new("t").ops_public().service();
        let get = |svc: &dyn Fn(Request) -> Response, path: &str, query: &str| {
            svc(Request {
                path: path.into(),
                query: query.into(),
                ..req(Method::Get, b"")
            })
        };
        assert_eq!(get(&open, "/__logs", "").status, 404);

        let guarded = App::new("t")
            .get("/x", "x", |_c| {
                sutegi_log::warn!("app", "marker", marker = "logs-endpoint-test");
                text(200, "ok")
            })
            .ops_guard(|_req| None)
            .service();
        let rid = "logs-endpoint-rid";
        let _scope = sutegi_log::scope(&[("rid", sutegi_log::Value::Str(rid.into()))]);
        get(&guarded, "/x", "");
        let resp = get(&guarded, "/__logs", &format!("level=warn&rid={rid}"));
        assert_eq!(resp.status, 200);
        let body = Json::parse(&full_body(resp)).unwrap();
        let lines = body.as_array().expect("an array of records");
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].get("marker").and_then(Json::as_str),
            Some("logs-endpoint-test")
        );

        let metrics = get(&guarded, "/__metrics", "");
        let text = full_body(metrics);
        assert!(text.contains("sutegi_log_events_total{level=\"warn\"}"));
    }

    #[test]
    fn ops_guard_gates_internal_surface_but_not_probes() {
        // A guard that denies everything it is asked about.
        let app = App::new("t")
            .get("/", "home", |_c| text(200, "ok"))
            .ops_guard(|_req| Some(text(401, "nope")));
        let svc = app.service();
        let call = |path: &str, method: Method| {
            svc(Request {
                path: path.into(),
                ..req(method, b"")
            })
        };
        // Liveness/readiness probes must stay open regardless of the guard.
        assert_eq!(call("/__health", Method::Get).status, 200);
        // Introspection + metrics are now gated (were previously un-gatable).
        assert_eq!(call("/__introspect", Method::Get).status, 401);
        assert_eq!(call("/__metrics", Method::Get).status, 401);
        // Tool invocation is gated even for a name that isn't a mounted route.
        assert_eq!(call("/__tools/anything", Method::Post).status, 401);
        // Ordinary routes are untouched by the ops guard.
        assert_eq!(call("/", Method::Get).status, 200);
    }

    #[cfg(feature = "orm")]
    #[test]
    fn introspection_includes_registered_capabilities() {
        // Absent unless registered — existing introspection docs are unchanged.
        let intro = App::new("t").introspection();
        assert!(intro.get("capabilities").is_none());

        let caps = sutegi_orm::BackendCaps {
            listen_notify: true,
            ..sutegi_orm::BackendCaps::none("postgres")
        };
        let intro = App::new("t").register_capabilities(caps).introspection();
        let block = intro.get("capabilities").unwrap();
        assert_eq!(
            block.get("backend").and_then(Json::as_str),
            Some("postgres")
        );
        assert_eq!(
            block.get("advisory_locks").and_then(Json::as_str),
            Some("none")
        );
    }

    #[test]
    fn introspection_lists_registered_search_tables() {
        let intro = App::new("t")
            .register_search("docs", &["title", "body"])
            .introspection();
        let entries = intro.get("search").and_then(Json::as_array).unwrap();
        assert_eq!(entries[0].get("table").and_then(Json::as_str), Some("docs"));
        assert_eq!(
            entries[0]
                .get("columns")
                .and_then(Json::as_array)
                .map(|c| c.len()),
            Some(2)
        );
        // Absent when nothing registered.
        assert!(App::new("t").introspection().get("search").is_none());
    }

    #[test]
    fn ops_surface_is_closed_without_a_guard() {
        // Fail closed: no guard and no opt-in => every guarded `/__` route is
        // 403, including tool invocation, while probes and app routes work.
        let svc = App::new("t")
            .get("/", "home", |_c| text(200, "ok"))
            .get("/__events", "app-mounted ops route", |_c| text(200, "x"))
            .tool("t", "a tool", schema::object(vec![], &[]), |_c, _a| {
                Ok(Json::Null)
            })
            .service();
        let call = |path: &str, method: Method| {
            svc(Request {
                path: path.into(),
                ..req(method, b"")
            })
            .status
        };
        assert_eq!(call("/__introspect", Method::Get), 403);
        assert_eq!(call("/__metrics", Method::Get), 403);
        assert_eq!(call("/__tools", Method::Get), 403);
        assert_eq!(call("/__tools/t", Method::Post), 403);
        assert_eq!(call("//__tools/t/", Method::Post), 403);
        assert_eq!(call("/__tools/t/stream", Method::Post), 403);
        assert_eq!(call("/__events", Method::Get), 403);
        assert_eq!(call("/__health", Method::Get), 200);
        assert_eq!(call("/__ready", Method::Get), 200);
        assert_eq!(call("/", Method::Get), 200);
    }

    #[test]
    fn ops_routes_are_not_shadowed_by_a_root_static_dir() {
        let dir = std::env::temp_dir().join(format!("sutegi-shadow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svc = App::new("t")
            .ops_public()
            .static_dir("/", &dir)
            .tool("t", "a tool", schema::object(vec![], &[]), |_c, _a| {
                Ok(Json::Null)
            })
            .service();
        let resp = svc(Request {
            path: "/__tools".into(),
            ..req(Method::Get, b"")
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(resp.status, 200);
        assert!(full_body(resp).contains("\"t\""));
    }

    #[test]
    fn ops_public_opts_in_and_a_guard_still_wins() {
        let open = App::new("t").ops_public().service();
        let intro = |svc: &dyn Fn(Request) -> Response| {
            svc(Request {
                path: "/__introspect".into(),
                ..req(Method::Get, b"")
            })
            .status
        };
        assert_eq!(intro(&open), 200);
        let guarded = App::new("t")
            .ops_public()
            .ops_guard(|_req| Some(text(401, "nope")))
            .service();
        assert_eq!(intro(&guarded), 401);
    }

    #[test]
    fn introspection_lists_listeners() {
        let intro = App::new("t")
            .listener("udp-echo", "Echoes datagrams.", |_ctx| {})
            .introspection();
        let entries = intro.get("listeners").and_then(Json::as_array).unwrap();
        assert_eq!(
            entries[0].get("name").and_then(Json::as_str),
            Some("udp-echo")
        );
        assert_eq!(
            entries[0].get("doc").and_then(Json::as_str),
            Some("Echoes datagrams.")
        );
        assert!(App::new("t").introspection().get("listeners").is_none());
    }

    #[test]
    fn service_never_spawns_listeners() {
        let svc = App::new("t")
            .listener("noop", "Would panic if spawned.", |_ctx| {
                panic!("spawned by service()")
            })
            .ops_public()
            .service();
        let resp = svc(Request {
            path: "/__introspect".into(),
            ..req(Method::Get, b"")
        });
        assert_eq!(resp.status, 200);
    }

    #[test]
    fn listener_reads_state_and_stops_on_shutdown() {
        let counter = Arc::new(AtomicU64::new(0));
        let app = App::new("t")
            .state(Arc::clone(&counter))
            .get("/", "home", |_c| text(200, "ok"))
            .listener("ticker", "Counts until shutdown.", |ctx| {
                while !ctx.should_stop() {
                    ctx.state::<Arc<AtomicU64>>()
                        .fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = std::thread::spawn(move || app.run_until("127.0.0.1:18501", flag));
        for _ in 0..200 {
            if counter.load(Ordering::Relaxed) > 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(counter.load(Ordering::Relaxed) > 2);
        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
        let settled = counter.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(counter.load(Ordering::Relaxed), settled);
    }

    #[test]
    fn udp_listener_echoes_and_joins_on_shutdown() {
        use std::net::UdpSocket;
        let udp_addr = "127.0.0.1:18503";
        let app = App::new("t")
            .get("/", "home", |_c| text(200, "ok"))
            .listener("udp-echo", "Echoes datagrams.", move |ctx| {
                let sock = UdpSocket::bind(udp_addr).unwrap();
                sock.set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 1024];
                while !ctx.should_stop() {
                    if let Ok((n, from)) = sock.recv_from(&mut buf) {
                        let _ = sock.send_to(&buf[..n], from);
                    }
                }
            });
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = std::thread::spawn(move || app.run_until("127.0.0.1:18502", flag));

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut buf = [0u8; 16];
        let mut echoed = None;
        for _ in 0..100 {
            let _ = client.send_to(b"ping", udp_addr);
            if let Ok((n, _)) = client.recv_from(&mut buf) {
                echoed = Some(buf[..n].to_vec());
                break;
            }
        }
        assert_eq!(echoed.as_deref(), Some(&b"ping"[..]));
        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn into_response_covers_common_return_types() {
        assert_eq!("hi".into_response().status, 200);
        assert_eq!(String::from("hi").into_response().status, 200);
        assert_eq!(().into_response().status, 204);
        assert_eq!((201, Json::Null).into_response().status, 201);
        assert_eq!((404, "nope").into_response().status, 404);
        let ok: Result<&str, Error> = Ok("ok");
        assert_eq!(ok.into_response().status, 200);
        let err: Result<&str, Error> = Err(Error::not_found("gone"));
        assert_eq!(err.into_response().status, 404);
    }

    #[test]
    fn error_renders_message_and_fields() {
        let resp = Error::unprocessable("bad")
            .with_fields(Json::obj(vec![("title", Json::str("required"))]))
            .into_response();
        assert_eq!(resp.status, 422);
        // 500 by default from a String via `?`.
        let from_string: Error = "boom".to_string().into();
        assert_eq!(from_string.status, 500);
    }

    #[test]
    fn ctx_reads_typed_state_and_params() {
        let mut state = StateMap::new();
        state.insert(TypeId::of::<u32>(), Arc::new(7u32));
        let state = Arc::new(state);
        let req = Request {
            method: Method::Get,
            path: "/x/9".into(),
            query: "a=1".into(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: vec![],
            peer: None,
        };
        let mut params = Params::new();
        params.insert("id".into(), "9".into());
        let ctx = Ctx {
            req: &req,
            params,
            state: Arc::clone(&state),
        };
        assert_eq!(ctx.param("id"), Some("9"));
        assert_eq!(*ctx.state::<u32>(), 7);
        assert_eq!(ctx.try_state::<String>(), None);
        assert_eq!(ctx.query().get("a").map(String::as_str), Some("1"));
    }
    #[test]
    fn form_values_only_become_finite_canonical_numbers() {
        let form = form_to_json(
            "nan=NaN&inf=inf&huge=1e999&zip=007&plus=%2B1&dot=.5&big=12345678901234567890\
             &neg=-0.5&int=12&exp=1e3&zero=0&negzero=-0&yes=true",
        );
        for key in ["nan", "inf", "zip", "plus", "dot"] {
            assert!(
                matches!(form.get(key), Some(Json::Str(_))),
                "{key} must stay a string: {:?}",
                form.get(key)
            );
        }
        for (key, n) in [
            ("neg", -0.5),
            ("int", 12.0),
            ("exp", 1000.0),
            ("zero", 0.0),
            ("negzero", 0.0),
        ] {
            assert_eq!(form.get(key).and_then(Json::as_f64), Some(n), "{key}");
        }
        assert_eq!(form["big"].as_u64(), Some(12_345_678_901_234_567_890));
        assert_eq!(form.get("yes"), Some(&Json::Bool(true)));
    }

    #[test]
    fn a_panicking_handler_still_runs_the_response_pipeline() {
        let app = App::new("t")
            .get("/panic", "boom", |_c| -> Response { panic!("handler bug") })
            .after(|_r, resp| resp.with_header("x-after", "1"))
            .access_log(AccessLog::new())
            .ops_public();
        let svc = app.service();
        let (resp, records) = sutegi_log::capture(|| {
            svc(Request {
                path: "/panic".into(),
                ..req(Method::Get, b"")
            })
        });
        assert_eq!(resp.status, 500);
        assert_eq!(header_of(&resp, "x-after").as_deref(), Some("1"));
        assert!(
            records
                .iter()
                .any(|r| r.msg == "request"
                    && r.field("status") == Some(&sutegi_log::Value::Uint(500))),
            "the access log records the 500"
        );
        let metrics = svc(Request {
            path: "/__metrics".into(),
            ..req(Method::Get, b"")
        });
        let Body::Full(bytes) = metrics.body else {
            panic!("metrics body")
        };
        let text = String::from_utf8(bytes).unwrap();
        // Only the /__metrics request itself is in flight.
        assert!(text.contains("sutegi_requests_in_flight 1\n"), "{text}");
        assert!(text.contains("class=\"5xx\"} 1\n"), "{text}");
    }

    #[cfg(feature = "validate")]
    #[test]
    #[should_panic(expected = "pattern")]
    fn tool_schema_with_an_unenforced_keyword_is_refused_at_registration() {
        let schema = Json::obj(vec![
            ("type", Json::str("object")),
            (
                "properties",
                Json::obj(vec![(
                    "sku",
                    Json::obj(vec![
                        ("type", Json::str("string")),
                        ("pattern", Json::str("^[A-Z]{3}$")),
                    ]),
                )]),
            ),
        ]);
        let _ = App::new("t").tool("t", "a tool", schema, |_c, a| Ok(a));
    }

    #[cfg(feature = "actors")]
    #[test]
    fn actors_endpoint_reports_live_actors() {
        struct Named;
        impl sutegi_actors::Actor for Named {
            type Msg = ();
            fn handle(
                &mut self,
                _msg: (),
                _ctx: &mut sutegi_actors::Ctx<Self>,
            ) -> sutegi_actors::Flow {
                sutegi_actors::Flow::Continue
            }
        }
        let rt = sutegi_actors::Runtime::deterministic(1);
        rt.spawn_opts(Named, sutegi_actors::Opts::new().name("named"));
        let svc = App::new("t").ops_public().actors(rt.clone()).service();
        let resp = svc(Request {
            path: "/__actors".into(),
            headers: vec![("host".to_string(), "localhost".to_string())],
            ..req(Method::Get, b"")
        });
        assert_eq!(resp.status, 200);
        let Body::Full(bytes) = resp.body else {
            panic!("actors body")
        };
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("\"named\""), "{text}");
        assert!(text.contains("\"runtime\""), "{text}");
    }
}
