//! The auth mail flows (feature `mail`): **email verification** and
//! **password reset**, Laravel-defaults style — sensible templates, signed
//! expiring links, no state tables.
//!
//! - Verification links live 24 h, are **bound to the address** they were
//!   mailed to, and flip `users.verified_at` on confirm only while the
//!   account still has that address.
//! - Reset links live 1 h and are **bound to the credential generation and
//!   the address**: any password change, "log out everywhere", or email
//!   change kills every outstanding link, and applying one is a
//!   compare-and-swap — of two concurrent uses, exactly one wins.
//! - A completed reset revokes every session, remember-me token and (with
//!   [`Auth::tokens`](crate::Auth::tokens) attached) API token.
//! - [`AuthMail::send_password_reset`] is enumeration-resistant: known and
//!   unknown addresses do the same lookup, signing and rendering work and
//!   return the same `Ok(())`; delivery failures are logged, never returned.
//!   SMTP latency itself still differs — for strict timing parity, call it
//!   from a background job rather than inline in the request.
//!
//! ```ignore
//! let secret = config.require("LINK_SECRET")?; // >= 32 random bytes
//! let mail = AuthMail::new(mailer, secret.as_bytes(), "https://app.example.com", "MyApp");
//! mail.send_verification(&user)?;                       // on register
//! mail.confirm_email(&auth.users, &token)?;             // GET /verify-email
//! mail.send_password_reset(&auth.users, &email)?;       // POST /forgot-password
//! mail.reset_password(&auth, &token, &new_pw)?;         // POST /reset-password
//! ```

use crate::Auth;
use crate::links::{Links, fingerprint};
use crate::users::{User, Users, normalize_email, now_secs};
use std::sync::Arc;
use sutegi_mail::{Email, Mailer, Theme};
use sutegi_orm::Backend;

const VERIFY_PURPOSE: &str = "verify-email";
const RESET_PURPOSE: &str = "reset-password";

/// The auth mail glue: a [`Mailer`], a link signer, and your app's URLs.
pub struct AuthMail {
    mailer: Arc<Mailer>,
    links: Links,
    base_url: String,
    theme: Theme,
    verify_ttl: i64,
    reset_ttl: i64,
    verify_path: String,
    reset_path: String,
}

impl AuthMail {
    /// `base_url` is your app's public origin (`https://app.example.com`);
    /// links are minted under it. `secret` signs the links — long, random,
    /// configured (rotating it invalidates outstanding links).
    ///
    /// # Panics
    ///
    /// If `secret` is shorter than [`sutegi_session::MIN_SECRET_LEN`] bytes.
    pub fn new(mailer: Arc<Mailer>, secret: &[u8], base_url: &str, app_name: &str) -> AuthMail {
        AuthMail {
            mailer,
            links: Links::new(secret),
            base_url: base_url.trim_end_matches('/').to_string(),
            theme: Theme::new(app_name),
            verify_ttl: 86_400,
            reset_ttl: 3_600,
            verify_path: "/verify-email".to_string(),
            reset_path: "/reset-password".to_string(),
        }
    }

    /// Restyle the emails (colors, logo, footer, layout — see
    /// [`sutegi_mail::Theme`]). The default theme carries the app name.
    pub fn theme(mut self, theme: Theme) -> AuthMail {
        self.theme = theme;
        self
    }

    /// Verification link lifetime (default 24 h).
    pub fn verify_ttl(mut self, secs: i64) -> AuthMail {
        self.verify_ttl = secs;
        self
    }

    /// Reset link lifetime (default 1 h).
    pub fn reset_ttl(mut self, secs: i64) -> AuthMail {
        self.reset_ttl = secs;
        self
    }

    /// The paths the links point at (defaults `/verify-email`,
    /// `/reset-password`); the token rides in `?token=`.
    pub fn paths(mut self, verify: &str, reset: &str) -> AuthMail {
        self.verify_path = verify.to_string();
        self.reset_path = reset.to_string();
        self
    }

    // --- email verification ---

    /// Mail `user` a verification link for their **current** address.
    /// Returns the link (for logs/tests).
    pub fn send_verification(&self, user: &User) -> Result<String, String> {
        let token = self.links.mint(
            VERIFY_PURPOSE,
            user.id,
            now_secs() + self.verify_ttl,
            &fingerprint(&[&user.email]),
        );
        let url = format!("{}{}?token={token}", self.base_url, self.verify_path);
        let hours = self.verify_ttl / 3_600;
        let app = self.theme.app_name.clone();
        self.mailer.send(
            self.theme
                .message()
                .subject(&format!("Verify your email — {app}"))
                .greeting(&format!("Hi{},", greeting(&user.name)))
                .line(&format!(
                    "Confirm your email address for {app} by clicking the button below."
                ))
                .action("Verify email address", &url)
                .note(&format!(
                    "The link is valid for {hours} hour(s). If you didn't create this account, ignore this email."
                ))
                .email()?
                .to(&user.email),
        )?;
        Ok(url)
    }

