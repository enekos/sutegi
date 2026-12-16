//! The sutegi **user system** — registration, login, guards, and API tokens,
//! with zero third-party dependencies. The Laravel `auth` scaffolding, over
//! sutegi's own seams:
//!
//! - [`password`] — PBKDF2-HMAC-SHA256 hashing as PHC strings (OWASP work
//!   factor, per-password salts, rehash detection).
//! - [`Users`] — the user store over any ORM `Backend`: SQLite single-node or
//!   Postgres multi-pod, same calls. Hashes never leave the store.
//! - [`Auth`] — encrypted-cookie login sessions (via `sutegi-session`) with
//!   a **server-side expiry** stamped into the sealed payload, so a stolen
//!   cookie dies on schedule regardless of what the client claims.
//! - [`Tokens`] — hashed bearer tokens for **agents and services**; the
//!   plaintext is returned once and only its SHA-256 is stored. Optional
//!   expiry, `last_used_at` tracking.
//! - [`Remember`] — "remember me" tokens: selector/validator cookies that
//!   rotate on every use (compare-and-swap, with a short grace for parallel
//!   tabs); [`Auth::identify`] revives an expired session from one.
//! - [`Throttle`] — DB-backed login rate limiting (Laravel's
//!   `ThrottlesLogins`), one counter shared by every pod.
//! - Route guards: [`require_auth`], [`require_role`], [`require_verified`],
//!   [`require_token`], [`require_csrf`] — plug into
//!   `App::group(prefix, vec![mw(...)], …)`.
//!
//! ## Revocation
//!
//! Each user has a **credential generation** (`users.auth_epoch`). Sessions,
//! remember-me tokens and password-reset links are minted under it, and
//! every store-checking lookup ([`Auth::user_id`], [`Auth::current`], the
//! guards) compares. Advancing it revokes them all at once:
//!
//! | event | sessions + remember-me | reset links | API tokens |
//! |---|---|---|---|
//! | password reset (mail flow) | revoked | revoked | revoked (attached [`Tokens`]) |
//! | [`Auth::change_password`] | revoked | revoked | caller's [`ApiTokens`] choice |
//! | [`Auth::logout_everywhere`] | revoked | revoked | kept |
//! | [`Auth::logout`] | this session + its remember token | — | — |
//! | email change | kept | revoked (bound to address) | kept |
//!
//! Single-device [`Auth::logout`] records the session's id server-side until
//! the session would have expired anyway, so a copied cookie dies too.
//! Logins transparently **re-hash upgraded work factors** without touching
//! the generation.
//!
//! ```rust
//! use sutegi_auth::{Auth, Tokens, Users};
//! use sutegi_orm::db::Db;
//! use sutegi_session::Sessions;
//! use sutegi_web::{Request, Response};
//!
//! fn setup(db: Db, secret: &[u8]) -> Result<Auth<Db>, String> {
//!     let users = Users::new(db.clone());
//!     users.migrate()?;
//!     let tokens = Tokens::new(db);
//!     tokens.migrate()?;
//!     Ok(Auth::new(users, Sessions::new(secret)).tokens(tokens))
//! }
//!
//! // Call this after applying the login throttle.
//! fn login(auth: &Auth<Db>, req: &Request, email: &str, password: &str)
//!     -> Result<Response, String>
//! {
//!     match auth.users.authenticate(email, password)? {
//!         Some(user) => auth.login(req, &user, Response::new(200)),
//!         None => Ok(Response::new(401)),
//!     }
//! }
//!
//! # fn main() -> Result<(), String> {
//! # let auth = setup(Db::memory()?, &sutegi_crypto::random_bytes(32)?)?;
//! # assert!(auth.tokens.is_some());
//! # Ok(())
//! # }
//! ```

pub mod links;
pub mod password;
pub mod remember;
pub mod throttle;
pub mod tokens;
pub mod users;

#[cfg(feature = "mail")]
pub mod flows;
#[cfg(feature = "mail")]
pub use flows::AuthMail;

pub use links::Links;
pub use password::{
    DEFAULT_ITERATIONS, MAX_ITERATIONS, MIN_ITERATIONS, hash_password, needs_rehash,
    verify_password,
};
pub use remember::{REMEMBER_COOKIE, REMEMBER_GRACE, REMEMBER_TTL, Redeemed, Remember};
pub use throttle::{Throttle, login_key};
pub use tokens::{ApiToken, TOKEN_PREFIX, Tokens};
pub use users::{MAX_PASSWORD_LEN, MIN_PASSWORD_LEN, User, Users};

use std::sync::Arc;
use sutegi_crypto::{hex, random_bytes};
use sutegi_json::Json;
use sutegi_orm::Backend;
use sutegi_session::{Session, Sessions};
use sutegi_web::{Method, Request, Response, json};

/// Session keys used inside the sealed cookie payload.
const UID_KEY: &str = "uid";
const EXP_KEY: &str = "exp";
/// The user's credential generation at login — sessions die when it moves.
const GEN_KEY: &str = "gen";
/// Random per-login session id — what single-device logout revokes.
const SID_KEY: &str = "sid";

/// Log target for store failures the guards hide from clients.
const LOG_TARGET: &str = "auth";

/// What a password change does to the user's API tokens. There is no
/// default: an agent token outliving a password change is sometimes the
/// point (CI keeps deploying) and sometimes the breach (the old password
/// leaked), so the caller decides. Password **resets** always revoke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiTokens {
    Keep,
    Revoke,
}

