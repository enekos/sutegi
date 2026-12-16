# Sessions & CSRF

A session lives in an encrypted, authenticated cookie. Sutegi derives a
ChaCha20-Poly1305 key from your session secret. Use at least 32 random bytes
and share the same secret across the replicas that serve a session.

- `Sessions::ttl` controls the lifetime enforced by the server, one day by
  default. Each save seals a new issue time and expiry. Loading an expired
  or invalid cookie returns an empty session.
- `Sessions::max_age` controls browser retention independently. Cookies use
  `HttpOnly`, `SameSite=Lax` and `Secure`. Reserve `.insecure()` for local HTTP.
- [Auth](auth.md) also checks an absolute login expiry, credential generation
  and revocation. Saving a session again cannot extend that login deadline.

When upgrading from pre-0.17 cookies, plan for users to sign in again.
Remember-me tokens and outstanding verification and reset links also expire
on this upgrade.

## Saving and verifying a session

This example uses a temporary key. In an application, construct `Sessions`
once from your configured secret. Propagate errors from `csrf`, `save` and
`cookie_for`. Use `cookie_for` in place of `save` when assembling headers yourself.

```rust
use sutegi::prelude::*;

fn main() -> Result<(), String> {
    let secret = sutegi::crypto::random_bytes(32)?;
    let sessions = Sessions::new(&secret).ttl(3600);
    let mut request = Request {
        method: Method::Get, path: "/cart".into(), query: String::new(),
        version: "HTTP/1.1".into(), headers: vec![], body: vec![], peer: None,
    };
    let mut cart = sessions.load(&request);
    cart.set("last_item", Json::str("sku-42"));
    let token = sessions.csrf(&mut cart)?;
    let response = sessions.save(&cart, Response::new(200))?;
    assert_eq!(response.status, 200);

    // Alternatively, collect the header and simulate the browser's next request.
    let header = sessions.cookie_for(&cart)?;
    let cookie = header.split(';').next().unwrap();
    request.headers.push(("Cookie".into(), cookie.into()));
    let restored = sessions.load(&request);
    assert_eq!(restored.get_str("last_item"), Some("sku-42"));
    assert!(sessions.verify_csrf(&restored, &token));
    Ok(())
}
```

## CSRF protection

For authenticated forms, return the token from `Auth::csrf` to the client and
send it back in `X-CSRF-Token` on mutations. The `require_csrf` guard checks it
against the session. A new login starts a fresh session, so fetch a new token.

```mermaid
sequenceDiagram
  participant B as Browser
  participant E as GET endpoint (Auth::csrf)
  participant G as require_csrf guard
  participant S as Sessions
  B->>E: GET with cookie, if any
  E->>S: Open cookie and check expiry
  E->>S: Get or mint CSRF token and seal session
  E-->>B: Token in body and encrypted session in Set-Cookie
  B->>G: POST with cookie and X-CSRF-Token
  G->>S: Load session and verify CSRF token
  alt token matches
    G-->>G: Run handler
  else missing or wrong
    G-->>B: 419 CSRF token mismatch
  end
```

## Signed tokens

`Sessions::token(purpose, value, ttl_secs)` produces a separate HMAC-signed
token. The holder can read its value. Keep secrets out of it and supply the
same purpose to `verify_token`.
