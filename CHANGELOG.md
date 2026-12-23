# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **BREAKING** — `sutegi-actors` is rebuilt on an M:N scheduler. Actors are a few hundred bytes instead of a thread each, so a process holds a million of them; a message between actors costs ~65 ns instead of ~2 µs. Workers run each actor for a turn of up to 64 messages, hand a message's receiver to the sending worker's next slot, and steal work when idle. Spawn on a `Runtime` (`rt.spawn(..)`), not with a free `spawn`. `handle` takes a `Ctx` (`myself`, `pid`, `spawn`) and returns a `Flow`; `started` and `stopped` take the `Ctx` too. `tell` hands the message back in `TellError::Full(msg)` / `Dead(msg)`. An unanswered `ReplyTo` fails the asker at once with `AskError::NoReply`. `ExitReason` gains Erlang's `Normal`, `Shutdown`, `Killed` and `Error`; `ActorRef::kill` is new. Dropping every `ActorRef` no longer stops an actor. `Registry` is gone: `Runtime::snapshot` lists every live actor and `App::actors` takes the runtime. `Supervisor::start` takes the runtime; children are new processes on each restart, and `SupervisorStatus` reports per-child pid, restarts and last exit. `Runtime::deterministic(seed)` runs actors only when a test drives it, in a seeded order. [Actors guide](docs/ACTORS.md)
- Actor timers: `ActorRef::send_after` / `Ctx::send_after` with a cancellable `TimerRef`, one timer thread per runtime. `Ctx::request` asks without blocking and delivers the outcome as a message; `ask` inside a handler now fails with `AskError::WouldBlock`. `Ctx::set_idle_timeout` calls the new `Actor::idle` after a quiet spell, `Flow::Hibernate` frees an actor's grown buffers, and `Runtime::advance` drives a deterministic runtime's virtual clock.
- Actor links, monitors and names. `Ctx::link`, `unlink`, `spawn_link` and `trap_exits` follow Erlang: a linked process's abnormal exit stops a non-trapping actor with the new `ExitReason::Linked`, or reaches `Actor::exit_signal` when trapping. `Ctx::monitor` delivers `Actor::down` with a `Down`; `ExitReason::NoProc` covers a pid that is already gone. `Runtime::register` / `whereis` / `addr` give typed names behind `Addr<M>`, an address that outlives restarts.
- **BREAKING** — the supervisor is an actor on the runtime instead of a thread. Backoff is a timer, restarts and shutdown stop children one at a time without blocking a worker, and a supervisor that gives up exits with `ExitReason::Error`. `ChildSpec<A>` is typed and `ChildSpec::addr` replaces `SupervisorHandle::child_ref`. New: nested trees (`ChildSpec::supervisor`, `ChildSpec::bind`), `DynamicSupervisor` with `SupervisorHandle::start_child`, and `PartitionSupervisor` routing by key. `Supervisor::start` is refused inside a handler.
- Blocking work on actors: `Opts::blocking()` runs an actor's turns on a growable blocking pool (the BEAM's dirty schedulers), where handlers may block and `ask`; `Ctx::spawn_blocking` runs one job there and delivers its result or panic as a message. A watchdog thread (`Config::watchdog`, default 20 ms) samples worker turn counters, counts long turns per actor and runtime (`long_turns` in `/__actors`), moves a stuck worker's queued actors to the injector, and adds a helper thread when every worker is stuck. `Config::blocking_threads` caps the pool.
- Actor scheduler: a worker woken for new work counts as searching from the moment it is woken, so a stream of schedules wakes one worker rather than one per message. Lock-free and spinning mailboxes were measured and rejected (fan-in cost); see the actors guide's design notes.
- **BREAKING** — WebSocket callback dispatch (`Ws::dispatch`, `Channels::dispatch`) runs on the actor runtime: one blocking actor per connection, ordered by its mailbox, with the close callback always delivered. `DispatchConfig` gains `runtime` to share an app's actor runtime (connections then appear in `/__actors`); its other limits keep their meaning. `ActorRef::tell_control` sends past a full mailbox, for control messages.
- ETS-style `Table` / `TableReader` (a sharded map an actor owns via `Ctx::table`, emptied when it exits, read directly by others) and pg-style process groups: `Runtime::join`, `leave`, `members`, `broadcast`, left automatically on exit.
- `examples/actors-load` measures spawn rate, idle memory, ping-pong, ring, fan-in, `ask` and skynet.

### Security

- **Deployment change** — `ontzi k8s apply` now requires a digest-pinned
  `SUTEGI_IMAGE`. Preview it with `ontzi k8s render`. The pod skips Kubernetes
  API credentials and local Compose publishes only on loopback.
- VPS provisioning runs the locked Cargo build as the user invoking sudo.
  Direct root logins must set `BUILD_USER` to a non-root account.
- Pin workflow actions and container images, restrict the Docker build
  context and check in Cargo lockfiles for the workspace and tooling.
- Correct the guarantees for random nonces and optimized comparisons.
  Test the authentication, session and crypto guides against the 0.17 APIs.
  The cookie format and encryption algorithms are unchanged.

### Fixed

- pgext: a panic payload that panics again when dropped no longer aborts the backend, which reset every session. In a non-UTF8 database, SPI query text and results, log messages and errors are converted instead of passed as raw UTF-8, which stored corrupted text. Sets check for cancellation on every row, not every 1024. A multi-line or backslashed crate description no longer breaks the control file. New projects set `overflow-checks`, so integer overflow is an error rather than a wrapped value. `spi::execute` and `spi::query_scalar` copy no rows and one row.

## [0.17.0] - 2026-12-06

A hardening release from a full audit of 0.16.0, plus OpenTelemetry tracing and template layouts. Several fixes change public APIs (marked **BREAKING** under Changed).

**Upgrading:** existing session cookies, remember-me tokens and outstanding verification and reset links stop working once, because sessions are now sealed and bound to a credential generation; users sign in again. `Users::migrate`, `Queue::migrate` and `Projections::migrate` add the new columns in place. Postgres servers that only offer MD5 or cleartext authentication need `AuthMethods::LEGACY` (or `require_auth=…,md5`).

### Added

- `sutegi-otel` and the `otel` feature add OpenTelemetry tracing on `std` only: W3C `traceparent` propagation, parent-based and ratio sampling, and batched OTLP/HTTP JSON export configured from the standard `OTEL_*` variables. Requests get server spans named by route, ORM statements get client spans, and queue jobs get producer and consumer spans that continue the dispatching request's trace. Log lines inside a sampled span carry `trace_id` and `span_id`. `/__traces` serves recent spans to agents behind the ops guard. [Tracing guide](docs/TRACING.md)
- Templates: layouts. `@extends(layout)` renders a layout with the template's `@section(name) … @endsection` blocks (or inline `@section(name, "value")`) in its `@yield(name, "default")` slots. Layouts nest, `@parent` renders the overridden section, partials inside a layout can `@yield`, and an `@include`d template can extend its own layout. [Templates](docs/reference/templates.md)
- Templates: `@elseif`, `@unless … @endunless`, `@forelse … @empty … @endforelse`, and conditions combining `!`, `&&`, `||` and parentheses with comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) against paths or literals. `@foreach` iterates objects and binds keys with `items as key => item`; `loop` adds `count`, `remaining`, `even`, `odd` and `depth` to `index`, `iteration`, `first` and `last`. Paths index arrays (`users.0.name`).
- Templates: filters `upper`, `lower`, `trim`, `capitalize`, `url`, `length`, `join(", ")`, `json` and `default("…")`; `{{- … -}}` / `{!!- … -!!}` whitespace trimming; `{{-- comments --}}`.
- Templates: `render_strict` errors on a missing interpolation or comparison path and on a `@yield` with neither a section nor a default — the mode for tests. `Templates::check` verifies that every `@include` and `@extends` names a registered template and that no layout chain loops, so a typo fails at startup. `Templates::names` lists the registry.

### Security

