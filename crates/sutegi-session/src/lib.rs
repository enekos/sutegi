//! Encrypted-cookie sessions for sutegi.
//!
//! State lives in the cookie — stateless on the server — sealed with
//! **ChaCha20-Poly1305** (from [`sutegi_crypto`], RFC 8439 known-answer
//! tested) under a key derived from the configured secret. The payload is
//! both **confidential** (clients cannot read what the server stored) and
//! **tamper-evident** (any modified byte fails to open and the session is
//! discarded). Every cookie carries its issue time and a **server-side
//! expiry** inside the sealed payload, so a copied cookie dies on schedule
//! whatever `Max-Age` the client honours. This crate has **zero
//! third-party dependencies**.
//!
//! [`Sessions::token`] is the other half: short HMAC-signed tokens bound to a
//! purpose and an expiry. Token holders can read the signed payload,
//! so keep secrets out of it.
//!
//! ```rust
//! use sutegi_session::Sessions;
//! use sutegi_json::Json;
//! use sutegi_web::{Request, Response};
//!
//! fn save_cart(sessions: &Sessions, req: &Request) -> Result<Response, String> {
//!     let mut cart = sessions.load(req);
//!     cart.set("last_item", Json::str("sku-42"));
//!     sessions.save(&cart, Response::new(200))
//! }
//! ```

use std::collections::BTreeMap;

use sutegi_crypto::{
    constant_time_eq, from_hex, hex as to_hex, hkdf_sha256, hmac_sha256, now_secs, open,
    random_bytes, seal,
};
use sutegi_json::Json;
use sutegi_web::{Request, Response};

/// Minimum signing-secret length in bytes. HMAC-SHA-256's security is capped
/// by the key's entropy; a short or human-chosen secret is guessable offline
/// from any one cookie. 32 random bytes (e.g. `openssl rand -hex 32`) is the
/// floor.
pub const MIN_SECRET_LEN: usize = 32;

/// Default server-side session lifetime (and cookie `Max-Age`): one day.
pub const DEFAULT_TTL: u64 = 86_400;

/// The session key the CSRF token lives under.
const CSRF_KEY: &str = "_csrf";

/// MAC domain tag for [`Sessions::token`]; cookies are sealed under a
/// separately derived key, so neither verifies as the other.
const TOKEN_DOMAIN: &[u8] = b"sutegi.token\0";

/// HKDF `info` for the cookie encryption key — never the raw secret.
const SESSION_KEY_INFO: &[u8] = b"sutegi.session.enc.v1";

/// Envelope fields inside the sealed cookie payload.
const ENV_ISSUED: &str = "iat";
const ENV_EXPIRES: &str = "exp";
const ENV_DATA: &str = "d";

/// Token payload fields.
const TOK_PURPOSE: &str = "p";
const TOK_EXPIRES: &str = "e";
const TOK_VALUE: &str = "v";

/// Session manager: holds the signing secret, the derived cookie key, and
/// the cookie policy.
pub struct Sessions {
    secret: Vec<u8>,
    enc_key: [u8; 32],
    cookie: String,
    secure: bool,
    max_age: Option<u64>,
    ttl: u64,
}

impl Sessions {
    /// Create a manager from a secret (use a long, random, configured value).
    ///
    /// # Panics
    ///
    /// If `secret` is shorter than [`MIN_SECRET_LEN`] bytes — a misconfigured
    /// deployment should fail at startup, not sign forgeable cookies.
    pub fn new(secret: &[u8]) -> Sessions {
        assert!(
            secret.len() >= MIN_SECRET_LEN,
            "Sessions::new: secret is {} bytes, need at least {MIN_SECRET_LEN} \
             (generate one with `openssl rand -hex 32`)",
            secret.len()
        );
        let mut enc_key = [0u8; 32];
        enc_key.copy_from_slice(&hkdf_sha256(secret, b"", SESSION_KEY_INFO, 32));
        Sessions {
            secret: secret.to_vec(),
            enc_key,
            cookie: "sutegi_session".to_string(),
            secure: true,
            max_age: Some(DEFAULT_TTL),
            ttl: DEFAULT_TTL,
        }
    }

    pub fn cookie_name(mut self, name: &str) -> Sessions {
        self.cookie = name.to_string();
        self
    }

    /// Drop the `Secure` attribute (for local `http://` development only).
    pub fn insecure(mut self) -> Sessions {
        self.secure = false;
        self
    }