    /// Confirm a verification token: marks the user verified and returns it.
    /// `Ok(None)` for invalid or expired tokens, and for tokens minted for an
    /// address the account no longer has.
    pub fn confirm_email<B: Backend>(
        &self,
        users: &Users<B>,
        token: &str,
    ) -> Result<Option<User>, String> {
        let Some((uid, bind)) = self.links.verify(VERIFY_PURPOSE, token, now_secs()) else {
            return Ok(None);
        };
        let Some(cred) = users.credential(uid)? else {
            return Ok(None);
        };
        if fingerprint(&[&cred.email]) != bind {
            return Ok(None); // the address changed since the link was mailed
        }
        if !users.mark_verified_if_email(uid, &cred.email)? {
            return Ok(None); // …or changed just now
        }
        users.find(uid)
    }

    // --- password reset ---

    /// Mail a reset link to `email` if an account exists. Always `Ok(())`
    /// whether or not it does, after the same lookup, signing and rendering
    /// work either way; a delivery failure is logged (target `auth`), not
    /// returned — the caller's response must not depend on it. `Err` only
    /// for a failing user store, which says nothing about the address.
    pub fn send_password_reset<B: Backend>(
        &self,
        users: &Users<B>,
        email: &str,
    ) -> Result<(), String> {
        let Ok(email) = normalize_email(email) else {
            return Ok(());
        };
        let account = match users.find_by_email(&email)? {
            Some(user) => users.credential(user.id)?.map(|cred| (user, cred)),
            None => None,
        };
        // Unknown addresses mint and render a decoy for uid 0 (never a real
        // row id), then drop it unsent.
        let (uid, epoch, name) = match &account {
            Some((user, cred)) => (user.id, cred.epoch, user.name.as_str()),
            None => (0, 0, ""),
        };
        let bind = fingerprint(&[&epoch.to_string(), &email]);
        let token = self
            .links
            .mint(RESET_PURPOSE, uid, now_secs() + self.reset_ttl, &bind);
        let url = format!("{}{}?token={token}", self.base_url, self.reset_path);
        let message = self.reset_email(name, &email, &url);
        let (Some(_), Ok(message)) = (account, message) else {
            return Ok(());
        };
        if let Err(e) = self.mailer.send(message) {
            sutegi_log::error!("auth", "password reset mail failed", error = e.as_str());
        }
        Ok(())
    }

    fn reset_email(&self, name: &str, to: &str, url: &str) -> Result<Email, String> {
        let minutes = self.reset_ttl / 60;
        let app = self.theme.app_name.clone();
        Ok(self
            .theme
            .message()
            .subject(&format!("Reset your password — {app}"))
            .greeting(&format!("Hi{},", greeting(name)))
            .line(&format!(
                "We received a request to reset your {app} password."
            ))
            .action("Reset password", url)
            .note(&format!(
                "The link is valid for {minutes} minute(s) and stops working once your password or email address changes. If you didn't ask for this, ignore this email."
            ))
            .email()?
            .to(to))
    }

    /// Apply a reset token: sets the new password, revokes every session,
    /// remember-me token and attached API token, and returns the user.
    /// `Ok(None)` for invalid, expired, already-consumed or superseded tokens
    /// (the credential generation or address moved since minting), and for
    /// the loser of two concurrent uses of one link.
    pub fn reset_password<B: Backend>(
        &self,
        auth: &Auth<B>,
        token: &str,
        new_password: &str,
    ) -> Result<Option<User>, String> {
        let Some((uid, bind)) = self.links.verify(RESET_PURPOSE, token, now_secs()) else {
            return Ok(None);
        };
        let Some(cred) = auth.users.credential(uid)? else {
            return Ok(None);
        };
        if fingerprint(&[&cred.epoch.to_string(), &cred.email]) != bind {
            return Ok(None);
        }
        if !auth.users.set_password_at(uid, new_password, cred.epoch)? {
            return Ok(None); // a concurrent use of this link won
        }
        auth.revoke_after_reset(uid)?;
        auth.users.find(uid)
    }
}

