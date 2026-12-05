//! The `Users` store: registration, credential checks, and lookups over any
//! ORM [`Backend`] — SQLite single-node or Postgres multi-pod, same calls.
//!
//! Passwords are stored as PHC strings (see [`crate::password`]) and **never
//! leave this module**: [`User`] carries no hash, and `authenticate` burns
//! comparable time on unknown emails so a missing account is not
//! distinguishable from a wrong password by timing.
//!
//! Every user carries a **credential generation** (`auth_epoch`). Sessions,
//! remember-me tokens and password-reset links are minted under the current
//! generation and die the moment it advances — which every password change
//! and [`Users::revoke_sessions`] does, atomically with the write.

use crate::password::{DEFAULT_ITERATIONS, hash_password_with, needs_rehash, verify_password};
use std::sync::OnceLock;
use sutegi_json::Json;
use sutegi_orm::{Backend, ColType, Column, TableSchema, Value};

/// A user record, hash-free by construction. `role` is a free-form label
/// (`"user"` by default) checked by [`crate::require_role`].
#[derive(Clone, Debug, PartialEq)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub role: String,
    pub created_at: i64,
    /// Unix seconds of email verification; `0` = unverified.
    pub verified_at: i64,
}

impl User {
    /// The machine-readable shape, for handlers and agent tools.
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("id", Json::int(self.id)),
            ("email", Json::str(self.email.clone())),
            ("name", Json::str(self.name.clone())),
            ("role", Json::str(self.role.clone())),
            ("created_at", Json::int(self.created_at)),
            ("verified_at", Json::int(self.verified_at)),
        ])
    }

    /// Whether the user carries `role`.
    pub fn is(&self, role: &str) -> bool {
        self.role == role
    }

    /// Whether the email address has been verified (see `sutegi-auth`'s
    /// `mail` feature for the verification flow).
    pub fn is_verified(&self) -> bool {
        self.verified_at > 0
    }
}

/// The credential state links and sessions bind to — crate-internal.
pub(crate) struct Credential {
    pub(crate) epoch: i64,
    #[cfg_attr(
        not(feature = "mail"),
        expect(dead_code, reason = "links bind to it; only the mail flows mint links")
    )]
    pub(crate) email: String,
}

/// The user store. Construct once, share via `App::state` (it is `Send + Sync`
/// when the backend is, and the pooled `Db`/`Pg` handles are).
pub struct Users<B: Backend> {
    backend: B,
    iterations: u32,
    /// Lazily-built decoy hash: `authenticate` verifies against it when the
    /// email is unknown, so both failure paths cost one PBKDF2 run.
    decoy: OnceLock<String>,
}

/// Minimum accepted password length (bytes).
pub const MIN_PASSWORD_LEN: usize = 8;

/// Maximum accepted password length (bytes). Bounds the PBKDF2 input so an
/// unauthenticated login cannot hand the hasher megabytes of key material.
pub const MAX_PASSWORD_LEN: usize = 1024;

/// The length rule shared by every password-setting path.
fn check_password_len(password: &str) -> Result<(), String> {
    if password.len() < MIN_PASSWORD_LEN {
        return Err(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        ));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(format!(
            "password must be at most {MAX_PASSWORD_LEN} characters"
        ));
    }
    Ok(())
}

impl<B: Backend> Users<B> {
    pub fn new(backend: B) -> Users<B> {
        Users {
            backend,
            iterations: DEFAULT_ITERATIONS,
            decoy: OnceLock::new(),
        }
    }

    /// Override the PBKDF2 work factor (tuning, or fast test/demo setups).
    /// Existing hashes keep their stored count and still verify.
    pub fn iterations(mut self, n: u32) -> Users<B> {
        self.iterations = n;
        self
    }

