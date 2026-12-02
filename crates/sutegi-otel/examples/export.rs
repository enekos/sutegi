//! Send one small trace to the collector named by the standard `OTEL_*`
//! variables, to check an endpoint end to end:
//!
//! ```sh
//! OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 cargo run -p sutegi-otel --example export
//! ```

use std::time::Duration;

use sutegi_otel::{SpanKind, install_from_env, span};

fn main() -> Result<(), String> {
    let Some(provider) = install_from_env("sutegi-otel-example")? else {
        return Err("OTEL_SDK_DISABLED is set".into());
    };
    {
        let request = span("GET /orders/:id")
            .kind(SpanKind::Server)
            .attr("http.request.method", "GET")
            .attr("http.route", "/orders/:id")
            .start();
        {
            let query = span("SELECT")
                .kind(SpanKind::Client)
                .attr("db.system.name", "sqlite")
                .attr("db.query.text", "SELECT * FROM orders WHERE id = ?")
                .start();
            query.add_event("cache miss");
        }
        request.set_attr("http.response.status_code", 200);
        println!(
            "trace {}",
            request
                .context()
                .map_or_else(String::new, |c| c.trace_id.to_string())
        );
    }
    let flushed = provider.flush(Duration::from_secs(10));
    let stats = sutegi_otel::stats();
    println!(
        "flushed={flushed} exported={} failed={}",
        stats.exported, stats.failed
    );
    if stats.exported == 0 {
        return Err("the collector did not accept the batch".into());
    }
    Ok(())
}
