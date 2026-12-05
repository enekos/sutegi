//! `{{ value | filter | filter("arg") }}` chains. Filters run left to right
//! over the JSON value; the result is displayed (and HTML-escaped for `{{ }}`)
//! only at the end.

use std::borrow::Cow;
use std::fmt::Write;
use sutegi_json::Json;

use crate::expr::{Path, parse_literal, parse_path};

pub(crate) enum Filter {
    Upper,
    Lower,
    Trim,
    Capitalize,
    /// Percent-encode (RFC 3986) — safe for query-string values.
    Url,
    /// Characters of a string, items of an array, keys of an object.
    Length,
    /// Array items displayed and joined by the separator (`", "` by default).
    Join(String),
    /// The value serialized as JSON, safe inside `<script>`: see
    /// [`script_safe_json`].
    Json,
    /// The value as a URL, or `about:invalid` when its scheme is not
    /// allowed — see [`crate::sanitize_url`].
    SafeUrl,
    /// Replaces a missing or `null` value.
    Default(Json),
}

impl Filter {
    pub(crate) fn is_default(&self) -> bool {
        matches!(self, Filter::Default(_))
    }
}

/// Parse `path | filter | filter("arg")` into the dot path and the chain.
pub(crate) fn parse_interp(expr: &str) -> Result<(Path, Vec<Filter>), String> {
    let mut parts = split_pipes(expr).into_iter();
    let head = parts.next().unwrap_or_default();
    let head = head.trim();
    if head.is_empty() {
        return Err("empty interpolation".to_string());
    }
    let path = parse_path(head)?;
    let filters = parts
        .map(|p| parse_filter(p.trim()))
        .collect::<Result<_, _>>()?;
    Ok((path, filters))
}

/// Split on `|` outside quotes: `name | upper | default("a|b")` is three
/// segments, the quoted pipe intact.
fn split_pipes(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '|' => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            None => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn parse_filter(s: &str) -> Result<Filter, String> {
    if s.is_empty() {
        return Err("empty filter (trailing or doubled `|`)".to_string());
    }
    let (name, arg) = match s.split_once('(') {
        Some((name, rest)) => {
            let inner = rest
                .trim_end()
                .strip_suffix(')')
                .ok_or_else(|| format!("unclosed argument in filter `{s}`"))?;
            (name.trim(), Some(inner.trim()))
        }
        None => (s, None),
    };
    let literal = |what: &str| -> Result<Json, String> {
        let a = arg.ok_or_else(|| format!("{what} needs an argument: {what}(\"…\")"))?;
        parse_literal(a).ok_or_else(|| format!("{what} argument must be a literal: {a}"))
    };
    let filter = match name {
        "default" => return Ok(Filter::Default(literal("default")?)),
        "join" => {
            let sep = match arg {
                None => ", ".to_string(),
                Some(_) => display(&literal("join")?).into_owned(),
            };
            return Ok(Filter::Join(sep));
        }
        "upper" => Filter::Upper,
        "lower" => Filter::Lower,
        "trim" => Filter::Trim,
        "capitalize" => Filter::Capitalize,
        "url" => Filter::Url,
        "length" => Filter::Length,
        "json" => Filter::Json,
        "safe_url" => Filter::SafeUrl,
        other => return Err(format!("unknown filter: {other}")),
    };
    if arg.is_some() {
        return Err(format!("filter {name} takes no argument"));
    }
    Ok(filter)
}

/// Run the chain. A missing value enters as `null`.
pub(crate) fn apply<'a>(value: Option<Cow<'a, Json>>, filters: &[Filter]) -> Cow<'a, Json> {
    let mut v = value.unwrap_or(Cow::Owned(Json::Null));
    for f in filters {
        v = match f {
            Filter::Default(d) if matches!(*v, Json::Null) => Cow::Owned(d.clone()),
            Filter::Default(_) => v,
            Filter::Upper => Cow::Owned(Json::Str(display(&v).to_uppercase())),
            Filter::Lower => Cow::Owned(Json::Str(display(&v).to_lowercase())),
            Filter::Trim => Cow::Owned(Json::Str(display(&v).trim().to_string())),
            Filter::Capitalize => Cow::Owned(Json::Str(capitalize(&display(&v)))),
            Filter::Url => Cow::Owned(Json::Str(url_encode(&display(&v)))),
            Filter::Length => {
                let n = match &*v {
                    Json::Str(s) => s.chars().count(),
                    Json::Arr(a) => a.len(),
                    Json::Obj(m) => m.len(),
                    _ => 0,
                };
                Cow::Owned(Json::num(n as f64))
            }
            Filter::Join(sep) => match &*v {
                Json::Arr(items) => {
                    let mut out = String::new();
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push_str(sep);
                        }
                        out.push_str(&display(item));
                    }
                    Cow::Owned(Json::Str(out))
                }
                _ => v,
            },
            Filter::Json => Cow::Owned(Json::Str(script_safe_json(&v))),
            Filter::SafeUrl => {
                Cow::Owned(Json::Str(crate::sanitize_url(&display(&v)).into_owned()))
            }
        };
    }
    v
}

/// How a value reads in output: `null` is empty, strings are unquoted,
/// everything else is its JSON form.
pub(crate) fn display(v: &Json) -> Cow<'_, str> {
    match v {
        Json::Null => Cow::Borrowed(""),
        Json::Str(s) => Cow::Borrowed(s),
        other => Cow::Owned(other.to_string()),
    }
}

/// JSON text that cannot end a `<script>` element, open an HTML comment or
/// entity, close a single-quoted attribute, or break a JavaScript string
/// (U+2028/U+2029 were line terminators before ES2019). These characters only
/// occur inside JSON strings, where the `\uXXXX` form means the same thing,
/// so the output is still the same JSON value.
fn script_safe_json(v: &Json) -> String {
    let json = v.to_string();
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' | '>' | '&' | '\'' | '\u{2028}' | '\u{2029}' => {
                // Writing to a String cannot fail.
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// RFC 3986 percent-encoding: unreserved characters pass through, everything
/// else becomes `%XX`. Safe for query-string values and URL path segments.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            other => {
                // Writing to a String cannot fail.
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}