    /// The underlying backend, for mixing with relational access.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    fn schema() -> TableSchema {
        TableSchema::new("users")
            .column(Column::new("id", ColType::Integer).primary())
            .column(Column::new("email", ColType::Text))
            .column(Column::new("password_hash", ColType::Text))
            .column(Column::new("name", ColType::Text))
            .column(Column::new("role", ColType::Text))
            .column(Column::new("created_at", ColType::Integer))
            .column(Column::new("verified_at", ColType::Integer))
            .column(Column::new("auth_epoch", ColType::Integer))
    }

    /// Create the `users` table, its unique email index, and the
    /// `auth_revoked_sessions` table (single-device logouts) if absent.
    /// Portable across SQLite and Postgres; upgrades older `users` tables in
    /// place (new columns default to `0`).
    pub fn migrate(&self) -> Result<(), String> {
        self.backend.migrate(&Self::schema())?;
        // Upgrade path for tables created before these columns existed; the
        // "duplicate column" error on an already-current table is expected.
        for col in ["verified_at", "auth_epoch"] {
            let _ = self.backend.execute(
                &format!("ALTER TABLE users ADD COLUMN {col} BIGINT NOT NULL DEFAULT 0"),
                &[],
            );
        }
        self.backend.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS users_email_unique ON users (email)",
            &[],
        )?;
        self.backend.migrate(
            &TableSchema::new("auth_revoked_sessions")
                .column(Column::new("id", ColType::Integer).primary())
                .column(Column::new("sid", ColType::Text))
                .column(Column::new("expires_at", ColType::Integer)),
        )?;
        self.backend
            .execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS auth_revoked_sessions_sid \
                 ON auth_revoked_sessions (sid)",
                &[],
            )
            .map(|_| ())
    }

    /// Register a user with the default `""` name and `"user"` role.
    pub fn register(&self, email: &str, password: &str) -> Result<User, String> {
        self.register_with(email, password, "", "user")
    }

    /// Register with an explicit name and role. Fails on a malformed email,
    /// a password under [`MIN_PASSWORD_LEN`] or over [`MAX_PASSWORD_LEN`]
    /// bytes, or a taken email.
    pub fn register_with(
        &self,
        email: &str,
        password: &str,
        name: &str,
        role: &str,
    ) -> Result<User, String> {
        let email = normalize_email(email)?;
        check_password_len(password)?;
        if self.find_by_email(&email)?.is_some() {
            return Err("email already registered".to_string());
        }
        let hash = hash_password_with(password, self.iterations)?;
        let created_at = now_secs();
        // The unique index is the backstop for the (benign) find→insert race:
        // a concurrent duplicate registration surfaces as a constraint error.
        let id = self.backend.insert(
            "users",
            &[
                ("email", Value::Text(email.clone())),
                ("password_hash", Value::Text(hash)),
                ("name", Value::Text(name.to_string())),
                ("role", Value::Text(role.to_string())),
                ("created_at", Value::Int(created_at)),
                ("verified_at", Value::Int(0)),
                ("auth_epoch", Value::Int(0)),
            ],
            "id",
        )?;
        Ok(User {
            id,
            email,
            name: name.to_string(),
            role: role.to_string(),
            created_at,
            verified_at: 0,
        })
    }

    /// Check credentials. `Ok(None)` covers both "no such user" and "wrong
    /// password" — with one PBKDF2 run burned either way — and `Err` is
    /// reserved for real store failures. A password over
    /// [`MAX_PASSWORD_LEN`] bytes is rejected before any lookup or hashing
    /// (it can match no stored hash), whether or not the email exists.
    pub fn authenticate(&self, email: &str, password: &str) -> Result<Option<User>, String> {
        if password.len() > MAX_PASSWORD_LEN {
            return Ok(None);
        }
        let email = match normalize_email(email) {
            Ok(e) => e,
            Err(_) => return Ok(None),
        };
        let row = self.backend.query_one(
            "SELECT id, email, password_hash, name, role, created_at, verified_at FROM users WHERE email = ?",
            &[Value::Text(email)],
        )?;
        match row {
            Some(row) => {
                let hash = row
                    .get("password_hash")
                    .and_then(Json::as_str)
                    .unwrap_or("");
                if verify_password(password, hash) {
                    let user = user_of(&row)?;
                    // Work factor raised since this hash was made? Upgrade it
                    // while we hold the plaintext — best-effort, a rehash
                    // failure must never fail a valid login. Same password,
                    // so the credential generation stays; the write is
                    // conditional on the hash we verified, so it can never
                    // clobber a password changed concurrently.
                    if needs_rehash(hash, self.iterations)
                        && let Ok(fresh) = hash_password_with(password, self.iterations)
                    {
                        let _ = self.backend.execute(
                            "UPDATE users SET password_hash = ? WHERE id = ? AND password_hash = ?",
                            &[
                                Value::Text(fresh),
                                Value::Int(user.id),
                                Value::Text(hash.to_string()),
                            ],
                        );
                    }
                    Ok(Some(user))
                } else {
                    Ok(None)
                }
            }
            None => {
                let decoy = self.decoy.get_or_init(|| {
                    hash_password_with("decoy", self.iterations).unwrap_or_default()
                });
                let _ = verify_password(password, decoy);
                Ok(None)
            }
        }
    }

    /// The user with `id`, if any.
    pub fn find(&self, id: i64) -> Result<Option<User>, String> {
        self.fetch_where("id = ?", Value::Int(id))
    }

    /// The user with `email` (normalized), if any.
    pub fn find_by_email(&self, email: &str) -> Result<Option<User>, String> {
        let email = normalize_email(email)?;
        self.fetch_where("email = ?", Value::Text(email))
    }

    /// Every user, sorted by id. Hash-free like everything else here.
    pub fn list(&self) -> Result<Vec<User>, String> {
        self.backend
            .query(
                "SELECT id, email, name, role, created_at, verified_at FROM users ORDER BY id ASC",
                &[],
            )?
            .iter()
            .map(user_of)
            .collect()
    }

    /// Replace a user's password (same length rules as registration) and
    /// advance the credential generation in the same statement: every
    /// session, remember-me token and reset link minted before dies.
    pub fn set_password(&self, id: i64, new_password: &str) -> Result<(), String> {
        check_password_len(new_password)?;
        let hash = hash_password_with(new_password, self.iterations)?;
        match self.backend.execute(
            "UPDATE users SET password_hash = ?, auth_epoch = auth_epoch + 1 WHERE id = ?",
            &[Value::Text(hash), Value::Int(id)],
        )? {
            0 => Err(format!("no user with id {id}")),
            _ => Ok(()),
        }
    }

    /// Replace a user's password **after verifying the current one** — the
    /// profile-screen shape (Laravel's `current_password` rule). `Ok(false)`
    /// = wrong current password (or a concurrent change won the race);
    /// `Err` is reserved for store failures. Advances the credential
    /// generation like [`set_password`](Users::set_password) — the caller's
    /// own session dies too, so log it back in.
    pub fn change_password(
        &self,
        id: i64,
        current: &str,
        new_password: &str,
    ) -> Result<bool, String> {
        check_password_len(new_password)?;
        let Some(row) = self.backend.query_one(
            "SELECT password_hash, auth_epoch FROM users WHERE id = ?",
            &[Value::Int(id)],
        )?
        else {
            return Err(format!("no user with id {id}"));
        };
        let hash = row
            .get("password_hash")
            .and_then(Json::as_str)
            .unwrap_or("");
        let epoch = int_field(&row, "auth_epoch").unwrap_or(0);
        // An over-long `current` can match no stored hash: reject unhashed.
        if current.len() > MAX_PASSWORD_LEN || !verify_password(current, hash) {
            return Ok(false);
        }
        self.set_password_at(id, new_password, epoch)
    }

    /// Set the password only if the credential generation is still
    /// `expected_epoch` — the compare-and-swap behind reset links and
    /// [`change_password`](Users::change_password): of two concurrent uses
    /// of one credential, exactly one wins. `Ok(false)` = lost the race.
    pub(crate) fn set_password_at(
        &self,
        id: i64,
        new_password: &str,
        expected_epoch: i64,
    ) -> Result<bool, String> {
        check_password_len(new_password)?;
        let hash = hash_password_with(new_password, self.iterations)?;
        Ok(self.backend.execute(
            "UPDATE users SET password_hash = ?, auth_epoch = auth_epoch + 1 \
             WHERE id = ? AND auth_epoch = ?",
            &[
                Value::Text(hash),
                Value::Int(id),
                Value::Int(expected_epoch),
            ],
        )? > 0)
    }

    /// Advance the user's credential generation without touching the
    /// password: every live session, remember-me token and reset link dies
    /// on its next check ("log out everywhere"). API tokens are separate —
    /// see [`crate::Tokens::revoke_all`].
    pub fn revoke_sessions(&self, id: i64) -> Result<(), String> {
        match self.backend.execute(
            "UPDATE users SET auth_epoch = auth_epoch + 1 WHERE id = ?",
            &[Value::Int(id)],
        )? {
            0 => Err(format!("no user with id {id}")),
            _ => Ok(()),
        }
    }

    /// Change a user's display name.
    pub fn set_name(&self, id: i64, name: &str) -> Result<(), String> {
        match self.backend.execute(
            "UPDATE users SET name = ? WHERE id = ?",
            &[Value::Text(name.to_string()), Value::Int(id)],
        )? {
            0 => Err(format!("no user with id {id}")),
            _ => Ok(()),
        }
    }

    /// Change a user's email. The new address starts **unverified**
    /// (`verified_at` resets to 0 — send a fresh verification link), and
    /// every verification or reset link minted for the old address dies
    /// (links bind to the address). Fails on a malformed or already-taken
    /// address.
    pub fn set_email(&self, id: i64, email: &str) -> Result<(), String> {
        let email = normalize_email(email)?;
        if self.find_by_email(&email)?.is_some_and(|u| u.id != id) {
            return Err("email already registered".to_string());
        }
        match self.backend.execute(
            "UPDATE users SET email = ?, verified_at = 0 WHERE id = ?",
            &[Value::Text(email), Value::Int(id)],
        )? {
            0 => Err(format!("no user with id {id}")),
            _ => Ok(()),
        }
    }

    /// Change a user's role.
    pub fn set_role(&self, id: i64, role: &str) -> Result<(), String> {
        match self.backend.execute(
            "UPDATE users SET role = ? WHERE id = ?",
            &[Value::Text(role.to_string()), Value::Int(id)],
        )? {
            0 => Err(format!("no user with id {id}")),
            _ => Ok(()),
        }
    }

    /// Record the email as verified now. Idempotent.
    pub fn mark_verified(&self, id: i64) -> Result<(), String> {
        match self.backend.execute(
            "UPDATE users SET verified_at = ? WHERE id = ?",
            &[Value::Int(now_secs()), Value::Int(id)],
        )? {
            0 => Err(format!("no user with id {id}")),
            _ => Ok(()),
        }
    }

    /// Mark verified only while the account still has `email` — the
    /// conditional write behind verification links, so a link for an old
    /// address can never verify a new one (even racing `set_email`).
    #[cfg(feature = "mail")]
    pub(crate) fn mark_verified_if_email(&self, id: i64, email: &str) -> Result<bool, String> {
        Ok(self.backend.execute(
            "UPDATE users SET verified_at = ? WHERE id = ? AND email = ?",
            &[
                Value::Int(now_secs()),
                Value::Int(id),
                Value::Text(email.to_string()),
            ],
        )? > 0)
    }

    /// The credential state for `id` (`None` = no such user).
    pub(crate) fn credential(&self, id: i64) -> Result<Option<Credential>, String> {
        let Some(row) = self.backend.query_one(
            "SELECT email, auth_epoch FROM users WHERE id = ?",
            &[Value::Int(id)],
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Credential {
            epoch: int_field(&row, "auth_epoch").unwrap_or(0),
            email: row
                .get("email")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
        }))
    }

    /// The credential generation of `id`, unless the user is gone or
    /// session `sid` was logged out — one round trip per guarded request.
    pub(crate) fn session_epoch(&self, id: i64, sid: &str) -> Result<Option<i64>, String> {
        let Some(row) = self.backend.query_one(
            "SELECT auth_epoch, \
             (SELECT COUNT(*) FROM auth_revoked_sessions WHERE sid = ?) AS revoked \
             FROM users WHERE id = ?",
            &[Value::Text(sid.to_string()), Value::Int(id)],
        )?
        else {
            return Ok(None);
        };
        if int_field(&row, "revoked").unwrap_or(1) != 0 {
            return Ok(None);
        }
        Ok(Some(int_field(&row, "auth_epoch").unwrap_or(0)))
    }

    /// Record session `sid` as logged out until `expires_at` (its own
    /// expiry — past that it is dead anyway), pruning expired entries on
    /// the way so the table stays bounded by live sessions.
    pub(crate) fn revoke_session(&self, sid: &str, expires_at: i64) -> Result<(), String> {
        self.backend.execute(
            "DELETE FROM auth_revoked_sessions WHERE expires_at < ?",
            &[Value::Int(now_secs())],
        )?;
        self.backend
            .execute(
                "INSERT INTO auth_revoked_sessions (sid, expires_at) VALUES (?, ?) \
                 ON CONFLICT (sid) DO NOTHING",
                &[Value::Text(sid.to_string()), Value::Int(expires_at)],
            )
            .map(|_| ())
    }

    #[cfg(test)]
    fn password_hash_of(&self, id: i64) -> Result<Option<String>, String> {
        Ok(self
            .backend
            .query_one(
                "SELECT password_hash FROM users WHERE id = ?",
                &[Value::Int(id)],
            )?
            .as_ref()
            .and_then(|r| r.get("password_hash"))
            .and_then(Json::as_str)
            .map(String::from))
    }

    /// Delete a user. Returns `true` if one was removed.
    pub fn delete(&self, id: i64) -> Result<bool, String> {
        Ok(self
            .backend
            .execute("DELETE FROM users WHERE id = ?", &[Value::Int(id)])?
            > 0)
    }

    /// Number of registered users.
    pub fn count(&self) -> Result<i64, String> {
        Ok(self
            .backend
            .query_one("SELECT COUNT(*) AS count FROM users", &[])?
            .and_then(|r| r.get("count").and_then(Json::as_f64))
            .map(|f| f as i64)
            .unwrap_or(0))
    }

    fn fetch_where(&self, cond: &str, param: Value) -> Result<Option<User>, String> {
        let sql = format!(
            "SELECT id, email, name, role, created_at, verified_at FROM users WHERE {cond}"
        );
        match self.backend.query_one(&sql, &[param])? {
            Some(row) => Ok(Some(user_of(&row)?)),
            None => Ok(None),
        }
    }
}