- Auth: **email verification links bind to the address** they were mailed to. Before, a link minted for the attacker's own address verified whatever address the account held when it was clicked.
- Auth: **revocation is real.** A per-user credential generation (`users.auth_epoch`, migrated in place) is bound into sessions, remember-me tokens and reset links. Password change, password reset and `logout_everywhere` advance it. `logout` revokes the presented session server-side, a reset revokes API tokens when `Auth::tokens` is attached, and reset links die on email change and apply as a compare-and-swap.
- Sessions: cookies are **encrypted** (ChaCha20-Poly1305) and carry an expiry enforced on load. `Sessions::token` has a purpose and an expiry inside the MAC. Cleared cookies keep `HttpOnly`/`SameSite`/`Secure`.
- HTTP: **idle and dripping clients can no longer pin workers.** Every read is armed with the time left to the request deadline, a new connection gets `first_byte_timeout` (5 s), keep-alive connections retire at `max_connection_age` (60 s), and 408/413/429/431 close the connection.
- HTTP: the request line must be exactly `METHOD SP target SP HTTP/1.x CRLF`; HTTP/1.1 needs exactly one `Host`.
- Web: `rate_limit` keeps a bounded client table, keys IPv6 by /64, and trusts `X-Forwarded-For` only from proxies listed with `RateLimit::trust_proxies`. Failed ops-guard attempts are throttled per client. `/__tools` requires `content-type: application/json`, and `ops_public` only answers loopback or `ops_hosts` `Host` headers, so DNS rebinding and no-cors pages cannot reach the ops surface.
- Web: **`download` serves user content safely by default**: `nosniff`, a CSP sandbox, and `content-disposition: attachment` unless the type is passive media. `static_dir` no longer follows symlinks out of its root and streams files instead of reading them whole.
- Web/auth/hexagon/facade: 5xx detail no longer reaches clients from model binding, `AppError::internal`, auth guards or panicking handlers.
- Template: an escaped `{{ }}` at the start of a URL attribute (`href`, `src`, `action`, …) is scheme-checked (anything but relative/http/https/mailto/tel renders `about:invalid`). The `json` filter is script-safe. Renders are bounded (4M nodes, 32 MiB). The mail theme sanitises action and logo URLs.
- Log: the text format escapes control and bidi characters, and secret redaction normalises keys (`X-Api-Key`, `session_id`, `password_hash`, `jwt`, … are now redacted).
- WebSocket: inbound buffers are hard-capped and discarded after a protocol error or Close. Channel topic, event and ref lengths are capped, and error replies never echo input.
- Postgres: SCRAM-only authentication by default (`AuthMethods::LEGACY` opts back into MD5/cleartext).
- Storage: `validate_key` rejects `:`, Windows-special segments and device names, and `FsStorage` checks joined paths stay under the root. `SystemCurl` caps responses while streaming, reaps curl on every path, uses random temp names and `--globoff`.
- CLI: scaffold names are validated, so `make:model ../../x` can't write outside the project or inject code.
- Kv: `scan_prefix` matches its prefix literally (`%` and `_` are no longer wildcards). Reserved words are rejected as identifiers.
- PHC iteration counts are bounded to 1,000..=10,000,000.

### Changed

