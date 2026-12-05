//! A minimal HTTP/1.1 server built directly on `std::net`.
//!
//! No async runtime, no `hyper`, no `tokio`. Connections are handled by a
//! fixed thread pool. This is deliberately small: it keeps the binary tiny
//! and the request lifecycle trivial to reason about — for a human reading
//! the source, or an agent reasoning about the running app.

mod upload;
pub use upload::{RequestBody, Service, UploadLimits};
mod lifecycle;
pub use lifecycle::{Lifecycle, Phase};

use std::borrow::Cow;
use std::fmt::NumBuffer;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// HTTP request methods sutegi recognizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
    Other,
}

impl Method {
    pub fn parse(s: &str) -> Method {
        match s {
            "GET" => Method::Get,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            "DELETE" => Method::Delete,
            "HEAD" => Method::Head,
            "OPTIONS" => Method::Options,
            _ => Method::Other,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Head => "HEAD",
            Method::Options => "OPTIONS",
            Method::Other => "OTHER",
        }
    }
}

/// A parsed HTTP request.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    /// Path with query string stripped, e.g. `/users/42`.
    pub path: String,
    /// Raw query string without the `?`, e.g. `page=2&q=foo`.
    pub query: String,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The peer socket address (`ip:port`), if known. Set by the server.
    pub peer: Option<String>,
}

impl Request {
    /// The client's IP (port stripped), e.g. for rate limiting / logging.
    pub fn peer_ip(&self) -> Option<String> {
        let p = self.peer.as_ref()?;
        if let Some(end) = p.find(']') {
            Some(p[..=end].to_string()) // [ipv6]
        } else if let Some(i) = p.rfind(':') {
            Some(p[..i].to_string()) // ipv4:port
        } else {
            Some(p.clone())
        }
    }

    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `Content-Type` header, if present.
    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    /// Whether the body is declared as JSON.
    pub fn is_json(&self) -> bool {
        self.content_type()
            .map(|ct| ct.contains("application/json"))
            .unwrap_or(false)
    }

    /// Read a cookie by name from the `Cookie` header.
    pub fn cookie(&self, name: &str) -> Option<String> {
        let header = self.header("cookie")?;
        for pair in header.split(';') {
            let pair = pair.trim();
            if let Some((k, v)) = pair.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim().to_string());
            }
        }
        None
    }
}

/// A response body: either fully buffered, or streamed incrementally.
///
/// Fully-buffered bodies are framed by `Content-Length` and may keep the
/// connection alive. Streaming responses opt out of keep-alive: we omit
/// `Content-Length`, announce `Connection: close`, write the headers, then
/// hand the raw socket to a producer closure that flushes bytes over time.
/// The client reads until the connection closes (a valid HTTP/1.1 framing).
/// No chunked encoding, no async.
/// Producer closure for a streaming [`Body`]: hands the raw socket to the
/// caller, which flushes bytes over time until it returns (and the connection
/// closes).
pub type StreamProducer = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static>;

/// Takeover closure for a protocol upgrade (WebSocket): receives the raw
/// socket plus any bytes the client pipelined after its upgrade request that
/// the request parser had already buffered. The closure MUST NOT block — it
/// should hand the socket to an event loop and return, freeing this worker
/// thread. That handoff is what lets one process hold hundreds of thousands
/// of live sockets while the HTTP side stays thread-per-connection.
pub type UpgradeTakeover = Box<dyn FnOnce(TcpStream, Vec<u8>) + Send + 'static>;

pub enum Body {
    Full(Vec<u8>),
    Stream(StreamProducer),
    /// A streaming body with an authoritative length, including for HEAD.
    Reader {
        reader: Box<dyn Read + Send>,
        length: u64,
    },
    Upgrade(UpgradeTakeover),
}

/// An HTTP response.
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Response {
    pub fn new(status: u16) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: Body::Full(Vec::new()),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Response {
        // Defensively strip CR/LF so a value derived from user input (e.g.
        // `redirect(user_input)`) can't inject header lines / split the
        // response (CWE-113). The authoritative choke point is
        // `write_head_and_body`; this is defense in depth for any code that
        // inspects `headers` before they are serialized.
        self.headers.push((
            strip_crlf(name).into_owned(),
            strip_crlf(value).into_owned(),
        ));
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Response {
        self.body = Body::Full(body.into());
        self
    }

    /// Stream the body: `producer` is given the raw writer and flushes chunks
    /// as they become available. Prefer the higher-level `StreamSink` /
    /// `SseSink` wrappers (see `sutegi-web`'s `stream()` / `sse()`).
    pub fn with_stream(
        mut self,
        producer: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static,
    ) -> Response {
        self.body = Body::Stream(Box::new(producer));
        self
    }

    /// Stream exactly `length` bytes without buffering. A short reader or
    /// write failure closes the connection; excess bytes are never written.
    pub fn with_reader(mut self, reader: impl Read + Send + 'static, length: u64) -> Response {
        self.body = Body::Reader {
            reader: Box::new(reader),
            length,
        };
        self
    }

    /// A `101 Switching Protocols` response: the server writes the status
    /// line + `headers`, then detaches the connection from the HTTP loop and
    /// hands the raw socket (plus any already-buffered bytes) to `takeover`.
    pub fn upgrade(takeover: impl FnOnce(TcpStream, Vec<u8>) + Send + 'static) -> Response {
        Response {
            status: 101,
            headers: Vec::new(),
            body: Body::Upgrade(Box::new(takeover)),
        }
    }

    /// Whether this response streams (no `Content-Length`).
    pub fn is_stream(&self) -> bool {
        matches!(self.body, Body::Stream(_))
    }

    /// Whether this response upgrades the connection (`Body::Upgrade`).
    pub fn is_upgrade(&self) -> bool {
        matches!(self.body, Body::Upgrade(_))
    }
}

/// A flushing sink for raw streamed bytes. Every `write` is flushed so the
/// client sees data immediately.
pub struct StreamSink<'a> {
    w: &'a mut dyn Write,
}

impl<'a> StreamSink<'a> {
    pub fn new(w: &'a mut dyn Write) -> StreamSink<'a> {
        StreamSink { w }
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.w.write_all(bytes)?;
        self.w.flush()
    }

    pub fn write_str(&mut self, s: &str) -> io::Result<()> {
        self.write(s.as_bytes())
    }
}

/// A flushing sink that formats Server-Sent Events (`text/event-stream`).
/// Each call emits one event frame and flushes — exactly what LLM token
/// streaming wants.
pub struct SseSink<'a> {
    w: &'a mut dyn Write,
}

impl<'a> SseSink<'a> {
    pub fn new(w: &'a mut dyn Write) -> SseSink<'a> {
        SseSink { w }
    }

    /// Send a `data:` event (multi-line data is split across `data:` lines).
    pub fn data(&mut self, data: &str) -> io::Result<()> {
        for line in data.split('\n') {
            writeln!(self.w, "data: {}", line)?;
        }
        self.w.write_all(b"\n")?;
        self.w.flush()
    }

    /// Send a named event.
    pub fn event(&mut self, event: &str, data: &str) -> io::Result<()> {
        writeln!(self.w, "event: {}", event)?;
        for line in data.split('\n') {
            writeln!(self.w, "data: {}", line)?;
        }
        self.w.write_all(b"\n")?;
        self.w.flush()
    }

    /// Send a comment line (`: ...`) — useful as a keep-alive heartbeat.
    pub fn comment(&mut self, text: &str) -> io::Result<()> {
        write!(self.w, ": {}\n\n", text)?;
        self.w.flush()
    }

    /// Suggest a client reconnection delay (ms).
    pub fn retry(&mut self, millis: u64) -> io::Result<()> {
        write!(self.w, "retry: {}\n\n", millis)?;
        self.w.flush()
    }
}

fn strip_crlf(s: &str) -> Cow<'_, str> {
    if s.as_bytes().iter().any(|&b| b == b'\r' || b == b'\n') {
        Cow::Owned(s.replace(['\r', '\n'], ""))
    } else {
        Cow::Borrowed(s)
    }
}

/// Server resource limits — the difference between "demo" and "won't fall over".
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Reject request bodies larger than this (HTTP 413). Default 2 MiB.
    pub max_body: usize,
    /// Reject requests whose headers exceed this many bytes (HTTP 413).
    pub max_header_bytes: usize,
    /// Per-socket read/write timeout: the longest a single stalled recv or
    /// send may block. Reads are additionally capped by the request deadline
    /// (`header_timeout`), so this never extends it. Default 30s.
    pub timeout: Option<Duration>,
    /// Wall-clock deadline for reading one whole request (request line +
    /// headers + body), counted from its first byte. Every socket read is
    /// armed with the time left until this deadline, so it holds even while a
    /// recv is blocked: a peer that stalls mid-request or drips one byte per
    /// interval gets `408` at the deadline (slowloris, CWE-400). Default 15s.
    pub header_timeout: Duration,
    /// How long a freshly accepted connection may stay silent before its
    /// first request starts. An idle socket pins a worker thread in the
    /// blocking model, so a handful of silent connections would otherwise
    /// starve the pool; the worker hangs up quietly. Default 5s.
    pub first_byte_timeout: Duration,
    /// How long a kept-alive connection may sit idle between requests before
    /// the worker hangs up. Deliberately much shorter than `timeout`: in the
    /// blocking thread-per-connection model an idle keep-alive connection
    /// pins a worker thread. Default 5s.
    pub keep_alive_idle: Duration,
    /// Maximum number of requests served over one connection before the
    /// server closes it (resource-pinning bound). Default 100.
    pub keep_alive_max: usize,
    /// Total lifetime of one connection: no new request starts on it after
    /// this, so a client trickling cheap requests just inside
    /// `keep_alive_idle` cannot hold a worker for `keep_alive_max` intervals.
    /// Default 60s.
    pub max_connection_age: Duration,
    /// Accepted connections allowed to wait for a free worker. When the
    /// queue is full the accept loop blocks, so excess clients wait in the
    /// kernel's listen backlog instead of in this process's memory.
    /// Default 1024.
    pub max_pending: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_body: 2 * 1024 * 1024,
            max_header_bytes: 64 * 1024,
            timeout: Some(Duration::from_secs(30)),
            header_timeout: Duration::from_secs(15),
            first_byte_timeout: Duration::from_secs(5),
            keep_alive_idle: Duration::from_secs(5),
            keep_alive_max: 100,
            max_connection_age: Duration::from_secs(60),
            max_pending: DEFAULT_MAX_PENDING,
        }
    }
}