fn int_field(row: &Json, key: &str) -> Option<i64> {
    row.get(key).and_then(Json::as_f64).map(|f| f as i64)
}

fn user_of(row: &Json) -> Result<User, String> {
    let str_of = |k: &str| {
        row.get(k)
            .and_then(Json::as_str)
            .map(String::from)
            .ok_or_else(|| format!("user row missing {k}"))
    };
    let int_of = |k: &str| {
        row.get(k)
            .and_then(Json::as_f64)
            .map(|f| f as i64)
            .ok_or_else(|| format!("user row missing {k}"))
    };
    Ok(User {
        id: int_of("id")?,
        email: str_of("email")?,
        name: str_of("name")?,
        role: str_of("role")?,
        created_at: int_of("created_at")?,
        verified_at: int_of("verified_at").unwrap_or(0),
    })
}

/// Trim, lowercase, and shape-check an email. Deliberately minimal — one `@`
/// with something on both sides; real validation is delivery.
pub(crate) fn normalize_email(email: &str) -> Result<String, String> {
    let email = email.trim().to_lowercase();
    let ok = email.len() <= 254
        && email
            .split_once('@')
            .is_some_and(|(l, d)| !l.is_empty() && d.contains('.') && !d.starts_with('.'));
    if ok && !email.contains(char::is_whitespace) {
        Ok(email)
    } else {
        Err("invalid email address".to_string())
    }
}

