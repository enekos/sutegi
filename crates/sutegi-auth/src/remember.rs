//! **Remember me** — the long-lived login that survives the session cookie,
//! done the selector/validator way rather than Laravel's single
//! `remember_token` column:
//!
//! - the cookie is `<selector>.<validator>`; only the validator's SHA-256 is
//!   stored, so a leaked table recalls nobody;
//! - the validator **rotates on every use** — a stolen-then-used cookie
//!   invalidates the victim's copy, which surfaces the theft as a logout.
//!   Rotation is a compare-and-swap on the old validator, so two requests
//!   racing on one cookie mint one successor, never two;
//! - the validator rotated away is honoured for [`REMEMBER_GRACE`] seconds
//!   (without minting anything): parallel tabs that sent the same cookie
//!   are not mistaken for theft. Past the grace, presenting it revokes the
//!   token. The trade-off: a thief replaying a validator within those
//!   seconds of the victim's own rotation is not detected;
//! - each token is **bound to the user's credential generation** at mint
//!   time, so a password change or "log out everywhere" silently kills
//!   every outstanding remember cookie;
//! - tokens expire server-side (default 30 days) regardless of the cookie's
//!   `Max-Age`.
//!
//! Pair it with [`crate::Auth`]: `Auth::remember(store)` makes
//! `login_remembered` mint the cookie and `identify` revive expired sessions
//! from it.

use crate::users::now_secs;
use sutegi_crypto::{constant_time_eq, hex, random_bytes, sha256};
use sutegi_json::Json;
use sutegi_orm::{Backend, ColType, Column, TableSchema, Value};
use sutegi_web::Request;

/// Default cookie name.
pub const REMEMBER_COOKIE: &str = "sutegi_remember";

/// Default server-side lifetime: 30 days.
pub const REMEMBER_TTL: i64 = 30 * 86_400;

/// Seconds the just-rotated-away validator still identifies the user (no
/// new cookie is minted for it) — covers concurrent requests from one
/// browser that all carried the pre-rotation cookie.
pub const REMEMBER_GRACE: i64 = 30;

/// A redeemed remember token.
#[derive(Clone, Debug, PartialEq)]
pub struct Redeemed {
    pub user_id: i64,
    /// The rotated cookie value to set. `None` when the presented validator
    /// was rotated away moments ago by a parallel request (within
    /// [`REMEMBER_GRACE`]): that request's response carries the successor,
    /// so leave the cookie alone.
    pub rotated: Option<String>,
}

/// The remember-token store, over any ORM [`Backend`].
pub struct Remember<B: Backend> {
    backend: B,
    ttl: i64,
    cookie: String,
    secure: bool,
}

impl<B: Backend> Remember<B> {
    pub fn new(backend: B) -> Remember<B> {
        Remember {
            backend,
            ttl: REMEMBER_TTL,
            cookie: REMEMBER_COOKIE.to_string(),
            secure: true,
        }
    }

    /// Server-side token lifetime in seconds (default 30 days).
    pub fn ttl(mut self, secs: i64) -> Remember<B> {
        self.ttl = secs.max(1);
        self
    }

    pub fn cookie_name(mut self, name: &str) -> Remember<B> {
        self.cookie = name.to_string();
        self
    }

    /// Drop the cookie's `Secure` attribute (local `http://` dev only).
    pub fn insecure(mut self) -> Remember<B> {
        self.secure = false;
        self
    }