/// The session glue: a [`Users`] store plus a [`Sessions`] cookie sealer, and
/// the login/logout/current-user operations between them. Add a [`Remember`]
/// store for Laravel's "remember me", and attach your [`Tokens`] store so
/// password resets revoke API tokens.
pub struct Auth<B: Backend> {
    pub users: Users<B>,
    pub sessions: Sessions,
    pub remember: Option<Remember<B>>,
    pub tokens: Option<Tokens<B>>,
    ttl: i64,
}

/// A decoded, unexpired login session.
struct LoginStamp {
    uid: i64,
    generation: i64,
    sid: String,
    exp: i64,
}

impl<B: Backend> Auth<B> {
    /// Sessions default to a 24 h server-side lifetime; see [`ttl`](Auth::ttl).
    pub fn new(users: Users<B>, sessions: Sessions) -> Auth<B> {
        Auth {
            users,
            sessions,
            remember: None,
            tokens: None,
            ttl: 86_400,
        }
    }

    /// Absolute login lifetime in seconds, stamped at login and enforced from
    /// the sealed payload at every request — re-saving the session (e.g. to
    /// mint a CSRF token) does not extend it.
    pub fn ttl(mut self, secs: i64) -> Auth<B> {
        self.ttl = secs.max(1);
        self
    }

    /// Attach a [`Remember`] store: [`login_remembered`](Auth::login_remembered)
    /// mints long-lived tokens and [`identify`](Auth::identify) revives
    /// expired sessions from them.
    pub fn remember(mut self, store: Remember<B>) -> Auth<B> {
        self.remember = Some(store);
        self
    }

    /// Attach the [`Tokens`] store your API tokens live in, so a password
    /// reset revokes them and [`change_password`](Auth::change_password)
    /// can. Without it a reset cannot reach them — attach it whenever you
    /// issue tokens.
    pub fn tokens(mut self, store: Tokens<B>) -> Auth<B> {
        self.tokens = Some(store);
        self
    }

    /// Stamp `user` into a **fresh** session and attach it to `resp`. Any
    /// pre-login session data — including its CSRF token — is discarded, so
    /// nothing an attacker planted or learned before login carries over
    /// (session fixation). The session is bound to the user's current
    /// credential generation and carries a random id for
    /// [`logout`](Auth::logout).
    ///
    /// # Errors
    ///
    /// If the user no longer exists, the store fails, or OS randomness is
    /// unavailable.
    pub fn login(&self, req: &Request, user: &User, resp: Response) -> Result<Response, String> {
        let s = self.fresh_session(req, user.id)?;
        self.sessions.save(&s, resp)
    }

    /// [`login`](Auth::login) plus a rotating remember-me cookie (requires a
    /// [`remember`](Auth::remember) store). The Laravel
    /// `Auth::attempt($creds, remember: true)` shape.
    pub fn login_remembered(
        &self,
        req: &Request,
        user: &User,
        resp: Response,
    ) -> Result<Response, String> {
        let Some(rem) = &self.remember else {
            return Err("no remember store configured — Auth::remember(...)".to_string());
        };
        let bind = self
            .stamp_of(user.id)?
            .ok_or_else(|| format!("no user with id {}", user.id))?;
        let cookie = rem.issue(user.id, &bind)?;
        Ok(self
            .login(req, user, resp)?
            .with_header("set-cookie", &rem.cookie_header(&cookie)))
    }

    /// Log this device out: the session is revoked **server-side** (a copy
    /// of the cookie stops working too), the remember token that rode in is
    /// revoked, and both cookies are expired. Store failures are logged, not
    /// returned — the cookies are cleared regardless.
    pub fn logout(&self, req: &Request, resp: Response) -> Response {
        if let Some(stamp) = self.session_of(req)
            && let Err(e) = self.users.revoke_session(&stamp.sid, stamp.exp)
        {
            sutegi_log::error!(LOG_TARGET, "session revocation failed", error = e.as_str());
        }
        let resp = self.sessions.clear(resp);
        match &self.remember {
            Some(rem) => {
                if let Some(presented) = rem.read(req)
                    && let Err(e) = rem.revoke_presented(&presented)
                {
                    sutegi_log::error!(
                        LOG_TARGET,
                        "remember token revocation failed",
                        error = e.as_str()
                    );
                }
                resp.with_header("set-cookie", &rem.clear_header())
            }
            None => resp,
        }
    }

    /// Log `user_id` out of **every** device: advances the credential
    /// generation, so every live session (this one included) and remember
    /// token dies on its next check, and deletes the remember rows. API
    /// tokens are kept — revoke them with [`Tokens::revoke_all`].
    pub fn logout_everywhere(&self, user_id: i64) -> Result<(), String> {
        self.users.revoke_sessions(user_id)?;
        if let Some(rem) = &self.remember {
            rem.revoke_all(user_id)?;
        }
        Ok(())
    }

    /// Change a password after verifying the current one, revoking every
    /// session and remember token (log the caller back in with
    /// [`login`](Auth::login)) and, per `api_tokens`, the user's API tokens.
    /// `Ok(false)` = wrong current password.
    ///
    /// # Errors
    ///
    /// On store failure, a rejected new password, or [`ApiTokens::Revoke`]
    /// without an attached [`tokens`](Auth::tokens) store (checked before
    /// anything changes).
    pub fn change_password(
        &self,
        user_id: i64,
        current: &str,
        new_password: &str,
        api_tokens: ApiTokens,
    ) -> Result<bool, String> {
        if api_tokens == ApiTokens::Revoke && self.tokens.is_none() {
            return Err("ApiTokens::Revoke needs a token store — Auth::tokens(...)".to_string());
        }
        if !self.users.change_password(user_id, current, new_password)? {
            return Ok(false);
        }
        if let Some(rem) = &self.remember {
            rem.revoke_all(user_id)?;
        }
        if let (ApiTokens::Revoke, Some(tokens)) = (api_tokens, &self.tokens) {
            tokens.revoke_all(user_id)?;
        }
        Ok(true)
    }