- **BREAKING (json):** `Json::Num` wraps `Number`, not `f64`. Non-RFC-8259 input (`01`, `NaN`, raw control characters) no longer parses. ORM `get_i64` rejects inexact values.
- **BREAKING (auth/session):** `Sessions::save`/`cookie_for`, `Auth::login`, `Auth::user_id` and `logout_everywhere` return `Result`. `Auth::logout(req, resp)` replaces `logout`/`logout_from`. `Sessions::token(purpose, value, ttl)` and `verify_token(purpose, token)`. `send_password_reset` returns `Result<()>`, `reset_password` takes `&Auth`, `Auth::change_password` takes `ApiTokens::{Keep, Revoke}`, and `Remember::consume` returns `Option<Redeemed>`. **Existing session cookies, remember tokens and outstanding links stop working once on upgrade.**
- **BREAKING (pg):** SCRAM-only by default; sessions run with `TimeZone=UTC`, `DateStyle=ISO, MDY`, `client_encoding=UTF8`.
- **BREAKING (http/web):** `Limits` has two new fields. Loose request lines and Host-less HTTP/1.1 are refused. Tool calls must send `content-type: application/json`. `download` serves non-passive types as attachments. `AppError` gains `Forbidden`, and hexagon 5xx bodies are `{"error":"internal error"}`. Form values like `007` stay strings.
- **BREAKING (template):** other schemes in URL attributes render `about:invalid` (use `{!! !!}` for trusted ones).
- **BREAKING (actors):** `Supervisor::start()` returns `Result<SupervisorHandle, StartError>`.
- **BREAKING (orm):** `Kv::with_table` returns `Result`; reserved-word identifiers are rejected.
- **BREAKING (storage/repl):** `S3Storage::verify_etag` is now `verify_integrity`; `Repl::connect` returns `Result`.
- `sutegi_projections` gains `failures`, `last_error` and `parked_at` columns (added by `migrate`).
- Templates: compile, check and render return `TemplateError` instead of `String`. It carries the template name and line of the innermost failure, implements `std::error::Error`, and converts into `String`, so `?` in functions returning `Result<_, String>` keeps compiling. Code that matched on the error string needs `.to_string()`.
- Templates: rendering borrows from the context instead of cloning each looked-up value — about 9× faster on a 2,000-row page — and compiling is linear in the source length (an 8,000-line template compiled in 452 ms, now 2 ms).
- The documentation site is now built by Jekyll (just-the-docs) straight from `docs/`, replacing the Svelte site; the Markdown pages are the source. [enekos.github.io/sutegi](https://enekos.github.io/sutegi/)

### Fixed

- Postgres: **a transaction whose COMMIT the server turned into a ROLLBACK now returns an error** instead of `Ok` with every write lost. The pool rolls back or discards connections a borrower left inside a transaction. Timed-out statements are cancelled on the server (CancelRequest). `Pg::lock` waits under `lock_timeout`. Prepared statements no longer leak when their first execution fails.
- JSON: **numbers are exact.** `Json::Num` holds a `Number` (exact `i64`, round-tripping `f64`, or decimal text), so Postgres `int8` ids above 2^53 and `numeric` values no longer round, and `as_i64` returns `None` instead of saturating. The parser follows RFC 8259 strictly. Integer-heavy parsing is about 19% faster; float-heavy parsing is about 10% slower.
- Queue: **a long-running job is no longer dead-lettered while it runs.** Workers renew the lease in the background, and a stalled worker's late settle records the real outcome.
- Events: a projection whose handler keeps failing is parked after `park_after` failures (default 10) instead of retrying forever; `status()` and `resume()` manage it.
- ORM: SQLite table-rebuild migrations keep FTS sync triggers (and `search::setup` repairs missing ones). `watch()` sees long transactions, unfiltered deletes and mixed-case tables, reconnects its Postgres LISTEN session, and coalesces slow subscribers. A join without `select` projects the base table, `count` respects DISTINCT/GROUP BY, negative limits are rejected, and `$.null` JSON paths work on Postgres. `?` placeholders skip comments, `E''` strings and dollar quotes (`??` is a literal `?`).
- Storage: S3 works on **SSE-KMS buckets** (uploads send a store-verified `x-amz-checksum-sha256`; downloads verify it). Listings decode `+` as a space, and SigV4 collapses repeated spaces in header values.
- Actors: a panicking child factory counts as a crash instead of killing the supervisor. `ActorRef::stop` never blocks (self-stop with a full mailbox no longer deadlocks). Dead unsupervised actors leave the registry.
- WebSocket: the connection slot is reserved before the 101, so a full server answers 503. `Poller::del` really deregisters on epoll and kqueue. No Pong after Close. Oversized unfragmented messages close with 1009. Stale sockets can't kick or track the current membership.
- Web: HEAD falls back to GET routes, and 405 responses carry `Allow`. A panicking handler still runs after-middleware, the access log and metrics.
- Validate: schemas with keywords the validator can't enforce are refused at tool registration. Type arrays, `const`, exclusive bounds, `additionalProperties`, item counts, `uniqueItems`, `allOf`/`anyOf`/`oneOf`/`not` and common formats are enforced. NaN and infinity fail numeric rules.
- pgext: the out-of-memory hook only raises FATAL on the backend thread.
- pgext: source discovery follows each symlinked file or directory once,
  rejects unreadable directory entries, and honors `CARGO` for metadata.
- REPL: `connect` supports a bearer token (`SUTEGI_TOKEN` in the CLI) and caps responses.
- Templates: a non-ASCII character outside quotes in an `@if` condition (`@if(ñ > 1)`) panicked at compile time.

## [0.16.0] - 2026-11-23

### Added

- `sutegi-pgext` and the `sutegi pgext` CLI commands build PostgreSQL extensions from Rust functions annotated with `#[pg_function]`. Extensions support scalar and set-returning functions, SQL errors, and parameterized SPI queries. The integration suite runs on PostgreSQL 14, 17, and 19. [Extension guide](docs/PGEXT.md)

### Fixed

- The extension builder preserves escaped SQL function names and Rust integer literals in planner hints, and generates distinct SQL argument names after PostgreSQL identifier truncation.
- The ORM releases pooled connections after transaction panics, rolls back failed commits, and handles unique columns and renamed constraints in schema migrations. Batch rollback selects migrations belonging to the current migrator.

### Security

- pgext now revokes `PUBLIC EXECUTE` on newly installed `security_definer` functions. Existing installations need an explicit privilege migration. [Migration SQL and example grants](docs/PGEXT.md#grant-access-to-a-definer-function)

## [0.15.0] - 2026-11-16

### Changed

- **MSRV is now Rust 1.100** (was 1.75), and the workspace is on **edition 2024**. The toolchain is pinned in `rust-toolchain.toml`, so CI, the perf gate and local builds all use the same compiler.

### Added

- http: `Incoming` implements `Debug`.

### Performance

- Integers are now written with `format_into` into a stack buffer instead of going through `fmt`. This covers JSON numbers, every response's status line and `content-length`, Postgres `$n` placeholders and COPY literals. `to_pretty` no longer allocates a string per indented line. Measured on the shipped `opt-level = "z"` profile: `pg_placeholders` −34%, `json_pretty` −32%, `json_serialize_ints` −30%, `http_write_response` −16%, `json_serialize` −12%.
- Percent-decoding and SQLite blob→text conversion keep the decoded buffer when it is valid UTF-8 instead of copying it.

## [0.14.0] - 2026-11-15

The calls release: everything a WebRTC call server needs from the framework — bounded WebSocket sends, ordered callback pools, a shared drain lifecycle, streaming uploads and seekable range downloads — plus a complete two-browser call example.

### Fixed

- HTTP: `App::run` / `serve_lifecycle` accept connections with a blocking `accept` again. The lifecycle path briefly polled a nonblocking listener, adding up to 250 µs of sleep to every new connection (`e2e_request` 106 → 322 µs); a waker thread now self-connects when the lifecycle stops or the drain deadline passes.
- ws: a graceful `Conn::close` is delivered after the frames already accepted for that connection, so `send(..); close(..)` no longer drops the send. Only the overload close (1013 from `send_*`) jumps ahead of its backlog.
- HTTP: running out of file descriptors while duplicating an accepted socket sheds that connection and backs off instead of stopping the server.
- `Duration::MAX` as a drain grace or upload timeout means "no limit", not "already expired".

### Changed

- HTTP: when the worker queue is full (`Limits::max_pending`), a new connection gets `503 Service Unavailable` with `retry-after: 1` instead of waiting (`serve`) or a bare close. `ThreadPool::is_saturated` reports it.
- ws: legacy `send_*` helpers close an overloaded connection with 1013 instead of buffering without bound; use `try_send_*` to handle `SendStatus::Full` yourself.
- web: `App::run_until` starts a drain (default grace 5 s, `App::drain_timeout`) instead of stopping at once.

### Added

- Example/docs: Sutegi-only two-browser WebRTC calls with authenticated room signalling, reconnect generations, opt-in recording, range playback, TURN configuration and browser verification tooling.

- Storage/playback: explicit streaming capabilities, atomic filesystem `put_reader`, seekable object handles, and length-delimited HTTP readers with GET byte ranges and HEAD support.

- HTTP/web: opt-in streaming upload routes with header authorization, per-route byte/deadline limits, sticky read failures, and unchanged buffered-route size limits. Content-Length is required; chunked requests remain rejected.

- HTTP/web/ws: shared Running/Draining/Stopped lifecycle, readiness during drain, authorized reconnect hooks, bounded transport shutdown and listener cancellation. `App::run_until` now starts a configurable grace period (default 5s).

- ws/channels: opt-in bounded callback pools with per-connection ordering, cancellation of queued messages on disconnect, and generation-fenced channel pushes.

- WebSockets: bounded shard inboxes, fallible sends and queue statistics. Legacy send helpers close overloaded connections with 1013. `WsConfig` gains pending command/byte limits.

## [0.13.0] - 2026-11-08

The security release. A whole-repo audit at v0.12.0 found one cross-user data leak and four unauthenticated ways to take a server down; this release fixes every critical/high/medium-with-reach finding. **Several defaults now fail closed — read *Breaking* before upgrading.**

### Security

- ws: **a retained `Conn`/`Socket` could deliver to a different user.** Reclaiming slab slots reset their generation to 0, so a handle kept from a closed connection matched the next occupant of its slot — the documented "reply from your own thread" pattern sent one user's frames to another. Liveness now keys on the never-reused u64 connection id.
- Crypto: **PBKDF2 cost no longer scales with password length.** The HMAC was re-keyed every iteration, so a 2 MB password on an unauthenticated login cost ~40 CPU-minutes. Keys are now derived once per call, and `sutegi-auth` caps passwords at `MAX_PASSWORD_LEN` (1024 bytes) before hashing.
- HTTP: **the read deadline holds again** (slowloris). A client dripping one whole header line just under the per-recv timeout bypassed the wall-clock deadline; it is now checked per request and header line, answering 408. Accept errors back off for 20 ms instead of spinning a core when out of file descriptors.
- Session: **`Sessions::token` output is no longer a valid session cookie.** Both were `hex(value).hmac` under one key, so any attacker-influenced value an app signed could be replayed as a session (`{"uid":1,…}` → admin). The MACs are domain-separated, and a session without the password binding is anonymous.
- Web: **the ops surface is closed by default.** With no `ops_guard`, every `/__` path except `/__health` and `/__ready` answers 403 — `/__tools*` used to let anyone invoke tools against app state. `/__` routes match ahead of app routes, so `static_dir("/")` can no longer shadow them. Bearer/basic credentials compare in constant time.
- Web: **`Ctx::json` / `json_body` answer 415 to non-JSON content types**, closing cross-site `text/plain` form posts to JSON endpoints and tools.
- ws/channels: **WebSocket upgrades are same-origin by default** (CSWSH). A browser `Origin` whose host differs from `Host` gets 403.
- Auth: `require_csrf` exempts only a `stg_` bearer request with no session cookie (any `Authorization` header used to skip it); the login throttle counts atomically (`Throttle::attempt`) and normalizes emails (`login_key`); login and remember-me revival start a fresh session.
- HTTP: header field lines are parsed strictly (obs-fold, non-token names, whitespace before the colon, missing colon, bare CR/LF/NUL → 400) to close desync behind lenient proxies; app-set framing headers are dropped instead of duplicated; stream producers and upgrade takeovers run under `catch_unwind`.
- Mail: addresses are limited to an injection-proof mailbox subset (no `,` `<` `>` whitespace or leading `-`), re-checked at send; sendmail gets `--` before recipients; SMTP never sends credentials in cleartext to a non-loopback peer, nor `AUTH` a server did not advertise.
- Storage: the chunked-response parser uses checked arithmetic (a `ffffffffffffffff` chunk size panicked the process); `SystemCurl` reads the real status behind a proxy (`suppress-connect-headers`), ignores `~/.curlrc` and stops double-de-chunking.
- Postgres client: backend message lengths are range-checked before allocating; a short MD5 auth message no longer panics; a failed connect never leaks a pool slot; cleartext-password auth and an unverified SCRAM `AuthenticationOk` are refused (MITM downgrade).
- Queue: a job whose worker died on its last attempt is dead-lettered instead of crash-looping every worker; heartbeat and settle are fenced on the claimed lease, so a timed-out worker can no longer delete, unlock or extend a job another worker is running.
- Channels: joins per connection (`max_joins_per_conn`, default 100) and inbound messages (`inbound_rate`, 100/s, burst 200) are capped. `PgPubSub` publishes through a bounded queue on its own thread instead of blocking the reactor on a NOTIFY round-trip.
- Actors: a panic message is truncated on a char boundary (a multi-byte char at byte 240 killed the actor before the supervisor saw it); `OneForOne` restarts only the crashed child.
- Build: release profile enables `overflow-checks`.

### Breaking

- **All existing session cookies and `Sessions::token` values stop verifying** — every user is logged out once; remember-me cookies revive sessions.
- `Sessions::new` / `Links::new` / `AuthMail::new` panic on secrets shorter than 32 bytes (`MIN_SECRET_LEN`). `require_auth` checks the password binding (one store lookup per request).
- An app without `ops_guard` gets 403 on `/__introspect`, `/__metrics`, `/__tools*`; opt in with `App::ops_public()`. Non-JSON bodies to `Ctx::json` get 415.
- Cross-origin WebSocket upgrades get 403; use `check_origin([...])` or `allow_any_origin()`.
- SMTP with credentials to a non-loopback relay fails unless `Smtp::allow_plaintext_auth(true)` / `MAIL_SMTP_ALLOW_PLAINTEXT_AUTH=1`. Quoted local parts and address literals are rejected.
- Postgres: `sslmode=require|verify-ca|verify-full` is a config error until TLS exists (it used to connect in plaintext silently); cleartext password auth needs `require_auth=password`.
- Queue: a worker death spends an attempt — with the default `max_attempts = 1` a crashed job is dead-lettered, not re-run. `JobCtx::heartbeat` returns `Err("lease lost: …")` once another worker reclaimed the job.
- New public fields on `sutegi_ws::Handlers` and `sutegi_pg::Config`; struct literals need `..Default::default()`. `PgPubSub::try_publish` returning `Ok` means queued, not sent.
- Deploy: the todo/storage examples need `OPS_TOKEN`; nginx proxies only `/__health` and `/__ready`; the container runs as uid 65532 with a read-only root filesystem; the auth example refuses to start without `SESSION_SECRET` (or `SUTEGI_ENV=dev`).

### Fixed

- **Release builds unwind again.** The workspace profile set `panic = "abort"`, which turned every `catch_unwind` the framework relies on — handler 500s, queue job failures, ws callbacks, actor supervision — into a process exit in the shipped example binaries. The profile now keeps the default, and the docs that recommended `abort` say to keep `unwind`. Cost, measured: `hello` 437 → 487 KB, `todo` 1.53 → 1.63 MB.
- HTTP: **the worker pool's queue is bounded** (`Limits::max_pending`, default 1024). An accept loop that outran its workers used to buffer connections without limit. It now blocks, and excess clients wait in the kernel's listen backlog. `ThreadPool::with_queue` sets the depth; a job that panics no longer takes its worker thread with it. Worker threads are named `sutegi-http-N`.
- Postgres: **`Config`'s `Debug` no longer prints the password.**
- Storage: `PlainHttp` validates headers before it resolves or connects, so a rejected `content_type` never opens a socket.
- ws: the kqueue/epoll poller and wake pipe hold `OwnedFd`s instead of raw fds closed by hand, and every `unsafe` block states why it is sound.

### Changed

- The workspace denies `unsafe_code`, `unsafe_op_in_unsafe_fn`, undocumented unsafe blocks and multi-op unsafe blocks. Only `sutegi-ws`'s poller, `sutegi-web`'s `graceful` signal handler and the `ws-load` example opt back in, each at module or function scope.

## [0.10.0 – 0.12.0] - 2026-08 … 2026-10-17

Shipped without per-version sections; everything below landed across 0.10.0, 0.11.0 and 0.12.0.

### Added

- **`sutegi::log` — one structured log for the framework and the app** (new crate `sutegi-log`, std only). Until now sutegi had no logging: `logger()` printed `[GET] /path` to stdout, and about a dozen framework paths (`[queue]`, `sutegi-pubsub:`, `  ! 500:`, `sutegi: listener …`) each wrote their own `eprintln!` shape, so an app with a JSON log ended up with a stream of mixed formats where the framework's own failures carried no request id. Now every event is one line on stderr — JSON off a terminal, aligned text on one — with typed values (`"ms":812`, not `"ms":"812"`), `%` for `Display` values, a 4 KiB clip per value, and redaction of any field named like a secret (`…password`, `…token`, `…secret`, `authorization`, `cookie`, `…api_key`). Levels are filtered per target with `SUTEGI_LOG=info,queue=debug,http=warn`; `SUTEGI_LOG_FORMAT` picks the format. `log::init` also routes panics through the log. `log::capture` collects a thread's events for tests. See `docs/LOGGING.md`.
- Log **context**: `log::scope(&[…])` opens fields that every event on the thread inherits until the guard drops, and `log::annotate(key, value)` adds one to the open scope (a tenant, a user) once it is known.
- Web: **`App::access_log(AccessLog::new())`** opens a request scope with a `rid` before the ops guard, middleware and handler run, writes one `http request` line with `method path status ms ip ua` after the after-hooks, and returns the id as `x-request-id`. A safe inbound `x-request-id` is reused. Probes log at debug, 5xx at error. `.client_ip(…)` sets the IP source behind a proxy, `.quiet(…)` the debug-level paths.
- Web: **`GET /__logs`** — the last 512 events as JSON, filterable by `level`, `limit` and any field (`rid=…`, `job=…`). Served only when an `ops_guard` is set, because log lines carry user data. `/__metrics` gains `sutegi_log_events_total{level}`.
- Queue: **jobs inherit the context they were dispatched from.** `dispatch` stores the dispatching thread's log context in a new nullable `sutegi_jobs.trace` column, and the worker reopens it around the handler with `job`, `job_id` and `attempt` added, so a request and the job it enqueued share one `rid`. Every attempt is now logged — success at debug with `ms`, a failure that will retry at warn (previously silent: only `last_error` saw it), the last one at error.

### Changed

- Queue: **`Queue::migrate` adds `trace` to an existing `sutegi_jobs` table** (probe, then `ALTER TABLE … ADD COLUMN`; idempotent, tolerates a racing pod). Call `migrate` before dispatching on a database created by an older sutegi: a dispatch made inside a log scope writes the column.
- The framework's error paths — `Error` 5xx responses, a panicking listener, queue worker errors, pubsub publish/reconnect failures, the ws poller, event projections — log through `sutegi::log` instead of `eprintln!`. `logger()` logs an `http request` event instead of printing to stdout.

### Changed

- ORM: **each migration now runs in a real transaction, and the runner is safe to race.** `Migrator::run`/`rollback` used to fake atomicity with `execute("BEGIN") … execute("COMMIT")` — but both stores are connection *pools*, so under any concurrent traffic those statements land on different connections: measured on the old runner, **7 of 60 failing migrations left their half-applied schema behind** (and on Postgres the parked `BEGIN` poisoned a pooled connection). Each migration's body and its history row now commit in one single-connection transaction via the `Transactional` seam, so `run`, `rollback`, `sync`, and `Model::migrate` now require `Backend + Transactional` — which also makes it a compile error to run migrations from inside an open transaction handle. Concurrent runners serialize on the backend's named advisory lock (`sutegi:migrations`: a dedicated crash-released session on Postgres, the process registry on SQLite), waited for by **polling** rather than a server-side `pg_advisory_lock()` wait — a parked waiter holds a snapshot, which deadlocks against a `CREATE INDEX CONCURRENTLY` holder — and each migration re-checks the history table *inside its own write transaction* (`BEGIN IMMEDIATE` on SQLite), so even two OS processes on one SQLite file — where no shared lock exists — skip instead of double-applying. Verified by a reliability suite that races 8 runners on a pooled file DB, 6 fresh handles on Postgres, and replays the exact old failure under load.

### Added

- ORM: **migration preflight guards — nothing runs until the whole plan is validated.** Duplicate versions (two files, or a file shadowing a coded migration), empty or non-portable version/name strings (also closes `write_migration_file` writing outside its directory via a `../`-shaped version), an applied migration that was *renamed* in code (the checksum guard already caught edits; `repair` now re-stamps names too), and an **out-of-order pending migration** — one sorting before a version already applied, the merged-stale-branch hazard whose DDL would run against a schema later migrations already reshaped. Out-of-order is a hard error naming the versions; teams that genuinely interleave opt in with `Migrator::allow_out_of_order()`. The guard anchors only on versions the migrator itself defines, so two apps sharing one database (and one `_sutegi_migrations` table) don't read each other's history as staleness.
- ORM: **`Migrator::rollback` preflights the whole batch before undoing anything.** It used to discover a forward-only or code-deleted migration *mid-batch*, erroring with the newer half already rolled back — the one state with no clean way forward or back. Now that discovery happens up front and the database is untouched. Rollback also only targets batches containing versions **this migrator defines**, so an app sharing a database (and the `_sutegi_migrations` table) with another can no longer pick the *other* app's newest batch as its rollback victim.
- ORM: **`Migrator::plan_run(&db)` — the dry run.** The pending migrations in apply order, each with the exact SQL a declarative migration would execute (rendered for the backend's dialect against the live schema, table-rebuild expansions included); closure bodies report `None` rather than pretending. Read-only, so it's safe to wire into a deploy pipeline's review step.
- ORM: **`Migration::no_transaction()`** for DDL that refuses to run inside a transaction — Postgres `CREATE INDEX CONCURRENTLY` being the canonical case. The trade is explicit and documented: a crash between the body and its history row re-runs the body next time, so such migrations must be idempotent. `Migrator::lock_timeout(...)` tunes how long a runner waits for a busy migration lock (default 300 s) instead of hanging a deploy forever, and `MigrationOps` gained `dialect()` so a closure migration can write dialect-specific SQL without guessing.

### Fixed

- ORM: **dev-mode `sync` (and `Model::migrate`) is now atomic.** A SQLite column widening is a four-statement table rebuild (create-new / copy / drop / rename); a failure or crash mid-rebuild could previously strand the copy — or worse, sit between the drop and the rename. The whole sync now runs inside one transaction.

### Added

- Web: **`App::listener` — non-HTTP socket loops as first-class app citizens.** A UDP ingest port, a raw TCP protocol, a discovery beacon: `std::net` could always run them on a hand-spawned thread, but that thread was invisible to the app — it outlived graceful drains, saw none of the shared state, and appeared nowhere an agent could discover it. `app.listener(name, doc, run)` registers a closure that runs on its own named thread for the life of the server and receives a `ListenerCtx`: `should_stop()` (the same flag `run_graceful` flips on SIGTERM) plus the typed `state::<T>()` / `db::<B>()` access handlers and tools already have. Shutdown is now whole-app: `run`/`run_until` stop accepting, drain in-flight HTTP requests, then **join listener threads before returning**, so a rolling deploy waits for your loop's last iteration. The contract is cooperative — block with a socket read timeout and poll `should_stop()`, because the join waits for the loop to notice. A panicking listener is caught and reported on stderr instead of dying silently; `/__introspect` gains a `listeners` block (name + doc), keeping the non-HTTP surface agent-discoverable; `App::service()` never spawns listeners, so in-process tests and benches stay socket-free. See `docs/LISTENERS.md`.

The S3 release: object storage joins the `Storage` trait, and still nothing third-party enters the tree. It also carries a path-matching fix on the ops surface worth reading even if you never touch storage.

### Added

- Web: **credentialed CORS** — `cors_preflight_credentialed` and `cors_credentialed`, for a browser frontend on a different origin that must send a session cookie. The existing `cors`/`cors_preflight` stamp `Access-Control-Allow-Origin` and nothing else, which is correct for a public API and quietly useless here. Three things have to be right and each fails silently alone: `Access-Control-Allow-Credentials` must be on the **real** response and not only the preflight (without it the browser discards a body it has already received, reporting no CORS error anyone sees); `Allow-Headers: *` stops being a wildcard once credentials are in play, so the first JSON `POST` is refused by a server that believes it allows everything; and a preflight without `Max-Age` is paid on every mutating call. The pair is idempotent, so composing both halves cannot emit a duplicate `Allow-Origin` — which a browser rejects outright while `curl -i` shows a perfectly good `204`. Added next to the originals rather than as flags on them: making `cors` credentialed by default would silently widen every app already using it.
- Storage: **`S3Storage<T>` implements `Storage`** — AWS S3, **Cloudflare R2**, MinIO, Garage, Ceph RGW behind the same `put`/`get`/`stat`/`delete`/`list`/`get_reader` call sites as `FsStorage` and `DbStorage`. This closes the gap the presigner left open: the swap seam now spans fs ↔ db ↔ bucket, so an app outgrows a single disk (or a Postgres row's few-MB ceiling) by changing the type it constructs. `S3Store::storage(transport)` is the crossing point from credentials to trait, and `S3Store::r2(account, bucket, ak, sk)` is R2 preconfigured (region `auto`, path-style endpoint).
- Storage: **an outbound-HTTP seam, `HttpTransport`** — one method, so a real S3 client exists without sutegi growing a TLS stack or a dependency. `SystemCurl` delegates the `https` handshake and certificate verification to the system `curl` (the crypto that must not be hand-rolled isn't); `PlainHttp` is pure `std` and **refuses `https`** rather than pretending, for stores on a trusted network path; your own client is `impl HttpTransport`.
- Storage: **`Authorization`-header SigV4** alongside query presigning (`S3Store::sign_request`, public so the rest of the S3 API — multipart, `CopyObject`, tagging — is reachable through the same transport). The **payload hash is signed** (`x-amz-content-sha256`, never `UNSIGNED-PAYLOAD`), so a body altered in flight is refused by the store — integrity that holds even over `PlainHttp`. Verified against AWS's published known-answer vectors for header-signed `GET Object` and `PUT Object`, next to the presign vector already pinned.
- Storage: **`ETag` verification on upload and download**, on by default — when the store reports a plain MD5 ETag (single-part, no SSE-C/KMS), the bytes are checked end-to-end; multipart/encrypted ETags are skipped, not faked. `verify_etag(false)` opts out.
- Storage: `list` follows `ListObjectsV2` continuation tokens and is bounded by `max_list_keys` (default 100 000) — a ten-million-object bucket **errors instead of silently truncating**, and a store that keeps replaying one token cannot spin forever. Keys arrive `encoding-type=url` and are decoded; keys no backend can address (the empty `dir/` markers S3 GUIs create) are skipped.
- Storage tests: 58 unit cases plus a 9-case wire suite (`tests/s3_roundtrip.rs`) driving the client against a tiny in-process S3 stub over a real socket — full lifecycle, 2400-key pagination across three round trips, unicode/space/plus keys through both path and XML encodings, a tampered download caught by ETag, a dead endpoint, and the same lifecycle again through a real `curl` subprocess (including a 2 MB upload, whose `Expect: 100-continue` interim block the parser skips).

### Security

- Web: **the ops-surface guard is gated on router segments, not on the raw path** (CWE-288). It tested `req.path.starts_with("/__")`, but the router trims leading and trailing slashes before splitting — so `//__tools/x` reached exactly the same route as `/__tools/x` while failing that test. One extra character left tool invocation, `/__introspect`, `/__metrics` and every other `/__`-mounted route reachable without the configured credential. The check and the dispatch now agree by construction rather than by both parsing the path the same way. **Worth auditing your reverse proxy too**: Apache's idiomatic `<LocationMatch "^/__">` has the identical blind spot, so a deployment can look doubly protected and be neither. (`MergeSlashes`, on by default since Apache 2.4.39, collapses it — which makes the anchored form correct by accident and one directive away from not being. `^/+__` is free.)
- Storage: **`S3Store`'s `Debug` redacts credentials.** It previously derived `Debug` over `access_key`/`secret_key`/`session_token`, so printing a store — or any struct holding one — leaked the secret key into logs.
- Storage: `SystemCurl` keeps credentials out of `argv` (config on stdin, so `Authorization` is invisible to `ps`/`/proc`), pins `--proto =https`, disables redirect following so a 3xx cannot replay a signature at an attacker-chosen host, floors TLS at 1.2, caps the body with `--max-filesize`, and exposes no way to disable certificate verification. `PUT` bodies stage through a `0600`, `O_EXCL` temp file removed on completion (`tmp_dir` points it at a tmpfs).
- Storage: header values are rejected if they carry control characters, so a caller-supplied `content_type` cannot inject a header; URLs carrying userinfo or whitespace are refused; response bodies, header counts and line lengths are all bounded.

## [0.9.0] - 2026-07-31

The portable-queue release: a durable job queue no longer requires a Postgres server.

### Changed

- **`sutegi-queue` runs on any `Backend`, not just Postgres.** The durable queue moved off `sutegi_pg::Pool` onto the ORM's `Backend` seam, so one jobs table and one set of SQL now work on bundled SQLite (a single box) and on Postgres (many pods) — the same parity `tsvector`↔FTS5 and `jsonb`↔JSON1 already had. Claims stay exclusive on both: `FOR UPDATE SKIP LOCKED` wherever `capabilities().skip_locked` says it exists, and on SQLite the serialized writer already provides it, since the second `UPDATE … RETURNING` no longer sees the claimed row. `queue.cross_pod()` reports which guarantee you actually have instead of letting the docs imply the stronger one. The `queue` feature no longer drags in a Postgres driver.
- Queue: **times are epoch milliseconds supplied by the caller**, not `now()` + `interval` SQL. That is what lets one statement work in both dialects, and it makes schedules testable without sleeping.
- Queue: `Queue::new` takes any `Backend + Send + Sync + 'static` (`Queue::with_store` for a store already behind an `Arc`), and handlers receive a `&JobCtx` rather than a `&Json` — **breaking** against 0.5.1: the payload is now `job.payload()`.
- Queue: `sutegi_jobs` gains `priority` and `unique_key`, and its timestamp columns are integers. Existing tables are not migrated — drop and recreate (pre-1.0, and the queue is not a history table).

### Added

- Queue: **named queues with their own worker pools** — `queue.job(name, payload).queue("video")` plus `Arc::clone(&q).start_on("video", 1)`. This is how a slow job class is kept from starving a fast one, which a single pool cannot express.
- Queue: **dedupe keys** — `.unique("yt:abc")` hands back the live row's id instead of enqueueing a second copy, backed by a partial unique index that deliberately excludes dead letters, so a failure never owns a key forever.
- Queue: **priorities** — `.priority(10)` runs ahead of older work within a queue.
- Queue: **`JobCtx`** — `payload()`, `attempts`/`max_attempts`, `is_last_attempt()` (so a handler can tell a retryable blip from a terminal failure *before* writing a user-visible error), `heartbeat()` (pushes the visibility window forward, which is what lets a job outlive the timeout), and `should_stop()` for handlers that loop.
- Queue: **a panicking handler is a failed job, not a lost worker** — the panic is caught, the row retries or dead-letters like any other, and the pool keeps going.
- Queue: **dispatch wakes an idle worker** over a condvar instead of making it wait out the poll interval; the interval stays as the safety net for delayed jobs and for work enqueued by another pod.
- Queue ops: `failed(limit)` lists dead letters, `retry(id, max_attempts)` revives one, `purge_failed(age)` clears them (inclusive bound, so `Duration::ZERO` really does clear the lot), and `stats_for(queue)` reports a single pool. `stats()` no longer uses Postgres-only `FILTER`.
- Queue tests: a full SQLite suite (`tests/sqlite.rs`, 16 cases — claim exclusivity under six concurrent workers, crash recovery through an expired lease, a heartbeat defeating a steal, dedupe, priority, named-queue isolation, panics, dead-letter/retry/purge) that needs no server, plus the Postgres leg (`tests/durable.rs`, `--features postgres`) pinning the same contract. Both verified against real backends.

## [0.8.0] - 2026-07-27

The production user-system release: everything Laravel's auth scaffolding does, still zero third-party dependencies.

### Added

- Auth: **remember me** (`sutegi_auth::Remember`) — selector/validator cookies where only the validator's SHA-256 is stored, the validator **rotates on every use** (a stolen-then-replayed copy revokes the row, surfacing the theft), tokens are **bound to the password hash** at mint (password change kills them silently), and server-side expiry (default 30 days) ignores whatever the client claims. `Auth::remember(store)` + `Auth::login_remembered` mint it; **`Auth::identify`** is the handler-side revival point — session-or-remember, returning an `Identified { user, via_remember }` whose `attach(resp)` sets the fresh session + rotated remember cookies (sutegi middleware cannot set cookies on pass-through, so revival lives in whatever endpoint establishes client identity: a `/me`, a page shell). `Auth::logout_from(req, resp)` revokes the presented token and expires both cookies; `Auth::logout_everywhere(uid)` revokes them all.
- Auth: **login throttling** (`sutegi_auth::Throttle`) — Laravel's `ThrottlesLogins` as a DB-backed fixed window (default 5 attempts / 60 s, per any key you choose — the convention is `login:<email>|<ip>`), so every pod counts the same attempts. `too_many(key)` → retry-after seconds, `hit(key)` (atomic `UPDATE … attempts + 1`), `clear(key)` on success.
- Session/Auth: **CSRF tokens** — `Sessions::csrf(&mut Session)` get-or-mints a 32-byte token inside the signed session, `Sessions::verify_csrf` compares in constant time, `Auth::csrf(req, resp)` is the handler shape, and the `require_csrf` guard enforces `X-CSRF-Token` on mutating methods (419 on mismatch, Laravel's "Page Expired") while passing reads and `Authorization`-header callers — bearer clients carry no ambient credential, which is what CSRF forges.
- Auth: **sessions bound to the password hash** — `Auth::login` stamps a 16-hex fingerprint of the current PHC string into the signed session; `Auth::current`/`Auth::identify` treat a stale binding as anonymous. Changing a password now logs out every other device on their next store-checking request (`AuthenticateSession` semantics). `Auth::user_id` stays pure cookie-HMAC (documented as not enforcing the binding). Sessions minted by 0.7 (no fingerprint) still pass — strict on mismatch, lenient on absence.
- Auth: **auto-rehash at login** — `Users::authenticate` transparently re-hashes a verified password whose stored iteration count is below the store's (best-effort; a rehash failure never fails a valid login). Raise the work factor in one place and the fleet upgrades itself credential-by-credential.
- Auth: `require_verified` guard — Laravel's `verified` middleware: 401 anonymous, 403 `email unverified` until `verified_at` is set.
- Auth: profile operations — `Users::change_password(id, current, new)` (verifies the current password first; the profile-screen shape), `Users::set_name`, and `Users::set_email` (normalizes, checks uniqueness, **resets `verified_at` to 0** so the new address must re-verify).
- Auth: API-token lifecycle — `Tokens::issue_expiring(uid, name, ttl)` mints tokens that stop verifying after their deadline (Sanctum expiration), every successful `verify` stamps `last_used_at`, and both fields ride `ApiToken::to_json()`/`list()`. Existing `api_tokens` tables upgrade in place (tolerant `ALTER`s, same pattern as `users.verified_at`).
- Session: `Sessions::cookie_for(&Session)` — the `Set-Cookie` value `save` would attach, for callers that collect cookies before touching a response (what `Auth::identify` rides).
- Example: `examples/auth` now exercises the whole system — `"remember": true` login, `/me` revival, throttled login (429 + `retry_after`), full logout.

### Changed

- Auth: `Auth` has a new public `remember: Option<Remember<B>>` field; code constructing `Auth` as a struct literal must add `remember: None` (the `Auth::new` builder is unaffected).
- Auth: a login that triggers an auto-rehash changes the password-hash fingerprint, so **other** devices' sessions and remember tokens from before the rehash stop validating — same semantics as an actual password change, and a one-time event per credential after raising the work factor.

## [0.7.0] - 2026-07-25

### Added

- ORM: reactive queries (`sutegi_orm::watch`) — `Watcher::watch(query, pk)` returns the current rows plus pushed `Change { added, updated, removed }` diffs whenever the watched result actually moves. **Cluster-scoped on Postgres** (`live_queries: cluster`): `watch()` idempotently installs a statement-level `_sutegi_watch_<t>` trigger that `pg_notify`s a shared channel, received on a dedicated LISTEN session — so any pod's committed write (including raw psql; the trigger lives in the database, not the framework) wakes every pod's watchers, and NOTIFY's transactionality means a rolled-back write never fires (tested). **Process-scoped on SQLite**: rusqlite's `update_hook` (the `hooks` feature — same dep, one flag) installed on every pooled connection, current and future. Invalidation is table-coarse requery-diff v1: debounced 25ms with burst coalescing (20 writes → one `Change` carrying 20 rows, tested), diffed by pk against the last snapshot, empty diffs swallowed — an insert outside the watched filter emits nothing. Guardrails: 1024-subscription cap per watcher, subscription drop unregisters, watcher drop shuts the worker down (interrupting the blocked LISTEN via `ListenerShutdown`). `Change::to_json()` is broadcast-ready for channels — a channel topic becomes a live query in one loop. Triggers/functions are `_sutegi_`-named and invisible to introspection/drift. This closes the Postgres-parity SDD (`specs/006-reactive`): the primitive that unifies LISTEN/NOTIFY, the event-store wakeups, and PgPubSub into one shape. Docs: `docs/REACTIVE.md`.

- ORM: full-text + hybrid search (`sutegi_orm::search`) — one grammar (`word "a phrase" -negated OR alternative`) over `tsvector` on Postgres and FTS5 on SQLite. Raw input never touches engine query syntax: words are sanitized to alphanumerics at parse time, so FTS5 operators / tsquery syntax can't be injected or even cause an engine syntax error; the rendered query is bound as a parameter. `search::setup` creates **framework-managed** artifacts (the `EventStore::migrate` pattern, `_sutegi_`-prefixed, invisible to introspection/`migrate:drift` — tested on both engines): a single *expression* GIN index on Postgres (nothing added to the user's table; the search query uses the byte-identical expression, EXPLAIN-verified to hit the index) vs an external-content FTS5 table + sync triggers + rebuild on SQLite. `search::search` returns ranked base-table rows (`ts_rank` / bm25, `_rank` attached). `search::hybrid_search` fuses a lexical leg with a vector leg — pgvector pushdown where `capabilities().vector`, portable brute-force cosine otherwise — via reciprocal-rank fusion in Rust (`Σ 1/(60+rank)`, `_score` attached): the modern RAG retrieval shape in one call, same code path on both engines. `App::register_search(table, cols)` surfaces searchable tables under `search` in `/__introspect`. Caps: `fts` on both backends. The `simple`/unstemmed config matches FTS5's tokenizer for cross-engine parity; stemming knob deferred. Deviation from plan, documented in `specs/005-fts-hybrid`: artifacts are framework-managed rather than migrations-emitted (`#[model(searchable)]` would require the schema IR to round-trip expression indexes + virtual tables — deferred; it can layer on top without changing the artifacts). Docs: `docs/SEARCH.md`.

- ORM: JSON path queries — `where_json(col, "$.a.b[0]", op, value)`, `select_json(col, path, alias)`, and `where_json_contains(col, json)` make `Value::Json` columns *queryable* (document-store mode for agent-authored data). One JSONPath subset (identifier keys + `[n]` indexes) parsed at builder time — malformed paths are builder errors, and compiled paths are always **bound as parameters**, never spliced. Compiled per dialect by the executing backend: SQLite `json_extract(col, ?)` (typed values), Postgres `col #>> ?` with a bound `{a,b,0}` text-array and value-driven casts (`::numeric` so `9 < 10` compares as numbers, `::boolean` for bools). Containment is Postgres `@>` only (`json_contains` cap) — SQLite errors honestly instead of emulating subset semantics with `json_each` walks. This is the first builder feature whose SQL shape differs per engine, so `QueryBuilder` grows `build_for(dialect)`/`build_count_for` (used by the `Backend::select`/`count` defaults, which also gate on `json_path` before sending SQL); `build()` remains the canonical-SQLite form. Caps: `json_path` on both backends, `json_contains` on Postgres. Deferred to 005: jsonb GIN index emission (the IR learns non-btree index kinds with FTS). Docs: `docs/JSON.md`.

- ORM: the concurrency & throughput cluster. **Row locks** — `QueryBuilder::for_update()/for_share()` with `.skip_locked()`/`.nowait()`; the builder stores the request and the executing backend emits it, so `build()` stays dialect-blind (Postgres: `FOR UPDATE [SKIP LOCKED|NOWAIT]`; SQLite: plain row locks are a documented no-op — its write transaction already holds the whole database — while `skip_locked`/`nowait` *error*, because altered contention semantics are the point and SQLite can't express them). Generalizes the claim shape `sutegi-queue` hand-rolls. **Isolation levels** — `transact_with(Isolation, f)` / `Db::transaction_with` / `Pg::transaction_with`; Postgres `BEGIN ISOLATION LEVEL …`, SQLite maps to when the write lock is taken (`EXCLUSIVE`/`IMMEDIATE`/plain — stronger than asked is honest, weaker is not); a lost-update race under `Serializable` surfaces as 40001 (live-PG tested). **RETURNING on DML** — `.returning(&cols)` on Update/DeleteBuilder + `Backend::update_returning`/`delete_returning` (rows back in one round-trip; same syntax both engines, gated on `returning_dml`). **Bulk insert** — `Backend::insert_many(table, cols, rows)`: default multi-row `VALUES` batches under the placeholder budget on any backend; Postgres overrides with wire-native `COPY FROM STDIN` (text format, metacharacters escaped, hostile-content round-trip tested) — measured **30.8×** faster than row-at-a-time at 5k rows locally. Caps flipped: Pg `row_locks`/`skip_locked`/`isolation_levels`/`returning_dml`/`bulk_copy`, Db `isolation_levels`/`returning_dml`. Docs: `docs/CONCURRENCY.md`.

- ORM: advisory locks through the `Backend` seam — `try_lock(name)` / `lock(name, timeout)` returning an RAII `LockGuard`, and `with_lock(name, timeout, f)` for the singleton-job shape (`Ok(None)` = another pod ran it). **Cluster-scoped on Postgres**: `pg_try_advisory_lock` on a *dedicated* session (never a pooled connection, so a leader lock held for the process lifetime can't starve request traffic), release = closing that session — which is exactly what the server does when a holder crashes, so crash-release needs no cleanup path; blocking `lock` waits server-side under `statement_timeout`. Inside a transaction, `try_lock` is transaction-scoped (`pg_try_advisory_xact_lock`, releases at COMMIT — documented). **Process-scoped on SQLite**: a named-mutex registry keyed per database file, honest about its reach. Names map to Postgres's key space via `lock_key(name)` (first 8 bytes of SHA-256), public so operators can take the same lock from psql. Capability bit: `advisory_locks: cluster|process|none`. Patterns (leader election, queue janitor, migration mutex) in `docs/LOCKS.md`.

- ORM: `Backend::capabilities()` → `BackendCaps` — a per-backend capability descriptor (advisory locks, row locks, isolation levels, RETURNING on DML, bulk copy, JSON path/containment, FTS, LISTEN/NOTIFY, vector columns, live queries; coordination scopes as `none`/`process`/`cluster`). The default is **all-off** so a backend never advertises what it hasn't implemented; the bundled backends override it (Postgres: `listen_notify` + `vector`; SQLite: nothing yet — the descriptor tracks the framework surface, not the bundled C library). `App::register_capabilities(db.capabilities())` (feature `orm`) surfaces the block under `capabilities` in `/__introspect`, so an agent reads what the store can do before reaching for a feature instead of finding out from a dialect SQL error. `sutegi_orm::unsupported(cap, backend)` is the uniform error features return when gated off. Groundwork for the Postgres-parity milestones (`specs/`): each flips its bits as it ships.
- `specs/`: spec-driven development scaffolding — `constitution.md` (two-sided-or-gated rule, zero-dep rule, agent-native rule, injection-safety rule, per-milestone gates) plus one spec dir per Postgres-parity milestone, starting with `001-backend-capabilities`.
- Crypto: two-way encryption. `sutegi-crypto` gains a ChaCha20-Poly1305 AEAD (RFC 8439) — `seal`/`open` encrypt with a fresh random nonce prepended to the output (`nonce ‖ ct ‖ tag`, +28 bytes), so nonce reuse is impossible by construction; `chacha20_poly1305_seal`/`_open` expose explicit nonce + AAD for counter schemes. ChaCha20 over AES deliberately: add-rotate-xor is constant-time in plain software, where AES table lookups leak through cache timing. The raw stream cipher and one-shot Poly1305 stay private. Plus `hkdf_sha256` (RFC 5869) to derive per-purpose subkeys from one master secret (`info` = `b"session-enc"`, `b"kv-enc"`, …) so signing and encryption keys never alias, and `constant_time_eq` now pipes its accumulator through `black_box` so the optimizer can't rewrite it into an early exit. SHA-256 is now incremental too — `Sha256::new()`/`update()`/`finalize()` hashes streams in constant memory (the old one-shot copied the whole input into a `Vec` first; it now wraps the streaming struct, and HMAC's inner/outer concatenations are gone), so S3 bodies and file reads no longer live in memory twice. Known-answer tested against the RFC 8439 §2.4.2/§2.5.2/§2.8.2 and RFC 5869 vectors; deterministic fuzz coverage for round-trip, bit-flip, AAD-mismatch, and truncation rejection. Still zero third-party dependencies.
- Actors (`sutegi-actors`, feature `actors`): actor processes and OTP-style supervision trees. An `Actor` owns its state on its own thread behind a typed, bounded mailbox (`tell` cast with explicit `TellError::Full` backpressure, `ask` call with timeout); a panic in `handle` crashes only the actor and is captured as `ExitReason::Crashed` — "let it crash" over `catch_unwind`, same posture as the ws reactor. `Supervisor` restarts children from their factory (clean state, never poisoned state) with OTP vocabulary: `Restart` policies (`Permanent`/`Transient`/`Temporary`), `Strategy` (`OneForOne`/`RestForOne`/`OneForAll`, dependents stopped in reverse and restarted in start order), restart intensity (default 3 per 5s) that fails the supervisor and stops all children when exceeded, and per-child fixed `backoff`. Stale exits from supervisor-stopped generations are discarded via a generation counter. `SupervisorHandle::child_ref(name)` is the `whereis` analog. Everything is observable through a clone-cheap `Registry` (state, mailbox depth, restart counts, last crash message), mountable at **`GET /__actors`** via `App::actors(registry)` (`ops_guard`-gated) — the Observer-lite half of the agent contract. 12 unit tests + 2 doctests.

### Fixed

- Events: `EventStore::append` now backs off quadratically between position-race retries. Under a thundering herd the losers retried in lockstep, so one writer could exhaust all 16 retries and surface a raw unique-constraint error (~1 in 3 runs of the live-PG race test locally).


## [0.6.0] - 2026-07-18

### Removed

- **`sutegi-ai` crate and the `ai` feature** (breaking). The crate was only a re-export alias (`sutegi::ai`) for the agent tool surface, which already lives in `sutegi-web` and is always compiled. `App::tool`/`stream_tool`, the `schema` helpers, `ToolCtx`, and `/__tools` are now documented as always-on core; the prelude already exported them. Drop `ai` from your feature list (it was in `default`); no code change is needed.
- **zumar fullstack coupling** (breaking). Removed the `sutegi-zumar` live bridge crate and the `zuc`-dependent CLI commands `dev`, `schema:zu`, and `new --fullstack`. The CLI is now `new` / `make:model` / `make:route` / `introspect` / `repl` and no longer requires an external `zuc` binary or a sibling `zumar` checkout.

### Added

- Channels (`sutegi-channels`, feature `channels`): Phoenix-style channels — the realtime identity feature. Topic join/leave with an auth callback, a self-describing JSON envelope (`{topic, event, ref, join_ref, payload}` — an object, not Phoenix's positional array, so `/__channels` alone teaches an agent the protocol), `push`/`broadcast`/`broadcast_from`/replies, per-membership `assigns`, heartbeats, rejoin-replaces semantics, `kick`, and `after_join` deferral. `App::channels(pattern, doc, hub)` mounts the WebSocket endpoint plus the **`/__channels` agent manifest** (patterns, docs, per-event payload schemas; `ops_guard`-gated). Broadcasts ride the pubsub `Broker` seam (one pre-encoded frame fanned via the ws reactor), so the same channel code is single-pod on the in-process broker and **cross-pod on `PgPubSub` with zero changes** — verified by two OS processes chatting through a real PostgreSQL. Ships a ~4 KB dependency-free browser client (`sutegi_channels::JS_CLIENT`: auto-rejoin with backoff, heartbeat liveness, ref-tracked receives). Example: `examples/chat`.
- Presence (feature `presence`): who's-online tracking on channels — `Presence::track/untrack/list`, `presence_state` to the tracked member and `presence_diff {joins, leaves}` to the room (Phoenix's client vocabulary). Cross-pod via per-pod state over the broker: incremental diffs, state-sync on first track, heartbeat re-publish with ~2.5× expiry that reports a silently-dead pod's members as leaves. Deliberately heartbeat-based rather than delta-CRDT; the trade-offs are documented honestly in the module docs. Untrack is automatic on leave/rejoin/disconnect.
- PubSub over PostgreSQL (`sutegi-pubsub` feature `postgres`, facade feature `pubsub-postgres`): `PgPubSub` implements the same `Broker` trait as the in-process `PubSub` over `LISTEN`/`NOTIFY` — one shared PG channel, topics inside a JSON envelope (immune to the 63-byte identifier truncation trap), synchronous local delivery with instance-id echo suppression, lazy publisher with one transparent retry, listener reconnect with capped backoff, and the ~8 KB `NOTIFY` cap surfaced via `try_publish`. `sutegi-pg` grows the underlying primitive: a dedicated `Listener` connection (`listen`/`unlisten`/`recv`, bounds-checked `NotificationResponse` parsing with a garbage fuzz suite, cross-thread `ListenerShutdown`).
- WebSockets (`sutegi-ws`, feature `ws`): `App::ws(pattern, doc, Ws::new().on_open(..).on_message(..).on_close(..))`. The HTTP side stays blocking thread-per-connection; an upgraded socket **detaches** (new `Body::Upgrade` in sutegi-http) into a sharded **kqueue/epoll reactor** — no async runtime, no futures, just `libc` poller syscalls — so an idle connection costs ~340 bytes of user-space RSS and **zero threads/CPU** (measured: 80,000 live sockets on a dev laptop at 0.0% idle CPU; broadcast enqueue of 80k shared-`Arc` frames in ~1.5ms; 5k-fleet delivery p50 15ms / max 30ms end-to-end). Strict RFC 6455 codec (masking required, minimal length encodings, control-frame rules, close-code validation, UTF-8 enforcement, u64-chunk unmasking) with a deterministic fuzz suite; per-connection ordering guaranteed (callbacks run inline on the shard); slow consumers dropped at a buffer cap; ping/idle sweeps; `RLIMIT_NOFILE` raised automatically. `Conn` handles are `Send + Sync + Clone` — broadcast by cloning one encoded frame `Arc` across a million queues. SHA-1 (handshake-only) added to sutegi-crypto with FIPS/RFC vectors. Examples: `ws-chat` (browser room) and `ws-load` (fleet stress harness).
- REPL (`sutegi-repl`, feature `repl`): a tinker-style interactive shell over the surfaces a sutegi app already exposes — routes, introspection, tool invocation (streaming tools print SSE frames live), raw HTTP through the app, and (with an attached `Backend`) raw SQL, a `where`-clause query DSL, KV, the event store, and the job queue. Works in-process (`Repl::new(app).db(db).run()`) or against a running server with no source access (`sutegi repl <addr>` via the CLI — the agent contract, driven by a human).
- Event sourcing (`sutegi-events`, feature `events`): append-only event store with optimistic concurrency (`Expected`), gap-free global log positions, `Aggregate` folding, and checkpointed `Projections` whose read-model writes commit in the same transaction as the checkpoint. Runs on SQLite or Postgres via the `Backend` seam; `append_tx` composes with caller-owned transactions.
- ORM: `Transactional` trait — run a closure inside a transaction on any capable backend (`Db`, `Pg`), receiving `&dyn Backend`. The `Backend` trait is now object-safe (typed `fetch`/`paginate_typed` are `Self: Sized`-gated).

## [0.5.1] - 2026-07-02

### Added

- Storage: unified `Storage` trait with local filesystem and database-blob backends, plus a pure-std S3 SigV4 presigner.
- Auth: full user system — PBKDF2 password hashing, `Users` store over any ORM backend, signed-cookie login sessions, route guards, and hashed API tokens.
- Mail: `sutegi-mail` email builder with RFC 2822/MIME rendering, built-in SMTP/sendmail/log/in-memory transports, and themed messages via the new template engine.
- Template engine: Blade-style templates with `{{ escaped }}` / `{!! raw !!}` interpolation, `@if`/`@else`, `@foreach`, and `@include` partials, rendered over JSON contexts.

## [0.5.0] - 2026-06-??

### Added

- Performance release (see commit `4f2655f`).

[0.17.0]: https://github.com/enekos/sutegi/compare/v0.16.0...v0.17.0
[0.10.0]: https://github.com/enekos/sutegi/compare/v0.9.0...v0.10.0
[0.5.1]: https://github.com/enekos/sutegi/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/enekos/sutegi/releases/tag/v0.5.0
