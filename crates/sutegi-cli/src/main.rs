//! The `sutegi` CLI — scaffold and introspect sutegi apps.
//!
//! Scaffolding follows rigid, predictable conventions on purpose: a model is
//! always `crates or src/models/<snake>.rs` with the same struct/impl shape, a
//! route file always exposes a `register(app: App) -> App`. That predictability
//! is the "heuristic" payload — an LLM can generate or extend a sutegi app
//! correctly with almost no context, because there is exactly one right shape.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::ExitCode;

use sutegi_json::Json;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("help");

    let result = match cmd {
        "new" => cmd_new(args.iter().skip(1).find(|a| !a.starts_with("--"))),
        "make:model" => cmd_make_model(args.get(1)),
        "make:route" => cmd_make_route(args.get(1)),
        "introspect" => cmd_introspect(args.get(1)),
        "repl" => cmd_repl(args.get(1)),
        "pgext" => cmd_pgext(&args[1..]),
        "version" | "--version" | "-V" => {
            println!("sutegi {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("unknown command '{}'\n", other);
            print_help();
            return ExitCode::FAILURE;
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn print_help() {
    println!(
        r#"sutegi {ver} — the forge

USAGE:
    sutegi <command> [args]

COMMANDS:
    new <name>            Scaffold a new sutegi application (a cargo package
                          name: letters, digits, '_' and '-')
    make:model <Name>     Generate a model under src/models/ (Name: a Rust
                          identifier, [A-Za-z][A-Za-z0-9_]*)
    make:route <name>     Generate a route module under src/routes/ (same rule)
    introspect [url]      Fetch and pretty-print a running app's /__introspect
                          (default url: http://127.0.0.1:8080/__introspect;
                          plain http only — no TLS client is built in)
    repl [addr]           Interactive REPL against a running app's HTTP surface
                          (default addr: 127.0.0.1:8080)

ENVIRONMENT:
    SUTEGI_TOKEN          Bearer token sent by `introspect` and `repl` (kept
                          out of argv so it never shows in `ps`)
    pgext new <dir> [--path <sutegi checkout>]
                          Scaffold a PostgreSQL extension crate
    pgext build [dir] [--pg-config <path>] [--debug]
                          Build the extension in dir (default .) with PGXS
    pgext install [dir] [--pg-config <path>] [--debug]
                          Build, then install it into that PostgreSQL
    version               Print the version
    help                  Show this help
"#,
        ver = env!("CARGO_PKG_VERSION")
    );
}

// ---- pgext ----------------------------------------------------------------

fn flag_value<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a String>, String> {
    match args.iter().position(|a| a == flag) {
        Some(i) => args
            .get(i + 1)
            .map(Some)
            .ok_or_else(|| format!("{flag} needs a value")),
        None => Ok(None),
    }
}

fn positional(args: &[String]) -> Option<&String> {
    let mut skip = false;
    args.iter().find(|a| {
        if skip {
            skip = false;
            return false;
        }
        if matches!(a.as_str(), "--path" | "--pg-config") {
            skip = true;
            return false;
        }
        !a.starts_with("--")
    })
}

fn cmd_pgext(args: &[String]) -> Result<(), String> {
    use sutegi_pgext::build;

    const USAGE: &str = "usage: sutegi pgext <new|build|install> ...";
    let sub = args.first().ok_or(USAGE)?;
    let rest = &args[1..];
    match sub.as_str() {
        "new" => {
            let dir = positional(rest)
                .ok_or("usage: sutegi pgext new <dir> [--path <sutegi checkout>]")?;
            let dep = match flag_value(rest, "--path")? {
                Some(p) => build::Dependency::Path(
                    Path::new(p)
                        .canonicalize()
                        .map_err(|e| format!("{p}: {e}"))?,
                ),
                None => build::Dependency::Git,
            };
            let name = build::new_project(Path::new(dir), &dep)?;
            println!("created PostgreSQL extension '{name}'");
            println!("  sutegi pgext install {dir}");
            println!("  psql -c 'CREATE EXTENSION {name}' -c \"SELECT hello('world')\"");
            Ok(())
        }
        "build" | "install" => {
            let pg_config = match flag_value(rest, "--pg-config")? {
                Some(p) => p.clone(),
                None => std::env::var("PG_CONFIG").unwrap_or_else(|_| "pg_config".into()),
            };
            let opts = build::Options {
                dir: positional(rest).map_or_else(|| ".".into(), Into::into),
                pg_config,
                release: !rest.iter().any(|a| a == "--debug"),
                install: sub == "install",
            };
            let built = build::build(&opts)?;
            println!(
                "{} {} {}: {} function(s) in {}",
                if opts.install { "installed" } else { "built" },
                built.name,
                built.version,
                built.functions.len(),
                built.work_dir.display()
            );
            Ok(())
        }
        other => Err(format!("unknown pgext command '{other}'\n{USAGE}")),
    }
}

// ---- new ------------------------------------------------------------------

fn cmd_new(name: Option<&String>) -> Result<(), String> {
    let name = crate_name(name.ok_or("usage: sutegi new <name>")?)?;
    let root = Path::new(name);
    if root.exists() {
        return Err(format!("'{}' already exists", name));
    }
    write_file(&root.join("Cargo.toml"), &new_cargo_toml(name))?;
    write_file(&root.join("src/main.rs"), NEW_MAIN_RS)?;
    write_file(&root.join("src/models/.keep"), "")?;
    write_file(&root.join("src/routes/.keep"), "")?;
    write_file(&root.join(".gitignore"), "/target\n")?;
    println!("created sutegi app '{}'", name);
    println!("  cd {} && cargo run", name);
    Ok(())
}

fn new_cargo_toml(name: &str) -> String {
    format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"

[dependencies]
sutegi = {{ git = "https://github.com/enekos/sutegi" }}
"#
    )
}

const NEW_MAIN_RS: &str = r#"use sutegi::prelude::*;

fn main() -> std::io::Result<()> {
    // Handlers take one `Ctx` and return anything `IntoResponse`.
    // `serve()` reads HOST/PORT/WORKERS (or argv[1]) and drains on SIGTERM.
    App::new("my-app")
        .get("/", "Health check", |_| "sutegi up")
        .serve()
}
"#;

// ---- make:model -----------------------------------------------------------

fn cmd_make_model(name: Option<&String>) -> Result<(), String> {
    let name = name.ok_or("usage: sutegi make:model <Name>")?;
    let pascal = to_pascal(rust_ident(name)?);
    let snake = module_name(&pascal)?;
    let table = pluralize(&snake);
    let path = Path::new("src/models").join(format!("{}.rs", snake));
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    write_file(&path, &model_template(&pascal, &table))?;
    println!("created model {} -> {}", pascal, path.display());
    Ok(())
}

fn model_template(pascal: &str, table: &str) -> String {
    format!(
        r#"use sutegi::prelude::*;

/// The `{table}` table. `#[derive(Model)]` generates the schema, `FromRow`
/// hydration, `save()`, `to_json()`, and `from_input()`. Add `#[derive(Validate)]`
/// with `#[validate(...)]` field attributes for `Ctx::validated::<{pascal}>()`.
#[derive(Model)]
#[model(table = "{table}")]
pub struct {pascal} {{
    #[model(primary)]
    pub id: i64,
    // sutegi convention: add fields below, then `.register_model({pascal}::schema())`
    // in main() so the model shows up in /__introspect.
}}
"#
    )
}

// ---- make:route -----------------------------------------------------------

fn cmd_make_route(name: Option<&String>) -> Result<(), String> {
    let name = name.ok_or("usage: sutegi make:route <name>")?;
    let snake = module_name(&to_pascal(rust_ident(name)?))?;
    let path = Path::new("src/routes").join(format!("{}.rs", snake));
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    write_file(&path, &route_template(&snake))?;
    println!("created route module {} -> {}", snake, path.display());
    Ok(())
}

fn route_template(snake: &str) -> String {
    format!(
        r#"use sutegi::prelude::*;

/// sutegi convention: every route module exposes `register`, called from main()
/// as `let app = {snake}::register(app);`. Keeps wiring uniform and agent-legible.
pub fn register(app: App) -> App {{
    app.get("/{snake}", "Describe what /{snake} does", |_c| "{snake} ok")
}}
"#
    )
}

// ---- repl -------------------------------------------------------------------

/// Attach the tinker REPL to a running app — remote mode drives the app's
/// public HTTP surface (introspection, routes, tools), no source access needed.
fn cmd_repl(addr: Option<&String>) -> Result<(), String> {
    let default = "127.0.0.1:8080".to_string();
    let addr = addr.unwrap_or(&default);
    let mut repl = sutegi_repl::Repl::connect(addr)?;
    if let Some(token) = token_from_env()? {
        repl = repl.bearer(&token)?;
    }
    repl.run().map_err(|e| e.to_string())
}

/// `SUTEGI_TOKEN`, if set and non-empty.
fn token_from_env() -> Result<Option<String>, String> {
    match std::env::var("SUTEGI_TOKEN") {
        Ok(t) if !t.trim().is_empty() => Ok(Some(t.trim().to_string())),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(format!("SUTEGI_TOKEN: {e}")),
    }
}

// ---- introspect (tiny HTTP client) ----------------------------------------

fn cmd_introspect(url: Option<&String>) -> Result<(), String> {
    let default = "http://127.0.0.1:8080/__introspect".to_string();
    let url = url.unwrap_or(&default);
    let target = HttpUrl::parse(url)?;
    let token = token_from_env()?;
    let body = http_get(&target, token.as_deref()).map_err(|e| format!("request failed: {}", e))?;
    match Json::parse(&body) {
        Ok(j) => {
            println!("{}", j.to_pretty());
            Ok(())
        }
        // If it isn't JSON, show whatever came back so the user can debug.
        Err(_) => {
            println!("{}", body);
            Ok(())
        }
    }
}

/// Cap on an introspection response. A manifest is kilobytes; anything near
/// this is not one.
const MAX_INTROSPECT_BYTES: u64 = 16 * 1024 * 1024;

/// An `http://host[:port][/path]` URL (the scheme may be omitted), parsed
/// strictly: an unknown scheme, a bad port or stray whitespace is an error,
/// never a silent fallback to port 80.
#[derive(Debug, PartialEq, Eq)]
struct HttpUrl {
    host: String,
    port: u16,
    path: String,
}

impl HttpUrl {
    fn parse(url: &str) -> Result<HttpUrl, String> {
        if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(format!(
                "url contains whitespace or control characters: {url:?}"
            ));
        }
        let rest = match url.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
            Some((scheme, _)) if scheme.eq_ignore_ascii_case("https") => {
                return Err(format!(
                    "{url}: https is not supported — the sutegi CLI has no TLS client. \
                     Use the app's plain-http port, or `curl {url}`"
                ));
            }
            Some((scheme, _)) => return Err(format!("{url}: unsupported scheme '{scheme}'")),
            None => url,
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.contains('@') {
            return Err(format!("{url}: credentials in the url are not supported"));
        }
        let (host, port) = match authority.rsplit_once(':') {
            // `[::1]` alone has colons but no port.
            Some((h, p)) if !p.contains(']') => {
                let port = p
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p != 0)
                    .ok_or_else(|| format!("{url}: bad port '{p}'"))?;
                (h, port)
            }
            _ => (authority, 80),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(format!("{url}: no host"));
        }
        Ok(HttpUrl {
            host: host.to_string(),
            port,
            path: path.to_string(),
        })
    }
}

