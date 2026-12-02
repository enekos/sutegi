/// Run one statement inside a client span when the thread's current span is
/// recording. Statements outside a recording span (queue polling, startup
/// migrations) stay untraced instead of each becoming a one-span trace.
#[cfg(feature = "otel")]
pub(crate) fn statement<T>(
    system: &'static str,
    sql: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if !sutegi_otel::is_recording() {
        return f();
    }
    let operation = operation_name(sql);
    let span = sutegi_otel::span(operation)
        .kind(sutegi_otel::SpanKind::Client)
        .attr("db.system.name", system)
        .attr("db.operation.name", operation)
        .attr("db.query.text", sql)
        .start();
    finish(&span, f())
}

#[cfg(not(feature = "otel"))]
#[inline]
pub(crate) fn statement<T>(
    _system: &'static str,
    _sql: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    f()
}

/// [`statement`] for the row writes whose SQL the backend builds itself.
#[cfg(feature = "otel")]
pub(crate) fn write<T>(
    system: &'static str,
    operation: &'static str,
    table: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if !sutegi_otel::is_recording() {
        return f();
    }
    let span = sutegi_otel::span(format!("{operation} {table}"))
        .kind(sutegi_otel::SpanKind::Client)
        .attr("db.system.name", system)
        .attr("db.operation.name", operation)
        .attr("db.collection.name", table)
        .start();
    finish(&span, f())
}

#[cfg(not(feature = "otel"))]
#[inline]
pub(crate) fn write<T>(
    _system: &'static str,
    _operation: &'static str,
    _table: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    f()
}

#[cfg(feature = "otel")]
fn finish<T>(span: &sutegi_otel::Span, result: Result<T, String>) -> Result<T, String> {
    if let Err(e) = &result {
        span.set_error(e);
    }
    result
}

/// The statement's leading keyword (`SELECT`, `INSERT`, `WITH`, ...), or
/// `QUERY` when it does not start with one.
#[cfg(feature = "otel")]
fn operation_name(sql: &str) -> &'static str {
    const KNOWN: [&str; 14] = [
        "SELECT", "INSERT", "UPDATE", "DELETE", "WITH", "CREATE", "ALTER", "DROP", "BEGIN",
        "COMMIT", "ROLLBACK", "PRAGMA", "COPY", "VALUES",
    ];
    let word = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    KNOWN
        .into_iter()
        .find(|k| k.eq_ignore_ascii_case(word))
        .unwrap_or("QUERY")
}

#[cfg(all(test, feature = "otel"))]
mod tests {
    use super::*;

    #[test]
    fn operation_names_are_bounded_keywords() {
        assert_eq!(operation_name("  select * from t"), "SELECT");
        assert_eq!(
            operation_name("WITH x AS (SELECT 1) SELECT * FROM x"),
            "WITH"
        );
        assert_eq!(operation_name("EXPLAIN SELECT 1"), "QUERY");
        assert_eq!(operation_name(""), "QUERY");
    }

    #[test]
    fn statements_nest_under_the_current_span_only() {
        let (_, spans) = sutegi_otel::capture(|| statement("sqlite", "SELECT 1", || Ok(1)));
        assert!(spans.is_empty());
        let (_, spans) = sutegi_otel::capture(|| {
            let _request = sutegi_otel::span("request").start();
            let _ = statement::<()>("sqlite", "DELETE FROM t", || Err("locked".into()));
            write("sqlite", "INSERT", "todos", || Ok(7))
        });
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["DELETE", "INSERT todos", "request"]);
        assert_eq!(spans[0].status, sutegi_otel::Status::Error("locked".into()));
        assert_eq!(
            spans[1].attr("db.collection.name"),
            Some(&sutegi_otel::AttrValue::from("todos"))
        );
    }
}