/// The outcome of parsing one request off the connection.
#[derive(Debug)]
pub enum Incoming {
    /// A well-formed request, ready to hand to the handler.
    Request(Request),
    /// Headers or body exceeded the configured size limits: the server replies
    /// 413 and closes the connection.
    TooLarge,
    /// The request is refused outright: the server writes `status`, then closes
    /// the connection (never keep-alive). Used for unsupported
    /// `Transfer-Encoding` (501), a malformed/conflicting `Content-Length`
    /// (400), and the request-read wall-clock deadline (408). Closing is
    /// mandatory — leaving the socket open would risk re-parsing leftover bytes
    /// as a smuggled next request (CWE-444).
    Reject { status: u16 },
}

/// Outcome of a single capped line read.
enum Line {
    /// A line of `usize` bytes (terminator included) sits in the buffer.
    Read(usize),
    /// The peer closed with nothing buffered.
    Eof,
    /// The line would exceed the remaining header budget.
    TooLarge,
    /// The wall-clock deadline elapsed before the line was fully read.
    Timeout,
}

/// Read one `\n`-terminated line into `buf` (cleared first) without ever
/// buffering more than `max` bytes. A plain [`BufRead::read_line`] on a stream
/// that never sends a newline allocates without bound — a memory DoS reachable
/// before any post-read length check can fire — so the read itself is capped.
///
/// `deadline` bounds the wall-clock time this may spend on a slow drip: the
/// check runs after every chunk, so a client feeding one byte (or one whole
/// line) per interval is cut off with [`Line::Timeout`] once the deadline
/// passes, rather than pinning the worker under the per-recv timeout forever.
/// A read that times out (the server arms each socket read with the time left
/// until the deadline, see [`DeadlineStream`]) is a [`Line::Timeout`] too.
fn read_line_capped<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
    deadline: Instant,
) -> io::Result<Line> {
    buf.clear();
    loop {
        let chunk = match reader.fill_buf() {
            Ok(c) => c,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e) if is_timeout(e) => return Ok(Line::Timeout),
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            break; // EOF
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if buf.len() + take > max {
            return Ok(Line::TooLarge);
        }
        buf.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        // Checked once per chunk, *including* the one that completes the line:
        // a client dripping one whole `a:b\r\n` per recv never leaves a line
        // incomplete, so a check skipped on completion never fires and the
        // worker is pinned forever. One clock read per line is cheap.
        if Instant::now() > deadline {
            return Ok(Line::Timeout);
        }
        if done {
            break;
        }
    }
    if buf.is_empty() {
        Ok(Line::Eof)
    } else {
        Ok(Line::Read(buf.len()))
    }
}

/// Decode a header/request line as UTF-8, mirroring `read_line`'s contract of
/// rejecting invalid UTF-8 rather than lossily mangling it.
fn decode_line(buf: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(buf).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "request line was not valid UTF-8",
        )
    })
}

/// Parse a single request off a buffered stream, enforcing `limits`. Returns
/// `Ok(None)` if the peer closed before sending anything, `Ok(Some(..))` with a
/// [`Request`] on success, or an [`Incoming::TooLarge`]/[`Incoming::Reject`]
/// refusal (so the server can reply without allocating an attacker-chosen
/// buffer or accepting ambiguous / unsupported framing).
///
/// The whole read (request line + headers + body) is bounded by a wall-clock
/// deadline derived from `limits.header_timeout`; see [`parse_request_deadline`]
/// for the deadline-threaded form the server loop uses.
pub fn parse_request<R: BufRead>(reader: &mut R, limits: &Limits) -> io::Result<Option<Incoming>> {
    // The deadline is freshly derived from `now`, so it can't already be past:
    // skip straight to the parse without the redundant guard clock read.
    let deadline = Instant::now() + limits.header_timeout;
    parse_request_impl(reader, limits, deadline)
}

/// Like [`parse_request`], but with an explicit wall-clock `deadline` spanning
/// the request line, headers, and body. `handle_connection` computes one
/// deadline per request and threads it here, so a slow drip is bounded in
/// total, not merely per recv (slowloris, CWE-400).
pub fn parse_request_deadline<R: BufRead>(
    reader: &mut R,
    limits: &Limits,
    deadline: Instant,
) -> io::Result<Option<Incoming>> {
    // Public entry for a caller-supplied deadline that may already be stale
    // (unlike the freshly-derived one `parse_request`/`handle_connection` pass):
    // reject up front so such a caller bails before touching the socket, and a
    // dripping peer can't slip one buffered line past an expired deadline.
    if Instant::now() > deadline {
        return Ok(Some(Incoming::Reject { status: 408 }));
    }
    parse_request_impl(reader, limits, deadline)
}

/// Shared parse body. Callers that derive `deadline` from `now` immediately
/// beforehand (`parse_request`, `handle_connection`) reach it directly, skipping
/// the redundant up-front deadline check. The clock is read once per request /
/// header line (see [`read_line_capped`]) and once per partial body read.
fn parse_head_impl<R: BufRead>(
    reader: &mut R,
    limits: &Limits,
    deadline: Instant,
) -> io::Result<Option<Incoming>> {
    // One byte buffer, reused for the request line and every header line —
    // this function runs per request, so allocation churn is latency.
    let mut buf: Vec<u8> = Vec::with_capacity(128);

    // Request line. Bounded by the header budget: a plain `read_line` on a
    // stream that never sends a newline would buffer without limit (a memory
    // DoS), so the request line and each header line are read through a
    // capped reader that stops at `max_header_bytes`.
    match read_line_capped(reader, &mut buf, limits.max_header_bytes, deadline)? {
        Line::Eof => return Ok(None),
        Line::TooLarge => return Ok(Some(Incoming::TooLarge)),
        Line::Timeout => return Ok(Some(Incoming::Reject { status: 408 })),
        Line::Read(_) => {}
    }
    let mut header_bytes = buf.len();
    // Parse the request line into owned pieces before `buf` is reused below.
    let (method, path, query, version) = match parse_request_line(&buf) {
        Ok(parts) => parts,
        Err(status) => return Ok(Some(Incoming::Reject { status })),
    };
    // HTTP/1.1 requires exactly one Host (RFC 9112 §3.2); two differing hosts
    // are a routing differential with whatever sits in front of us.
    let needs_host = version == "HTTP/1.1";
    let mut hosts = 0usize;

    let mut headers = Vec::with_capacity(8);
    // `None` until a Content-Length is seen, so a second, differing value can
    // be detected (request smuggling, CWE-444) instead of silently winning.
    let mut content_length: Option<usize> = None;
    loop {
        let remaining = limits.max_header_bytes.saturating_sub(header_bytes);
        let n = match read_line_capped(reader, &mut buf, remaining, deadline)? {
            Line::Eof => break,
            Line::TooLarge => return Ok(Some(Incoming::TooLarge)),
            Line::Timeout => return Ok(Some(Incoming::Reject { status: 408 })),
            Line::Read(n) => n,
        };
        header_bytes += n;
        // Field lines are strict: CRLF-terminated, `token ":" OWS value OWS`,
        // no obs-fold, no bare CR/LF or NUL. Every leniency here is a parse
        // that some proxy in front of us disagrees with — a smuggling
        // differential (CWE-444) — so anything else is refused with 400.
        let Some(raw) = buf.strip_suffix(b"\r\n") else {
            return Ok(Some(Incoming::Reject { status: 400 }));
        };
        if raw.is_empty() {
            break;
        }
        let line = decode_line(raw)?;
        let Some((k, v)) = line.split_once(':') else {
            return Ok(Some(Incoming::Reject { status: 400 }));
        };
        // A leading SP/HTAB (obs-fold) or whitespace before the colon fails
        // the token check, as does an empty name.
        if k.is_empty() || !k.bytes().all(is_tchar) || v.bytes().any(|b| b == b'\r' || b == 0) {
            return Ok(Some(Incoming::Reject { status: 400 }));
        }
        let v = v.trim_matches([' ', '\t']);
        // Transfer-Encoding framing (chunked, …) is not implemented. We
        // must NOT fall through to Content-Length framing: that treats a
        // chunked body as a 0-length body and leaves the chunk data in the
        // buffer to be re-parsed as the next request (CWE-444). Refuse it.
        if k.eq_ignore_ascii_case("transfer-encoding") {
            return Ok(Some(Incoming::Reject { status: 501 }));
        }
        if k.eq_ignore_ascii_case("host") {
            hosts += 1;
        }
        // Content-Length must be exactly 1*DIGIT that fits in usize, and
        // consistent if repeated. A malformed or conflicting value used to
        // coerce to 0, desynchronizing body framing (CWE-444) — reject it.
        if k.eq_ignore_ascii_case("content-length") {
            let parsed = match parse_content_length(v) {
                Some(n) => n,
                None => return Ok(Some(Incoming::Reject { status: 400 })),
            };
            match content_length {
                Some(prev) if prev != parsed => {
                    return Ok(Some(Incoming::Reject { status: 400 }));
                }
                _ => content_length = Some(parsed),
            }
        }
        headers.push((k.to_string(), v.to_string()));
    }
    if hosts > 1 || (needs_host && hosts == 0) {
        return Ok(Some(Incoming::Reject { status: 400 }));
    }

    Ok(Some(Incoming::Request(Request {
        method,
        path,
        query,
        version,
        headers,
        body: Vec::new(),
        peer: None,
    })))
}

fn parse_request_impl<R: BufRead>(
    reader: &mut R,
    limits: &Limits,
    deadline: Instant,
) -> io::Result<Option<Incoming>> {
    match parse_head_impl(reader, limits, deadline)? {
        Some(Incoming::Request(mut req)) => {
            match read_buffered_body(reader, &mut req, limits, deadline)? {
                Some(reject) => Ok(Some(reject)),
                None => Ok(Some(Incoming::Request(req))),
            }
        }
        other => Ok(other),
    }
}