fn greeting(name: &str) -> String {
    if name.is_empty() {
        String::new()
    } else {
        format!(" {name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Remember, Tokens};
    use sutegi_mail::transports::Memory;
    use sutegi_orm::db::Db;
    use sutegi_session::Sessions;
    use sutegi_web::{Request, Response};

    const SECRET: &[u8] = b"link-secret-0123456789abcdef012345";

    fn rig() -> (Auth<Db>, AuthMail, Memory) {
        let db = Db::memory().unwrap();
        let users = Users::new(db.clone()).iterations(1_000);
        users.migrate().unwrap();
        let tokens = Tokens::new(db.clone());
        tokens.migrate().unwrap();
        let remember = Remember::new(db).insecure();
        remember.migrate().unwrap();
        let auth = Auth::new(
            users,
            Sessions::new(b"session-secret-0123456789abcdef0123").insecure(),
        )
        .remember(remember)
        .tokens(tokens);
        let mem = Memory::new();
        let mailer = Arc::new(Mailer::new(mem.clone(), "App <app@example.com>").unwrap());
        let mail = AuthMail::new(mailer, SECRET, "https://app.test/", "TestApp");
        (auth, mail, mem)
    }

    fn token_of(url: &str) -> String {
        url.split_once("token=").unwrap().1.to_string()
    }

    /// The reset link from the last mail sent.
    fn last_link(mem: &Memory) -> String {
        let sent = mem.sent();
        let text = sent.last().unwrap().0.text.clone().unwrap();
        let start = text.find("https://app.test/reset-password?token=").unwrap();
        text[start..]
            .split_whitespace()
            .next()
            .unwrap()
            .trim_end_matches([')', '>', '.'])
            .to_string()
    }

    fn request(cookie: Option<String>) -> Request {
        Request {
            method: sutegi_web::Method::Get,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: cookie
                .map(|c| vec![("Cookie".to_string(), c)])
                .unwrap_or_default(),
            body: vec![],
            peer: None,
        }
    }

    fn cookie_pair(resp: &Response, name: &str) -> String {
        resp.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| v.split(';').next())
            .find(|kv| kv.starts_with(&format!("{name}=")))
            .unwrap()
            .to_string()
    }

    #[test]
    fn verification_flow_end_to_end() {
        let (auth, mail, mem) = rig();
        let users = &auth.users;
        let user = users
            .register_with("v@a.co", "password1", "Vera", "user")
            .unwrap();
        assert!(!user.is_verified());

        let url = mail.send_verification(&user).unwrap();
        assert!(url.starts_with("https://app.test/verify-email?token="));
        assert_eq!(mem.count(), 1);
        let (sent, rendered) = &mem.sent()[0];
        assert_eq!(sent.to[0].email, "v@a.co");
        assert!(sent.subject.contains("TestApp"));
        assert!(rendered.contains("Message-ID"));

        let confirmed = mail.confirm_email(users, &token_of(&url)).unwrap().unwrap();
        assert!(confirmed.is_verified());
        // Idempotent, and garbage tokens are just None.
        assert!(
            mail.confirm_email(users, &token_of(&url))
                .unwrap()
                .is_some()
        );
        assert!(mail.confirm_email(users, "junk").unwrap().is_none());
    }

    #[test]
    fn verification_link_cannot_verify_a_changed_address() {
        let (auth, mail, _mem) = rig();
        let users = &auth.users;
        // Attacker registers with their own inbox and keeps the link…
        let user = users.register("attacker@evil.co", "password1").unwrap();
        let url = mail.send_verification(&user).unwrap();
        // …then switches the account to the victim's address.
        users.set_email(user.id, "victim@corp.com").unwrap();
        assert!(
            mail.confirm_email(users, &token_of(&url))
                .unwrap()
                .is_none()
        );
        assert!(!users.find(user.id).unwrap().unwrap().is_verified());
        // A link mailed to the new address still works.
        let moved = users.find(user.id).unwrap().unwrap();
        let fresh = mail.send_verification(&moved).unwrap();
        assert!(
            mail.confirm_email(users, &token_of(&fresh))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn reset_flow_binds_to_credentials() {
        let (auth, mail, mem) = rig();
        let users = &auth.users;
        users.register("r@a.co", "oldpassword").unwrap();

        mail.send_password_reset(users, "R@a.co").unwrap();
        assert_eq!(mem.count(), 1);
        let token = token_of(&last_link(&mem));

        let reset = mail.reset_password(&auth, &token, "newpassword1").unwrap();
        assert!(reset.is_some());
        assert!(
            users
                .authenticate("r@a.co", "newpassword1")
                .unwrap()
                .is_some()
        );
        assert!(
            users
                .authenticate("r@a.co", "oldpassword")
                .unwrap()
                .is_none()
        );

        // The same link is dead now — the credential generation moved.
        assert!(
            mail.reset_password(&auth, &token, "another-pass1")
                .unwrap()
                .is_none()
        );
        assert!(
            users
                .authenticate("r@a.co", "newpassword1")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn reset_link_dies_on_email_change_and_logout_everywhere() {
        let (auth, mail, mem) = rig();
        let user = auth.users.register("m@a.co", "password1").unwrap();
        mail.send_password_reset(&auth.users, "m@a.co").unwrap();
        let before_move = token_of(&last_link(&mem));
        auth.users.set_email(user.id, "moved@a.co").unwrap();
        assert!(
            mail.reset_password(&auth, &before_move, "password2")
                .unwrap()
                .is_none()
        );

        mail.send_password_reset(&auth.users, "moved@a.co").unwrap();
        let before_logout = token_of(&last_link(&mem));
        auth.logout_everywhere(user.id).unwrap();
        assert!(
            mail.reset_password(&auth, &before_logout, "password2")
                .unwrap()
                .is_none()
        );
        assert!(
            auth.users
                .authenticate("moved@a.co", "password1")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn reset_revokes_sessions_remember_and_api_tokens() {
        let (auth, mail, mem) = rig();
        let user = auth.users.register("t@a.co", "password1").unwrap();
        let login = auth
            .login_remembered(&request(None), &user, Response::new(200))
            .unwrap();
        let session = request(Some(cookie_pair(&login, "sutegi_session")));
        let remembered = request(Some(cookie_pair(&login, crate::REMEMBER_COOKIE)));
        let tokens = auth.tokens.as_ref().unwrap();
        let (api, _) = tokens.issue(user.id, "agent").unwrap();
        assert_eq!(auth.user_id(&session).unwrap(), Some(user.id));
        assert_eq!(tokens.verify(&api).unwrap(), Some(user.id));

        mail.send_password_reset(&auth.users, "t@a.co").unwrap();
        let token = token_of(&last_link(&mem));
        assert!(
            mail.reset_password(&auth, &token, "password2")
                .unwrap()
                .is_some()
        );

        assert_eq!(auth.user_id(&session).unwrap(), None);
        assert!(auth.identify(&remembered).unwrap().is_none());
        assert_eq!(tokens.verify(&api).unwrap(), None);
    }

    #[test]
    fn reset_for_unknown_email_sends_nothing() {
        let (auth, mail, mem) = rig();
        assert_eq!(mail.send_password_reset(&auth.users, "ghost@a.co"), Ok(()));
        assert_eq!(
            mail.send_password_reset(&auth.users, "not an email"),
            Ok(())
        );
        assert_eq!(mem.count(), 0);
    }

    struct Down;

    impl sutegi_mail::Transport for Down {
        fn send(&self, _: &Email, _: &str, _: &str) -> Result<String, String> {
            Err("smtp: connection refused to relay.internal:25".to_string())
        }
    }

    #[test]
    fn reset_mail_failure_is_logged_not_returned() {
        let (auth, _, _) = rig();
        auth.users.register("k@a.co", "password1").unwrap();
        let mail = AuthMail::new(
            Arc::new(Mailer::new(Down, "App <app@example.com>").unwrap()),
            SECRET,
            "https://app.test",
            "TestApp",
        );
        // Known and unknown addresses answer identically even when SMTP is
        // down — the failure only reaches the log.
        let (known, logs) = sutegi_log::capture(|| mail.send_password_reset(&auth.users, "k@a.co"));
        assert_eq!(known, Ok(()));
        assert!(logs.iter().any(|r| r.target == "auth"));
        assert_eq!(mail.send_password_reset(&auth.users, "ghost@a.co"), Ok(()));
    }

    #[test]
    fn expired_links_are_rejected() {
        let (auth, mail, _mem) = rig();
        let user = auth.users.register("e@a.co", "password1").unwrap();
        let mail = AuthMail {
            verify_ttl: -10, // already expired at mint time
            ..mail
        };
        let url = mail.send_verification(&user).unwrap();
        assert!(
            mail.confirm_email(&auth.users, &token_of(&url))
                .unwrap()
                .is_none()
        );
        assert!(!auth.users.find(user.id).unwrap().unwrap().is_verified());
    }

    #[test]
    fn templates_are_multipart_with_link() {
        let (auth, mail, mem) = rig();
        let user = auth
            .users
            .register_with("t@a.co", "password1", "Toni", "user")
            .unwrap();
        let url = mail.send_verification(&user).unwrap();
        let (email, _) = &mem.sent()[0];
        assert!(email.text.as_ref().unwrap().contains(&url));
        assert!(email.html.as_ref().unwrap().contains(&url));
        assert!(email.text.as_ref().unwrap().contains("Hi Toni"));
    }
}