    /// Create the `remember_tokens` table and its selector index if absent;
    /// upgrades older tables in place (new columns default to empty/`0`).
    pub fn migrate(&self) -> Result<(), String> {
        self.backend.migrate(
            &TableSchema::new("remember_tokens")
                .column(Column::new("id", ColType::Integer).primary())
                .column(Column::new("user_id", ColType::Integer))
                .column(Column::new("selector", ColType::Text))
                .column(Column::new("validator_hash", ColType::Text))
                .column(Column::new("prev_validator_hash", ColType::Text))
                .column(Column::new("rotated_at", ColType::Integer))
                .column(Column::new("pw_bind", ColType::Text))
                .column(Column::new("created_at", ColType::Integer))
                .column(Column::new("last_used_at", ColType::Integer))
                .column(Column::new("expires_at", ColType::Integer)),
        )?;
        // Upgrade path for tables created before rotation grace existed; the
        // "duplicate column" error on an already-current table is expected.
        for (col, ty) in [
            ("prev_validator_hash", "TEXT NOT NULL DEFAULT ''"),
            ("rotated_at", "BIGINT NOT NULL DEFAULT 0"),
        ] {
            let _ = self.backend.execute(
                &format!("ALTER TABLE remember_tokens ADD COLUMN {col} {ty}"),
                &[],
            );
        }
        self.backend
            .execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS remember_selector_unique \
                 ON remember_tokens (selector)",
                &[],
            )
            .map(|_| ())
    }

    /// Mint a token for `user_id`, bound to `bind` (the user's current
    /// credential stamp — [`crate::Auth`] supplies it). Returns the cookie
    /// **value**; wrap it with [`cookie_header`](Remember::cookie_header).
    pub fn issue(&self, user_id: i64, bind: &str) -> Result<String, String> {
        let selector = hex(&random_bytes(9)?);
        let validator = hex(&random_bytes(32)?);
        let now = now_secs();
        self.backend.insert(
            "remember_tokens",
            &[
                ("user_id", Value::Int(user_id)),
                ("selector", Value::Text(selector.clone())),
                ("validator_hash", Value::Text(hash_of(&validator))),
                ("prev_validator_hash", Value::Text(String::new())),
                ("rotated_at", Value::Int(0)),
                ("pw_bind", Value::Text(bind.to_string())),
                ("created_at", Value::Int(now)),
                ("last_used_at", Value::Int(now)),
                ("expires_at", Value::Int(now + self.ttl)),
            ],
            "id",
        )?;
        Ok(format!("{selector}.{validator}"))
    }

    /// Redeem a presented cookie value. `current_bind_of` maps a candidate
    /// user id to their **current** credential stamp (`None` = user gone); a
    /// stale binding is a dead token. On success the validator is
    /// **rotated** (compare-and-swap) and the successor returned in
    /// [`Redeemed::rotated`]; a validator rotated away less than
    /// [`REMEMBER_GRACE`] seconds ago still redeems, without a successor.
    pub fn consume(
        &self,
        presented: &str,
        current_bind_of: impl FnOnce(i64) -> Result<Option<String>, String>,
    ) -> Result<Option<Redeemed>, String> {
        let Some((selector, validator)) = presented.split_once('.') else {
            return Ok(None);
        };
        let Some(row) = self.row(selector)? else {
            return Ok(None);
        };
        let presented_hash = hash_of(validator);
        let now = now_secs();
        let current = constant_time_eq(presented_hash.as_bytes(), row.validator_hash.as_bytes());
        if !current && !row.in_grace(&presented_hash, now) {
            // Correct selector, unknown or long-rotated validator: garbage,
            // or a copy replayed after the owner moved on — revoke the row
            // so a possibly stolen token can't be brute-forced in place.
            self.delete(row.id);
            return Ok(None);
        }
        if row.expires_at < now {
            self.delete(row.id);
            return Ok(None);
        }
        if current_bind_of(row.user_id)?.as_deref() != Some(row.bind.as_str()) {
            self.delete(row.id);
            return Ok(None); // credentials changed since mint
        }
        let redeemed = |rotated| {
            Ok(Some(Redeemed {
                user_id: row.user_id,
                rotated,
            }))
        };
        if !current {
            return redeemed(None);
        }
        // Rotate only if nobody else rotated this validator first.
        let fresh = hex(&random_bytes(32)?);
        let swapped = self.backend.execute(
            "UPDATE remember_tokens SET validator_hash = ?, prev_validator_hash = ?, \
             rotated_at = ?, last_used_at = ? WHERE id = ? AND validator_hash = ?",
            &[
                Value::Text(hash_of(&fresh)),
                Value::Text(presented_hash.clone()),
                Value::Int(now),
                Value::Int(now),
                Value::Int(row.id),
                Value::Text(presented_hash.clone()),
            ],
        )?;
        if swapped == 1 {
            return redeemed(Some(format!("{selector}.{fresh}")));
        }
        // Lost the race: a parallel request rotated it a moment ago — still
        // a legitimate holder, unless the row was revoked meanwhile.
        match self.row(selector)? {
            Some(now_row) if now_row.in_grace(&presented_hash, now_secs()) => redeemed(None),
            _ => Ok(None),
        }
    }

    fn row(&self, selector: &str) -> Result<Option<TokenRow>, String> {
        let Some(row) = self.backend.query_one(
            "SELECT id, user_id, validator_hash, prev_validator_hash, rotated_at, pw_bind, \
             expires_at FROM remember_tokens WHERE selector = ?",
            &[Value::Text(selector.to_string())],
        )?
        else {
            return Ok(None);
        };
        let int_of = |k: &str| row.get(k).and_then(Json::as_f64).map(|f| f as i64);
        let str_of = |k: &str| row.get(k).and_then(Json::as_str).unwrap_or("").to_string();
        let (Some(id), Some(user_id), Some(expires_at)) =
            (int_of("id"), int_of("user_id"), int_of("expires_at"))
        else {
            return Ok(None);
        };
        Ok(Some(TokenRow {
            id,
            user_id,
            expires_at,
            validator_hash: str_of("validator_hash"),
            prev_validator_hash: str_of("prev_validator_hash"),
            rotated_at: int_of("rotated_at").unwrap_or(0),
            bind: str_of("pw_bind"),
        }))
    }

    /// Best-effort revocation of one row: a failed delete leaves a token
    /// that the caller is about to refuse anyway.
    fn delete(&self, id: i64) {
        let _ = self.backend.execute(
            "DELETE FROM remember_tokens WHERE id = ?",
            &[Value::Int(id)],
        );
    }

    /// Revoke the token behind a presented cookie value (logout on this
    /// device). Returns `true` if a row was removed.
    pub fn revoke_presented(&self, presented: &str) -> Result<bool, String> {
        let Some((selector, _)) = presented.split_once('.') else {
            return Ok(false);
        };
        Ok(self.backend.execute(
            "DELETE FROM remember_tokens WHERE selector = ?",
            &[Value::Text(selector.to_string())],
        )? > 0)
    }

    /// Revoke every remember token a user holds (logout everywhere).
    pub fn revoke_all(&self, user_id: i64) -> Result<usize, String> {
        self.backend.execute(
            "DELETE FROM remember_tokens WHERE user_id = ?",
            &[Value::Int(user_id)],
        )
    }

    /// The presented cookie value on a request, if any.
    pub fn read(&self, req: &Request) -> Option<String> {
        req.cookie(&self.cookie)
    }

    /// A `Set-Cookie` header value carrying `value` for the token's lifetime.
    pub fn cookie_header(&self, value: &str) -> String {
        self.header(value, self.ttl)
    }

    /// A `Set-Cookie` header value that expires the cookie (with the same
    /// security attributes it was set with).
    pub fn clear_header(&self) -> String {
        self.header("", 0)
    }

    fn header(&self, value: &str, max_age: i64) -> String {
        let mut c = format!(
            "{}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}",
            self.cookie
        );
        if self.secure {
            c.push_str("; Secure");
        }
        c
    }
}

