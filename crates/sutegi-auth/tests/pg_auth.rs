//! Live integration test: the user system over the Postgres backend. Runs
//! only when `SUTEGI_PG_TEST_URL` is set (same gate as the other suites).

use sutegi_auth::{Tokens, Users};
use sutegi_orm::Backend;
use sutegi_orm::pg::Pg;

/// Tests share one database: serialize them (concurrent `CREATE TABLE IF
/// NOT EXISTS` races on the Postgres catalog).
static PG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn pg() -> Option<Pg> {
    let url = match std::env::var("SUTEGI_PG_TEST_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("skipping: SUTEGI_PG_TEST_URL not set");
            return None;
        }
    };
    Some(Pg::connect(&url, 4).expect("connect to test postgres"))
}

#[test]
fn users_and_tokens_on_postgres() {
    let _serial = PG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pg) = pg() else { return };
    let users = Users::new(pg.clone()).iterations(1_000);
    users.migrate().expect("migrate users");
    users.backend().execute("DELETE FROM users", &[]).unwrap();
    let tokens = Tokens::new(pg);
    tokens.migrate().expect("migrate tokens");

    let u = users
        .register_with("pg-it@example.com", "password1", "IT", "admin")
        .unwrap();
    assert!(u.id > 0);
    assert!(users.register("pg-it@example.com", "password2").is_err()); // unique

    assert_eq!(
        users
            .authenticate("PG-IT@example.com", "password1")
            .unwrap()
            .unwrap()
            .id,
        u.id
    );
    assert!(
        users
            .authenticate("pg-it@example.com", "wrong password")
            .unwrap()
            .is_none()
    );

    let (plain, rec) = tokens.issue(u.id, "agent").unwrap();
    assert_eq!(tokens.verify(&plain).unwrap(), Some(u.id));
    assert!(tokens.revoke(rec.id).unwrap());
    assert_eq!(tokens.verify(&plain).unwrap(), None);

    users.set_password(u.id, "rotated-pass").unwrap();
    assert!(
        users
            .authenticate("pg-it@example.com", "rotated-pass")
            .unwrap()
            .is_some()
    );
    assert!(users.delete(u.id).unwrap());
}

/// The revocation SQL (generation CAS, revoked-session subquery and
/// upsert, remember-me CAS, throttle prune) on the Postgres dialect.
#[test]
fn revocation_on_postgres() {
    use sutegi_auth::{Auth, Remember, Throttle};
    use sutegi_session::Sessions;
    use sutegi_web::{Method, Request, Response};

    let _serial = PG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pg) = pg() else { return };
    let users = Users::new(pg.clone()).iterations(1_000);
    users.migrate().expect("migrate users");
    users.migrate().expect("migrate is idempotent");
    let remember = Remember::new(pg.clone()).insecure();
    remember.migrate().expect("migrate remember");
    remember.migrate().expect("remember migrate is idempotent");
    users
        .backend()
        .execute("DELETE FROM users WHERE email = 'pg-rev@example.com'", &[])
        .unwrap();
    let auth = Auth::new(
        users,
        Sessions::new(b"pg-secret-0123456789abcdef0123456789").insecure(),
    )
    .remember(remember);
    let user = auth
        .users
        .register("pg-rev@example.com", "password1")
        .unwrap();

    let request = |cookie: String| Request {
        method: Method::Get,
        path: "/".into(),
        query: String::new(),
        version: "HTTP/1.1".into(),
        headers: vec![("Cookie".into(), cookie)],
        body: vec![],
        peer: None,
    };
    let pair = |resp: &Response, name: &str| {
        resp.headers
            .iter()
            .filter_map(|(_, v)| v.split(';').next())
            .find(|kv| kv.starts_with(&format!("{name}=")))
            .unwrap()
            .to_string()
    };
    let blank = request(String::new());

    // Single-device logout revokes the session server-side.
    let a = auth.login(&blank, &user, Response::new(200)).unwrap();
    let a_req = request(pair(&a, "sutegi_session"));
    assert_eq!(auth.user_id(&a_req).unwrap(), Some(user.id));
    let _ = auth.logout(&a_req, Response::new(200));
    let _ = auth.logout(&a_req, Response::new(200)); // idempotent upsert
    assert_eq!(auth.user_id(&a_req).unwrap(), None);

    // Remember-me rotates once, then the generation bump kills everything.
    let b = auth
        .login_remembered(&blank, &user, Response::new(200))
        .unwrap();
    let b_req = request(pair(&b, "sutegi_session"));
    let rem_req = request(pair(&b, "sutegi_remember"));
    assert!(auth.identify(&rem_req).unwrap().unwrap().via_remember);
    assert_eq!(auth.user_id(&b_req).unwrap(), Some(user.id));
    auth.logout_everywhere(user.id).unwrap();
    assert_eq!(auth.user_id(&b_req).unwrap(), None);
    assert!(auth.identify(&rem_req).unwrap().is_none());

    let throttle = Throttle::new(pg);
    throttle.migrate().expect("migrate throttle");
    throttle.prune().expect("prune");
    assert!(auth.users.delete(user.id).unwrap());
}
