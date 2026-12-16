# Authentication

`Users` registers and authenticates users. `Auth` issues [encrypted session
cookies](sessions.md). `Tokens` manages bearer tokens for agents. The guards
attach to route groups.

The example uses a temporary SQLite database and a fresh secret so it can
run offline. In production, use a persistent database and supply the same
random session secret to every replica.

```rust
use std::sync::Arc;
use sutegi::auth::login_key;
use sutegi::prelude::*;

fn main() -> Result<(), String> {
    let db = Db::memory()?;
    let secret = sutegi::crypto::random_bytes(32)?;
    let users = Users::new(db.clone());
    users.migrate()?;
    let tokens = Arc::new(Tokens::new(db.clone()));
    tokens.migrate()?;
    let remember = Remember::new(db.clone());
    remember.migrate()?;
    let throttle = Throttle::new(db.clone());
    throttle.migrate()?;
    let accounts = Throttle::new(db).max(20);

    let auth = Arc::new(Auth::new(users, Sessions::new(&secret))
        .remember(remember)
        .tokens(Tokens::clone(&tokens)));
    let login = auth.clone();
    let me = auth.clone();

    let _service = App::new("app")
        .post("/login", "Log in", move |c| {
            let body = c.json()?;
            let email = body.get("email").and_then(Json::as_str).unwrap_or("");
            let password = body.get("password").and_then(Json::as_str).unwrap_or("");
            let ip = c.req.peer_ip().unwrap_or_default();
            let client = login_key(email, Some(&ip));
            let account = login_key(email, None);
            for (limit, key) in [(&throttle, &client), (&accounts, &account)] {
                if let Some(retry) = limit.attempt(key)? {
                    return Ok(json(429, &Json::obj(vec![("retry_after", Json::int(retry))])));
                }
            }
            let Some(user) = login.users.authenticate(email, password)? else {
                return Err(Error::unauthorized("bad credentials"));
            };
            throttle.clear(&client)?;
            accounts.clear(&account)?;
            let response = json(200, &user.to_json());
            Ok::<_, Error>(if body.get("remember").and_then(Json::as_bool) == Some(true) {
                login.login_remembered(c.req, &user, response)?
            } else {
                login.login(c.req, &user, response)?
            })
        })
        .get("/me", "Current user", move |c| match me.identify(c.req)? {
            Some(id) => Ok::<_, Error>(id.attach(json(200, &id.user.to_json()))),
            None => Err(Error::unauthorized("unauthenticated")),
        })
        .group("/admin", vec![mw(require_role(auth.clone(), "admin")),
                              mw(require_verified(auth.clone())),
                              mw(require_csrf(auth))], |g| g.get("/status", "Admin", |_| "ok"))
        .group("/api", vec![mw(require_token(tokens))], |g| g.get("/status", "Agent", |_| "ok"))
        .service();
    Ok(())
}
```

```mermaid
sequenceDiagram
  participant C as Client
  participant H as POST /login handler
  participant T as Throttle
  participant U as Users
  participant A as Auth
  C->>H: email and password
  H->>T: attempt(client key), then attempt(account key)
  alt over the limit
    H-->>C: 429 with retry_after
  else under the limit
    H->>U: authenticate(email, password)
    Note over U: PBKDF2 verify, a decoy hash for unknown emails, rehash if iterations are stale
    alt no match
      Note over T: The attempts already count
      H-->>C: 401 bad credentials
    else match
      H->>T: clear both keys
      H->>A: login or login_remembered
      Note over A: New session ID, expiry and credential generation
      A-->>C: Encrypted session and optional remember cookie
    end
  end
```

*Login checks the throttle and password before issuing a session. The user can also request a remember cookie.*

## What the production pieces do

- **Remember me** — the server stores a hash of the validator, checks the credential generation and enforces a 30-day default lifetime. Rotation allows 30 seconds for concurrent requests to finish with the previous validator.
- **Revocable sessions** — sessions carry the user’s credential generation and a per-login id. A password change or reset, or `logout_everywhere`, advances the generation and kills every session and remember token; `logout` revokes the presented session server-side, so a copied cookie dies with it. A reset also revokes API tokens when a token store is attached.
- **Bound links** — verification links bind to the address they were mailed to; reset links bind to the generation and address and apply as a compare-and-swap, so exactly one of two concurrent uses wins.
- **Login throttling** — `Throttle::attempt` increments and checks each counter atomically. The example limits each client to five attempts and each account to twenty per minute. All pods share the database counters.
- **CSRF** — `require_csrf` checks `X-CSRF-Token` on mutations (419 on mismatch). Reads and `stg_` bearer requests with an empty session are exempt. Use `require_token` to authenticate API calls.
- **Auto-rehash at login** — a verified password whose stored iteration count is below the store’s is transparently re-hashed (best-effort; a rehash failure never fails a valid login). Raise the work factor once and the fleet upgrades itself credential-by-credential.
- **Guards** — `require_auth`, `require_role`, `require_verified`, `require_csrf`, `require_token`. `Auth::identify` is the revival point (session-or-remember) and its `Identified::attach` sets the fresh cookies, because sutegi middleware cannot set cookies on pass-through.
- **API tokens** — issuance returns the plaintext once. The server stores its SHA-256 hash and records `last_used_at` after verification. Use `issue_expiring` to set a deadline. Logout preserves API tokens.
- **Profile operations** — `change_password` (verifies the current one first), `set_name`, and `set_email` (normalizes, checks uniqueness, and resets `verified_at` so the new address must re-verify).

Unknown emails also trigger PBKDF2 work. See the [limits of timing assurance](crypto.md#timing-assurance).

```mermaid
flowchart TD
  R["Auth::identify(req)"] --> S{"Valid cookie with live session and login?"}
  S -->|"yes"| B{"Current credential generation and live session ID?"}
  B -->|"yes"| OK["user from the session, no new cookies"]
  B -->|"no"| RC
  S -->|"no"| RC{"remember store and remember cookie present?"}
  RC -->|"no"| ANON["anonymous (None)"]
  RC -->|"yes"| SEL{"selector row exists?"}
  SEL -->|"no"| ANON
  SEL -->|"yes"| VAL{"Valid, unexpired token for current credential generation?"}
  VAL -->|"no"| ANON
  VAL -->|"yes"| ROT["rotate the validator, mint a fresh session"]
  ROT --> ATT["Identified::attach sets both cookies"]
```

*How Auth::identify resolves a request: a live session, else a remember-me revival that rotates the token, else anonymous.*

> [!TIP]
> **Verification & reset**
>
> The `auth-mail` feature adds `AuthMail` for email verification and password
> resets. Verification links bind to the email address. Reset links also bind
> to the credential generation, which changes when the password changes.
> Attach the token store with `Auth::tokens` so resets revoke API tokens too.