    /// Post-reset cleanup for the mail flow: the generation already moved
    /// (sessions, remember tokens and links are dead); delete the remember
    /// rows and revoke every API token.
    #[cfg_attr(
        not(feature = "mail"),
        expect(dead_code, reason = "only the mail flow resets passwords")
    )]
    pub(crate) fn revoke_after_reset(&self, user_id: i64) -> Result<(), String> {
        if let Some(rem) = &self.remember {
            rem.revoke_all(user_id)?;
        }
        if let Some(tokens) = &self.tokens {
            tokens.revoke_all(user_id)?;
        }
        Ok(())
    }

    /// The logged-in user id: the request carries a valid, unexpired session
    /// that was not logged out, and whose credential generation still
    /// matches the store (one lookup).
    pub fn user_id(&self, req: &Request) -> Result<Option<i64>, String> {
        let Some(stamp) = self.session_of(req) else {
            return Ok(None);
        };
        Ok(match self.users.session_epoch(stamp.uid, &stamp.sid)? {
            Some(epoch) if epoch == stamp.generation => Some(stamp.uid),
            _ => None,
        })
    }

    /// The logged-in [`User`], loaded from the store, under the same checks
    /// as [`user_id`](Auth::user_id).
    pub fn current(&self, req: &Request) -> Result<Option<User>, String> {
        match self.user_id(req)? {
            Some(id) => self.users.find(id),
            None => Ok(None),
        }
    }

    /// The login stamp of a valid, unexpired session. Fails closed: any
    /// missing field is anonymous.
    fn session_of(&self, req: &Request) -> Option<LoginStamp> {
        let s = self.sessions.load(req);
        let exp = s.get(EXP_KEY).and_then(Json::as_i64)?;
        if exp < users::now_secs() {
            return None;
        }
        Some(LoginStamp {
            uid: s.get(UID_KEY).and_then(Json::as_i64)?,
            generation: s.get(GEN_KEY).and_then(Json::as_i64)?,
            sid: s.get_str(SID_KEY)?.to_string(),
            exp,
        })
    }

    /// The request's user via session **or** remember-me revival: when the
    /// session is gone but a valid remember cookie rides along, the token is
    /// consumed (rotated) and fresh cookies are minted — call
    /// [`Identified::attach`] on your response to set them. This is the
    /// handler-side revival point (sutegi middleware cannot set cookies on
    /// pass-through), so wire it into whatever endpoint establishes your
    /// client's identity — a `/me`, a page shell, a session probe.
    pub fn identify(&self, req: &Request) -> Result<Option<Identified>, String> {
        if let Some(user) = self.current(req)? {
            return Ok(Some(Identified {
                user,
                via_remember: false,
                cookies: vec![],
            }));
        }
        let Some(rem) = &self.remember else {
            return Ok(None);
        };
        let Some(presented) = rem.read(req) else {
            return Ok(None);
        };
        let Some(hit) = rem.consume(&presented, |uid| self.stamp_of(uid))? else {
            return Ok(None);
        };
        let Some(user) = self.users.find(hit.user_id)? else {
            return Ok(None);
        };
        let s = self.fresh_session(req, user.id)?;
        let mut cookies = vec![self.sessions.cookie_for(&s)?];
        if let Some(rotated) = hit.rotated {
            cookies.push(rem.cookie_header(&rotated));
        }
        Ok(Some(Identified {
            user,
            via_remember: true,
            cookies,
        }))
    }

    /// Get-or-mint the session's CSRF token and attach the (possibly
    /// re-sealed) session to `resp`. Serve it from a small `GET` endpoint;
    /// clients echo it back in `X-CSRF-Token` past [`require_csrf`].
    pub fn csrf(&self, req: &Request, resp: Response) -> Result<(String, Response), String> {
        let mut s = self.sessions.load(req);
        let token = self.sessions.csrf(&mut s)?;
        Ok((token, self.sessions.save(&s, resp)?))
    }

    /// A session holding only `uid`'s login stamp: whatever the request's
    /// session carried before authentication is dropped.
    fn fresh_session(&self, req: &Request, uid: i64) -> Result<Session, String> {
        let cred = self
            .users
            .credential(uid)?
            .ok_or_else(|| format!("no user with id {uid}"))?;
        let mut s = self.sessions.load(req);
        s.clear();
        s.set(UID_KEY, Json::int(uid));
        s.set(
            EXP_KEY,
            Json::int(users::now_secs().saturating_add(self.ttl)),
        );
        s.set(GEN_KEY, Json::int(cred.epoch));
        s.set(SID_KEY, Json::str(hex(&random_bytes(16)?)));
        Ok(s)
    }

    /// The credential stamp remember tokens bind to (`None` = user gone).
    fn stamp_of(&self, uid: i64) -> Result<Option<String>, String> {
        Ok(self
            .users
            .credential(uid)?
            .map(|c| format!("gen:{}", c.epoch)))
    }
}