fn read_buffered_body<R: Read>(
    reader: &mut R,
    req: &mut Request,
    limits: &Limits,
    deadline: Instant,
) -> io::Result<Option<Incoming>> {
    let content_length = req
        .header("content-length")
        .and_then(parse_content_length)
        .unwrap_or(0);
    if content_length > limits.max_body {
        return Ok(Some(Incoming::TooLarge));
    }
    req.body = vec![0u8; content_length];
    let mut filled = 0;
    while filled < content_length {
        match reader.read(&mut req.body[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete request body",
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e) if is_timeout(e) => return Ok(Some(Incoming::Reject { status: 408 })),
            Err(e) => return Err(e),
        }
        if filled < content_length && Instant::now() > deadline {
            return Ok(Some(Incoming::Reject { status: 408 }));
        }
    }
    Ok(None)
}

/// Split a request line into `(method, path, query, version)`. Strict on
/// purpose (RFC 9112 §3): exactly `method SP target SP HTTP/1.x CRLF` with
/// single spaces, a `token` method and a visible-ASCII target. Splitting on
/// "any whitespace" (tabs, VT, NBSP) or defaulting a missing target is a
/// parse some proxy in front of us disagrees with (CWE-444). Errors carry the
/// status to answer with: `400` for a malformed line, `505` for a well-formed
/// but unsupported HTTP version.
fn parse_request_line(buf: &[u8]) -> Result<(Method, String, String, String), u16> {
    let raw = buf.strip_suffix(b"\r\n").ok_or(400u16)?;
    let mut parts = raw.split(|&b| b == b' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(400);
    };
    if method.is_empty()
        || !method.iter().copied().all(is_tchar)
        || target.is_empty()
        || !target.iter().all(u8::is_ascii_graphic)
    {
        return Err(400);
    }
    let version = match version {
        b"HTTP/1.1" => "HTTP/1.1",
        b"HTTP/1.0" => "HTTP/1.0",
        [b'H', b'T', b'T', b'P', b'/', major, b'.', minor]
            if major.is_ascii_digit() && minor.is_ascii_digit() =>
        {
            return Err(505);
        }
        _ => return Err(400),
    };
    // Every byte checked above is ASCII, so these conversions cannot fail.
    let method = std::str::from_utf8(method).map_err(|_| 400u16)?;
    let target = std::str::from_utf8(target).map_err(|_| 400u16)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Ok((
        Method::parse(method),
        path.to_string(),
        query.to_string(),
        version.to_string(),
    ))
}

/// A recv that hit its socket timeout (`EAGAIN` on Unix, `ETIMEDOUT` elsewhere).
fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// RFC 9110 `tchar`: the bytes allowed in a header field name (`token`).
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// Parse a `Content-Length` field value: exactly `1*DIGIT` that fits in
/// `usize`. Empty, signed (`+5`/`-5`), non-digit, or overflowing values return
/// `None` so the caller can reject them, rather than `parse().unwrap_or(0)`
/// silently framing a 0-length body (request smuggling, CWE-444).
fn parse_content_length(v: &str) -> Option<usize> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse::<usize>().ok()
}

/// Write a response to the stream. `keep_alive` controls the `Connection`
/// header on fully-buffered bodies (framed by `Content-Length`); streaming
/// bodies always announce `Connection: close`, because their framing IS the
/// close. Takes the response by value so a streaming body's `FnOnce` producer
/// can be invoked.
pub fn write_response<W: Write>(w: &mut W, resp: Response, keep_alive: bool) -> io::Result<()> {
    write_head_and_body(w, resp, keep_alive, false)
}

fn push_content_length(head: &mut String, length: u64) {
    head.push_str("content-length: ");
    head.push_str(length.format_into(&mut NumBuffer::new()));
    head.push_str("\r\n");
}

/// Like [`write_response`], but when `head_only` is set (a `HEAD` request) the
/// status line and headers — including the exact `Content-Length` a `GET` would
/// have produced — are written and the body bytes (or stream producer) are
/// omitted.
fn write_head_and_body<W: Write>(
    w: &mut W,
    resp: Response,
    keep_alive: bool,
    head_only: bool,
) -> io::Result<()> {
    // One growable buffer for the whole head — no per-header `format!` allocs,
    // and numbers go through `format_into` rather than the `fmt` machinery.
    let mut head = String::with_capacity(256);
    head.push_str("HTTP/1.1 ");
    head.push_str(resp.status.format_into(&mut NumBuffer::new()));
    head.push(' ');
    head.push_str(status_reason(resp.status));
    head.push_str("\r\n");
    let mut has_content_type = false;
    // Upgrade heads are written verbatim (the app's `connection: upgrade` is
    // the point); every other body's framing belongs to the server.
    let server_framed = !matches!(resp.body, Body::Upgrade(_));
    let keep_alive = keep_alive && !asks_close(&resp);
    for (k, v) in &resp.headers {
        // The single output choke point for CRLF-injection defense (CWE-113):
        // a `\r`/`\n` in a name or value would otherwise split the response
        // into attacker-controlled header lines. Strip them here regardless of
        // how the header entered `resp.headers`.
        let k_clean = strip_crlf(k);
        let v_clean = strip_crlf(v);
        if k_clean.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        // Framing is written once, below, from the body itself. An app-set
        // copy would sit next to it — two Content-Lengths, or CL + TE — and a
        // downstream proxy may pick the other one (CWE-444). Drop it.
        if server_framed && is_framing_header(&k_clean) {
            continue;
        }
        head.push_str(&k_clean);
        head.push_str(": ");
        head.push_str(&v_clean);
        head.push_str("\r\n");
    }
    if !has_content_type {
        head.push_str("content-type: text/plain; charset=utf-8\r\n");
    }

    match resp.body {
        Body::Full(bytes) => {
            push_content_length(&mut head, bytes.len() as u64);
            head.push_str(if keep_alive {
                "connection: keep-alive\r\n\r\n"
            } else {
                "connection: close\r\n\r\n"
            });
            if head_only {
                // HEAD: the Content-Length above still reports the body a GET
                // would return, but no body bytes follow.
                w.write_all(head.as_bytes())?;
            } else if bytes.len() <= 16 * 1024 {
                // One write per response when the body is small (the common API
                // case): a single TCP segment instead of a head segment + a body
                // segment, which interacts badly with Nagle + delayed ACK. Large
                // bodies aren't worth the extra copy.
                let mut out = head.into_bytes();
                out.extend_from_slice(&bytes);
                w.write_all(&out)?;
            } else {
                w.write_all(head.as_bytes())?;
                w.write_all(&bytes)?;
            }
            w.flush()
        }
        Body::Reader { reader, length } => {
            push_content_length(&mut head, length);
            head.push_str(if keep_alive {
                "connection: keep-alive\r\n\r\n"
            } else {
                "connection: close\r\n\r\n"
            });
            w.write_all(head.as_bytes())?;
            if !head_only {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let copied = io::copy(&mut reader.take(length), w)?;
                    if copied != length {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "short response body",
                        ));
                    }
                    Ok(())
                }))
                .unwrap_or_else(|_| Err(io::Error::other("response reader panicked")))?;
            }
            w.flush()
        }
        Body::Stream(producer) => {
            // No content-length: framing is "read until close".
            head.push_str("connection: close\r\n\r\n");
            w.write_all(head.as_bytes())?;
            w.flush()?;
            // HEAD on a streaming endpoint: emit the head, run no producer.
            if head_only {
                Ok(())
            } else {
                // Panic isolation, as for the handler: the producer is app
                // code running on a pool worker. The head is already out, so
                // the only honest outcome is an error that closes the socket.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| producer(w)))
                    .unwrap_or_else(|_| Err(io::Error::other("stream producer panicked")))
            }
        }
        // Upgrades need the raw `TcpStream`, which only the server loop has:
        // `handle_connection` intercepts them before ever calling this
        // function. Reaching this arm means an upgrade response was written
        // to a plain writer (a test, a proxy layer) — emit the head so the
        // output is still valid HTTP, and drop the takeover.
        Body::Upgrade(_) => {
            head.push_str("\r\n");
            w.write_all(head.as_bytes())?;
            w.flush()
        }
    }
}

/// Response headers the server owns: it derives them from the body and the
/// connection state, so an app-set copy is dropped rather than duplicated.
fn is_framing_header(name: &str) -> bool {
    ["content-length", "transfer-encoding", "connection"]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
}

/// Whether the app asked for the connection to close (`Connection: close`).
/// The server's own `connection` header replaces the app's, so this is how
/// that request still takes effect.
fn asks_close(resp: &Response) -> bool {
    resp.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("connection")
            && v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"))
    })
}

/// Write the head of an upgrade response: status line + headers + blank line,
/// with no content-type/length/connection defaults injected (RFC 6455 clients
/// reject a 101 carrying unexpected framing headers).
fn write_upgrade_head<W: Write>(
    w: &mut W,
    status: u16,
    headers: &[(String, String)],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", status, status_reason(status));
    for (k, v) in headers {
        // Strip CR/LF (CWE-113): upgrade handshakes echo caller-supplied header
        // values (e.g. `Sec-WebSocket-Protocol`), so sanitize here too.
        let k_clean = strip_crlf(k);
        let v_clean = strip_crlf(v);
        head.push_str(&k_clean);
        head.push_str(": ");
        head.push_str(&v_clean);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.flush()
}

/// Whether the client asked to keep the connection open: HTTP/1.1 defaults to
/// keep-alive unless `Connection: close`; HTTP/1.0 defaults to close unless
/// `Connection: keep-alive`.
fn wants_keep_alive(req: &Request) -> bool {
    let conn = req.header("connection").map(str::to_ascii_lowercase);
    if req.version.eq_ignore_ascii_case("HTTP/1.0") {
        matches!(conn.as_deref(), Some(c) if c.contains("keep-alive"))
    } else {
        !matches!(conn.as_deref(), Some(c) if c.contains("close"))
    }
}

/// Map a status code to its canonical reason phrase.
pub fn status_reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        206 => "Partial Content",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        417 => "Expectation Failed",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        // Fall back to a class-appropriate phrase rather than a misleading "OK".
        s if (100..200).contains(&s) => "Informational",
        s if (200..300).contains(&s) => "OK",
        s if (300..400).contains(&s) => "Redirect",
        s if (400..500).contains(&s) => "Client Error",
        _ => "Server Error",
    }
}

