# Tracing — OpenTelemetry on std

`sutegi::otel` (crate `sutegi-otel`, feature `otel`) adds distributed tracing
without adding a dependency: W3C trace context, sampling, and batched
OTLP/HTTP JSON export, all on `std`.

```toml
sutegi = { version = "0.16", features = ["otel", "sqlite", "queue"] }
```

```rust
fn main() -> std::io::Result<()> {
    // Reads OTEL_SERVICE_NAME, OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_TRACES_SAMPLER, ...
    // Keep the guard: dropping it flushes and stops the exporter.
    let _otel = sutegi::otel::install_from_env("billing").map_err(std::io::Error::other)?;
    sutegi::web::App::new("billing")
        .get("/invoices/:id", "one invoice", |c| { /* ... */ })
        .serve()
}
```

## What the feature instruments

| Where | Span | Kind | Notes |
|---|---|---|---|
| every request | `GET /invoices/:id` | server | continues an inbound `traceparent`; named by route, `GET` alone when nothing matched; `http.response.status_code`; 5xx marks it failed. `/__health` and `/__ready` are not traced. |
| ORM statement (SQLite, Postgres) | `SELECT`, `INSERT invoices` | client | only inside a recording span, so queue polling and startup migrations stay untraced. `db.query.text` is the parameterised SQL. |
| `queue.dispatch` | `send mail.welcome` | producer | the job row's `trace` column carries the ids |
| job run | `process mail.welcome` | consumer | child of the producer span, so the request and its background work share one trace; a failed run marks it failed |

Every log line written inside a sampled span carries `trace_id` and `span_id`,
so logs and traces join on those fields in any backend.

## Your own spans

```rust
use sutegi::otel;

let span = otel::span("charge card").attr("amount_cents", cents).start();
match gateway.charge(cents) {
    Ok(receipt) => span.set_attr("receipt", receipt.id),
    Err(e) => span.set_error(&e),
}
// the span ends when `span` drops

otel::set_attr("tenant", slug);            // on the innermost open span
let header = otel::traceparent();          // send as `traceparent` on outbound HTTP
```

A span is current on its thread until it drops; spans started meanwhile are
its children. It is not `Send`: work handed to another thread starts its own
span with `.parent(ctx)`, where `ctx` is `span.context()` from the first one.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `OTEL_SDK_DISABLED` | `false` | `true`: `install_from_env` returns `None` |
| `OTEL_SERVICE_NAME` | the name you pass | `service.name` on every span |
| `OTEL_RESOURCE_ATTRIBUTES` | | `k=v,k=v`, percent-decoded |
| `OTEL_TRACES_SAMPLER` / `_ARG` | `parentbased_always_on` | also `always_on`, `always_off`, `traceidratio`, `parentbased_traceidratio`, `parentbased_always_off` |
| `OTEL_TRACES_EXPORTER` | `otlp` | `none` keeps spans in memory for `/__traces` only |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | | full URL, used as is |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | `http://localhost:4318` | `/v1/traces` is appended |
| `OTEL_EXPORTER_OTLP_[TRACES_]HEADERS` | | `k=v,k=v`, e.g. an API key |
| `OTEL_EXPORTER_OTLP_[TRACES_]TIMEOUT` | `10000` | ms, per connect, write and read |
| `OTEL_EXPORTER_OTLP_[TRACES_]PROTOCOL` | | `http/json`; `http/protobuf` is accepted and sent as JSON; `grpc` is refused |

Or build it in code:

```rust
let _otel = otel::install(
    otel::Config::new("billing")
        .sampler(otel::Sampler::ParentBased(Box::new(otel::Sampler::Ratio(0.1))))
        .exporter(otel::OtlpHttp::new("http://otel-agent:4318/v1/traces")?)
        .resource_attr("deployment.environment", "prod"),
)?;
```

`Exporter` is a one-method trait if you need another destination.

## Limits and failure behaviour

- **No TLS.** `https` endpoints are refused at startup. Export to a collector
  on the pod or node over plain HTTP (the usual `localhost:4318` agent) and
  let it forward over TLS.
- **Bounded.** 2048 spans queue for export (`max_queue`), 512 per batch,
  flushed every 2 s; a full queue drops spans and counts them. 128
  attributes and 128 events per span, values clipped at 4 KiB.
- **No retries.** A failed batch is counted and logged (with backoff on the
  log line, not the export).
- **Inbound `traceparent` is trusted** by default. On an edge facing
  untrusted clients, `App::trust_traceparent(false)` starts a fresh trace per
  request so callers cannot choose trace ids or force sampling.
- `db.query.text` is the SQL you passed. ORM statements are parameterised;
  raw SQL with inline literals exports those literals.
- Error messages go into the span status. Keep secrets out of them.

## Ops surface

With an `ops_guard` set:

- `GET /__traces` — the last 256 finished spans (`keep_recent`), oldest
  first. `?trace_id=<hex>` keeps one trace, `?limit=N` (max 1000).
- `GET /__metrics` adds `sutegi_otel_spans_total{outcome="exported|dropped|failed"}`.

## Testing

`otel::capture(|| ...)` records every span the closure starts on this thread
and returns them, with no pipeline installed and no global state, so tests
run in parallel:

```rust
let (resp, spans) = sutegi::otel::capture(|| svc(request));
assert_eq!(spans.last().unwrap().name, "GET /invoices/:id");
```