/// A resolved request identity from [`Auth::identify`] — the user plus any
/// cookies a remember-me revival minted.
pub struct Identified {
    pub user: User,
    /// `true` when the identity came from a remember token rather than a
    /// live session (Laravel's `viaRemember`).
    pub via_remember: bool,
    cookies: Vec<String>,
}

impl Identified {
    /// Set any revival cookies on the response. A no-op for plain session
    /// hits.
    pub fn attach(&self, resp: Response) -> Response {
        self.cookies
            .iter()
            .fold(resp, |r, c| r.with_header("set-cookie", c))
    }
}

/// Guard: reject with `401` JSON unless the request carries a valid session
/// whose credential generation still matches the store (one lookup per
/// request, like [`require_role`]) — so a password change or "log out
/// everywhere" locks other devices out of guarded routes too. Handlers
/// needing the full user call [`Auth::current`].
pub fn require_auth<B>(
    auth: Arc<Auth<B>>,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static
where
    B: Backend + Send + Sync + 'static,
{
    move |req| match auth.user_id(req) {
        Ok(Some(_)) => None,
        Ok(None) => Some(unauthenticated()),
        Err(e) => Some(store_failure(&e)),
    }
}

/// Guard: `401` without a valid session, `403` unless the logged-in user
/// carries `role` (one store lookup per request).
pub fn require_role<B>(
    auth: Arc<Auth<B>>,
    role: &str,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + use<B>
where
    B: Backend + Send + Sync + 'static,
{
    let role = role.to_string();
    move |req| match auth.current(req) {
        Ok(Some(user)) if user.is(&role) => None,
        Ok(Some(_)) => Some(json(
            403,
            &Json::obj(vec![("error", Json::str("forbidden"))]),
        )),
        Ok(None) => Some(unauthenticated()),
        Err(e) => Some(store_failure(&e)),
    }
}

/// Guard: `401` without a valid session, `403 {"error":"email unverified"}`
/// until the logged-in user confirms their address — Laravel's `verified`
/// middleware (one store lookup per request).
pub fn require_verified<B>(
    auth: Arc<Auth<B>>,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static
where
    B: Backend + Send + Sync + 'static,
{
    move |req| match auth.current(req) {
        Ok(Some(user)) if user.is_verified() => None,
        Ok(Some(_)) => Some(json(
            403,
            &Json::obj(vec![("error", Json::str("email unverified"))]),
        )),
        Ok(None) => Some(unauthenticated()),
        Err(e) => Some(store_failure(&e)),
    }
}

/// Guard: on mutating methods, require an `X-CSRF-Token` header matching the
/// session's token (see [`Auth::csrf`]). Reads (`GET`/`HEAD`/`OPTIONS`) pass,
/// and so do requests authenticated **only** by an `Authorization: Bearer
/// stg_…` API token — no session cookie rides along, so there is no ambient
/// credential for CSRF to forge. Any other `Authorization` header (`Basic`,
/// a non-`stg_` bearer) or any session cookie keeps the check on: a forged
/// cross-site request can add headers the guard would otherwise trust.
pub fn require_csrf<B>(
    auth: Arc<Auth<B>>,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static
where
    B: Backend + Send + Sync + 'static,
{
    move |req| {
        if matches!(req.method, Method::Get | Method::Head | Method::Options) {
            return None;
        }
        let s = auth.sessions.load(req);
        let api_token = bearer_of(req).is_some_and(|t| t.starts_with(TOKEN_PREFIX));
        if api_token && s.is_empty() {
            return None;
        }
        let presented = req.header("x-csrf-token").unwrap_or("");
        if auth.sessions.verify_csrf(&s, presented) {
            None
        } else {
            Some(json(
                419, // Laravel's "Page Expired" — distinct from a plain 403
                &Json::obj(vec![("error", Json::str("csrf token mismatch"))]),
            ))
        }
    }
}

/// Guard: reject with `401` unless the request carries a valid
/// `Authorization: Bearer stg_…` API token — the agent/service door.
/// Handlers can identify the caller with [`token_user`].
pub fn require_token<B>(
    tokens: Arc<Tokens<B>>,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static
where
    B: Backend + Send + Sync + 'static,
{
    move |req| match bearer_of(req).and_then(|t| tokens.verify(t).ok().flatten()) {
        Some(_) => None,
        None => Some(unauthenticated().with_header("www-authenticate", "Bearer")),
    }
}

/// Resolve the request's bearer token to its owning [`User`], for handlers
/// and tools behind [`require_token`].
pub fn token_user<B: Backend>(
    tokens: &Tokens<B>,
    users: &Users<B>,
    req: &Request,
) -> Result<Option<User>, String> {
    match bearer_of(req) {
        Some(t) => match tokens.verify(t)? {
            Some(uid) => users.find(uid),
            None => Ok(None),
        },
        None => Ok(None),
    }
}

fn bearer_of(req: &Request) -> Option<&str> {
    req.header("authorization")?.strip_prefix("Bearer ")
}

/// A guard's store lookup failed: log the detail, tell the client nothing
/// about the database (driver errors can carry SQL, hosts, or schema).
fn store_failure(e: &str) -> Response {
    sutegi_log::error!(LOG_TARGET, "auth guard store lookup failed", error = e);
    json(
        500,
        &Json::obj(vec![("error", Json::str("internal server error"))]),
    )
}

fn unauthenticated() -> Response {
    json(
        401,
        &Json::obj(vec![("error", Json::str("unauthenticated"))]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sutegi_orm::db::Db;
    use sutegi_web::Method;

    fn rig() -> Arc<Auth<Db>> {
        let db = Db::memory().unwrap();
        let users = Users::new(db).iterations(1_000);
        users.migrate().unwrap();
        Arc::new(Auth::new(
            users,
            Sessions::new(b"test-secret-0123456789abcdef012345").insecure(),
        ))
    }

    fn request(headers: Vec<(String, String)>) -> Request {
        Request {
            method: Method::Get,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers,
            body: vec![],
            peer: None,
        }
    }

    fn cookie_of(resp: &Response) -> String {
        let header = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.clone())
            .unwrap();
        header.split(';').next().unwrap().to_string()
    }

    #[test]
    fn login_cookie_roundtrips_to_current_user() {
        let auth = rig();
        let user = auth.users.register("a@b.co", "password1").unwrap();

        let resp = auth
            .login(&request(vec![]), &user, Response::new(200))
            .unwrap();
        let cookie = cookie_of(&resp);

        let next = request(vec![("Cookie".into(), cookie)]);
        assert_eq!(auth.user_id(&next).unwrap(), Some(user.id));
        assert_eq!(auth.current(&next).unwrap().unwrap().email, "a@b.co");

        // No cookie → anonymous.
        assert_eq!(auth.user_id(&request(vec![])).unwrap(), None);
    }

    #[test]
    fn expired_session_is_anonymous() {
        let auth_rig = rig();
        let auth = Auth {
            users: Users::new(auth_rig.users.backend().clone()).iterations(1_000),
            sessions: Sessions::new(b"test-secret-0123456789abcdef012345").insecure(),
            remember: None,
            tokens: None,
            ttl: 0, // expires immediately (ttl(0) would clamp to 1)
        };
        let user = auth.users.register("x@y.co", "password1").unwrap();
        let cookie = cookie_of(
            &auth
                .login(&request(vec![]), &user, Response::new(200))
                .unwrap(),
        );
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(
            auth.user_id(&request(vec![("Cookie".into(), cookie)]))
                .unwrap(),
            None
        );
    }

    #[test]
    fn guards_gate_by_session_and_role() {
        let auth = rig();
        let admin = auth
            .users
            .register_with("root@a.co", "password1", "Root", "admin")
            .unwrap();
        let pleb = auth.users.register("user@a.co", "password1").unwrap();

        let admin_req = request(vec![(
            "Cookie".into(),
            cookie_of(
                &auth
                    .login(&request(vec![]), &admin, Response::new(200))
                    .unwrap(),
            ),
        )]);
        let pleb_req = request(vec![(
            "Cookie".into(),
            cookie_of(
                &auth
                    .login(&request(vec![]), &pleb, Response::new(200))
                    .unwrap(),
            ),
        )]);
        let anon_req = request(vec![]);

        let need_auth = require_auth(auth.clone());
        assert!(need_auth(&admin_req).is_none());
        assert!(need_auth(&pleb_req).is_none());
        assert_eq!(need_auth(&anon_req).unwrap().status, 401);

        let need_admin = require_role(auth.clone(), "admin");
        assert!(need_admin(&admin_req).is_none());
        assert_eq!(need_admin(&pleb_req).unwrap().status, 403);
        assert_eq!(need_admin(&anon_req).unwrap().status, 401);
    }

    #[test]
    fn token_guard_and_owner_lookup() {
        let auth = rig();
        let user = auth.users.register("svc@a.co", "password1").unwrap();
        let tokens = Arc::new(Tokens::new(auth.users.backend().clone()));
        tokens.migrate().unwrap();
        let (plain, _) = tokens.issue(user.id, "agent").unwrap();

        let guard = require_token(tokens.clone());
        let good = request(vec![("Authorization".into(), format!("Bearer {plain}"))]);
        let bad = request(vec![("Authorization".into(), "Bearer stg_bogus".into())]);

        assert!(guard(&good).is_none());
        assert_eq!(guard(&bad).unwrap().status, 401);
        assert_eq!(guard(&request(vec![])).unwrap().status, 401);

        let owner = token_user(&tokens, &auth.users, &good).unwrap().unwrap();
        assert_eq!(owner.id, user.id);
    }

    fn rig_remembered() -> Arc<Auth<Db>> {
        let db = Db::memory().unwrap();
        let users = Users::new(db.clone()).iterations(1_000);
        users.migrate().unwrap();
        let remember = Remember::new(db).insecure();
        remember.migrate().unwrap();
        Arc::new(
            Auth::new(
                users,
                Sessions::new(b"test-secret-0123456789abcdef012345").insecure(),
            )
            .remember(remember),
        )
    }

    fn cookies_of(resp: &Response) -> Vec<(String, String)> {
        resp.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| {
                v.split(';')
                    .next()?
                    .split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect()
    }

    #[test]
    fn password_change_invalidates_other_sessions() {
        let auth = rig();
        let user = auth.users.register("p@a.co", "password1").unwrap();
        let cookie = cookie_of(
            &auth
                .login(&request(vec![]), &user, Response::new(200))
                .unwrap(),
        );
        let req = request(vec![("Cookie".into(), cookie)]);
        assert!(auth.current(&req).unwrap().is_some());

        assert!(require_auth(auth.clone())(&req).is_none());

        auth.users.set_password(user.id, "newpassword").unwrap();
        assert_eq!(auth.user_id(&req).unwrap(), None);
        assert!(auth.current(&req).unwrap().is_none());
        assert!(auth.identify(&req).unwrap().is_none());
        assert_eq!(require_auth(auth.clone())(&req).unwrap().status, 401);
    }

    #[test]
    fn signed_token_is_not_a_session_cookie() {
        let auth = rig();
        let user = auth.users.register("victim@a.co", "password1").unwrap();
        // `Sessions::token` over attacker-chosen JSON, replayed as the cookie.
        let forged = auth.sessions.token(
            "x",
            &format!(
                r#"{{"uid":{},"exp":99999999999,"gen":0,"sid":"s"}}"#,
                user.id
            ),
            60,
        );
        let req = request(vec![("Cookie".into(), format!("sutegi_session={forged}"))]);
        assert_eq!(auth.user_id(&req).unwrap(), None);
        assert!(auth.current(&req).unwrap().is_none());
        assert_eq!(require_auth(auth.clone())(&req).unwrap().status, 401);
    }

    #[test]
    fn session_without_generation_fails_closed() {
        let auth = rig();
        let user = auth.users.register("nogen@a.co", "password1").unwrap();
        // A valid session that lacks `gen`/`sid` (e.g. app code writing
        // `uid` itself).
        let mut s = auth.sessions.load(&request(vec![]));
        s.set(UID_KEY, Json::int(user.id));
        s.set(EXP_KEY, Json::int(users::now_secs() + 3600));
        let cookie = cookie_of(&auth.sessions.save(&s, Response::new(200)).unwrap());
        let req = request(vec![("Cookie".into(), cookie)]);
        assert_eq!(auth.user_id(&req).unwrap(), None);
        assert!(auth.current(&req).unwrap().is_none());
        assert_eq!(require_auth(auth.clone())(&req).unwrap().status, 401);
    }

    #[test]
    fn remember_revives_expired_session_and_rotates() {
        let auth = rig_remembered();
        let user = auth.users.register("r@a.co", "password1").unwrap();
        let resp = auth
            .login_remembered(&request(vec![]), &user, Response::new(200))
            .unwrap();
        let jar = cookies_of(&resp);
        assert_eq!(jar.len(), 2, "session + remember cookies");
        let remember_cookie = jar
            .iter()
            .find(|(k, _)| k == REMEMBER_COOKIE)
            .map(|(_, v)| v.clone())
            .unwrap();

        // Only the remember cookie survives (session expired / new browser).
        let req = request(vec![(
            "Cookie".into(),
            format!("{REMEMBER_COOKIE}={remember_cookie}"),
        )]);
        assert!(auth.current(&req).unwrap().is_none());
        let hit = auth.identify(&req).unwrap().unwrap();
        assert_eq!(hit.user.id, user.id);
        assert!(hit.via_remember);
        let fresh = cookies_of(&hit.attach(Response::new(200)));
        assert_eq!(fresh.len(), 2, "revival mints session + rotated remember");
        let rotated = fresh
            .iter()
            .find(|(k, _)| k == REMEMBER_COOKIE)
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_ne!(rotated, remember_cookie);

        // The revived session cookie works on its own.
        let session_cookie = fresh
            .iter()
            .find(|(k, _)| k == "sutegi_session")
            .map(|(_, v)| v.clone())
            .unwrap();
        let next = request(vec![(
            "Cookie".into(),
            format!("sutegi_session={session_cookie}"),
        )]);
        assert_eq!(auth.current(&next).unwrap().unwrap().id, user.id);

        // Within the grace window the pre-rotation cookie still identifies
        // (a parallel tab), without minting another successor.
        let parallel = auth.identify(&req).unwrap().unwrap();
        assert_eq!(cookies_of(&parallel.attach(Response::new(200))).len(), 1);

        // Password change kills remember tokens too.
        let user2 = auth.users.register("s@a.co", "password1").unwrap();
        let resp2 = auth
            .login_remembered(&request(vec![]), &user2, Response::new(200))
            .unwrap();
        let rc2 = cookies_of(&resp2)
            .iter()
            .find(|(k, _)| k == REMEMBER_COOKIE)
            .map(|(_, v)| v.clone())
            .unwrap();
        auth.users.set_password(user2.id, "changed-pass").unwrap();
        let req2 = request(vec![("Cookie".into(), format!("{REMEMBER_COOKIE}={rc2}"))]);
        assert!(auth.identify(&req2).unwrap().is_none());
    }

    #[test]
    fn logout_revokes_remember_and_clears() {
        let auth = rig_remembered();
        let user = auth.users.register("l@a.co", "password1").unwrap();
        let resp = auth
            .login_remembered(&request(vec![]), &user, Response::new(200))
            .unwrap();
        let rc = cookies_of(&resp)
            .iter()
            .find(|(k, _)| k == REMEMBER_COOKIE)
            .map(|(_, v)| v.clone())
            .unwrap();

        let req = request(vec![("Cookie".into(), format!("{REMEMBER_COOKIE}={rc}"))]);
        let out = auth.logout(&req, Response::new(200));
        let cleared = cookies_of(&out);
        assert_eq!(cleared.len(), 2, "clears both cookies");
        assert!(cleared.iter().all(|(_, v)| v.is_empty()));
        // The token row is gone: revival is impossible.
        assert!(auth.identify(&req).unwrap().is_none());
    }

    fn remember_cookie(resp: &Response) -> String {
        cookies_of(resp)
            .into_iter()
            .find(|(k, _)| k == REMEMBER_COOKIE)
            .map(|(_, v)| v)
            .unwrap()
    }

    fn session_req(resp: &Response) -> Request {
        let session = cookies_of(resp)
            .into_iter()
            .find(|(k, _)| k == "sutegi_session")
            .map(|(_, v)| v)
            .unwrap();
        request(vec![("Cookie".into(), format!("sutegi_session={session}"))])
    }

    #[test]
    fn logout_everywhere_kills_live_sessions_and_remember_tokens() {
        let auth = rig_remembered();
        let user = auth.users.register("e@a.co", "password1").unwrap();
        let logins: Vec<Response> = (0..3)
            .map(|_| {
                auth.login_remembered(&request(vec![]), &user, Response::new(200))
                    .unwrap()
            })
            .collect();
        for resp in &logins {
            assert_eq!(auth.user_id(&session_req(resp)).unwrap(), Some(user.id));
        }
        auth.logout_everywhere(user.id).unwrap();
        for resp in &logins {
            // The still-unexpired session cookies are dead…
            let req = session_req(resp);
            assert_eq!(auth.user_id(&req).unwrap(), None);
            assert_eq!(require_auth(auth.clone())(&req).unwrap().status, 401);
            // …and so is every remember cookie.
            let rc = remember_cookie(resp);
            let req = request(vec![("Cookie".into(), format!("{REMEMBER_COOKIE}={rc}"))]);
            assert!(auth.identify(&req).unwrap().is_none());
        }
        // A fresh login works again.
        let again = auth
            .login(&request(vec![]), &user, Response::new(200))
            .unwrap();
        assert_eq!(auth.user_id(&session_req(&again)).unwrap(), Some(user.id));
    }

    #[test]
    fn logout_kills_a_copied_session_cookie() {
        let auth = rig();
        let user = auth.users.register("copy@a.co", "password1").unwrap();
        let here = auth
            .login(&request(vec![]), &user, Response::new(200))
            .unwrap();
        let elsewhere = auth
            .login(&request(vec![]), &user, Response::new(200))
            .unwrap();
        let stolen = session_req(&here);
        let cleared = auth.logout(&stolen, Response::new(200));
        let header = cleared
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(header.contains("Max-Age=0") && header.contains("HttpOnly"));
        // The client dropped its cookie, but a copy replayed later is dead
        // server-side; the user's other device is untouched.
        assert_eq!(auth.user_id(&stolen).unwrap(), None);
        assert_eq!(require_auth(auth.clone())(&stolen).unwrap().status, 401);
        assert_eq!(
            auth.user_id(&session_req(&elsewhere)).unwrap(),
            Some(user.id)
        );
    }

    fn rig_with_tokens() -> (Arc<Auth<Db>>, Tokens<Db>) {
        let db = Db::memory().unwrap();
        let users = Users::new(db.clone()).iterations(1_000);
        users.migrate().unwrap();
        let tokens = Tokens::new(db);
        tokens.migrate().unwrap();
        let auth = Auth::new(
            users,
            Sessions::new(b"test-secret-0123456789abcdef012345").insecure(),
        )
        .tokens(tokens.clone());
        (Arc::new(auth), tokens)
    }

    #[test]
    fn change_password_revokes_sessions_and_optionally_tokens() {
        let (auth, tokens) = rig_with_tokens();
        let user = auth.users.register("cp@a.co", "password1").unwrap();
        let req = session_req(
            &auth
                .login(&request(vec![]), &user, Response::new(200))
                .unwrap(),
        );
        let (keep, _) = tokens.issue(user.id, "ci").unwrap();

        assert!(
            !auth
                .change_password(user.id, "wrong-pass", "password2", ApiTokens::Revoke)
                .unwrap()
        );
        assert_eq!(tokens.verify(&keep).unwrap(), Some(user.id));
        assert_eq!(auth.user_id(&req).unwrap(), Some(user.id));

        assert!(
            auth.change_password(user.id, "password1", "password2", ApiTokens::Keep)
                .unwrap()
        );
        assert_eq!(auth.user_id(&req).unwrap(), None);
        assert_eq!(tokens.verify(&keep).unwrap(), Some(user.id));

        assert!(
            auth.change_password(user.id, "password2", "password3", ApiTokens::Revoke)
                .unwrap()
        );
        assert_eq!(tokens.verify(&keep).unwrap(), None);

        // Asking to revoke tokens with no store attached fails up front.
        let bare = rig();
        let u = bare.users.register("bare@a.co", "password1").unwrap();
        assert!(
            bare.change_password(u.id, "password1", "password2", ApiTokens::Revoke)
                .is_err()
        );
        assert!(
            bare.users
                .authenticate("bare@a.co", "password1")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn guard_store_errors_are_logged_not_leaked() {
        let auth = rig();
        let user = auth.users.register("db@a.co", "password1").unwrap();
        let req = session_req(
            &auth
                .login(&request(vec![]), &user, Response::new(200))
                .unwrap(),
        );
        auth.users
            .backend()
            .execute("DROP TABLE auth_revoked_sessions", &[])
            .unwrap();
        auth.users
            .backend()
            .execute("DROP TABLE users", &[])
            .unwrap();
        type Guard = Box<dyn Fn(&Request) -> Option<Response>>;
        let guards: Vec<Guard> = vec![
            Box::new(require_auth(auth.clone())),
            Box::new(require_role(auth.clone(), "admin")),
            Box::new(require_verified(auth.clone())),
        ];
        for guard in &guards {
            let (resp, logs) = sutegi_log::capture(|| guard(&req).unwrap());
            assert_eq!(resp.status, 500);
            let sutegi_web::Body::Full(bytes) = &resp.body else {
                panic!("guard 500 must be a plain JSON body");
            };
            let body = String::from_utf8_lossy(bytes).to_lowercase();
            assert!(!body.contains("users"), "store detail leaked: {body}");
            assert!(!body.contains("table"), "store detail leaked: {body}");
            assert!(
                logs.iter()
                    .any(|r| r.target == LOG_TARGET && r.field("error").is_some())
            );
        }
    }

    #[test]
    fn csrf_guard_gates_mutations() {
        let auth = rig();
        let (token, resp) = auth.csrf(&request(vec![]), Response::new(200)).unwrap();
        let cookie = cookie_of(&resp);
        let guard = require_csrf(auth.clone());

        let mut ok = request(vec![
            ("Cookie".into(), cookie.clone()),
            ("X-CSRF-Token".into(), token.clone()),
        ]);
        ok.method = Method::Post;
        assert!(guard(&ok).is_none());

        let mut missing = request(vec![("Cookie".into(), cookie.clone())]);
        missing.method = Method::Post;
        assert_eq!(guard(&missing).unwrap().status, 419);

        let mut wrong = request(vec![
            ("Cookie".into(), cookie),
            ("X-CSRF-Token".into(), "forged".into()),
        ]);
        wrong.method = Method::Delete;
        assert_eq!(guard(&wrong).unwrap().status, 419);

        // Reads pass without a token; bearer callers pass on any method.
        let get = request(vec![]);
        assert!(guard(&get).is_none());
        let mut bearer = request(vec![("Authorization".into(), "Bearer stg_x".into())]);
        bearer.method = Method::Post;
        assert!(guard(&bearer).is_none());
    }

    #[test]
    fn csrf_guard_ignores_authorization_on_cookie_requests() {
        let auth = rig();
        let (_, resp) = auth.csrf(&request(vec![]), Response::new(200)).unwrap();
        let cookie = cookie_of(&resp);
        let guard = require_csrf(auth.clone());

        // Cookie session + an arbitrary Authorization header: still checked.
        let mut basic = request(vec![
            ("Cookie".into(), cookie.clone()),
            ("Authorization".into(), "Basic dTpw".into()),
        ]);
        basic.method = Method::Post;
        assert_eq!(guard(&basic).unwrap().status, 419);

        // Even an API-token bearer doesn't exempt a request that also
        // carries the session cookie.
        let mut both = request(vec![
            ("Cookie".into(), cookie),
            ("Authorization".into(), "Bearer stg_x".into()),
        ]);
        both.method = Method::Post;
        assert_eq!(guard(&both).unwrap().status, 419);

        // Non-API bearer without a cookie: no exemption either.
        let mut other = request(vec![("Authorization".into(), "Bearer abc".into())]);
        other.method = Method::Post;
        assert_eq!(guard(&other).unwrap().status, 419);
    }

    #[test]
    fn login_starts_a_fresh_session() {
        let auth = rig();
        let user = auth.users.register("fix@a.co", "password1").unwrap();
        // Pre-login session: a CSRF token (known to whoever planted it) and
        // arbitrary attacker-chosen state.
        let (old_csrf, resp) = auth.csrf(&request(vec![]), Response::new(200)).unwrap();
        let mut planted = auth
            .sessions
            .load(&request(vec![("Cookie".into(), cookie_of(&resp))]));
        planted.set("role_hint", Json::str("admin"));
        let pre = cookie_of(&auth.sessions.save(&planted, Response::new(200)).unwrap());

        let post = cookie_of(
            &auth
                .login(
                    &request(vec![("Cookie".into(), pre)]),
                    &user,
                    Response::new(200),
                )
                .unwrap(),
        );
        let req = request(vec![("Cookie".into(), post)]);
        let s = auth.sessions.load(&req);
        assert!(s.get("role_hint").is_none());
        assert!(!auth.sessions.verify_csrf(&s, &old_csrf));
        assert_eq!(auth.current(&req).unwrap().unwrap().id, user.id);
    }

    #[test]
    fn verified_guard() {
        let auth = rig();
        let user = auth.users.register("v@a.co", "password1").unwrap();
        let req = request(vec![(
            "Cookie".into(),
            cookie_of(
                &auth
                    .login(&request(vec![]), &user, Response::new(200))
                    .unwrap(),
            ),
        )]);
        let guard = require_verified(auth.clone());
        assert_eq!(guard(&req).unwrap().status, 403);
        assert_eq!(guard(&request(vec![])).unwrap().status, 401);
        auth.users.mark_verified(user.id).unwrap();
        assert!(guard(&req).is_none());
    }

    #[test]
    fn tampered_cookie_is_anonymous() {
        let auth = rig();
        let user = auth.users.register("t@a.co", "password1").unwrap();
        let cookie = cookie_of(
            &auth
                .login(&request(vec![]), &user, Response::new(200))
                .unwrap(),
        );
        // Splice two hex chars into the payload: still well-formed, but the
        // signature no longer matches.
        let tampered = cookie.replacen('=', "=61", 1);
        assert_eq!(
            auth.user_id(&request(vec![("Cookie".into(), tampered)]))
                .unwrap(),
            None
        );
    }

    #[test]
    fn logout_clears_cookie() {
        let auth = rig();
        let resp = auth.logout(&request(vec![]), Response::new(200));
        let header = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(header.contains("Max-Age=0"));
    }
}