/// Bind to `addr` and serve requests with `handler` until the process exits.
/// `handler` is shared across worker threads, so it must be `Send + Sync`.
pub fn serve<H>(addr: &str, workers: usize, limits: Limits, handler: H) -> io::Result<()>
where
    H: Fn(Request) -> Response + Send + Sync + 'static,
{
    let listener = TcpListener::bind(addr)?;
    let handler = Arc::new(handler);
    let pool = ThreadPool::with_queue(workers.max(1), limits.max_pending);

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                accept_error_backoff(&e);
                continue;
            }
        };
        // HTTP responses are written whole; never wait for a delayed ACK.
        let _ = stream.set_nodelay(true);
        let handler = Arc::clone(&handler);
        pool.execute(move || {
            let _ = handle_connection(stream, &*handler, &limits);
        });
    }
    Ok(())
}

/// Like [`serve`], but stops accepting new connections once `shutdown` is set,
/// then drains in-flight requests (by dropping the pool, which joins workers)
/// and returns. This is what makes a sutegi process safe to roll in a pod: on
/// SIGTERM you flip the flag, stop taking traffic, and let live requests finish
/// within the termination grace period.
pub fn serve_until<H>(
    addr: &str,
    workers: usize,
    limits: Limits,
    handler: H,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()>
where
    H: Fn(Request) -> Response + Send + Sync + 'static,
{
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let handler = Arc::new(handler);
    let pool = ThreadPool::with_queue(workers.max(1), limits.max_pending);

    // Non-blocking accept so the shutdown flag is honored, with an adaptive
    // backoff: hot accepts poll at 250µs (sub-ms accept latency under load),
    // an idle listener decays to 10ms sleeps (~100 wakeups/s, negligible CPU).
    // std has no accept-with-timeout, and poll(2) would cost a libc dep.
    const IDLE_MIN: Duration = Duration::from_micros(250);
    const IDLE_MAX: Duration = Duration::from_millis(10);
    let mut idle = IDLE_MIN;
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                idle = IDLE_MIN;
                // Hand the connection back to blocking mode for the worker.
                let _ = stream.set_nonblocking(false);
                // HTTP responses are written whole; never wait for a delayed ACK.
                let _ = stream.set_nodelay(true);
                let handler = Arc::clone(&handler);
                pool.execute(move || {
                    let _ = handle_connection(stream, &*handler, &limits);
                });
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(idle);
                idle = (idle * 2).min(IDLE_MAX);
            }
            Err(e) => accept_error_backoff(&e),
        }
    }

    // Dropping the pool closes the job channel and joins workers, so any
    // in-flight requests run to completion before we return.
    drop(pool);
    Ok(())
}

/// Serve probes and requests during draining; stop at the lifecycle deadline.
/// Closes active HTTP sockets and cancels queued work on stop. Arbitrary user
/// callbacks cannot be forcibly killed and must observe the same lifecycle.
pub fn serve_lifecycle<H>(
    addr: &str,
    workers: usize,
    limits: Limits,
    handler: H,
    lifecycle: Lifecycle,
) -> io::Result<()>
where
    H: Service + Send + Sync + 'static,
{
    let listener = TcpListener::bind(addr)?;
    // Blocking accept: a polled listener adds its sleep to every new
    // connection. Stop (or the drain deadline) wakes it with a self-connect.
    spawn_accept_waker(listener.local_addr()?, lifecycle.clone());
    let handler = Arc::new(handler);
    let pool = ThreadPool::with_queue(workers.max(1), limits.max_pending);
    let sockets = Arc::new(Mutex::new(
        std::collections::HashMap::<u64, TcpStream>::new(),
    ));
    let mut id = 0u64;
    while lifecycle.phase() != Phase::Stopped {
        match listener.accept() {
            Ok((stream, _)) => {
                if lifecycle.phase() == Phase::Stopped {
                    break;
                }
                let _ = stream.set_nodelay(true);
                // Out of descriptors (EMFILE) shows up here as often as in
                // accept: shed this one connection and ride it out.
                let copy = match stream.try_clone() {
                    Ok(copy) => copy,
                    Err(e) => {
                        accept_error_backoff(&e);
                        continue;
                    }
                };
                if pool.is_saturated() {
                    reject_overloaded(stream);
                    continue;
                }
                id += 1;
                sockets.lock().unwrap().insert(id, copy);
                let guard = SocketGuard {
                    id,
                    sockets: Arc::clone(&sockets),
                };
                let handler = Arc::clone(&handler);
                pool.try_execute(move || {
                    let _guard = guard;
                    let _ = handle_connection(stream, &*handler, &limits);
                });
            }
            Err(e) => accept_error_backoff(&e),
        }
    }
    for socket in sockets.lock().unwrap().values() {
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
    pool.cancel_pending();
    Ok(())
}
/// Wakes a blocking `accept` once the lifecycle stops: on `stop()`, or when a
/// drain deadline passes with no request around to observe it.
fn spawn_accept_waker(local: std::net::SocketAddr, lifecycle: Lifecycle) {
    let (tx, rx) = mpsc::channel::<()>();
    lifecycle.on_change(move || {
        let _ = tx.send(());
    });
    let mut target = local;
    if target.ip().is_unspecified() {
        target.set_ip(match target {
            std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    let _ = thread::Builder::new()
        .name("sutegi-http-accept-waker".into())
        .spawn(move || {
            loop {
                match lifecycle.phase() {
                    Phase::Stopped => {
                        let _ = TcpStream::connect_timeout(&target, Duration::from_secs(1));
                        return;
                    }
                    Phase::Draining => {
                        let left = lifecycle.deadline().map_or(Duration::ZERO, |d| {
                            d.saturating_duration_since(Instant::now())
                        });
                        let _ = rx.recv_timeout(left.max(Duration::from_millis(1)));
                    }
                    Phase::Running => {
                        if rx.recv().is_err() {
                            return;
                        }
                    }
                }
            }
        });
}

struct SocketGuard {
    id: u64,
    sockets: Arc<Mutex<std::collections::HashMap<u64, TcpStream>>>,
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.sockets.lock().unwrap().remove(&self.id);
    }
}

/// The read half of a connection, with every recv armed against a wall-clock
/// deadline. A blocking `recv` only honours `SO_RCVTIMEO`, so a deadline that
/// is merely checked *after* a read returns never fires while the peer sends
/// nothing at all: the worker sits out the full per-recv timeout instead.
/// Arming each read with `min(recv, time left)` makes the deadline real.
struct DeadlineStream {
    stream: TcpStream,
    /// Upper bound for one recv ([`Limits::timeout`]).
    recv: Option<Duration>,
    /// `None` hands timeout control to someone else (a streaming upload body
    /// arms the socket with its own budget).
    deadline: Option<Instant>,
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connection deadline exceeded",
                ));
            }
            let wait = self.recv.map_or(left, |recv| recv.min(left));
            // `set_read_timeout(Some(ZERO))` is an error; a 1 ms floor is not.
            self.stream
                .set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        }
        self.stream.read(buf)
    }
}