    /// The cookie's `Max-Age` attribute (`None` = a browser-session cookie).
    /// Advisory only — the server-side lifetime is [`ttl`](Sessions::ttl).
    pub fn max_age(mut self, secs: Option<u64>) -> Sessions {
        self.max_age = secs;
        self
    }

    /// Server-side lifetime of a saved cookie in seconds (default one day),
    /// stamped into the sealed payload at every [`save`](Sessions::save) and
    /// enforced by [`load`](Sessions::load). Clamped to at least 1.
    pub fn ttl(mut self, secs: u64) -> Sessions {
        self.ttl = secs.max(1);
        self
    }

    /// HMAC over `TOKEN_DOMAIN ‖ msg`.
    fn sign_token(&self, msg: &[u8]) -> String {
        let mut tagged = Vec::with_capacity(TOKEN_DOMAIN.len() + msg.len());
        tagged.extend_from_slice(TOKEN_DOMAIN);
        tagged.extend_from_slice(msg);
        to_hex(&hmac_sha256(&self.secret, &tagged))
    }

    /// Sign `value` into a `<payload-hex>.<sig>` token for `purpose`, valid
    /// for `ttl_secs` from now. The purpose and expiry are inside the MAC, so
    /// a token minted for one purpose never verifies for another and dies on
    /// schedule. The payload is **readable** by whoever holds the token.
    pub fn token(&self, purpose: &str, value: &str, ttl_secs: u64) -> String {
        let exp = now_secs().saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX));
        let payload = Json::obj(vec![
            (TOK_PURPOSE, Json::str(purpose)),
            (TOK_EXPIRES, Json::int(exp)),
            (TOK_VALUE, Json::str(value)),
        ])
        .to_string();
        format!(
            "{}.{}",
            to_hex(payload.as_bytes()),
            self.sign_token(payload.as_bytes())
        )
    }

    /// Verify a token from [`token`](Sessions::token) for `purpose`; returns
    /// the original value while the signature holds, the purpose matches, and
    /// the expiry has not passed.
    pub fn verify_token(&self, purpose: &str, token: &str) -> Option<String> {
        let (hex, sig) = token.split_once('.')?;
        let bytes = from_hex(hex)?;
        if !constant_time_eq(self.sign_token(&bytes).as_bytes(), sig.as_bytes()) {
            return None;
        }
        let payload = Json::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
        if payload.get(TOK_PURPOSE)?.as_str()? != purpose {
            return None;
        }
        if payload.get(TOK_EXPIRES)?.as_i64()? < now_secs() {
            return None;
        }
        Some(payload.get(TOK_VALUE)?.as_str()?.to_string())
    }

    /// Load and open the session from the request cookie; returns an empty
    /// session if absent, tampered, malformed, or past its server-side
    /// expiry.
    pub fn load(&self, req: &Request) -> Session {
        let data = req
            .cookie(&self.cookie)
            .and_then(|raw| self.open_cookie(&raw))
            .unwrap_or_default();
        Session { data, dirty: false }
    }

    fn open_cookie(&self, raw: &str) -> Option<BTreeMap<String, Json>> {
        let sealed = from_hex(raw)?;
        let plain = open(&self.enc_key, &sealed)?;
        let Json::Obj(mut env) = Json::parse(std::str::from_utf8(&plain).ok()?).ok()? else {
            return None;
        };
        if env.get(ENV_EXPIRES)?.as_i64()? < now_secs() {
            return None;
        }
        match env.remove(ENV_DATA)? {
            Json::Obj(map) => Some(map),
            _ => None,
        }
    }

    /// Attach the sealed session as a `Set-Cookie` on the response.
    ///
    /// # Errors
    ///
    /// Only if OS randomness (for the AEAD nonce) is unavailable.
    pub fn save(&self, session: &Session, resp: Response) -> Result<Response, String> {
        Ok(resp.with_header("set-cookie", &self.cookie_for(session)?))
    }

    /// The `Set-Cookie` header value that [`save`](Sessions::save) would
    /// attach — for callers that collect cookies before touching a response.
    ///
    /// # Errors
    ///
    /// Only if OS randomness (for the AEAD nonce) is unavailable.
    pub fn cookie_for(&self, session: &Session) -> Result<String, String> {
        let now = now_secs();
        let exp = now.saturating_add(i64::try_from(self.ttl).unwrap_or(i64::MAX));
        let envelope = Json::obj(vec![
            (ENV_ISSUED, Json::int(now)),
            (ENV_EXPIRES, Json::int(exp)),
            (ENV_DATA, Json::Obj(session.data.clone())),
        ])
        .to_string();
        let sealed = seal(&self.enc_key, envelope.as_bytes())?;
        let mut cookie = self.attributes(&to_hex(&sealed));
        if let Some(age) = self.max_age {
            cookie.push_str(&format!("; Max-Age={age}"));
        }
        Ok(cookie)
    }

    /// `name=value` plus the security attributes every cookie this manager
    /// writes carries — set and clear alike.
    fn attributes(&self, value: &str) -> String {
        let mut cookie = format!("{}={value}; Path=/; HttpOnly; SameSite=Lax", self.cookie);
        if self.secure {
            cookie.push_str("; Secure");
        }
        cookie
    }

    /// Get-or-mint the session's CSRF token (Laravel's `csrf_token()`):
    /// 32 bytes of OS randomness, hex-encoded, carried in the sealed session.
    /// Hand it to your frontend and require it back on mutating requests via
    /// [`verify_csrf`](Sessions::verify_csrf). Minting marks the session
    /// dirty — save it.
    pub fn csrf(&self, session: &mut Session) -> Result<String, String> {
        if let Some(t) = session.get_str(CSRF_KEY) {
            return Ok(t.to_string());
        }
        let token = to_hex(&random_bytes(32)?);
        session.set(CSRF_KEY, Json::str(token.clone()));
        Ok(token)
    }

    /// Compare `presented` with the session's CSRF token using
    /// [`sutegi_crypto::constant_time_eq`]. A session without a token matches nothing.
    pub fn verify_csrf(&self, session: &Session, presented: &str) -> bool {
        match session.get_str(CSRF_KEY) {
            Some(t) if !presented.is_empty() => {
                constant_time_eq(t.as_bytes(), presented.as_bytes())
            }
            _ => false,
        }
    }

    /// Expire the session cookie (with the same `Secure`/`HttpOnly`/
    /// `SameSite` attributes the cookie was set with).
    pub fn clear(&self, resp: Response) -> Response {
        resp.with_header("set-cookie", &self.clear_cookie())
    }

    /// The `Set-Cookie` header value that [`clear`](Sessions::clear) attaches.
    pub fn clear_cookie(&self) -> String {
        let mut cookie = self.attributes("");
        cookie.push_str("; Max-Age=0");
        cookie
    }
}