pub(crate) use sutegi_crypto::now_secs;

#[cfg(test)]
mod tests {
    use super::*;
    use sutegi_orm::db::Db;

    fn store() -> Users<Db> {
        let u = Users::new(Db::memory().unwrap()).iterations(1_000);
        u.migrate().unwrap();
        u
    }

    #[test]
    fn register_authenticate_roundtrip() {
        let users = store();
        let u = users
            .register("Eneko@Example.COM ", "correct horse")
            .unwrap();
        assert_eq!(u.email, "eneko@example.com"); // normalized
        assert_eq!(u.role, "user");
        assert!(u.id > 0);

        let hit = users
            .authenticate("eneko@example.com", "correct horse")
            .unwrap();
        assert_eq!(hit.unwrap().id, u.id);
        assert!(
            users
                .authenticate("eneko@example.com", "wrong pass!")
                .unwrap()
                .is_none()
        );
        assert!(
            users
                .authenticate("nobody@example.com", "correct horse")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn over_long_passwords_rejected_without_hashing() {
        // Default work factor on purpose: if any path hashed the 2 MiB
        // input, this test would take minutes instead of milliseconds.
        let users = Users::new(Db::memory().unwrap());
        users.migrate().unwrap();
        let huge = "x".repeat(2 << 20);
        let at_cap = "y".repeat(MAX_PASSWORD_LEN);
        let over_cap = "y".repeat(MAX_PASSWORD_LEN + 1);

        let start = std::time::Instant::now();
        assert!(users.register("big@a.co", &huge).is_err());
        assert!(users.register("big@a.co", &over_cap).is_err());
        // Unknown email and known email both reject before the decoy/real hash.
        assert_eq!(users.authenticate("nobody@a.co", &huge).unwrap(), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));

        let users = store(); // fast work factor for the happy paths
        let u = users.register("cap@a.co", &at_cap).unwrap();
        assert!(users.authenticate("cap@a.co", &at_cap).unwrap().is_some());
        assert_eq!(users.authenticate("cap@a.co", &huge).unwrap(), None);
        assert!(users.set_password(u.id, &over_cap).is_err());
        assert!(users.change_password(u.id, &at_cap, &over_cap).is_err());
        assert_eq!(users.change_password(u.id, &huge, "newpassword"), Ok(false));
        // Nothing above changed the credential.
        assert!(users.authenticate("cap@a.co", &at_cap).unwrap().is_some());
    }

    #[test]
    fn duplicate_email_rejected() {
        let users = store();
        users.register("a@b.co", "password1").unwrap();
        assert!(users.register("A@B.CO", "password2").is_err());
    }

    #[test]
    fn bad_inputs_rejected() {
        let users = store();
        assert!(users.register("not-an-email", "password1").is_err());
        assert!(users.register("a@b", "password1").is_err()); // no dot in domain
        assert!(users.register("a@b.co", "short").is_err());
        assert!(users.register("", "password1").is_err());
    }

    #[test]
    fn find_list_roles_delete() {
        let users = store();
        let a = users
            .register_with("a@b.co", "password1", "Ana", "admin")
            .unwrap();
        let b = users.register("b@b.co", "password2").unwrap();

        assert_eq!(users.find(a.id).unwrap().unwrap().name, "Ana");
        assert_eq!(users.find_by_email("B@b.co").unwrap().unwrap().id, b.id);
        assert_eq!(users.count().unwrap(), 2);
        let all = users.list().unwrap();
        assert_eq!(all.len(), 2);
        assert!(all[0].is("admin") && !all[1].is("admin"));

        users.set_role(b.id, "admin").unwrap();
        assert!(users.find(b.id).unwrap().unwrap().is("admin"));

        assert!(users.delete(b.id).unwrap());
        assert!(!users.delete(b.id).unwrap());
        assert_eq!(users.count().unwrap(), 1);
    }

    #[test]
    fn set_password_rotates_credentials() {
        let users = store();
        let u = users.register("a@b.co", "oldpassword").unwrap();
        users.set_password(u.id, "newpassword").unwrap();
        assert!(
            users
                .authenticate("a@b.co", "oldpassword")
                .unwrap()
                .is_none()
        );
        assert!(
            users
                .authenticate("a@b.co", "newpassword")
                .unwrap()
                .is_some()
        );
        assert!(users.set_password(999, "whatever12").is_err());
    }

    #[test]
    fn change_password_requires_current() {
        let users = store();
        let u = users.register("a@b.co", "oldpassword").unwrap();
        assert!(
            !users
                .change_password(u.id, "wrong-pass", "newpassword")
                .unwrap()
        );
        assert!(
            users
                .authenticate("a@b.co", "oldpassword")
                .unwrap()
                .is_some()
        );
        assert!(
            users
                .change_password(u.id, "oldpassword", "newpassword")
                .unwrap()
        );
        assert!(
            users
                .authenticate("a@b.co", "newpassword")
                .unwrap()
                .is_some()
        );
        assert!(users.change_password(999, "x", "whatever12").is_err());
    }

    #[test]
    fn set_name_and_email_reset_verification() {
        let users = store();
        let u = users
            .register_with("a@b.co", "password1", "Ana", "user")
            .unwrap();
        users.mark_verified(u.id).unwrap();
        assert!(users.find(u.id).unwrap().unwrap().is_verified());

        users.set_name(u.id, "Ane").unwrap();
        assert_eq!(users.find(u.id).unwrap().unwrap().name, "Ane");

        // Email change lands normalized and unverified.
        users.set_email(u.id, " NEW@B.CO ").unwrap();
        let after = users.find(u.id).unwrap().unwrap();
        assert_eq!(after.email, "new@b.co");
        assert!(!after.is_verified());
        // Setting your own address again is fine; someone else's is not.
        users.set_email(u.id, "new@b.co").unwrap();
        let other = users.register("taken@b.co", "password1").unwrap();
        assert!(users.set_email(u.id, "taken@b.co").is_err());
        assert!(users.set_email(other.id, "not-an-email").is_err());
    }

    fn epoch_of(users: &Users<Db>, id: i64) -> i64 {
        users.credential(id).unwrap().unwrap().epoch
    }

    #[test]
    fn password_writes_advance_the_epoch_and_rehash_does_not() {
        let users = store();
        let u = users.register("ep@b.co", "password1").unwrap();
        assert_eq!(epoch_of(&users, u.id), 0);
        users.set_password(u.id, "password2").unwrap();
        assert_eq!(epoch_of(&users, u.id), 1);
        assert!(
            users
                .change_password(u.id, "password2", "password3")
                .unwrap()
        );
        assert_eq!(epoch_of(&users, u.id), 2);
        users.revoke_sessions(u.id).unwrap();
        assert_eq!(epoch_of(&users, u.id), 3);
        assert!(users.revoke_sessions(999).is_err());
        // A stale compare-and-swap loses and changes nothing.
        assert!(!users.set_password_at(u.id, "password4", 0).unwrap());
        assert!(
            users
                .authenticate("ep@b.co", "password3")
                .unwrap()
                .is_some()
        );
        assert!(users.set_password_at(u.id, "password4", 3).unwrap());
        assert!(
            users
                .authenticate("ep@b.co", "password4")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn migrate_upgrades_a_pre_epoch_table() {
        let db = Db::memory().unwrap();
        db.execute(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL, \
             password_hash TEXT NOT NULL, name TEXT NOT NULL, role TEXT NOT NULL, \
             created_at INTEGER NOT NULL, verified_at INTEGER NOT NULL)",
            &[],
        )
        .unwrap();
        db.execute(
            "INSERT INTO users (email, password_hash, name, role, created_at, verified_at) \
             VALUES ('old@b.co', 'x', '', 'user', 1, 0)",
            &[],
        )
        .unwrap();
        let users = Users::new(db).iterations(1_000);
        users.migrate().unwrap();
        users.migrate().unwrap(); // idempotent
        let old = users.find_by_email("old@b.co").unwrap().unwrap();
        assert_eq!(epoch_of(&users, old.id), 0);
        assert!(users.register("new@b.co", "password1").is_ok());
    }

    #[test]
    fn login_rehashes_weaker_hashes() {
        let users = Users::new(Db::memory().unwrap()).iterations(2_000);
        users.migrate().unwrap();
        let u = users.register("a@b.co", "password1").unwrap();
        // Downgrade the stored hash below the store's work factor.
        let weak = hash_password_with("password1", 1_000).unwrap();
        users
            .backend
            .execute(
                "UPDATE users SET password_hash = ? WHERE id = ?",
                &[Value::Text(weak), Value::Int(u.id)],
            )
            .unwrap();
        assert!(users.authenticate("a@b.co", "password1").unwrap().is_some());
        let upgraded = users.password_hash_of(u.id).unwrap().unwrap();
        assert!(
            upgraded.contains("i=2000"),
            "hash was not upgraded: {upgraded}"
        );
        assert!(users.authenticate("a@b.co", "password1").unwrap().is_some());
        // Rehashing is not a credential change: nothing gets logged out.
        assert_eq!(epoch_of(&users, u.id), 0);
    }

    #[test]
    fn user_json_has_no_hash() {
        let users = store();
        let u = users.register("a@b.co", "password1").unwrap();
        let js = u.to_json().to_string();
        assert!(js.contains("a@b.co"));
        assert!(!js.contains("pbkdf2"));
    }
}
