//! The **outbound-HTTP seam** — one trait, two built-in implementations. This
//! is what lets [`S3Storage`](crate::S3Storage) move real bytes without sutegi
//! growing a TLS stack or a third-party dependency.
//!
//! - [`PlainHttp`] — pure-`std` HTTP/1.1 over `TcpStream`. **Refuses `https`**
//!   rather than pretending: point it at an in-cluster MinIO/Garage or a dev
//!   container. Same stance as the Postgres driver and the SMTP transport.
//! - [`SystemCurl`] — `https` by delegating the TLS handshake and certificate
//!   verification to the system `curl` binary. This is how AWS S3 and
//!   Cloudflare R2 work out of the box with zero Cargo dependencies: the
//!   crypto that must not be hand-rolled isn't.
//! - your own — implement [`HttpTransport`] over `ureq`/`reqwest`/`hyper` in
//!   *your* crate if you already pay for one.
//!
//! Requests arriving here are **already signed**: the transport must send the
//! given headers verbatim and must not follow redirects (a 3xx would replay
//! the `Authorization` header at an attacker-chosen host).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;
use sutegi_crypto::{hex, random_bytes};

/// Default cap on a single response body (64 MiB). A hostile or misconfigured
/// endpoint cannot make the process allocate more than this.
pub const DEFAULT_MAX_BODY: usize = 64 * 1024 * 1024;

const MAX_HEADERS: usize = 100;
const MAX_LINE: usize = 8 * 1024;
/// Interim `1xx` blocks tolerated before the final response. A peer streaming
/// `100 Continue` forever would otherwise hold the caller indefinitely.
const MAX_INTERIM: usize = 8;
/// `u64::MAX` is 16 hex digits; anything longer is hostile or broken.
const MAX_CHUNK_HEX: usize = 16;

/// One outbound request, fully formed and already signed.
///
/// `headers` is the exact set the signature covers (lowercase names, including
/// `host`) — send them as given, add nothing that could collide, drop nothing.
#[derive(Debug)]
pub struct HttpRequest<'a> {
    /// Uppercase HTTP method.
    pub method: &'a str,
    /// Absolute URL: `scheme://host[:port]/path[?query]`.
    pub url: String,
    /// Signed headers, lowercase names, `host` included.
    pub headers: Vec<(String, String)>,
    /// Request body; empty for GET/HEAD/DELETE.
    pub body: &'a [u8],
}

