//! Static file serving for [`App::static_dir`](crate::App::static_dir).
//!
//! Deliberately small: open the file per request and stream it through the
//! same range/HEAD machinery as [`download`](crate::download) (the OS page
//! cache does the real work at this framework's scale), a fixed
//! extension→MIME table, and a conservative path policy — any `..`, hidden
//! (dot-prefixed), empty or backslash segment is a 404 before the filesystem
//! is touched, and the resolved path (symlinks followed) must still lie
//! under the resolved root, so neither a crafted path nor a symlink planted
//! in the tree can serve a file outside it. A directory (or the empty rest)
//! serves its `index.html`.

use std::path::{Path, PathBuf};

use sutegi_http::{Request, Response};

use crate::download::serve_reader;
use crate::text;

/// MIME by extension; `application/wasm` matters — without it the browser
/// refuses `WebAssembly.instantiateStreaming`.
fn mime_of(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wasm" => "application/wasm",
        "json" | "map" => "application/json; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn rejected(seg: &str) -> bool {
    seg.is_empty() || seg.starts_with('.') || seg.contains('\\') || seg.contains('\0')
}

/// Serve `rel` (a `*rest` capture — never starts with `/`) from `root`.
pub(crate) fn serve(request: &Request, root: &Path, rel: &str) -> Response {
    if !rel.is_empty() && rel.split('/').any(rejected) {
        return text(404, "not found");
    }
    let mut named: PathBuf = root.join(rel);
    if rel.is_empty() || named.is_dir() {
        named = named.join("index.html");
    }
    // Canonicalise both ends and compare: the segment policy above cannot see
    // a symlink, and `root/leak -> /etc/passwd` is a perfectly clean path.
    // The canonical path is what gets opened, so a check-then-open race needs
    // write access to the served tree itself.
    let resolved = match (root.canonicalize(), named.canonicalize()) {
        (Ok(root), Ok(path)) if path.starts_with(&root) => path,
        _ => return text(404, "not found"),
    };
    let file = match std::fs::File::open(&resolved) {
        Ok(file) if file.metadata().is_ok_and(|m| m.is_file()) => file,
        _ => return text(404, "not found"),
    };
    serve_reader(request, file, mime_of(&named))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header<'a>(r: &'a Response, name: &str) -> Option<&'a str> {
        r.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn tmp_root() -> PathBuf {
        // One directory per call: tests run in parallel and rewrite these
        // files, so a shared root lets one test read another's half-write.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sutegi-files-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        std::fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(dir.join("app.js"), "export {}").unwrap();
        std::fs::write(dir.join("pkg/app.wasm"), b"\0asm").unwrap();
        std::fs::write(dir.join(".secret"), "nope").unwrap();
        dir
    }

    #[test]
    fn serves_files_with_mime_and_index() {
        let root = tmp_root();
        assert_eq!(serve(&get("app.js", None), &root, "app.js").status, 200);
        let wasm = serve(&get("pkg/app.wasm", None), &root, "pkg/app.wasm");
        assert_eq!(header(&wasm, "content-type"), Some("application/wasm"));
        // "" and a directory both resolve to index.html
        for rel in ["", "index.html"] {
            let r = serve(&get(rel, None), &root, rel);
            assert_eq!(r.status, 200);
            assert_eq!(header(&r, "content-type"), Some("text/html; charset=utf-8"));
        }
    }

    #[test]
    fn rejects_traversal_dotfiles_and_missing() {
        let root = tmp_root();
        for rel in [
            "../etc/passwd",
            "pkg/../../etc/passwd",
            ".secret",
            "pkg/.hidden",
            "a\\b",
            "nope.js",
            "pkg//app.wasm",
        ] {
            assert_eq!(
                serve(&get(rel, None), &root, rel).status,
                404,
                "{rel} should 404"
            );
        }
    }
    fn get(rel: &str, range: Option<&str>) -> sutegi_http::Request {
        sutegi_http::Request {
            method: sutegi_http::Method::Get,
            path: format!("/{rel}"),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: range
                .map(|r| vec![("range".to_string(), r.to_string())])
                .unwrap_or_default(),
            body: vec![],
            peer: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_root_are_not_followed() {
        let base = std::env::temp_dir().join(format!("sutegi-files-link-{}", std::process::id()));
        let root = base.join("public");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(base.join("secret.txt"), "top secret").unwrap();
        std::fs::write(root.join("inside.txt"), "fine").unwrap();
        let _ = std::fs::remove_file(root.join("leak.txt"));
        let _ = std::fs::remove_file(root.join("alias.txt"));
        std::os::unix::fs::symlink(base.join("secret.txt"), root.join("leak.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("inside.txt"), root.join("alias.txt")).unwrap();
        assert_eq!(serve(&get("leak.txt", None), &root, "leak.txt").status, 404);
        // A link that stays inside the root is still served.
        assert_eq!(
            serve(&get("alias.txt", None), &root, "alias.txt").status,
            200
        );
    }

    #[test]
    fn files_stream_with_range_support() {
        let root = tmp_root();
        let r = serve(&get("app.js", Some("bytes=0-5")), &root, "app.js");
        assert_eq!(r.status, 206);
        assert_eq!(header(&r, "content-range"), Some("bytes 0-5/9"));
        assert!(matches!(r.body, sutegi_http::Body::Reader { .. }));
        assert_eq!(header(&r, "x-content-type-options"), Some("nosniff"));
    }
}