/// The session payload — a small JSON map.
pub struct Session {
    data: BTreeMap<String, Json>,
    dirty: bool,
}

impl Session {
    pub fn get(&self, key: &str) -> Option<&Json> {
        self.data.get(key)
    }
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.data.get(key).and_then(|j| j.as_str())
    }
    pub fn set(&mut self, key: &str, value: Json) {
        self.data.insert(key.to_string(), value);
        self.dirty = true;
    }
    pub fn remove(&mut self, key: &str) {
        self.data.remove(key);
        self.dirty = true;
    }
    pub fn clear(&mut self) {
        self.data.clear();
        self.dirty = true;
    }
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
    /// Whether the session was modified since loading (worth re-saving).
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_with_cookie(name: &str, value: &str) -> Request {
        Request {
            method: sutegi_web::Method::Get,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![("Cookie".into(), format!("{}={}", name, value))],
            body: vec![],
            peer: None,
        }
    }

    fn set_cookie(resp: &Response) -> String {
        resp.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.clone())
            .unwrap()
    }

    /// Pull the cookie value out of a Set-Cookie response header.
    fn cookie_value(resp: &Response) -> String {
        let header = set_cookie(resp);
        let kv = header.split(';').next().unwrap();
        kv.split_once('=').unwrap().1.to_string()
    }

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    fn empty() -> Session {
        Session {
            data: BTreeMap::new(),
            dirty: false,
        }
    }

    /// A cookie value sealed exactly like `cookie_for`, but with a chosen
    /// expiry — a cookie copied off a device long ago.
    fn sealed_with_exp(s: &Sessions, exp: i64) -> String {
        let env = Json::obj(vec![
            (ENV_ISSUED, Json::int(exp - 10)),
            (ENV_EXPIRES, Json::int(exp)),
            (ENV_DATA, Json::obj(vec![("uid", Json::int(1))])),
        ])
        .to_string();
        to_hex(&seal(&s.enc_key, env.as_bytes()).unwrap())
    }

    #[test]
    #[should_panic(expected = "need at least 32")]
    fn short_secret_is_rejected() {
        let _ = Sessions::new(b"short");
    }

    #[test]
    fn roundtrip_and_tamper() {
        let s = Sessions::new(KEY).insecure();
        let mut sess = s.load(&req_with_cookie("x", "")); // empty
        assert!(sess.is_empty());
        sess.set("user_id", Json::int(42));

        let cookie = cookie_value(&s.save(&sess, Response::new(200)).unwrap());
        let reloaded = s.load(&req_with_cookie("sutegi_session", &cookie));
        assert_eq!(reloaded.get("user_id").and_then(Json::as_i64), Some(42));

        // Flip any byte → the AEAD tag fails → empty session.
        for at in [0, cookie.len() / 2, cookie.len() - 1] {
            let mut bytes = cookie.clone().into_bytes();
            bytes[at] = if bytes[at] == b'0' { b'1' } else { b'0' };
            let tampered = String::from_utf8(bytes).unwrap();
            assert!(
                s.load(&req_with_cookie("sutegi_session", &tampered))
                    .is_empty()
            );
        }
    }

    #[test]
    fn payload_is_not_readable() {
        let s = Sessions::new(KEY).insecure();
        let mut sess = empty();
        sess.set("secret_note", Json::str("plain-text-marker"));
        let cookie = cookie_value(&s.save(&sess, Response::new(200)).unwrap());
        let raw = String::from_utf8_lossy(&from_hex(&cookie).unwrap()).into_owned();
        assert!(!raw.contains("plain-text-marker"));
        assert!(!raw.contains("secret_note"));
    }

    #[test]
    fn cookie_expires_server_side() {
        let s = Sessions::new(KEY).insecure().max_age(None);
        // Still-valid envelope opens; a past one is discarded even though
        // the client kept sending it (no Max-Age to stop it).
        let live = sealed_with_exp(&s, now_secs() + 60);
        assert!(!s.load(&req_with_cookie("sutegi_session", &live)).is_empty());
        let stale = sealed_with_exp(&s, now_secs() - 1);
        assert!(
            s.load(&req_with_cookie("sutegi_session", &stale))
                .is_empty()
        );
    }

    #[test]
    fn ttl_is_stamped_into_the_cookie() {
        let s = Sessions::new(KEY).insecure().ttl(120);
        let mut sess = empty();
        sess.set("k", Json::int(1));
        let cookie = cookie_value(&s.save(&sess, Response::new(200)).unwrap());
        let plain = open(&s.enc_key, &from_hex(&cookie).unwrap()).unwrap();
        let env = Json::parse(std::str::from_utf8(&plain).unwrap()).unwrap();
        let iat = env.get(ENV_ISSUED).and_then(Json::as_i64).unwrap();
        let exp = env.get(ENV_EXPIRES).and_then(Json::as_i64).unwrap();
        assert_eq!(exp - iat, 120);
    }

    #[test]
    fn token_sign_verify() {
        let s = Sessions::new(KEY);
        let t = s.token("invite", "user:42", 60);
        assert_eq!(s.verify_token("invite", &t).as_deref(), Some("user:42"));
        assert!(s.verify_token("reset", &t).is_none()); // wrong purpose
        assert!(s.verify_token("invite", "deadbeef.badsig").is_none());
    }

    #[test]
    fn tokens_expire() {
        let s = Sessions::new(KEY);
        // A correctly signed token whose expiry has passed.
        let payload = Json::obj(vec![
            (TOK_PURPOSE, Json::str("invite")),
            (TOK_EXPIRES, Json::int(now_secs() - 1)),
            (TOK_VALUE, Json::str("user:42")),
        ])
        .to_string();
        let stale = format!(
            "{}.{}",
            to_hex(payload.as_bytes()),
            s.sign_token(payload.as_bytes())
        );
        assert!(s.verify_token("invite", &stale).is_none());
    }

    #[test]
    fn tokens_and_session_cookies_do_not_cross_verify() {
        let s = Sessions::new(KEY).insecure();
        // A token over attacker-chosen JSON must not load as a session.
        let forged = s.token("x", r#"{"uid":1,"exp":99999999999}"#, 60);
        assert!(
            s.load(&req_with_cookie("sutegi_session", &forged))
                .is_empty()
        );
        // And a real session cookie must not verify as a token.
        let mut sess = empty();
        sess.set("uid", Json::int(1));
        let cookie = cookie_value(&s.save(&sess, Response::new(200)).unwrap());
        assert!(s.verify_token("x", &cookie).is_none());
    }

    #[test]
    fn save_sets_cookie_attributes() {
        let s = Sessions::new(KEY); // secure by default, 1-day max-age
        let mut sess = empty();
        sess.set("k", Json::int(1));
        let header = set_cookie(&s.save(&sess, Response::new(200)).unwrap());
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("SameSite=Lax"));
        assert!(header.contains("Secure"));
        assert!(header.contains("Max-Age=86400"));
        assert!(header.starts_with("sutegi_session="));
    }

    #[test]
    fn insecure_and_no_max_age_omit_attributes() {
        let s = Sessions::new(KEY).insecure().max_age(None);
        let header = set_cookie(&s.save(&empty(), Response::new(200)).unwrap());
        assert!(!header.contains("Secure"));
        assert!(!header.contains("Max-Age"));
    }

    #[test]
    fn custom_cookie_name_roundtrips() {
        let s = Sessions::new(KEY).cookie_name("sid").insecure();
        let mut sess = empty();
        sess.set("user", Json::str("eneko"));
        let cookie = cookie_value(&s.save(&sess, Response::new(200)).unwrap());
        let reloaded = s.load(&req_with_cookie("sid", &cookie));
        assert_eq!(reloaded.get_str("user"), Some("eneko"));
        // A session saved under "sid" is invisible under the default name.
        assert!(
            s.load(&req_with_cookie("sutegi_session", &cookie))
                .is_empty()
        );
    }

    #[test]
    fn clear_expires_cookie_with_set_attributes() {
        let header = set_cookie(&Sessions::new(KEY).clear(Response::new(200)));
        assert!(header.starts_with("sutegi_session=;"));
        assert!(header.contains("Max-Age=0"));
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("SameSite=Lax"));
        assert!(header.contains("Secure"));
        let dev = set_cookie(&Sessions::new(KEY).insecure().clear(Response::new(200)));
        assert!(!dev.contains("Secure"));
    }

    #[test]
    fn session_mutation_tracks_dirty() {
        let mut sess = empty();
        assert!(!sess.is_dirty());
        sess.set("a", Json::int(1));
        assert!(sess.is_dirty());
        assert_eq!(sess.get("a").and_then(Json::as_i64), Some(1));
        sess.remove("a");
        assert!(sess.get("a").is_none());
        sess.set("b", Json::int(2));
        sess.clear();
        assert!(sess.is_empty());
    }

    #[test]
    fn csrf_mints_once_and_verifies_after_cookie_roundtrip() {
        let s = Sessions::new(KEY).insecure();
        let mut sess = s.load(&req_with_cookie("x", ""));
        let t1 = s.csrf(&mut sess).unwrap();
        assert_eq!(t1.len(), 64);
        assert!(sess.is_dirty());
        // Idempotent within the session.
        assert_eq!(s.csrf(&mut sess).unwrap(), t1);

        assert!(s.verify_csrf(&sess, &t1));
        assert!(!s.verify_csrf(&sess, "wrong"));
        assert!(!s.verify_csrf(&sess, ""));
        // No token in session → nothing verifies.
        let none = s.load(&req_with_cookie("x", ""));
        assert!(!s.verify_csrf(&none, &t1));

        // And it survives the cookie roundtrip.
        let cookie = cookie_value(&s.save(&sess, Response::new(200)).unwrap());
        let reloaded = s.load(&req_with_cookie("sutegi_session", &cookie));
        assert!(s.verify_csrf(&reloaded, &t1));
    }

    #[test]
    fn cookie_for_matches_save_shape() {
        let s = Sessions::new(KEY);
        let mut sess = empty();
        sess.set("a", Json::int(1));
        let via_save = set_cookie(&s.save(&sess, Response::new(200)).unwrap());
        let direct = s.cookie_for(&sess).unwrap();
        // Fresh nonce per seal: same attributes, different ciphertext.
        let attrs = |c: &str| c.split_once(';').unwrap().1.to_string();
        assert_eq!(attrs(&via_save), attrs(&direct));
        assert_ne!(via_save, direct);
    }

    #[test]
    fn empty_payload_token_verification_fails_cleanly() {
        let s = Sessions::new(KEY);
        // No dot separator → None, not a panic.
        assert!(s.verify_token("p", "nosig").is_none());
        // Odd-length hex → None.
        assert!(s.verify_token("p", "abc.sig").is_none());
    }
}