/// One `remember_tokens` row, decoded.
struct TokenRow {
    id: i64,
    user_id: i64,
    expires_at: i64,
    validator_hash: String,
    prev_validator_hash: String,
    rotated_at: i64,
    bind: String,
}

impl TokenRow {
    /// Whether `presented_hash` is the validator rotated away within the
    /// grace window.
    fn in_grace(&self, presented_hash: &str, now: i64) -> bool {
        !self.prev_validator_hash.is_empty()
            && now.saturating_sub(self.rotated_at) <= REMEMBER_GRACE
            && constant_time_eq(
                presented_hash.as_bytes(),
                self.prev_validator_hash.as_bytes(),
            )
    }
}

fn hash_of(validator: &str) -> String {
    hex(&sha256(validator.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sutegi_orm::db::Db;

    fn store() -> Remember<Db> {
        let r = Remember::new(Db::memory().unwrap()).insecure();
        r.migrate().unwrap();
        r
    }

    fn bind_ok(_: i64) -> Result<Option<String>, String> {
        Ok(Some("bind".to_string()))
    }

    fn redeem(r: &Remember<Db>, cookie: &str) -> Option<Redeemed> {
        r.consume(cookie, bind_ok).unwrap()
    }

    /// Push the last rotation past the grace window.
    fn age_rotation(r: &Remember<Db>) {
        r.backend
            .execute(
                "UPDATE remember_tokens SET rotated_at = ?",
                &[Value::Int(now_secs() - REMEMBER_GRACE - 1)],
            )
            .unwrap();
    }

    #[test]
    fn issue_consume_rotates() {
        let r = store();
        let cookie = r.issue(7, "bind").unwrap();
        let hit = redeem(&r, &cookie).unwrap();
        assert_eq!(hit.user_id, 7);
        let fresh = hit.rotated.unwrap();
        assert_ne!(fresh, cookie);
        // Past the grace window the old value is dead — and replaying it
        // revokes the row (theft response), so the fresh one dies too.
        age_rotation(&r);
        assert!(redeem(&r, &cookie).is_none());
        assert!(redeem(&r, &fresh).is_none());
    }

    #[test]
    fn parallel_tab_within_grace_is_not_theft() {
        let r = store();
        let cookie = r.issue(7, "bind").unwrap();
        let fresh = redeem(&r, &cookie).unwrap().rotated.unwrap();
        // A second tab sent the same pre-rotation cookie: identified, no
        // successor minted, nothing revoked.
        assert_eq!(
            redeem(&r, &cookie),
            Some(Redeemed {
                user_id: 7,
                rotated: None
            })
        );
        assert!(redeem(&r, &fresh).unwrap().rotated.is_some());
    }

    #[test]
    fn concurrent_redeems_mint_exactly_one_successor() {
        let dir = std::env::temp_dir().join(format!(
            "sutegi-remember-{}-{}",
            std::process::id(),
            sutegi_crypto::now_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.db");
        let r = Remember::new(Db::open(path.to_str().unwrap()).unwrap()).insecure();
        r.migrate().unwrap();
        let cookie = r.issue(9, "bind").unwrap();
        let results: Vec<Option<Redeemed>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(|| r.consume(&cookie, bind_ok).unwrap()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            results
                .iter()
                .all(|h| h.as_ref().map(|h| h.user_id) == Some(9))
        );
        let minted: Vec<_> = results
            .iter()
            .flatten()
            .filter_map(|h| h.rotated.clone())
            .collect();
        assert_eq!(minted.len(), 1, "one successor, not one per racer");
    }

    #[test]
    fn rotation_chain_survives_when_only_fresh_is_used() {
        let r = store();
        let mut cookie = r.issue(1, "bind").unwrap();
        for _ in 0..3 {
            let hit = redeem(&r, &cookie).unwrap();
            assert_eq!(hit.user_id, 1);
            cookie = hit.rotated.unwrap();
        }
    }

    #[test]
    fn password_change_kills_token() {
        let r = store();
        let cookie = r.issue(1, "old-bind").unwrap();
        let hit = r
            .consume(&cookie, |_| Ok(Some("new-bind".to_string())))
            .unwrap();
        assert!(hit.is_none());
        // And the row is gone: even the original bind can't revive it.
        assert!(r.consume(&cookie, bind_ok).unwrap().is_none());
    }

    #[test]
    fn expiry_and_revocation() {
        let r = Remember::new(Db::memory().unwrap()).ttl(1).insecure();
        r.migrate().unwrap();
        // ttl(1) then a backdated row: simulate expiry directly.
        let cookie = r.issue(2, "bind").unwrap();
        r.backend
            .execute("UPDATE remember_tokens SET expires_at = 1", &[])
            .unwrap();
        assert!(r.consume(&cookie, bind_ok).unwrap().is_none());

        let c2 = r.issue(2, "bind").unwrap();
        let c3 = r.issue(2, "bind").unwrap();
        assert!(r.revoke_presented(&c2).unwrap());
        assert!(!r.revoke_presented(&c2).unwrap());
        assert_eq!(r.revoke_all(2).unwrap(), 1);
        assert!(r.consume(&c3, bind_ok).unwrap().is_none());
    }

    #[test]
    fn garbage_cookies_are_none() {
        let r = store();
        assert!(r.consume("no-dot", bind_ok).unwrap().is_none());
        assert!(r.consume("", bind_ok).unwrap().is_none());
        assert!(r.consume("dead.beef", bind_ok).unwrap().is_none());
        assert!(!r.revoke_presented("no-dot").unwrap());
    }

    #[test]
    fn cookie_headers() {
        let r = Remember::new(Db::memory().unwrap()).ttl(60);
        let h = r.cookie_header("abc.def");
        assert!(h.starts_with("sutegi_remember=abc.def;"));
        assert!(h.contains("HttpOnly") && h.contains("Secure") && h.contains("Max-Age=60"));
        let clear = r.clear_header();
        assert!(clear.starts_with("sutegi_remember=;"));
        assert!(clear.contains("Max-Age=0"));
        assert!(clear.contains("HttpOnly") && clear.contains("Secure"));
        assert!(clear.contains("SameSite=Lax"));
        let ins = Remember::new(Db::memory().unwrap())
            .insecure()
            .cookie_name("r");
        assert!(!ins.cookie_header("v").contains("Secure"));
        assert!(ins.cookie_header("v").starts_with("r=v;"));
    }
}