/// Wait until the next request's first byte is buffered, for at most until
/// `deadline`. `false` means hang up quietly: the peer closed, or stayed
/// silent past its idle budget (nothing was asked, so nothing is answered).
fn await_request(reader: &mut BufReader<DeadlineStream>, deadline: Instant) -> io::Result<bool> {
    reader.get_mut().deadline = Some(deadline);
    loop {
        match reader.fill_buf() {
            Ok(chunk) => return Ok(!chunk.is_empty()),
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(ref e) if is_timeout(e) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
}

/// Statuses after which the connection is closed even if the client asked to
/// keep it: each says the peer is slow, oversized or over its quota, and
/// keeping the socket open would let it keep pinning this worker.
fn closes_connection(status: u16) -> bool {
    matches!(status, 408 | 413 | 429 | 431)
}

fn handle_connection<H>(stream: TcpStream, handler: &H, limits: &Limits) -> io::Result<()>
where
    H: Service,
{
    // Reads are armed per recv by `DeadlineStream`; writes keep a plain
    // per-send timeout.
    if let Some(t) = limits.timeout {
        let _ = stream.set_write_timeout(Some(t));
    }
    let peer = stream.peer_addr().ok().map(|a| a.to_string());
    let retire_at = lifecycle::deadline_after(limits.max_connection_age);
    let mut reader = BufReader::new(DeadlineStream {
        stream: stream.try_clone()?,
        recv: limits.timeout,
        deadline: None,
    });
    let mut writer = stream;

    // HTTP/1.1 keep-alive: serve requests off this connection until the
    // client hangs up, asks to close, streams (close-framed), idles past
    // its idle budget, or hits the per-connection request cap or age.
    for served in 0..limits.keep_alive_max.max(1) {
        // An open connection pins this worker, so the wait for a request's
        // first byte gets its own short budget, never past the connection's
        // retirement.
        let idle = if served == 0 {
            limits.first_byte_timeout
        } else {
            limits.keep_alive_idle
        };
        if !await_request(&mut reader, lifecycle::deadline_after(idle).min(retire_at))? {
            return Ok(());
        }
        // Wall-clock deadline for this whole request (line + headers + body),
        // from its first byte. `DeadlineStream` arms each recv with the time
        // left, so a stalled or dripping client gets 408 at the deadline
        // instead of pinning this worker (slowloris, CWE-400).
        let deadline = lifecycle::deadline_after(limits.header_timeout);
        reader.get_mut().deadline = Some(deadline);
        // Deadline is fresh from `now`, so skip the redundant up-front guard.
        match parse_head_impl(&mut reader, limits, deadline) {
            Ok(Some(Incoming::Request(mut req))) => {
                req.peer = peer.clone();
                if let Some(upload) = handler.upload_limits(&req) {
                    // The upload body arms the socket with its own budget.
                    reader.get_mut().deadline = None;
                    let Some(length) = req.header("content-length").and_then(parse_content_length)
                    else {
                        return write_response(&mut writer, Response::new(411), false);
                    };
                    if length > upload.max_bytes {
                        return write_response(&mut writer, Response::new(413), false);
                    }
                    if req.header("expect").is_some() {
                        return write_response(&mut writer, Response::new(417), false);
                    }
                    let is_head = req.method == Method::Head;
                    let mut body =
                        RequestBody::new(&mut reader, writer.try_clone()?, length, upload);
                    let mut response =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handler.handle_upload(req, &mut body)
                        }))
                        .unwrap_or_else(|_| Response::new(500));
                    if let Some(status) = body.failure() {
                        if response.status != status {
                            response = Response::new(status);
                        }
                    } else if (200..300).contains(&response.status) && body.remaining() != 0 {
                        response = Response::new(400);
                    }
                    // Always close: a refusal may leave unread body/pipeline bytes.
                    return write_head_and_body(&mut writer, response, false, is_head);
                }
                if let Some(reject) = read_buffered_body(&mut reader, &mut req, limits, deadline)? {
                    let status = match reject {
                        Incoming::TooLarge => 413,
                        Incoming::Reject { status } => status,
                        _ => unreachable!(),
                    };
                    return write_response(&mut writer, Response::new(status), false);
                }
                let keep = wants_keep_alive(&req);
                let is_head = req.method == Method::Head;
                // Panic isolation: a panicking handler returns 500 instead of
                // silently killing this worker thread.
                let resp =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.handle(req)))
                        .unwrap_or_else(|_| {
                            Response::new(500).with_body(&b"500 Internal Server Error"[..])
                        });
                if let Body::Upgrade(takeover) = resp.body {
                    // Protocol upgrade: write the 101 head, then detach. Any
                    // bytes the client pipelined after its request (e.g. the
                    // first WebSocket frames) are sitting in the parser's
                    // buffer — recover them so the new protocol sees them.
                    write_upgrade_head(&mut writer, resp.status, &resp.headers)?;
                    let leftover = reader.buffer().to_vec();
                    drop(reader); // closes the try_clone'd read handle
                    // Upgraded sockets are event-loop-managed; per-op
                    // timeouts belong to the blocking HTTP path.
                    let _ = writer.set_read_timeout(None);
                    let _ = writer.set_write_timeout(None);
                    // Panic isolation: the takeover is app code too. A panic
                    // drops the socket it owned; the worker carries on.
                    let taken = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        takeover(writer, leftover)
                    }));
                    return taken.map_err(|_| io::Error::other("upgrade takeover panicked"));
                }
                let persist = keep
                    && !resp.is_stream()
                    && !asks_close(&resp)
                    && !closes_connection(resp.status)
                    && served + 1 < limits.keep_alive_max
                    && Instant::now() < retire_at;
                // HEAD: emit exactly the headers a GET would (incl. its
                // Content-Length), but never the body bytes.
                write_head_and_body(&mut writer, resp, persist, is_head)?;
                if !persist {
                    return Ok(());
                }
            }
            Ok(Some(Incoming::TooLarge)) => {
                return write_response(
                    &mut writer,
                    Response::new(413).with_body(&b"413 Payload Too Large"[..]),
                    false,
                );
            }
            // A request refused outright (unsupported/ambiguous framing, or the
            // read deadline): write the status and close. Never fall through to
            // the keep-alive loop — leftover bytes could otherwise be re-parsed
            // as a smuggled next request (CWE-444).
            Ok(Some(Incoming::Reject { status })) => {
                return write_response(
                    &mut writer,
                    Response::new(status).with_body(format!(
                        "{} {}",
                        status,
                        status_reason(status)
                    )),
                    false,
                );
            }
            // Peer closed between requests: a normal keep-alive hang-up.
            Ok(None) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---- thread pool ----------------------------------------------------------

/// How long the accept loop sleeps after a non-transient accept error.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(20);

/// Back off after an accept error. Out of file descriptors (`EMFILE`) fails
/// every call immediately, so retrying at once would spin a core at 100%;
/// a client aborting mid-handshake or a signal is transient and retried now.
/// Best effort `503` for a connection the worker queue has no room for: the
/// client learns to back off instead of seeing a bare reset.
fn reject_overloaded(mut stream: TcpStream) {
    let _ = stream.set_nonblocking(true);
    let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    );
}