/// One response: status, headers, body.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    /// HTTP status code (never 1xx — interim responses are skipped).
    pub status: u16,
    /// Response headers with names lowercased.
    pub headers: Vec<(String, String)>,
    /// Response body (empty for HEAD).
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The first value for `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// How [`S3Storage`](crate::S3Storage) reaches the object store. One method.
///
/// Implementations **must**: send `req.headers` unchanged, not follow
/// redirects, and bound the response body they buffer.
pub trait HttpTransport: Send + Sync {
    /// Perform `req` and return the response. `Err` is a transport failure
    /// (DNS, connect, TLS, timeout) — an HTTP error *status* is a successful
    /// send and belongs in [`HttpResponse::status`].
    fn send(&self, req: &HttpRequest<'_>) -> Result<HttpResponse, String>;
}

impl<T: HttpTransport + ?Sized> HttpTransport for std::sync::Arc<T> {
    fn send(&self, req: &HttpRequest<'_>) -> Result<HttpResponse, String> {
        (**self).send(req)
    }
}

/// Reject header injection before it reaches the wire. Signed values are ours,
/// but `content_type` originates with the caller.
fn check_header(name: &str, value: &str) -> Result<(), String> {
    let bad_name = name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
    if bad_name {
        return Err(format!("invalid header name: {name:?}"));
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("header {name} contains control characters"));
    }
    Ok(())
}

/// Split an absolute URL into `(scheme, host[:port], path?query)`.
fn split_url(url: &str) -> Result<(&str, &str, &str), String> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("url contains whitespace or control characters".to_string());
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("url has no scheme: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("url has no host: {url}"));
    }
    // Credentials in the authority would be sent to an unexpected host.
    if authority.contains('@') {
        return Err("url must not carry userinfo".to_string());
    }
    Ok((scheme, authority, path))
}

// ---------------------------------------------------------------- PlainHttp

/// Pure-`std` HTTP/1.1 transport: blocking `TcpStream`, one connection per
/// request (`Connection: close`), bounded reads and hard timeouts.
///
/// **`https` URLs are rejected.** This is for object stores you reach over a
/// trusted network path — an in-cluster MinIO, a sidecar Garage, a dev
/// container. Note that SigV4 still signs the payload hash end-to-end, so a
/// tampered request body is rejected by the store even in plaintext; secrecy,
/// not integrity, is what plaintext costs you. For anything crossing the
/// public internet use [`SystemCurl`].
#[derive(Clone, Debug)]
pub struct PlainHttp {
    connect_timeout: Duration,
    io_timeout: Duration,
    max_body: usize,
}

impl Default for PlainHttp {
    fn default() -> PlainHttp {
        PlainHttp::new()
    }
}

impl PlainHttp {
    /// 5 s connect, 30 s read/write, 64 MiB body cap.
    pub fn new() -> PlainHttp {
        PlainHttp {
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(30),
            max_body: DEFAULT_MAX_BODY,
        }
    }

    /// Override the connect and per-read/write timeouts.
    pub fn timeouts(mut self, connect: Duration, io: Duration) -> PlainHttp {
        self.connect_timeout = connect;
        self.io_timeout = io;
        self
    }

    /// Override the response-body cap.
    pub fn max_body(mut self, bytes: usize) -> PlainHttp {
        self.max_body = bytes;
        self
    }
}

impl HttpTransport for PlainHttp {
    fn send(&self, req: &HttpRequest<'_>) -> Result<HttpResponse, String> {
        let (scheme, authority, path) = split_url(&req.url)?;
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(format!(
                "PlainHttp speaks http only (got {scheme}://); use SystemCurl \
                 or your own HttpTransport for TLS"
            ));
        }
        let mut head = format!("{} {path} HTTP/1.1\r\n", req.method);
        for (k, v) in &req.headers {
            check_header(k, v)?;
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("content-length: {}\r\n", req.body.len()));
        head.push_str("connection: close\r\n\r\n");

        let host_port = if authority.contains(':') {
            authority.to_string()
        } else {
            format!("{authority}:80")
        };

        let addrs = host_port
            .to_socket_addrs()
            .map_err(|e| format!("resolve {host_port}: {e}"))?;
        let mut last = format!("resolve {host_port}: no addresses");
        let mut stream = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.connect_timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = format!("connect {addr}: {e}"),
            }
        }
        let mut stream = stream.ok_or(last)?;
        stream
            .set_read_timeout(Some(self.io_timeout))
            .and_then(|()| stream.set_write_timeout(Some(self.io_timeout)))
            .map_err(|e| format!("set timeouts: {e}"))?;
        let _ = stream.set_nodelay(true);

        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(req.body))
            .and_then(|()| stream.flush())
            .map_err(|e| format!("write request: {e}"))?;

        let head_only = req.method.eq_ignore_ascii_case("HEAD");
        let mut reader = BufReader::new(stream);
        read_response(&mut reader, self.max_body, head_only, Framing::Wire)
    }
}

// -------------------------------------------------------------- SystemCurl

/// `https` transport that delegates TLS to the system `curl` binary — the
/// zero-dependency way to talk to AWS S3 and Cloudflare R2.
///
/// Hardening, all of it on purpose:
/// - **Credentials never touch `argv`.** The URL and every signed header go
///   into a config file fed on `curl`'s **stdin** (`--config -`), so
///   `Authorization` is not visible in `ps` or `/proc/<pid>/cmdline`.
/// - `--proto =https` — the URL cannot downgrade the protocol.
/// - No redirect following, so a 3xx cannot replay the signature elsewhere.
/// - TLS 1.2 floor; certificate and hostname verification left **on** (there
///   is deliberately no knob here that turns it off).
/// - `--max-filesize` makes `curl` itself refuse an oversized body it was
///   told the length of; an unannounced one is cut off **while it streams**:
///   `curl`'s output is parsed as it arrives, and the child is killed the
///   moment the cap is crossed. No path leaves a `curl` running or unreaped.
/// - `--globoff`, so `[]{}` in a key are bytes, not a URL range to expand.
/// - Interim `1xx` header blocks (`Expect: 100-continue`) are skipped, and a
///   proxy's `CONNECT` reply is suppressed, so the status read is the
///   origin's — not an `https_proxy`'s `200 Connection established`.
/// - `-q` comes first in `argv`, so a `~/.curlrc` cannot undo any of this.
///
/// The one thing that does hit disk: a `PUT` body is handed over as a
/// `0600`, `O_EXCL`-created temp file with a random name (`curl` reads its
/// upload from a file, and stdin is already carrying the config). It is
/// removed as soon as `curl` exits. Point [`tmp_dir`](SystemCurl::tmp_dir) at a `tmpfs` if object bytes
/// must never land on a real filesystem.
#[derive(Clone, Debug)]
pub struct SystemCurl {
    program: String,
    connect_timeout: u64,
    max_time: u64,
    max_body: usize,
    allow_http: bool,
    tmp_dir: Option<std::path::PathBuf>,
}

impl Default for SystemCurl {
    fn default() -> SystemCurl {
        SystemCurl::new()
    }
}

impl SystemCurl {
    /// `curl` from `PATH`, 10 s connect, 300 s total, 64 MiB cap.
    pub fn new() -> SystemCurl {
        SystemCurl {
            program: "curl".to_string(),
            connect_timeout: 10,
            max_time: 300,
            max_body: DEFAULT_MAX_BODY,
            allow_http: false,
            tmp_dir: None,
        }
    }

    /// Pin the binary by absolute path — the right call in a hardened image,
    /// where resolving `curl` through `PATH` is one more thing to trust.
    pub fn at(path: &str) -> SystemCurl {
        SystemCurl {
            program: path.to_string(),
            ..SystemCurl::new()
        }
    }

    /// Connect and total-operation timeouts, in seconds.
    pub fn timeouts(mut self, connect_secs: u64, total_secs: u64) -> SystemCurl {
        self.connect_timeout = connect_secs;
        self.max_time = total_secs;
        self
    }

    /// Override the response-body cap.
    pub fn max_body(mut self, bytes: usize) -> SystemCurl {
        self.max_body = bytes;
        self
    }

    /// Also allow plaintext `http` URLs (a MinIO inside your own network).
    /// Certificate verification for `https` is unaffected — and unreachable
    /// by configuration.
    pub fn allow_http(mut self) -> SystemCurl {
        self.allow_http = true;
        self
    }

    /// Where `PUT` bodies are staged (default: [`std::env::temp_dir`]).
    pub fn tmp_dir(mut self, dir: impl Into<std::path::PathBuf>) -> SystemCurl {
        self.tmp_dir = Some(dir.into());
        self
    }

    /// The `--config` document for `req`. Everything secret lives here, and
    /// this goes to `curl` on stdin.
    fn config(&self, req: &HttpRequest<'_>, upload: Option<&std::path::Path>) -> String {
        let mut c = String::new();
        c.push_str(&format!("url = \"{}\"\n", curl_escape(&req.url)));
        // `=https` sets the allowed set to exactly https; a bare entry after it
        // adds to that set. Never two `=` entries — the second would disable
        // the first.
        c.push_str(&format!(
            "proto = \"=https{}\"\n",
            if self.allow_http { ",http" } else { "" }
        ));
        c.push_str("tlsv1.2\n");
        c.push_str("silent\nshow-error\ninclude\nno-location\nhttp1.1\n");
        c.push_str("suppress-connect-headers\ngloboff\n");
        c.push_str(&format!("connect-timeout = \"{}\"\n", self.connect_timeout));
        c.push_str(&format!("max-time = \"{}\"\n", self.max_time));
        c.push_str(&format!("max-filesize = \"{}\"\n", self.max_body));
        if req.method.eq_ignore_ascii_case("HEAD") {
            c.push_str("head\n");
        } else {
            c.push_str(&format!("request = \"{}\"\n", curl_escape(req.method)));
        }
        for (k, v) in &req.headers {
            c.push_str(&format!(
                "header = \"{}: {}\"\n",
                curl_escape(k),
                curl_escape(v)
            ));
        }
        if let Some(path) = upload {
            c.push_str(&format!(
                "upload-file = \"{}\"\n",
                curl_escape(&path.to_string_lossy())
            ));
        }
        c
    }
}

/// Escape a value for a double-quoted `curl` config parameter.
fn curl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// Attempts at a fresh random temp name before giving up. 128 random bits
/// collide only when someone is squatting on them; a few retries ride out
/// the astronomically unlucky, not the adversary.
const TEMP_ATTEMPTS: usize = 8;
/// Cap on `curl`'s stderr kept for an error message.
const MAX_STDERR: u64 = 16 * 1024;

/// A `0600`, exclusively-created temp file with an unguessable name, removed
/// on drop.
struct TempFile(std::path::PathBuf);

impl TempFile {
    fn write(dir: &std::path::Path, bytes: &[u8]) -> Result<TempFile, String> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut attempt = 0;
        let (mut f, path) = loop {
            let name = hex(&random_bytes(16)?);
            let path = dir.join(format!("sutegi-s3-{name}.tmp"));
            match opts.open(&path) {
                Ok(f) => break (f, path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    attempt += 1;
                    if attempt >= TEMP_ATTEMPTS {
                        return Err(format!("create {}: {e}", path.display()));
                    }
                }
                Err(e) => return Err(format!("create {}: {e}", path.display())),
            }
        };
        let guard = TempFile(path);
        f.write_all(bytes)
            .and_then(|()| f.flush())
            .map_err(|e| format!("write {}: {e}", guard.0.display()))?;
        Ok(guard)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A spawned `curl` that is killed and reaped unless [`wait`](Reaped::wait)
/// collected it first — so an early `?` can neither leave it running nor
/// leave a zombie behind.
struct Reaped(Option<std::process::Child>);

impl Reaped {
    fn child(&mut self) -> Result<&mut std::process::Child, String> {
        self.0
            .as_mut()
            .ok_or_else(|| "curl already reaped".to_string())
    }

    /// Kill (a no-op if it already exited) and reap.
    fn kill(mut self) -> Result<std::process::ExitStatus, String> {
        let mut child = self.0.take().ok_or("curl already reaped")?;
        let _ = child.kill(); // fails only if it already exited
        child.wait().map_err(|e| format!("wait for curl: {e}"))
    }

    /// Wait for a normal exit.
    fn wait(mut self) -> Result<std::process::ExitStatus, String> {
        let mut child = self.0.take().ok_or("curl already reaped")?;
        child.wait().map_err(|e| format!("wait for curl: {e}"))
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill(); // fails only if it already exited
            let _ = child.wait(); // reap; nothing to report from a destructor
        }
    }
}

/// Drain `curl`'s stderr on its own thread (it must not block on a full
/// pipe while we read stdout), keeping at most [`MAX_STDERR`] bytes.
fn drain_stderr(stderr: std::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut stderr = stderr;
        let _ = stderr.by_ref().take(MAX_STDERR).read_to_end(&mut kept);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&kept).trim().to_string()
    })
}

impl HttpTransport for SystemCurl {
    fn send(&self, req: &HttpRequest<'_>) -> Result<HttpResponse, String> {
        use std::process::{Command, Stdio};

        let (scheme, _, _) = split_url(&req.url)?;
        let ok_scheme = scheme.eq_ignore_ascii_case("https")
            || (self.allow_http && scheme.eq_ignore_ascii_case("http"));
        if !ok_scheme {
            return Err(format!(
                "SystemCurl refuses {scheme}:// (call .allow_http() to permit plaintext)"
            ));
        }
        for (k, v) in &req.headers {
            check_header(k, v)?;
        }

        let staged = if req.body.is_empty() {
            None
        } else {
            let dir = self.tmp_dir.clone().unwrap_or_else(std::env::temp_dir);
            Some(TempFile::write(&dir, req.body)?)
        };
        let config = self.config(req, staged.as_ref().map(|t| t.0.as_path()));

        // `-q` must be the very first argument or curl reads ~/.curlrc anyway.
        let mut child = Reaped(Some(
            Command::new(&self.program)
                .arg("-q")
                .arg("--config")
                .arg("-")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("spawn {}: {e}", self.program))?,
        ));
        let stderr = drain_stderr(
            child
                .child()?
                .stderr
                .take()
                .ok_or("curl stderr unavailable")?,
        );
        // Dropping stdin after the write sends EOF: curl parses the whole
        // config before it touches the network.
        child
            .child()?
            .stdin
            .take()
            .ok_or("curl stdin unavailable")?
            .write_all(config.as_bytes())
            .map_err(|e| format!("write curl config: {e}"))?;
        let stdout = child
            .child()?
            .stdout
            .take()
            .ok_or("curl stdout unavailable")?;

        // Parse as it streams: `read_response` bounds every line, the header
        // count, the interim blocks and the body, so the cap bites mid-stream.
        let head_only = req.method.eq_ignore_ascii_case("HEAD");
        let mut reader = BufReader::new(stdout);
        // curl has already de-chunked the body but echoes the original
        // `Transfer-Encoding`; its stdout ends where the body does.
        let parsed = read_response(&mut reader, self.max_body, head_only, Framing::ToEof);
        drop(reader);

        let status = match parsed {
            Ok(_) => child.wait()?,
            Err(_) => child.kill()?,
        };
        drop(staged);
        let stderr = stderr.join().unwrap_or_default();
        // An exit code (not a signal) means curl stopped on its own: its own
        // diagnosis beats our parse error on the truncated output.
        if !status.success() && status.code().is_some() {
            return Err(format!("curl exited {status}: {stderr}"));
        }
        parsed
    }
}

// ---------------------------------------------------- HTTP/1.1 response read

/// How the body is delimited in the stream being read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    /// Raw socket bytes: honour `Transfer-Encoding` / `Content-Length`.
    Wire,
    /// Already-decoded output (`curl -i`): the body runs to EOF, and the
    /// framing headers describe bytes that are no longer there.
    ToEof,
}

/// Read one response: status line, headers, body. Interim `1xx` blocks are
/// consumed and skipped; `chunked` bodies are de-chunked; everything is
/// bounded.
fn read_response<R: BufRead>(
    r: &mut R,
    max_body: usize,
    head_only: bool,
    framing: Framing,
) -> Result<HttpResponse, String> {
    let mut interim = 0;
    let (status, headers) = loop {
        let status = parse_status(&read_line(r)?)?;
        let headers = read_headers(r)?;
        if !(100..200).contains(&status) {
            break (status, headers);
        }
        interim += 1;
        if interim > MAX_INTERIM {
            return Err(format!("more than {MAX_INTERIM} interim 1xx responses"));
        }
    };

    let mut body = Vec::new();
    let chunked = framing == Framing::Wire
        && headers
            .iter()
            .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let mut length: Option<u64> = None;
    let framed = headers
        .iter()
        .filter(|(k, _)| framing == Framing::Wire && k == "content-length");
    for (_, v) in framed {
        let n = parse_decimal(v.trim()).ok_or_else(|| format!("bad content-length: {v:?}"))?;
        // Conflicting lengths mean the framing cannot be trusted.
        if length.is_some_and(|prev| prev != n) {
            return Err("conflicting content-length headers".to_string());
        }
        length = Some(n);
    }

    let bodyless = head_only || status == 204 || status == 304;
    if !bodyless {
        if chunked {
            read_chunked(r, max_body, &mut body)?;
        } else if let Some(n) = length {
            let n = usize::try_from(n)
                .ok()
                .filter(|&n| n <= max_body)
                .ok_or_else(|| format!("response body {n} exceeds cap {max_body}"))?;
            body.resize(n, 0);
            r.read_exact(&mut body)
                .map_err(|e| format!("read body: {e}"))?;
        } else {
            // No framing: read to EOF, still bounded.
            r.by_ref()
                .take(
                    u64::try_from(max_body)
                        .unwrap_or(u64::MAX)
                        .saturating_add(1),
                )
                .read_to_end(&mut body)
                .map_err(|e| format!("read body: {e}"))?;
            if body.len() > max_body {
                return Err(format!("response body exceeds cap {max_body}"));
            }
        }
    }
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn read_line<R: BufRead>(r: &mut R) -> Result<String, String> {
    let mut line = String::new();
    let n = r
        .by_ref()
        .take(MAX_LINE as u64)
        .read_line(&mut line)
        .map_err(|e| format!("read: {e}"))?;
    if n == 0 {
        return Err("connection closed mid-response".to_string());
    }
    if !line.ends_with('\n') {
        return Err(format!("response line exceeds {MAX_LINE} bytes"));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn parse_status(line: &str) -> Result<u16, String> {
    let mut parts = line.split(' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!("not an HTTP response: {line:?}"));
    }
    parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .filter(|c| (100..600).contains(c))
        .ok_or_else(|| format!("bad status line: {line:?}"))
}

fn read_headers<R: BufRead>(r: &mut R) -> Result<Vec<(String, String)>, String> {
    let mut headers = Vec::new();
    loop {
        let line = read_line(r)?;
        if line.is_empty() {
            return Ok(headers);
        }
        if headers.len() >= MAX_HEADERS {
            return Err(format!("response has more than {MAX_HEADERS} headers"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("bad header line: {line:?}"))?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
}

/// Strict unsigned decimal: digits only (no sign, no whitespace), no overflow.
fn parse_decimal(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Strict chunk-size: 1..=16 hex digits, nothing else (`from_str_radix`
/// alone would accept a leading `+`).
fn parse_chunk_size(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > MAX_CHUNK_HEX || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(s, 16).ok()
}

fn read_chunked<R: BufRead>(r: &mut R, max_body: usize, out: &mut Vec<u8>) -> Result<(), String> {
    let mut trailers = 0;
    loop {
        let line = read_line(r)?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size =
            parse_chunk_size(size_hex).ok_or_else(|| format!("bad chunk size: {size_hex:?}"))?;
        if size == 0 {
            // Trailers, then the terminating blank line — bounded like headers.
            while !read_line(r)?.is_empty() {
                trailers += 1;
                if trailers > MAX_HEADERS {
                    return Err(format!("more than {MAX_HEADERS} trailer lines"));
                }
            }
            return Ok(());
        }
        // Sizes come from the peer: no `as`, no unchecked `+`.
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| out.len().checked_add(size))
            .filter(|&end| end <= max_body)
            .ok_or_else(|| format!("chunked body exceeds cap {max_body}"))?;
        let start = out.len();
        out.resize(end, 0);
        r.read_exact(&mut out[start..])
            .map_err(|e| format!("read chunk: {e}"))?;
        if !read_line(r)?.is_empty() {
            return Err("chunk not terminated by CRLF".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str, head_only: bool) -> Result<HttpResponse, String> {
        read_response(
            &mut BufReader::new(raw.as_bytes()),
            1024,
            head_only,
            Framing::Wire,
        )
    }

    #[test]
    fn parses_content_length_body() {
        let r = parse(
            "HTTP/1.1 200 OK\r\nETag: \"abc\"\r\nContent-Length: 5\r\n\r\nhello",
            false,
        )
        .unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        assert_eq!(r.header("etag"), Some("\"abc\""));
        assert_eq!(r.header("ETAG"), Some("\"abc\""));
    }

    #[test]
    fn skips_interim_100_continue() {
        let r = parse(
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            false,
        )
        .unwrap();
        assert_eq!((r.status, r.body), (200, b"ok".to_vec()));
    }

    #[test]
    fn decodes_chunked() {
        let r = parse(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
             4\r\nsute\r\n2;ext\r\ngi\r\n0\r\n\r\n",
            false,
        )
        .unwrap();
        assert_eq!(r.body, b"sutegi");
    }

    #[test]
    fn head_and_204_have_no_body() {
        // A HEAD response advertises the length it *would* have sent.
        let r = parse("HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n", true).unwrap();
        assert!(r.body.is_empty());
        assert_eq!(r.header("content-length"), Some("99"));
        let r = parse("HTTP/1.1 204 No Content\r\n\r\n", false).unwrap();
        assert_eq!((r.status, r.body.len()), (204, 0));
    }

    #[test]
    fn body_cap_is_enforced() {
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n{}",
            "x".repeat(4096)
        );
        assert!(parse(&raw, false).unwrap_err().contains("exceeds cap"));
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1000\r\n";
        assert!(parse(chunked, false).unwrap_err().contains("exceeds cap"));
    }

    #[test]
    fn hostile_chunk_size_errors_instead_of_panicking() {
        // u64::MAX chunk after one byte: `len + size` used to wrap to 0 and the
        // slice `out[1..]` panicked (an abort under `panic = "abort"`).
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                   1\r\nx\r\nffffffffffffffff\r\n";
        assert!(parse(raw, false).unwrap_err().contains("exceeds cap"));
        // Same with an unbounded cap: nothing to compare against but overflow.
        let mut r = BufReader::new(raw.as_bytes());
        assert!(read_response(&mut r, usize::MAX, false, Framing::Wire).is_err());
        for bad in ["1ffffffffffffffff", "+5", "-1", "", "0x5"] {
            let raw = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{bad}\r\n");
            assert!(
                parse(&raw, false).unwrap_err().contains("bad chunk size"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn hostile_framing_is_rejected() {
        let mut r = BufReader::new(&b"HTTP/1.1 200 OK\r\n\r\nabc"[..]);
        assert_eq!(
            read_response(&mut r, usize::MAX, false, Framing::Wire)
                .unwrap()
                .body,
            b"abc"
        );
        assert!(parse("HTTP/1.1 200 OK\r\nContent-Length: +2\r\n\r\nok", false).is_err());
        assert!(
            parse(
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\nok!",
                false
            )
            .unwrap_err()
            .contains("conflicting")
        );
        let flood = "HTTP/1.1 100 Continue\r\n\r\n".repeat(50);
        assert!(parse(&flood, false).unwrap_err().contains("interim"));
        let trailers = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n{}",
            "x: y\r\n".repeat(200)
        );
        assert!(parse(&trailers, false).unwrap_err().contains("trailer"));
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert!(parse("220 smtp.example.com ESMTP\r\n\r\n", false).is_err());
        assert!(parse("HTTP/1.1 999 Nope\r\n\r\n", false).is_err());
        assert!(parse("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi", false).is_err());
    }

    #[test]
    fn url_split_and_guards() {
        assert_eq!(
            split_url("https://a.example.com/x/y?q=1").unwrap(),
            ("https", "a.example.com", "/x/y?q=1")
        );
        assert_eq!(
            split_url("http://localhost:9000").unwrap(),
            ("http", "localhost:9000", "/")
        );
        assert!(split_url("no-scheme/x").is_err());
        assert!(split_url("http://user:pw@evil/x").is_err());
        assert!(split_url("http://host/a b").is_err());
        assert!(split_url("http://host/a\r\nX: y").is_err());
    }

    #[test]
    fn header_injection_rejected() {
        assert!(check_header("content-type", "text/plain").is_ok());
        assert!(check_header("content-type", "a\r\nauthorization: leak").is_err());
        assert!(check_header("bad name", "v").is_err());
    }

    #[test]
    fn plain_http_refuses_tls() {
        let err = PlainHttp::new()
            .send(&HttpRequest {
                method: "GET",
                url: "https://bucket.s3.amazonaws.com/k".to_string(),
                headers: vec![],
                body: b"",
            })
            .unwrap_err();
        assert!(err.contains("http only"), "{err}");
    }

    #[test]
    fn curl_config_hides_secrets_and_pins_protocol() {
        let req = HttpRequest {
            method: "PUT",
            url: "https://acct.r2.cloudflarestorage.com/bkt/a%20b.txt".to_string(),
            headers: vec![
                (
                    "authorization".to_string(),
                    "AWS4-HMAC-SHA256 Credential=AK/x".to_string(),
                ),
                ("content-type".to_string(), "text/plain".to_string()),
            ],
            body: b"hi",
        };
        let cfg = SystemCurl::new().config(&req, Some(std::path::Path::new("/tmp/x.tmp")));
        assert!(cfg.contains("url = \"https://acct.r2.cloudflarestorage.com/bkt/a%20b.txt\"\n"));
        assert!(cfg.contains("proto = \"=https\"\n"));
        assert!(cfg.contains("no-location\n") && cfg.contains("tlsv1.2\n"));
        // Behind https_proxy, curl -i would otherwise print the proxy's
        // "200 Connection established" first and a 403 would read as 200.
        assert!(cfg.contains("suppress-connect-headers\n"));
        assert!(cfg.contains("request = \"PUT\"\n"));
        assert!(cfg.contains("header = \"authorization: AWS4-HMAC-SHA256 Credential=AK/x\"\n"));
        assert!(cfg.contains("upload-file = \"/tmp/x.tmp\"\n"));
        assert!(cfg.contains("max-filesize = \"67108864\"\n"));
        // HEAD uses --head, never -X HEAD (which would hang waiting for a body).
        let head = HttpRequest {
            method: "HEAD",
            ..req
        };
        let cfg = SystemCurl::new().config(&head, None);
        assert!(cfg.contains("head\n") && !cfg.contains("request ="));
        assert!(
            SystemCurl::new()
                .allow_http()
                .config(&head, None)
                .contains("proto = \"=https,http\"\n")
        );
    }

    #[test]
    fn curl_refuses_plaintext_by_default() {
        let req = HttpRequest {
            method: "GET",
            url: "http://127.0.0.1:9000/bkt/k".to_string(),
            headers: vec![],
            body: b"",
        };
        let err = SystemCurl::new().send(&req).unwrap_err();
        assert!(err.contains("refuses http://"), "{err}");
        // …and there is no knob anywhere that disables certificate checking.
        assert!(
            !SystemCurl::new()
                .allow_http()
                .config(&req, None)
                .contains("insecure")
        );
    }

    /// A stand-in `curl` that checks `-q` is first and prints what real curl
    /// prints for a chunked response: the header kept, the body decoded.
    #[cfg(unix)]
    #[test]
    fn curl_output_is_read_to_eof_and_curlrc_ignored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sutegi-fake-curl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("curl");
        std::fs::write(
            &bin,
            "#!/bin/sh\n[ \"$1\" = \"-q\" ] || { echo 'first arg not -q' >&2; exit 9; }\n\
             cat >/dev/null\n\
             printf 'HTTP/1.1 200 OK\\r\\nTransfer-Encoding: chunked\\r\\n\\r\\nhello'\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let res = SystemCurl::at(bin.to_str().unwrap()).send(&HttpRequest {
            method: "GET",
            url: "https://bucket.example.com/k".to_string(),
            headers: vec![],
            body: b"",
        });
        let _ = std::fs::remove_dir_all(&dir); // best-effort cleanup
        let res = res.unwrap();
        assert_eq!((res.status, res.body.as_slice()), (200, &b"hello"[..]));
    }

    /// Write an executable stand-in for `curl` into a fresh directory.
    #[cfg(unix)]
    fn fake_curl(name: &str, script: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("sutegi-fake-curl-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("curl");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, bin)
    }

    #[cfg(unix)]
    fn get(url: &str) -> HttpRequest<'static> {
        HttpRequest {
            method: "GET",
            url: url.to_string(),
            headers: vec![],
            body: b"",
        }
    }

    /// A peer that never stops sending: the cap must bite while reading, and
    /// the child must be killed — not buffered to EOF that never comes.
    #[cfg(unix)]
    #[test]
    fn curl_body_cap_is_enforced_while_reading() {
        let (dir, bin) = fake_curl(
            "endless",
            "#!/bin/sh\ncat >/dev/null\nprintf 'HTTP/1.1 200 OK\\r\\n\\r\\n'\nexec yes\n",
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let program = bin.to_str().unwrap().to_string();
        std::thread::spawn(move || {
            let res = SystemCurl::at(&program)
                .max_body(64 * 1024)
                .send(&get("https://bucket.example.com/k"));
            let _ = tx.send(res);
        });
        let res = rx.recv_timeout(Duration::from_secs(20));
        let _ = std::fs::remove_dir_all(&dir); // best-effort cleanup
        let err = res
            .expect("send did not return: the cap was not enforced while reading")
            .unwrap_err();
        assert!(err.contains("exceeds cap"), "{err}");
    }

    /// A `curl` that dies before reading its config: the write fails, and the
    /// child must still be reaped rather than left a zombie.
    #[cfg(unix)]
    #[test]
    fn curl_is_reaped_when_the_config_write_fails() {
        let (dir, bin) = fake_curl(
            "early-exit",
            "#!/bin/sh\necho $$ > \"$(dirname \"$0\")/pid\"\nexit 3\n",
        );
        // Bigger than any pipe buffer, so the write cannot complete before
        // the child exits.
        let mut req = get("https://bucket.example.com/k");
        req.headers
            .push(("x-amz-meta-pad".to_string(), "p".repeat(1 << 20)));
        let res = SystemCurl::at(bin.to_str().unwrap()).send(&req);
        assert!(res.is_err());
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir); // best-effort cleanup
        let stat = String::from_utf8_lossy(&ps.stdout);
        assert!(!stat.contains('Z'), "curl left as a zombie: {stat:?}");
    }

    #[test]
    fn curl_config_disables_url_globbing() {
        let cfg = SystemCurl::new().config(&get_static(), None);
        assert!(cfg.contains("globoff\n"), "{cfg}");
    }

    fn get_static() -> HttpRequest<'static> {
        HttpRequest {
            method: "GET",
            url: "https://bucket.example.com/a[1-2]{x,y}.txt".to_string(),
            headers: vec![],
            body: b"",
        }
    }

    /// Names in a shared temp dir must not be guessable: a local user who
    /// pre-creates the next one would otherwise fail every upload.
    #[test]
    fn temp_file_names_are_not_predictable() {
        let dir = std::env::temp_dir().join(format!("sutegi-tmp-squat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for seq in 0..2_000 {
            let squat = dir.join(format!("sutegi-s3-{}-{seq}.tmp", std::process::id()));
            std::fs::write(squat, b"").unwrap();
        }
        let res = TempFile::write(&dir, b"x").map(|t| t.0.clone());
        let _ = std::fs::remove_dir_all(&dir); // best-effort cleanup
        res.unwrap();
    }

    #[test]
    fn curl_escapes_quotes_and_newlines() {
        assert_eq!(curl_escape("a\"b\\c\r\nd"), "a\\\"b\\\\c\\r\\nd");
    }

    #[test]
    fn temp_file_is_private_and_removed() {
        let t = TempFile::write(&std::env::temp_dir(), b"secret").unwrap();
        let path = t.0.clone();
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "temp upload must not be world-readable"
            );
        }
        drop(t);
        assert!(!path.exists());
    }
}