/// A bare-minimum HTTP/1.1 GET client (std only), enough to read an
/// introspection endpoint. The response is bounded.
fn http_get(url: &HttpUrl, token: Option<&str>) -> io::Result<String> {
    let mut stream = TcpStream::connect((url.host.as_str(), url.port))?;
    let auth = match token {
        Some(t) if t.bytes().any(|b| b < 0x20 || b == 0x7f) => {
            return Err(io::Error::other("SUTEGI_TOKEN contains control characters"));
        }
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\n{auth}\r\n",
        url.path, url.host
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream
        .take(MAX_INTROSPECT_BYTES + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_INTROSPECT_BYTES {
        return Err(io::Error::other(format!(
            "response exceeds {MAX_INTROSPECT_BYTES} bytes"
        )));
    }
    let raw = String::from_utf8_lossy(&raw);
    Ok(match raw.split_once("\r\n\r\n") {
        Some((_headers, body)) => body.to_string(),
        None => raw.into_owned(),
    })
}

// ---- naming helpers (the convention engine) -------------------------------

/// Longest name a scaffolder accepts.
const MAX_NAME: usize = 64;

/// Rust's strict and reserved keywords: not usable as a module or package
/// name.
const KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// A model or route name: `[A-Za-z][A-Za-z0-9_]*`. It becomes a Rust type, a
/// module, a file name and a URL path in generated code, so nothing that
/// could escape a string literal or a directory gets through.
fn rust_ident(name: &str) -> Result<&str, String> {
    let mut bytes = name.bytes();
    let ok = name.len() <= MAX_NAME
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !ok {
        return Err(format!(
            "invalid name {name:?}: use a Rust identifier, [A-Za-z][A-Za-z0-9_]* \
             (at most {MAX_NAME} characters)"
        ));
    }
    Ok(name)
}

/// The snake-case module name for `pascal`, refusing a Rust keyword (it
/// would not compile as `mod <name>;`).
fn module_name(pascal: &str) -> Result<String, String> {
    let snake = to_snake(pascal);
    if KEYWORDS.contains(&snake.as_str()) {
        return Err(format!("'{snake}' is a Rust keyword; pick another name"));
    }
    Ok(snake)
}

/// A cargo package name, which `new` also uses as the directory: ASCII
/// letters, digits, `_` and `-`, starting with a letter, not a keyword.
fn crate_name(name: &str) -> Result<&str, String> {
    let mut bytes = name.bytes();
    let ok = name.len() <= MAX_NAME
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !ok || KEYWORDS.contains(&name) {
        return Err(format!(
            "invalid package name {name:?}: letters, digits, '_' and '-', starting \
             with a letter, not a Rust keyword (at most {MAX_NAME} characters)"
        ));
    }
    Ok(name)
}

fn to_pascal(s: &str) -> String {
    s.split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                }
                None => String::new(),
            }
        })
        .collect()
}