fn accept_error_backoff(e: &io::Error) {
    if !matches!(
        e.kind(),
        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
    ) {
        thread::sleep(ACCEPT_ERROR_BACKOFF);
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

const DEFAULT_MAX_PENDING: usize = 1024;

/// A fixed-size pool of worker threads pulling jobs off a bounded queue.
pub struct ThreadPool {
    sender: Option<mpsc::SyncSender<Job>>,
    workers: Vec<thread::JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
    max_pending: usize,
}

impl ThreadPool {
    /// `size` workers over a queue of the default depth (1024).
    pub fn new(size: usize) -> ThreadPool {
        ThreadPool::with_queue(size, DEFAULT_MAX_PENDING)
    }

    /// `size` workers; [`execute`](ThreadPool::execute) blocks once
    /// `max_pending` jobs are waiting for one.
    pub fn with_queue(size: usize, max_pending: usize) -> ThreadPool {
        let (sender, receiver) = mpsc::sync_channel::<Job>(max_pending);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut workers = Vec::with_capacity(size);
        let cancel = Arc::new(AtomicBool::new(false));
        let queued = Arc::new(AtomicUsize::new(0));
        for i in 0..size {
            let receiver = Arc::clone(&receiver);
            let cancel = Arc::clone(&cancel);
            let queued = Arc::clone(&queued);
            let worker = thread::Builder::new()
                .name(format!("sutegi-http-{i}"))
                .spawn(move || {
                    loop {
                        let job = receiver
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .recv();
                        match job {
                            Ok(job) => {
                                queued.fetch_sub(1, Ordering::AcqRel);
                                if cancel.load(Ordering::Acquire) {
                                    continue;
                                }
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                            }
                            Err(_) => break,
                        }
                    }
                })
                .expect("spawn http worker thread");
            workers.push(worker);
        }
        ThreadPool {
            sender: Some(sender),
            workers,
            cancel,
            queued,
            max_pending,
        }
    }

    /// True when the queue is full. Exact for a single submitting thread
    /// (workers only ever shrink the queue); advisory with several.
    pub fn is_saturated(&self) -> bool {
        self.queued.load(Ordering::Acquire) >= self.max_pending
    }

    /// Nonblocking admission. A rejected closure is dropped immediately.
    pub fn try_execute(&self, f: impl FnOnce() + Send + 'static) -> bool {
        // Count before sending: a worker may dequeue (and decrement) before
        // `try_send` returns.
        self.queued.fetch_add(1, Ordering::AcqRel);
        let sent = self
            .sender
            .as_ref()
            .is_some_and(|s| s.try_send(Box::new(f)).is_ok());
        if !sent {
            self.queued.fetch_sub(1, Ordering::AcqRel);
        }
        sent
    }

    /// Stop pending work and join only completed workers. In-flight callbacks
    /// must cooperate; their threads are detached if they have not returned.
    pub fn cancel_pending(mut self) {
        self.cancel.store(true, Ordering::Release);
        self.sender.take();
        for worker in self.workers.drain(..) {
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }

    /// Queue `f` for a worker, blocking while the queue is full.
    pub fn execute<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        if let Some(sender) = &self.sender {
            self.queued.fetch_add(1, Ordering::AcqRel);
            if sender.send(Box::new(f)).is_err() {
                self.queued.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

impl Drop for ThreadPool {
    fn drop(&mut self) {
        // Dropping the sender closes the channel, so workers exit their loop.
        drop(self.sender.take());
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn sized_readers_frame_head_and_reject_truncation() {
        let mut wire = Vec::new();
        let response = Response::new(200).with_reader(std::io::empty(), 200_000_000);
        write_head_and_body(&mut wire, response, false, true).unwrap();
        let wire = String::from_utf8(wire).unwrap();
        assert!(wire.contains("content-length: 200000000\r\n"));
        assert!(wire.ends_with("\r\n\r\n"));
        let mut wire = Vec::new();
        let response = Response::new(200).with_reader(std::io::Cursor::new(b"abc"), 4);
        assert_eq!(
            write_response(&mut wire, response, true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut wire = Vec::new();
        let response = Response::new(200).with_reader(std::io::Cursor::new(b"abc"), 2);
        write_response(&mut wire, response, true).unwrap();
        assert!(wire.ends_with(b"\r\n\r\nab"));
    }

    #[test]
    fn parses_request_with_body() {
        let raw = "POST /todos?x=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello";
        let mut reader = BufReader::new(raw.as_bytes());
        let req = match parse_request(&mut reader, &Limits::default())
            .unwrap()
            .unwrap()
        {
            Incoming::Request(r) => r,
            Incoming::TooLarge => panic!("unexpected 413"),
            Incoming::Reject { status } => panic!("unexpected reject {status}"),
        };
        assert_eq!(req.method, Method::Post);
        assert_eq!(req.path, "/todos");
        assert_eq!(req.query, "x=1");
        assert_eq!(req.body, b"hello");
        assert_eq!(req.header("host"), Some("localhost"));
    }

    #[test]
    fn writes_response_with_default_content_type() {
        let resp = Response::new(200).with_body("hi");
        let mut buf = Vec::new();
        write_response(&mut buf, resp, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("content-length: 2\r\n"));
        assert!(s.ends_with("\r\n\r\nhi"));
    }

    #[test]
    fn rejects_oversized_body() {
        let raw = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5000\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        let limits = Limits {
            max_body: 100,
            ..Limits::default()
        };
        assert_matches!(
            parse_request(&mut reader, &limits).unwrap(),
            Some(Incoming::TooLarge)
        );
    }

    #[test]
    fn request_content_type_and_cookies() {
        let raw = "GET / HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nCookie: sid=abc; theme=dark\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        let req = match parse_request(&mut reader, &Limits::default())
            .unwrap()
            .unwrap()
        {
            Incoming::Request(r) => r,
            Incoming::TooLarge => panic!("unexpected 413"),
            Incoming::Reject { status } => panic!("unexpected reject {status}"),
        };
        assert!(req.is_json());
        assert_eq!(req.cookie("sid").as_deref(), Some("abc"));
        assert_eq!(req.cookie("theme").as_deref(), Some("dark"));
        assert_eq!(req.cookie("missing"), None);
    }

    #[test]
    fn streams_without_content_length() {
        let resp = Response::new(200)
            .with_header("content-type", "text/event-stream")
            .with_stream(|w| {
                let mut sink = SseSink::new(w);
                sink.data("one")?;
                sink.data("two")?;
                Ok(())
            });
        let mut buf = Vec::new();
        write_response(&mut buf, resp, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("content-type: text/event-stream\r\n"));
        assert!(!s.to_lowercase().contains("content-length"));
        assert!(s.contains("data: one\n\n"));
        assert!(s.contains("data: two\n\n"));
    }

    #[test]
    fn method_parse_and_as_str_roundtrip() {
        for (s, m) in [
            ("GET", Method::Get),
            ("POST", Method::Post),
            ("PUT", Method::Put),
            ("PATCH", Method::Patch),
            ("DELETE", Method::Delete),
            ("HEAD", Method::Head),
            ("OPTIONS", Method::Options),
        ] {
            assert_eq!(Method::parse(s), m);
            assert_eq!(m.as_str(), s);
        }
        assert_eq!(Method::parse("BREW"), Method::Other);
    }

    #[test]
    fn status_reason_known_and_fallbacks() {
        assert_eq!(status_reason(200), "OK");
        assert_eq!(status_reason(404), "Not Found");
        assert_eq!(status_reason(422), "Unprocessable Entity");
        // Unknown codes fall back to a class-appropriate phrase, never a wrong "OK".
        assert_eq!(status_reason(299), "OK");
        assert_eq!(status_reason(399), "Redirect");
        assert_eq!(status_reason(418), "Client Error");
        assert_eq!(status_reason(599), "Server Error");
    }

    #[test]
    fn peer_ip_handles_ipv4_and_ipv6() {
        let mk = |peer: &str| Request {
            method: Method::Get,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: vec![],
            peer: Some(peer.into()),
        };
        assert_eq!(mk("1.2.3.4:55000").peer_ip().as_deref(), Some("1.2.3.4"));
        assert_eq!(mk("[::1]:8080").peer_ip().as_deref(), Some("[::1]"));
        // No peer at all → None.
        let mut r = mk("x");
        r.peer = None;
        assert_eq!(r.peer_ip(), None);
    }

    #[test]
    fn rejects_oversized_headers() {
        let big = "X-Pad: ".to_string() + &"a".repeat(500) + "\r\n";
        let raw = format!("GET / HTTP/1.1\r\n{}\r\n", big);
        let mut reader = BufReader::new(raw.as_bytes());
        let limits = Limits {
            max_header_bytes: 100,
            ..Limits::default()
        };
        assert_matches!(
            parse_request(&mut reader, &limits).unwrap(),
            Some(Incoming::TooLarge)
        );
    }

    #[test]
    fn empty_stream_yields_none() {
        let mut reader = BufReader::new(&b""[..]);
        assert!(
            parse_request(&mut reader, &Limits::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn explicit_content_type_is_not_overridden() {
        let resp = Response::new(200)
            .with_header("content-type", "application/json")
            .with_body("{}");
        let mut buf = Vec::new();
        write_response(&mut buf, resp, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("content-type: application/json\r\n"));
        // The default text/plain header must not also be appended.
        assert!(!s.contains("text/plain"));
    }

    #[test]
    fn stream_sink_writes_and_flushes() {
        let mut buf = Vec::new();
        {
            let mut sink = StreamSink::new(&mut buf);
            sink.write_str("chunk-").unwrap();
            sink.write(b"bytes").unwrap();
        }
        assert_eq!(buf, b"chunk-bytes");
    }

    #[test]
    fn sse_named_event_and_comment() {
        let mut buf = Vec::new();
        {
            let mut sink = SseSink::new(&mut buf);
            sink.event("tick", "1\n2").unwrap(); // multi-line data splits across data: lines
            sink.comment("keep-alive").unwrap();
            sink.retry(3000).unwrap();
        }
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("event: tick\n"));
        assert!(s.contains("data: 1\ndata: 2\n\n"));
        assert!(s.contains(": keep-alive\n\n"));
        assert!(s.contains("retry: 3000\n\n"));
    }

    #[test]
    fn keep_alive_negotiation() {
        let mk = |version: &str, conn: Option<&str>| Request {
            method: Method::Get,
            path: "/".into(),
            query: String::new(),
            version: version.into(),
            headers: conn
                .map(|c| vec![("connection".to_string(), c.to_string())])
                .unwrap_or_default(),
            body: vec![],
            peer: None,
        };
        // HTTP/1.1: keep-alive unless the client says close.
        assert!(wants_keep_alive(&mk("HTTP/1.1", None)));
        assert!(wants_keep_alive(&mk("HTTP/1.1", Some("keep-alive"))));
        assert!(!wants_keep_alive(&mk("HTTP/1.1", Some("close"))));
        assert!(!wants_keep_alive(&mk("HTTP/1.1", Some("Close"))));
        // HTTP/1.0: close unless the client asks to keep alive.
        assert!(!wants_keep_alive(&mk("HTTP/1.0", None)));
        assert!(wants_keep_alive(&mk("HTTP/1.0", Some("Keep-Alive"))));
    }

    #[test]
    fn keep_alive_response_header() {
        let mut buf = Vec::new();
        write_response(&mut buf, Response::new(200).with_body("hi"), true).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("connection: keep-alive\r\n"));
        assert!(s.contains("content-length: 2\r\n"));
    }

    #[test]
    fn streaming_response_always_closes() {
        let resp = Response::new(200).with_stream(|w| w.write_all(b"x"));
        let mut buf = Vec::new();
        // Even when the caller asks for keep-alive: framing is the close.
        write_response(&mut buf, resp, true).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("connection: close\r\n"));
    }

    #[test]
    fn serves_multiple_requests_on_one_connection() {
        use std::io::Read;
        let addr = "127.0.0.1:18461";
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = thread::spawn(move || {
            serve_until(
                addr,
                2,
                Limits::default(),
                |_req| Response::new(200).with_body("ok"),
                flag,
            )
        });
        // Wait for the listener.
        for _ in 0..100 {
            if TcpStream::connect(addr).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Read one full response: headers, then the 2-byte "ok" body.
        let read_response = |stream: &mut TcpStream| {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 512];
            loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "connection closed mid-response");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    && buf.len() >= head_end + 4 + 2
                {
                    return String::from_utf8_lossy(&buf).into_owned();
                }
            }
        };

        let mut stream = TcpStream::connect(addr).unwrap();
        for i in 0..3 {
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                .unwrap();
            let s = read_response(&mut stream);
            assert!(s.starts_with("HTTP/1.1 200"), "request {i} failed: {s}");
            assert!(s.contains("connection: keep-alive"));
        }
        // A Connection: close request ends the session.
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        assert!(String::from_utf8_lossy(&rest).contains("connection: close"));

        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn upgrade_detaches_socket_with_pipelined_bytes() {
        use std::io::Read;
        let addr = "127.0.0.1:18462";
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = thread::spawn(move || {
            serve_until(
                addr,
                2,
                Limits::default(),
                |_req| {
                    Response::upgrade(|mut stream, leftover| {
                        // Echo whatever the client pipelined behind the
                        // request, then speak the "new protocol" directly.
                        let _ = stream.write_all(b"echo:");
                        let _ = stream.write_all(&leftover);
                        let _ = stream.write_all(b":done");
                    })
                    .with_header("upgrade", "test-proto")
                    .with_header("connection", "Upgrade")
                },
                flag,
            )
        });
        for _ in 0..100 {
            if TcpStream::connect(addr).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let mut stream = TcpStream::connect(addr).unwrap();
        // Upgrade request with bytes of the next protocol pipelined behind it.
        stream
            .write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: test-proto\r\n\r\nHELLO")
            .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        let s = String::from_utf8_lossy(&buf);
        assert!(s.starts_with("HTTP/1.1 101 "), "got: {s}");
        assert!(s.contains("upgrade: test-proto\r\n"));
        // No framing headers on a 101.
        assert!(!s.to_lowercase().contains("content-length"));
        assert!(!s.to_lowercase().contains("content-type"));
        // The pipelined bytes reached the takeover closure intact.
        assert!(s.ends_with("echo:HELLO:done"), "got: {s}");

        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn panicking_stream_producer_is_an_error_not_a_panic() {
        let resp = Response::new(200).with_stream(|_| panic!("producer panic (expected)"));
        let mut buf = Vec::new();
        assert!(write_response(&mut buf, resp, false).is_err());
    }

    #[test]
    fn worker_survives_panicking_stream_and_upgrade() {
        use std::io::Read;
        let addr = "127.0.0.1:18466";
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = thread::spawn(move || {
            serve_until(
                addr,
                1,
                Limits::default(),
                |req| match req.path.as_str() {
                    "/stream" => Response::new(200).with_stream(|_| panic!("stream (expected)")),
                    "/upgrade" => Response::upgrade(|_, _| panic!("takeover (expected)")),
                    _ => Response::new(200).with_body("alive"),
                },
                flag,
            )
        });
        let roundtrip = |path: &str| {
            let mut stream = (0..100)
                .find_map(|_| {
                    TcpStream::connect(addr).ok().or_else(|| {
                        thread::sleep(Duration::from_millis(10));
                        None
                    })
                })
                .expect("server never listened");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).unwrap();
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        };
        roundtrip("/stream");
        roundtrip("/upgrade");
        // The single worker must still be alive to answer this.
        let s = roundtrip("/");
        assert!(s.ends_with("alive"), "worker died after a panic: {s:?}");

        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn thread_pool_runs_jobs() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let count = Arc::new(AtomicU32::new(0));
        {
            let pool = ThreadPool::new(3);
            for _ in 0..30 {
                let c = Arc::clone(&count);
                pool.execute(move || {
                    c.fetch_add(1, Ordering::Relaxed);
                });
            }
            // Dropping the pool joins all workers, so every job has run.
        }
        assert_eq!(count.load(Ordering::Relaxed), 30);
    }

    #[test]
    fn thread_pool_survives_a_panicking_job() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let count = Arc::new(AtomicU32::new(0));
        {
            let pool = ThreadPool::new(1);
            pool.execute(|| panic!("job blew up"));
            let c = Arc::clone(&count);
            pool.execute(move || {
                c.fetch_add(1, Ordering::Relaxed);
            });
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn thread_pool_queue_is_bounded() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let pool = Arc::new(ThreadPool::with_queue(1, 1));
        pool.execute(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        started_rx.recv().unwrap();
        pool.execute(|| {});

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let p = Arc::clone(&pool);
        let producer = thread::spawn(move || {
            p.execute(|| {});
            done_tx.send(()).unwrap();
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "execute must block while the queue is full"
        );
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        producer.join().unwrap();
    }

    #[test]
    fn thread_pool_reports_saturation_without_counting_rejects() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let pool = ThreadPool::with_queue(1, 1);
        assert!(pool.try_execute(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        started_rx.recv().unwrap();
        assert!(!pool.is_saturated());
        assert!(pool.try_execute(|| {}));
        assert!(pool.is_saturated());
        assert!(!pool.try_execute(|| {}));
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.is_saturated() {
            assert!(Instant::now() < deadline, "queue never drained");
            thread::sleep(Duration::from_millis(1));
        }
    }

    // ---- security regressions -------------------------------------------

    #[test]
    fn transfer_encoding_is_rejected_not_framed_as_empty_body() {
        // A chunked request with no Content-Length must be refused (501), never
        // parsed as a 0-length-body request whose chunk data leaks into the
        // next request on keep-alive (request smuggling, CWE-444). Chunked
        // decoding is intentionally not implemented.
        let raw = "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        match parse_request(&mut reader, &Limits::default()).unwrap() {
            Some(Incoming::Reject { status }) => assert_eq!(status, 501),
            Some(Incoming::Request(_)) => panic!("chunked request must not parse as a request"),
            Some(Incoming::TooLarge) => panic!("expected 501 Reject, got TooLarge"),
            None => panic!("expected 501 Reject, got None"),
        }
    }

    #[test]
    fn conflicting_content_length_is_rejected() {
        let raw =
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello";
        let mut reader = BufReader::new(raw.as_bytes());
        match parse_request(&mut reader, &Limits::default()).unwrap() {
            Some(Incoming::Reject { status }) => assert_eq!(status, 400),
            _ => panic!("duplicate differing Content-Length must be rejected 400, not framed"),
        }
    }

    #[test]
    fn non_numeric_content_length_is_rejected() {
        let raw = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: not-a-number\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        match parse_request(&mut reader, &Limits::default()).unwrap() {
            Some(Incoming::Reject { status }) => assert_eq!(status, 400),
            _ => panic!("non-numeric Content-Length must be rejected 400, not coerced to 0"),
        }
    }

    #[test]
    fn duplicate_identical_content_length_is_accepted() {
        // A repeated *identical* value is unambiguous, so we collapse rather
        // than reject (the spec allows either).
        let raw =
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
        let mut reader = BufReader::new(raw.as_bytes());
        match parse_request(&mut reader, &Limits::default()).unwrap() {
            Some(Incoming::Request(r)) => assert_eq!(r.body, b"hello"),
            _ => panic!("identical duplicate Content-Length should collapse, not reject"),
        }
    }

    #[test]
    fn request_read_past_deadline_is_rejected_408() {
        // A deadline already in the past forces the wall-clock check to fire on
        // the first read: the parser returns 408 rather than pinning the worker
        // on a slow drip (slowloris, CWE-400).
        let raw = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        let past = Instant::now() - Duration::from_secs(1);
        match parse_request_deadline(&mut reader, &Limits::default(), past).unwrap() {
            Some(Incoming::Reject { status }) => assert_eq!(status, 408),
            _ => panic!("a past deadline must yield a 408 reject"),
        }
    }

    /// A reader that hands out one whole line per `read`, sleeping first — the
    /// slowloris shape that never stalls mid-line.
    struct LineDrip {
        lines: Vec<&'static [u8]>,
        next: usize,
        delay: Duration,
    }

    impl io::Read for LineDrip {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let Some(line) = self.lines.get(self.next) else {
                return Ok(0);
            };
            thread::sleep(self.delay);
            self.next += 1;
            out[..line.len()].copy_from_slice(line);
            Ok(line.len())
        }
    }

    #[test]
    fn whole_line_drip_hits_deadline_408() {
        // Each recv delivers a complete header line, so a deadline checked only
        // while a line is incomplete never fires. 10 lines x 200ms = 2s against
        // a 1s deadline must be cut off with 408, not parsed as a request.
        let mut lines: Vec<&'static [u8]> = vec![b"GET / HTTP/1.1\r\n"];
        lines.extend(std::iter::repeat_n(&b"a: b\r\n"[..], 9));
        lines.push(b"\r\n");
        let mut reader = BufReader::new(LineDrip {
            lines,
            next: 0,
            delay: Duration::from_millis(200),
        });
        let limits = Limits {
            header_timeout: Duration::from_secs(1),
            ..Limits::default()
        };
        match parse_request(&mut reader, &limits).unwrap() {
            Some(Incoming::Reject { status }) => assert_eq!(status, 408),
            _ => panic!("a whole-line drip past the deadline must yield 408"),
        }
    }

    #[test]
    fn malformed_header_lines_are_rejected_400() {
        // Each of these is parsed differently by some proxy in front of us;
        // accepting any of them leniently is a request-smuggling differential
        // (CWE-444), so all must be refused with 400.
        let cases: &[(&str, &[u8])] = &[
            (
                "obs-fold",
                b"GET / HTTP/1.1\r\nHost: x\r\nX-A: 1\r\n folded\r\n\r\n",
            ),
            (
                "obs-fold tab",
                b"GET / HTTP/1.1\r\nHost: x\r\nX-A: 1\r\n\tfolded\r\n\r\n",
            ),
            (
                "space before colon",
                b"GET / HTTP/1.1\r\nHost: x\r\nContent-Length : 5\r\n\r\nhello",
            ),
            (
                "no colon",
                b"GET / HTTP/1.1\r\nHost: x\r\nnot a header\r\n\r\n",
            ),
            ("empty name", b"GET / HTTP/1.1\r\nHost: x\r\n: v\r\n\r\n"),
            (
                "non-token name",
                b"GET / HTTP/1.1\r\nHost: x\r\nX(A): v\r\n\r\n",
            ),
            (
                "bare CR",
                b"GET / HTTP/1.1\r\nHost: x\r\nX-A: 1\rX-B: 2\r\n\r\n",
            ),
            (
                "NUL in value",
                b"GET / HTTP/1.1\r\nHost: x\r\nX-A: 1\x002\r\n\r\n",
            ),
            (
                "bare LF line",
                b"GET / HTTP/1.1\r\nHost: x\r\nX-A: 1\nX-B: 2\r\n\r\n",
            ),
            ("bare LF end", b"GET / HTTP/1.1\r\nHost: x\r\nX-A: 1\r\n\n"),
        ];
        for (name, raw) in cases {
            let mut reader = BufReader::new(*raw);
            match parse_request(&mut reader, &Limits::default()).unwrap() {
                Some(Incoming::Reject { status }) => assert_eq!(status, 400, "{name}"),
                _ => panic!("{name}: malformed header line must be rejected 400"),
            }
        }
        // Tab OWS around a well-formed value is still accepted and trimmed.
        let raw = b"GET / HTTP/1.1\r\nHost: x\r\nX-A:\t v \t\r\n\r\n";
        match parse_request(&mut BufReader::new(&raw[..]), &Limits::default()).unwrap() {
            Some(Incoming::Request(r)) => assert_eq!(r.header("x-a"), Some("v")),
            _ => panic!("a well-formed header with tab OWS must parse"),
        }
    }

    #[test]
    fn write_response_strips_crlf_preventing_response_splitting() {
        // Push a raw header (bypassing with_header's own sanitizing) so this
        // exercises write_response's choke-point stripping directly (CWE-113).
        let mut resp = Response::new(200).with_body("ok");
        resp.headers
            .push(("x-evil".to_string(), "a\r\nInjected: yes".to_string()));
        let mut buf = Vec::new();
        write_response(&mut buf, resp, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        // No attacker-inserted header line survives the serialization.
        assert!(!s.contains("\r\nInjected: yes"), "response splitting: {s}");
        // The CR/LF are stripped, collapsing the value onto one line.
        assert!(s.contains("x-evil: aInjected: yes\r\n"), "got: {s}");
    }

    #[test]
    fn app_set_framing_headers_are_not_duplicated() {
        // App-set framing headers used to be written next to the server's
        // own, giving two Content-Lengths (or CL + TE) — ambiguous framing
        // a downstream proxy may resolve differently (CWE-444).
        let resp = Response::new(200)
            .with_header("Content-Length", "999")
            .with_header("Transfer-Encoding", "chunked")
            .with_header("Connection", "keep-alive")
            .with_body("hi");
        let mut buf = Vec::new();
        write_response(&mut buf, resp, false).unwrap();
        let s = String::from_utf8(buf).unwrap().to_ascii_lowercase();
        assert_eq!(s.matches("content-length:").count(), 1, "got: {s}");
        assert!(s.contains("content-length: 2\r\n"), "got: {s}");
        assert!(!s.contains("transfer-encoding"), "got: {s}");
        assert_eq!(s.matches("connection:").count(), 1, "got: {s}");
        assert!(s.contains("connection: close\r\n"), "got: {s}");

        // An app asking to close wins over the server's keep-alive.
        let resp = Response::new(200)
            .with_header("connection", "close")
            .with_body("hi");
        assert!(asks_close(&resp));
        let mut buf = Vec::new();
        write_response(&mut buf, resp, true).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert_eq!(s.matches("connection:").count(), 1, "got: {s}");
        assert!(s.contains("connection: close\r\n"), "got: {s}");

        // Streams are close-framed: an app Content-Length must not leak out.
        let resp = Response::new(200)
            .with_header("content-length", "5")
            .with_stream(|w| w.write_all(b"x"));
        let mut buf = Vec::new();
        write_response(&mut buf, resp, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(!s.contains("content-length"), "got: {s}");
    }

    #[test]
    fn with_header_strips_crlf_defensively() {
        let resp = Response::new(302).with_header("location", "/a\r\nSet-Cookie: sid=evil");
        assert_eq!(resp.headers[0].0, "location");
        assert_eq!(resp.headers[0].1, "/aSet-Cookie: sid=evil");
    }

    #[test]
    fn head_only_writes_content_length_but_no_body() {
        let resp = Response::new(200).with_body("hello");
        let mut buf = Vec::new();
        write_head_and_body(&mut buf, resp, false, true).unwrap();
        let s = String::from_utf8(buf).unwrap();
        // The Content-Length a GET would produce is still present...
        assert!(s.contains("content-length: 5\r\n"), "got: {s}");
        // ...but the body bytes are omitted.
        assert!(s.ends_with("\r\n\r\n"), "HEAD must send no body: {s:?}");
        assert!(!s.contains("hello"));
    }

    #[test]
    fn chunked_request_closes_connection_without_smuggling() {
        use std::io::Read;
        use std::sync::atomic::AtomicU32;
        let addr = "127.0.0.1:18463";
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let hits = Arc::new(AtomicU32::new(0));
        let hits_h = Arc::clone(&hits);
        let server = thread::spawn(move || {
            serve_until(
                addr,
                2,
                Limits::default(),
                move |_req| {
                    hits_h.fetch_add(1, Ordering::Relaxed);
                    Response::new(200).with_body("ok")
                },
                flag,
            )
        });
        for _ in 0..100 {
            if TcpStream::connect(addr).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let mut stream = TcpStream::connect(addr).unwrap();
        // A chunked request with a whole second request pipelined as its
        // "body". Old behavior framed a 0-length body and re-parsed
        // GET /smuggled as a second request; the fix rejects 501 and closes.
        stream
            .write_all(
                b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n\
                  0\r\n\r\nGET /smuggled HTTP/1.1\r\nHost: x\r\n\r\n",
            )
            .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        let s = String::from_utf8_lossy(&buf);
        assert!(s.starts_with("HTTP/1.1 501 "), "expected 501, got: {s}");
        assert!(!s.contains("/smuggled"));
        // The handler must never run: the chunked request is rejected before
        // dispatch, and the pipelined request is discarded when the socket
        // closes — it is NOT interpreted as a second request.
        assert_eq!(hits.load(Ordering::Relaxed), 0);

        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn head_request_over_socket_sends_no_body() {
        use std::io::Read;
        let addr = "127.0.0.1:18464";
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = thread::spawn(move || {
            serve_until(
                addr,
                2,
                Limits::default(),
                |_req| Response::new(200).with_body("hello"),
                flag,
            )
        });
        for _ in 0..100 {
            if TcpStream::connect(addr).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(b"HEAD / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        let s = String::from_utf8_lossy(&buf).into_owned();
        assert!(s.starts_with("HTTP/1.1 200 "), "got: {s}");
        // Reports the length a GET would return...
        assert!(s.contains("content-length: 5\r\n"), "got: {s}");
        // ...but sends no body bytes.
        let head_end = s.find("\r\n\r\n").expect("header terminator present");
        assert_eq!(
            &s[head_end + 4..],
            "",
            "HEAD response must have an empty body: {s}"
        );

        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    /// Boot `serve_until` on `addr` and wait for the listener.
    fn boot(
        addr: &'static str,
        limits: Limits,
        handler: impl Fn(Request) -> Response + Send + Sync + 'static,
    ) -> (Arc<AtomicBool>, thread::JoinHandle<io::Result<()>>) {
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let server = thread::spawn(move || serve_until(addr, 2, limits, handler, flag));
        for _ in 0..100 {
            if TcpStream::connect(addr).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        (shutdown, server)
    }

    /// Read until the server closes, failing (not hanging) after `limit`.
    fn read_until_close(stream: &mut TcpStream, limit: Duration) -> String {
        use std::io::Read;
        stream.set_read_timeout(Some(limit)).unwrap();
        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .expect("server must close the connection, not leave it open");
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn stalled_request_is_cut_at_the_deadline_not_the_recv_timeout() {
        // Half a request, then silence. The recv timeout is 30 s; the
        // request deadline (400 ms) must cut it off, not the next byte.
        let limits = Limits {
            header_timeout: Duration::from_millis(400),
            ..Limits::default()
        };
        let (shutdown, server) = boot("127.0.0.1:18467", limits, |_req| Response::new(200));
        let mut stream = TcpStream::connect("127.0.0.1:18467").unwrap();
        let started = Instant::now();
        stream.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap();
        let s = read_until_close(&mut stream, Duration::from_secs(5));
        assert!(s.starts_with("HTTP/1.1 408 "), "got: {s}");
        assert!(started.elapsed() < Duration::from_secs(2));
        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn abuse_statuses_close_a_keep_alive_connection() {
        // A 429 that keeps the connection alive lets the limited client keep
        // pinning the worker; the server must hang up after it.
        let (shutdown, server) = boot("127.0.0.1:18468", Limits::default(), |_req| {
            Response::new(429).with_body("slow down")
        });
        let mut stream = TcpStream::connect("127.0.0.1:18468").unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let s = read_until_close(&mut stream, Duration::from_secs(3));
        assert!(s.starts_with("HTTP/1.1 429 "), "got: {s}");
        assert!(s.contains("connection: close\r\n"), "got: {s}");
        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    fn parse_status(raw: &[u8]) -> Result<Request, u16> {
        match parse_request(&mut BufReader::new(raw), &Limits::default()) {
            Ok(Some(Incoming::Request(r))) => Ok(r),
            Ok(Some(Incoming::Reject { status })) => Err(status),
            Ok(Some(Incoming::TooLarge)) => Err(413),
            Ok(None) => Err(0),
            Err(_) => Err(1),
        }
    }

    #[test]
    fn request_line_is_exactly_method_sp_target_sp_version_crlf() {
        let cases: &[(&str, &[u8], u16)] = &[
            ("double space", b"GET  / HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("trailing space", b"GET / HTTP/1.1 \r\nHost: x\r\n\r\n", 400),
            ("tab separator", b"GET\t/ HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("VT separator", b"GET\x0b/ HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            (
                "NBSP separator",
                "GET\u{a0}/ HTTP/1.1\r\nHost: x\r\n\r\n".as_bytes(),
                400,
            ),
            ("missing target", b"GET HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("extra token", b"GET / x HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("bare LF", b"GET / HTTP/1.1\nHost: x\r\n\r\n", 400),
            ("not a version", b"GET / FOO/1.1\r\nHost: x\r\n\r\n", 400),
            (
                "unsupported version",
                b"GET / HTTP/2.0\r\nHost: x\r\n\r\n",
                505,
            ),
            ("empty method", b" / HTTP/1.1\r\nHost: x\r\n\r\n", 400),
        ];
        for (name, raw, status) in cases {
            assert_eq!(parse_status(raw).err(), Some(*status), "{name}");
        }
        let ok = parse_status(b"OPTIONS * HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        assert_eq!((ok.method, ok.path.as_str()), (Method::Options, "*"));
    }

    #[test]
    fn http11_requires_exactly_one_host() {
        assert_eq!(parse_status(b"GET / HTTP/1.1\r\n\r\n").err(), Some(400));
        assert_eq!(
            parse_status(b"GET / HTTP/1.1\r\nHost: a\r\nhost: b\r\n\r\n").err(),
            Some(400)
        );
        assert!(parse_status(b"GET / HTTP/1.1\r\nHost:\r\n\r\n").is_ok());
        // HTTP/1.0 predates Host; it stays optional there.
        assert!(parse_status(b"GET / HTTP/1.0\r\n\r\n").is_ok());
    }

    #[test]
    fn silent_connections_release_workers_at_first_byte_timeout() {
        // Both workers pinned by connections that never send a byte: the
        // 30 s recv timeout must not decide when the pool is free again.
        let limits = Limits {
            first_byte_timeout: Duration::from_millis(300),
            ..Limits::default()
        };
        let addr = "127.0.0.1:18469";
        let (shutdown, server) = boot(addr, limits, |_req| Response::new(200).with_body("ok"));
        let started = Instant::now();
        let mut silent: Vec<TcpStream> =
            (0..2).map(|_| TcpStream::connect(addr).unwrap()).collect();
        let mut real = TcpStream::connect(addr).unwrap();
        real.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let s = read_until_close(&mut real, Duration::from_secs(5));
        assert!(s.starts_with("HTTP/1.1 200 "), "got: {s}");
        assert!(started.elapsed() < Duration::from_secs(2));
        for idle in &mut silent {
            assert_eq!(read_until_close(idle, Duration::from_secs(2)), "");
        }
        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn connection_age_retires_a_keep_alive_drip() {
        // Cheap requests just inside the idle timeout would otherwise hold
        // the worker for keep_alive_max intervals.
        use std::io::Read;
        let limits = Limits {
            max_connection_age: Duration::from_millis(300),
            ..Limits::default()
        };
        let addr = "127.0.0.1:18465";
        let (shutdown, server) = boot(addr, limits, |_req| Response::new(200).with_body("ok"));
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let started = Instant::now();
        let mut served = 0;
        let closed = loop {
            if served == 20
                || stream
                    .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                    .is_err()
            {
                break false;
            }
            let mut buf = [0u8; 512];
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break true,
                Ok(n) => {
                    served += 1;
                    if String::from_utf8_lossy(&buf[..n]).contains("connection: close") {
                        break true;
                    }
                }
            }
            thread::sleep(Duration::from_millis(100));
        };
        assert!(closed, "connection outlived max_connection_age");
        assert!(served >= 1 && started.elapsed() < Duration::from_secs(2));
        shutdown.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    }
}
