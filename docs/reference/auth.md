<!-- Generated from landing/src/Docs.svelte. Run: cd landing && pnpm docs:export -->

[← File storage](storage.md) · [Documentation index](../README.md) · [Crypto primitives →](crypto.md)

# Authentication

The `auth` feature is a complete user system over either backend — everything Laravel’s auth scaffolding does, with no third-party dependency. `Users` handles registration and authentication with PBKDF2-HMAC-SHA256 passwords (600k iterations by default, per OWASP; the hash never leaves the store). `Auth` issues signed-cookie logins. `Tokens` mints `stg_` bearer tokens for agents. The guards are just middleware you attach to a group.

```rust
use std::sync::Arc;

let users = Users::new(db.clone());       // PBKDF2-HMAC-SHA256, 600k iters (OWASP)
users.migrate()?;
let tokens = Arc::new(Tokens::new(db.clone()));
tokens.migrate()?;

let auth = Arc::new(
    Auth::new(users, Sessions::new(secret.as_bytes()))   // .insecure() for local http://
        .remember(Remember::new(db.clone())),            // selector/validator cookies
);
let throttle = Throttle::new(db.clone());                // 5 attempts / 60s by default

App::new("app")
    .state(auth.clone())
    .post("/login", "Log in", move |c| {
        let key = format!("login:{}|{}", email, c.req.peer.as_deref().unwrap_or(""));
        if let Some(retry_after) = throttle.too_many(&key)? {
            return Err(Error::new(429, "too many attempts").with_fields(
                Json::obj(vec![("retry_after", Json::Int(retry_after))])));
        }
        match auth.users.authenticate(email, password)? {
            Some(u) => { throttle.clear(&key)?;
                         Ok::<_, Error>(auth.login_remembered(c.req, &u, json(200, &u.to_json()))?) }
            None => { throttle.hit(&key)?; Err(Error::unauthorized("bad credentials")) }
        }
    })
    // identify() = session-or-remember revival; attach() sets the fresh cookies.
    .get("/me", "Current user", move |c| match auth_me.identify(c.req)? {
        Some(id) => Ok::<_, Error>(id.attach(json(200, &id.user.to_json()))),
        None => Err(Error::unauthorized("unauthenticated")),
    })
    // Guards are just middleware:
    .group("/admin", vec![mw(require_role(auth.clone(), "admin")),
                          mw(require_verified(auth.clone())),
                          mw(require_csrf(auth.clone()))], |g| { /* … */ })
    .group("/api", vec![mw(require_token(tokens.clone()))], |g| { /* stg_ bearer tokens */ })
    .serve()
```

```mermaid
sequenceDiagram
  participant C as Client
  participant H as POST /login handler
  participant T as Throttle
  participant U as Users
  participant A as Auth
  C->>H: email and password
  H->>T: too_many(login key)
  alt over the limit
    H-->>C: 429 with retry_after
  else under the limit
    H->>U: authenticate(email, password)
    Note over U: PBKDF2 verify, a decoy hash for unknown emails, rehash if iterations are stale
    alt no match
      H->>T: hit(key)
      H-->>C: 401 bad credentials
    else match
      H->>T: clear(key)
      H->>A: login_remembered(req, user, resp)
      Note over A: fresh session with uid, exp and a password-hash fingerprint, pre-login data and CSRF dropped
      A-->>C: Set-Cookie session and Set-Cookie remember (selector.validator)
    end
  end
```

*Login: throttle, verify the password, then mint a fresh session and a remember cookie.*

## What the production pieces do

- **Remember me** — selector/validator cookies where only the validator’s SHA-256 is stored, the validator *rotates on every use* (a stolen-then-replayed copy revokes the row, surfacing the theft), tokens are bound to the user’s credential generation at mint, and server-side expiry (default 30 days) ignores whatever the client claims. Rotation is a compare-and-swap; the just-rotated validator keeps working for 30 s so parallel tabs are not mistaken for theft.
- **Revocable sessions** — sessions carry the user’s credential generation and a per-login id. A password change or reset, or `logout_everywhere`, advances the generation and kills every session and remember token; `logout` revokes the presented session server-side, so a copied cookie dies with it. A reset also revokes API tokens when a token store is attached.
- **Bound links** — verification links bind to the address they were mailed to; reset links bind to the generation and address and apply as a compare-and-swap, so exactly one of two concurrent uses wins.
- **Login throttling** — a DB-backed fixed window (default 5 attempts / 60 s, keyed however you like; the convention is `login:<email>|<ip>`), so every pod counts the same attempts.
- **CSRF** — a token minted inside the signed session and compared in constant time; the `require_csrf` guard enforces `X-CSRF-Token` on mutating methods (419, Laravel’s “Page Expired”) while passing reads and `Authorization`-header callers.
- **Auto-rehash at login** — a verified password whose stored iteration count is below the store’s is transparently re-hashed (best-effort; a rehash failure never fails a valid login). Raise the work factor once and the fleet upgrades itself credential-by-credential.
- **Guards** — `require_auth`, `require_role`, `require_verified`, `require_csrf`, `require_token`. `Auth::identify` is the revival point (session-or-remember) and its `Identified::attach` sets the fresh cookies, because sutegi middleware cannot set cookies on pass-through.
- **API tokens** — the agent door. Plaintext shown once, only the SHA-256 stored; `issue_expiring` adds a deadline, every successful verify stamps `last_used_at`, and tokens survive logout.
- **Profile operations** — `change_password` (verifies the current one first), `set_name`, and `set_email` (normalizes, checks uniqueness, and resets `verified_at` so the new address must re-verify).

Unknown emails burn the same PBKDF2 time as wrong passwords, so the endpoint does not become a user enumeration oracle.

```mermaid
flowchart TD
  R["Auth::identify(req)"] --> S{"session HMAC valid and exp in the future?"}
  S -->|"yes"| B{"fingerprint matches the current password hash?"}
  B -->|"yes"| OK["user from the session, no new cookies"]
  B -->|"no"| RC
  S -->|"no"| RC{"remember store and remember cookie present?"}
  RC -->|"no"| ANON["anonymous (None)"]
  RC -->|"yes"| SEL{"selector row exists?"}
  SEL -->|"no"| ANON
  SEL -->|"yes"| VAL{"validator SHA-256 matches, unexpired, bound to the current password hash?"}
  VAL -->|"no"| DEL["delete the row, anonymous"]
  VAL -->|"yes"| ROT["rotate the validator, mint a fresh session"]
  ROT --> ATT["Identified::attach sets both cookies"]
```

*How Auth::identify resolves a request: a live session, else a remember-me revival that rotates the token, else anonymous.*

> [!TIP]
> **Verification & reset**
>
> Add the `auth-mail` feature and `AuthMail` for email verification and password-reset flows: built-in text+HTML templates, signed expiring links (24 h / 1 h), no state tables. Reset tokens are enumeration-safe (an unknown email is a silent `Ok`) and bound to the current password hash — the moment the password changes, every outstanding link dies, which makes them single-use without storing anything.

---

[← File storage](storage.md) · [Documentation index](../README.md) · [Crypto primitives →](crypto.md)
