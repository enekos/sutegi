//! Seekable response bodies for recordings, uploads and other large objects.
//!
//! [`download`] serves bytes someone else chose — an uploader, a recording
//! client — so it never trusts the stored content type to be harmless:
//! every response carries `x-content-type-options: nosniff` and
//! `content-security-policy: sandbox` (bar inline PDFs, which the viewer
//! isolates), and anything outside a small allowlist
//! of passive media is `content-disposition: attachment`. A stored
//! `text/html` or `image/svg+xml` upload is therefore a file the browser
//! saves, not a page that runs script on the app's origin.
use std::io::{Read, Seek, SeekFrom};
use sutegi_http::{Method, Request, Response};

/// How the browser should present a [`download_with`] response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// `inline` for passive media (non-SVG images, audio, video, PDF, plain
    /// text); `attachment` for everything else. What [`download`] uses.
    Auto,
    /// Always `inline` — the caller vouches for the bytes (e.g. it generated
    /// them). The CSP sandbox still applies.
    Inline,
    /// Always `attachment`.
    Attachment,
}

fn essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Types a browser renders without running script, so safe to show inline.
fn inline_safe(content_type: &str) -> bool {
    let essence = essence(content_type);
    match essence.split_once('/') {
        Some(("image", sub)) => !sub.contains("svg"),
        Some(("audio" | "video", sub)) => !sub.is_empty(),
        _ => matches!(essence.as_str(), "application/pdf" | "text/plain"),
    }
}

/// Serve one already-authorized open object with bounded memory and safe
/// presentation defaults ([`Disposition::Auto`]); see [`download_with`].
pub fn download(
    request: &Request,
    reader: impl Read + Seek + Send + 'static,
    content_type: &str,
) -> Response {
    download_with(request, reader, content_type, Disposition::Auto)
}

/// [`download`] with an explicit [`Disposition`]. Supports GET and HEAD, one
/// byte range (closed, open-ended, or suffix), and 416 for unsatisfiable
/// ranges. Invalid/multiple ranges are ignored with a full 200. Range is
/// ignored on HEAD; If-Range falls back to 200 because this helper does not
/// own an ETag/Last-Modified validator. Authenticate before opening.
pub fn download_with(
    request: &Request,
    reader: impl Read + Seek + Send + 'static,
    content_type: &str,
    disposition: Disposition,
) -> Response {
    let inline = match disposition {
        Disposition::Auto => inline_safe(content_type),
        Disposition::Inline => true,
        Disposition::Attachment => false,
    };
    let content_type = if content_type.trim().is_empty() {
        "application/octet-stream"
    } else {
        content_type
    };
    let response = serve_reader(request, reader, content_type).with_header(
        "content-disposition",
        if inline { "inline" } else { "attachment" },
    );
    // Chromium's PDF viewer refuses to render under a CSP sandbox, and a PDF's
    // own scripts run in the viewer, never on the app's origin.
    if inline && essence(content_type) == "application/pdf" {
        response
    } else {
        response.with_header("content-security-policy", "sandbox")
    }
}

/// The range/HEAD machinery shared by [`download`] and static files: no
/// presentation policy beyond `nosniff`, which is always right.
pub(crate) fn serve_reader(
    request: &Request,
    mut reader: impl Read + Seek + Send + 'static,
    content_type: &str,
) -> Response {
    if !matches!(request.method, Method::Get | Method::Head) {
        return Response::new(405).with_header("allow", "GET, HEAD");
    }
    let length = match reader.seek(SeekFrom::End(0)) {
        Ok(length) => length,
        Err(_) => return Response::new(500),
    };
    let range = if request.method == Method::Get && request.header("if-range").is_none() {
        request.header("range").map(|v| parse_range(v, length))
    } else {
        None
    };
    let (status, start, count) = match range {
        Some(Range::Bytes(start, count)) => (206, start, count),
        Some(Range::Unsatisfiable) => {
            return Response::new(416)
                .with_header("accept-ranges", "bytes")
                .with_header("x-content-type-options", "nosniff")
                .with_header("content-range", &format!("bytes */{length}"));
        }
        _ => (200, 0, length),
    };
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Response::new(500);
    }
    let mut response = Response::new(status)
        .with_header("content-type", content_type)
        .with_header("x-content-type-options", "nosniff")
        .with_header("accept-ranges", "bytes");
    if status == 206 {
        response = response.with_header(
            "content-range",
            &format!("bytes {start}-{}/{length}", start + count - 1),
        );
    }
    response.with_reader(reader, count)
}