fn to_snake(pascal: &str) -> String {
    let mut out = String::new();
    for (i, c) in pascal.chars().enumerate() {
        if c.is_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Naive English pluralization — enough for table-name conventions.
fn pluralize(word: &str) -> String {
    if word.ends_with('s') {
        word.to_string()
    } else if let Some(stem) = word.strip_suffix('y') {
        format!("{}ies", stem)
    } else {
        format!("{}s", word)
    }
}

fn write_file(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
    }
    std::fs::write(path, contents).map_err(|e| format!("{}: {}", path.display(), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pascal_case_from_varied_separators() {
        assert_eq!(to_pascal("blog_post"), "BlogPost");
        assert_eq!(to_pascal("blog-post"), "BlogPost");
        assert_eq!(to_pascal("blog post"), "BlogPost");
        assert_eq!(to_pascal("USER"), "User"); // mixed case is normalized
        assert_eq!(to_pascal("user"), "User");
    }

    #[test]
    fn snake_case_from_pascal() {
        assert_eq!(to_snake("BlogPost"), "blog_post");
        assert_eq!(to_snake("User"), "user");
        assert_eq!(to_snake("HTTPServer"), "h_t_t_p_server"); // naive, but predictable
    }

    #[test]
    fn pluralize_follows_simple_english_rules() {
        assert_eq!(pluralize("user"), "users");
        assert_eq!(pluralize("category"), "categories"); // y → ies
        assert_eq!(pluralize("posts"), "posts"); // already plural, unchanged
    }

    #[test]
    fn make_model_name_pipeline_is_consistent() {
        // The convention chain a user relies on: Name → Pascal → snake → table.
        let pascal = to_pascal("blog_post");
        let snake = to_snake(&pascal);
        let table = pluralize(&snake);
        assert_eq!(
            (pascal.as_str(), snake.as_str(), table.as_str()),
            ("BlogPost", "blog_post", "blog_posts")
        );
    }

    #[test]
    fn model_template_wires_struct_and_table() {
        let tpl = model_template("Category", "categories");
        assert!(tpl.contains("#[derive(Model)]"));
        assert!(tpl.contains("pub struct Category"));
        assert!(tpl.contains(r#"#[model(table = "categories")]"#));
        assert!(tpl.contains("use sutegi::prelude::*;"));
    }

    #[test]
    fn route_template_exposes_register_with_snake_path() {
        let tpl = route_template("health_check");
        assert!(tpl.contains("pub fn register(app: App) -> App"));
        assert!(tpl.contains("/health_check"));
    }

    #[test]
    fn scaffold_names_cannot_escape_or_inject() {
        for bad in [
            "../../x",
            "/tmp/x",
            "a/b",
            "x\"}",
            "x\";std::process::exit(1);\"",
            "9lives",
            "",
            "blog-post",
            "café",
            &"a".repeat(MAX_NAME + 1),
        ] {
            assert!(rust_ident(bad).is_err(), "{bad:?} accepted");
        }
        for good in ["User", "blog_post", "Http2Client"] {
            assert_eq!(rust_ident(good), Ok(good));
        }
        assert!(module_name("Type").is_err(), "keyword module");
        assert_eq!(module_name("BlogPost").unwrap(), "blog_post");
    }

    #[test]
    fn package_names_follow_cargo_rules() {
        for good in ["my_app", "my-app", "App2"] {
            assert_eq!(crate_name(good), Ok(good));
        }
        for bad in [
            "../evil", "/tmp/x", "a\"b", "x}", "1app", "-x", "fn", "a b", "",
        ] {
            assert!(crate_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn introspect_urls_parse_strictly() {
        let u = |host: &str, port, path: &str| HttpUrl {
            host: host.to_string(),
            port,
            path: path.to_string(),
        };
        assert_eq!(
            HttpUrl::parse("http://127.0.0.1:8080/__introspect"),
            Ok(u("127.0.0.1", 8080, "/__introspect"))
        );
        assert_eq!(
            HttpUrl::parse("HTTP://example.test"),
            Ok(u("example.test", 80, "/"))
        );
        assert_eq!(
            HttpUrl::parse("localhost:9000/x"),
            Ok(u("localhost", 9000, "/x"))
        );
        assert_eq!(
            HttpUrl::parse("http://[::1]:8080/"),
            Ok(u("::1", 8080, "/"))
        );
        assert_eq!(HttpUrl::parse("http://[::1]/"), Ok(u("::1", 80, "/")));
        // Used to connect to host "https", port 80.
        let err = HttpUrl::parse("https://app.example.com/__introspect").unwrap_err();
        assert!(err.contains("https is not supported"), "{err}");
        for bad in [
            "ftp://x/",
            "http://h:notaport/",
            "http://h:0/",
            "http://h:99999/",
            "http://u:p@h/",
            "http:///x",
            "http://h/a b",
            "http://h/\r\nX: y",
        ] {
            assert!(HttpUrl::parse(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn new_cargo_toml_names_package_and_depends_on_sutegi() {
        let toml = new_cargo_toml("my_app");
        assert!(toml.contains(r#"name = "my_app""#));
        assert!(toml.contains("sutegi = {"));
        assert!(toml.contains(r#"edition = "2021""#));
    }
}
