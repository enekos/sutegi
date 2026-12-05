//! Route-model binding error mapping: a database failure is a logged,
//! redacted 500 — the SQL error never reaches the client.
//!
//! Requires `derive` (⇒ `orm`) and the runnable `sqlite` backend.
#![cfg(all(feature = "derive", feature = "sqlite"))]

use sutegi::prelude::*;

#[derive(Model, Default)]
#[expect(dead_code, reason = "only the lookup error path is exercised")]
struct Secret {
    #[model(primary)]
    id: i64,
    name: String,
}

fn body(resp: &Response) -> String {
    match &resp.body {
        sutegi_web::Body::Full(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    }
}

#[test]
fn a_database_error_is_a_redacted_500() {
    // No table created: the lookup fails inside SQLite.
    let db = Db::memory().unwrap();
    let mut params = sutegi_web::Params::new();
    params.insert("id".into(), "1".into());
    let Err(resp) = sutegi::binding::model::<Secret, _>(&db, &params, "id") else {
        panic!("the lookup must fail");
    };
    assert_eq!(resp.status, 500);
    let text = body(&resp);
    assert!(!text.contains("secret"), "{text}");
    assert_eq!(text, r#"{"error":"internal error"}"#);

    let missing = sutegi_web::Params::new();
    let Err(resp) = sutegi::binding::model::<Secret, _>(&db, &missing, "id") else {
        panic!("no id is a 404");
    };
    assert_eq!(resp.status, 404);
}