enum Range {
    Ignore,
    Unsatisfiable,
    Bytes(u64, u64),
}
fn decimal(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit()) {
        None
    } else {
        value.parse().ok()
    }
}
fn parse_range(value: &str, length: u64) -> Range {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return Range::Ignore;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Range::Ignore;
    };
    if first.is_empty() {
        let Some(suffix) = decimal(last) else {
            return Range::Ignore;
        };
        if suffix == 0 || length == 0 {
            return Range::Unsatisfiable;
        }
        let count = suffix.min(length);
        return Range::Bytes(length - count, count);
    }
    let Some(start) = decimal(first) else {
        return Range::Ignore;
    };
    let end = if last.is_empty() {
        length.saturating_sub(1)
    } else {
        let Some(end) = decimal(last) else {
            return Range::Ignore;
        };
        if end < start {
            return Range::Ignore;
        }
        end.min(length.saturating_sub(1))
    };
    if start >= length {
        Range::Unsatisfiable
    } else {
        Range::Bytes(start, end - start + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    fn response(range: &str) -> Response {
        let mut request = Request {
            method: Method::Get,
            path: "/recording".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: vec![],
            peer: None,
        };
        request.headers.push(("range".into(), range.into()));
        download(&request, Cursor::new(b"0123456789".to_vec()), "video/webm")
    }
    #[test]
    fn byte_ranges_match_wire_lengths() {
        for (range, status, body) in [
            ("bytes=2-4", 206, "234"),
            ("bytes=8-", 206, "89"),
            ("bytes=-3", 206, "789"),
            ("bytes=0-999", 206, "0123456789"),
            ("bytes=10-", 416, ""),
            ("bytes=-0", 416, ""),
            ("bytes=4-2", 200, "0123456789"),
            ("bytes=0-1,4-5", 200, "0123456789"),
            ("bytes=18446744073709551616-", 200, "0123456789"),
        ] {
            let response = response(range);
            assert_eq!(response.status, status, "{range}");
            let mut wire = Vec::new();
            sutegi_http::write_response(&mut wire, response, false).unwrap();
            let wire = String::from_utf8(wire).unwrap();
            assert!(wire.contains(&format!("content-length: {}\r\n", body.len())));
            assert_eq!(wire.split_once("\r\n\r\n").unwrap().1, body);
        }
    }
    fn header<'a>(r: &'a Response, name: &str) -> Option<&'a str> {
        r.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn get() -> Request {
        Request {
            method: Method::Get,
            path: "/file".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            body: vec![],
            peer: None,
        }
    }

    #[test]
    fn uploader_chosen_active_types_are_attachments_in_a_sandbox() {
        for content_type in [
            "text/html",
            "TEXT/HTML; charset=utf-8",
            "image/svg+xml",
            "application/xhtml+xml",
            "application/javascript",
            "text/xml",
            "",
        ] {
            let r = download(&get(), Cursor::new(b"<script>".to_vec()), content_type);
            assert_eq!(r.status, 200);
            assert_eq!(header(&r, "x-content-type-options"), Some("nosniff"));
            assert_eq!(header(&r, "content-security-policy"), Some("sandbox"));
            assert_eq!(
                header(&r, "content-disposition"),
                Some("attachment"),
                "{content_type}"
            );
        }
    }

    #[test]
    fn passive_media_stays_inline_and_inline_is_an_explicit_opt_in() {
        for content_type in [
            "image/png",
            "text/plain; charset=utf-8",
            "audio/ogg",
            "video/webm",
        ] {
            let r = download(&get(), Cursor::new(b"x".to_vec()), content_type);
            assert_eq!(
                header(&r, "content-disposition"),
                Some("inline"),
                "{content_type}"
            );
            assert_eq!(header(&r, "x-content-type-options"), Some("nosniff"));
            assert_eq!(header(&r, "content-security-policy"), Some("sandbox"));
        }
        let pdf = download(&get(), Cursor::new(b"%PDF".to_vec()), "application/pdf");
        assert_eq!(header(&pdf, "content-disposition"), Some("inline"));
        assert_eq!(header(&pdf, "x-content-type-options"), Some("nosniff"));
        assert_eq!(header(&pdf, "content-security-policy"), None);
        let pdf_saved = download_with(
            &get(),
            Cursor::new(b"%PDF".to_vec()),
            "application/pdf",
            Disposition::Attachment,
        );
        assert_eq!(
            header(&pdf_saved, "content-security-policy"),
            Some("sandbox")
        );
        let forced = download_with(
            &get(),
            Cursor::new(b"<p>".to_vec()),
            "text/html",
            Disposition::Inline,
        );
        assert_eq!(header(&forced, "content-disposition"), Some("inline"));
        assert_eq!(header(&forced, "content-security-policy"), Some("sandbox"));
        let saved = download_with(
            &get(),
            Cursor::new(b"x".to_vec()),
            "image/png",
            Disposition::Attachment,
        );
        assert_eq!(header(&saved, "content-disposition"), Some("attachment"));
    }
}
