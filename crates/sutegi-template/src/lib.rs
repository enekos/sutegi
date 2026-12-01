//! A small **Blade-style template engine** over [`sutegi_json::Json`]
//! contexts. Compile once, render many times.
//!
//! ```text
//! {{ user.name }}          HTML-escaped interpolation (dot paths)
//! {!! body_html !!}        raw interpolation (trusted content only)
//! {{ name | upper }}       filters: upper · lower · trim · url · default("…")
//! {{- x -}}                trims whitespace around the interpolation
//! @if(user.admin) … @else … @endif      truthy test; @if(!x) negates
//! @if(count > 0) / @if(plan == "pro")   comparisons against paths or literals
//! @foreach(items as item) … @endforeach with {{ loop.index }} /
//!                          {{ loop.iteration }} / {{ loop.first }} /
//!                          {{ loop.last }}
//! @include(partial-name)   render another registered template here
//! @@ and @{{               escape to a literal `@` / `{{`
//! ```
//!
//! Missing values render as empty (Blade-forgiving); truthiness is JSON-ish:
//! `null`, `false`, `0`, `""`, and `[]` are false, everything else true.
//! [`Templates::render_strict`] / [`Template::render_strict`] instead error on
//! a missing interpolation path — the CI-friendly mode that catches misspelled
//! keys before the mail leaves the building.
//!
//! ```
//! use sutegi_template::Templates;
//! use sutegi_json::Json;
//!
//! let mut t = Templates::new();
//! t.add("hello", "Hi {{ name }}!").unwrap();
//! let out = t.render("hello", &Json::obj(vec![("name", Json::str("Eneko"))])).unwrap();
//! assert_eq!(out, "Hi Eneko!");
//! ```

use std::collections::BTreeMap;
use sutegi_json::Json;

const MAX_INCLUDE_DEPTH: usize = 32;

/// Maximum nesting of `@if`/`@foreach` blocks. Guards the recursive-descent
/// parser (and the matching recursive render) against a stack-overflow abort
/// from pathologically nested input — defense-in-depth for the day templates
/// come from somewhere less trusted than the app binary.
const MAX_PARSE_DEPTH: usize = 128;

/// A compiled template. Compile with [`Template::compile`]; render with
/// [`Template::render`] (no `@include`) or through a [`Templates`] registry.
pub struct Template {
    nodes: Vec<Node>,
}

enum Node {
    Text(String),
    Interp {
        path: Vec<String>,
        filters: Vec<Filter>,
        raw: bool,
    },
    If {
        cond: Cond,
        then: Vec<Node>,
        els: Vec<Node>,
    },
    Foreach {
        path: Vec<String>,
        var: String,
        body: Vec<Node>,
    },
    Include(String),
}

enum Cond {
    /// `@if(path)` / `@if(!path)` — JSON-ish truthiness.
    Truthy { path: Vec<String>, negated: bool },
    /// `@if(a == b)` and friends against paths or literals; a leading `!`
    /// negates the whole comparison.
    Compare {
        left: Operand,
        op: CmpOp,
        right: Operand,
        negated: bool,
    },
}

enum Operand {
    Path(Vec<String>),
    Lit(Json),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
}

/// A `| filter` on an interpolation. Applied left to right; `default`
/// materializes a missing/`null` value before the string filters run.
#[derive(Clone)]
enum Filter {
    Upper,
    Lower,
    Trim,
    /// Percent-encode (RFC 3986) — safe for query-string values.
    Url,
    Default(Json),
}

impl Filter {
    fn is_default(&self) -> bool {
        matches!(self, Filter::Default(_))
    }
}

impl Template {
    /// Compile a source string; errors carry a line number.
    pub fn compile(src: &str) -> Result<Template, String> {
        let tokens = lex(src)?;
        let mut pos = 0;
        let nodes = parse(&tokens, &mut pos, None, src, 0)?;
        Ok(Template { nodes })
    }

    /// Render against a context. `@include` needs a registry — use
    /// [`Templates::render`] for that.
    pub fn render(&self, ctx: &Json) -> Result<String, String> {
        let mut r = Render::new(ctx, None, false);
        let mut out = String::new();
        r.nodes(&self.nodes, 0, &mut out)?;
        Ok(out)
    }

    /// Strict render: a missing interpolation path is an error instead of
    /// empty output. `@if` truthiness and `@foreach` over a missing
    /// collection stay forgiving (absent means false/empty).
    pub fn render_strict(&self, ctx: &Json) -> Result<String, String> {
        let mut r = Render::new(ctx, None, true);
        let mut out = String::new();
        r.nodes(&self.nodes, 0, &mut out)?;
        Ok(out)
    }
}

/// A named-template registry: partials and layouts resolve through it.
#[derive(Default)]
pub struct Templates {
    map: BTreeMap<String, Template>,
}

impl Templates {
    pub fn new() -> Templates {
        Templates::default()
    }

    /// Compile and register `src` under `name` (replacing any previous one).
    pub fn add(&mut self, name: &str, src: &str) -> Result<(), String> {
        let t = Template::compile(src).map_err(|e| format!("template {name}: {e}"))?;
        self.map.insert(name.to_string(), t);
        Ok(())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// Render a registered template; `@include` resolves against this
    /// registry. Errors carry the template name.
    pub fn render(&self, name: &str, ctx: &Json) -> Result<String, String> {
        self.render_named(name, ctx, false)
    }

    /// Strict variant of [`Templates::render`] — see
    /// [`Template::render_strict`].
    pub fn render_strict(&self, name: &str, ctx: &Json) -> Result<String, String> {
        self.render_named(name, ctx, true)
    }

    fn render_named(&self, name: &str, ctx: &Json, strict: bool) -> Result<String, String> {
        let t = self
            .map
            .get(name)
            .ok_or_else(|| format!("unknown template: {name}"))?;
        let mut r = Render::new(ctx, Some(self), strict);
        let mut out = String::new();
        r.nodes(&t.nodes, 0, &mut out)
            .map_err(|e| format!("template {name}: {e}"))?;
        Ok(out)
    }
}

/// HTML-escape `&`, `<`, `>`, `"`, `'`.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

enum Tok {
    Text(String),
    Interp { expr: String, raw: bool },
    If(String),
    Else,
    EndIf,
    Foreach(String),
    EndForeach,
    Include(String),
}

fn line_of(src: &str, offset: usize) -> usize {
    src[..offset.min(src.len())].matches('\n').count() + 1
}

/// Trailing-whitespace trim for `{{- …` — only text whitespace adjacent to
/// the interpolation is removed; nothing else in the document changes.
fn trim_trailing_ws(text: &mut String) {
    let trimmed = text.trim_end().len();
    text.truncate(trimmed);
}

/// Leading-whitespace trim for `… -}}` / `… -!!}`: consumed in place so the
/// next token starts at the first non-whitespace char.
fn skip_leading_ws(src: &str, i: &mut usize) {
    while let Some(c) = src[*i..].chars().next() {
        if !c.is_whitespace() {
            break;
        }
        *i += c.len_utf8();
    }
}

/// Lex one interpolation (escaped `{{ }}` or raw `{!! !!}`), honoring the
/// `{{-` / `-}}` whitespace-trim markers. `open` is `"{{"` or `"{!!"`,
/// `close` `"}}"` or `"!!}"`.
fn lex_interp(
    src: &str,
    i: &mut usize,
    open: &str,
    close: &str,
    raw: bool,
    text: &mut String,
    toks: &mut Vec<(Tok, usize)>,
) -> Result<(), String> {
    let start = *i;
    let mut body = &src[*i + open.len()..];
    let mut open_len = open.len();
    let trim_left = body.starts_with('-');
    if trim_left {
        body = &body[1..];
        open_len += 1;
    }
    let end = body
        .find(close)
        .ok_or_else(|| format!("line {}: unclosed {open} … {close}", line_of(src, start)))?;
    // A `-` immediately before the closer is the right-trim marker.
    let trim_right = end > 0 && body.as_bytes()[end - 1] == b'-';
    let expr_end = if trim_right { end - 1 } else { end };
    if trim_left {
        trim_trailing_ws(text);
    }
    if !text.is_empty() {
        toks.push((Tok::Text(std::mem::take(text)), *i));
    }
    toks.push((
        Tok::Interp {
            expr: body[..expr_end].trim().to_string(),
            raw,
        },
        start,
    ));
    *i += open_len + end + close.len();
    if trim_right {
        skip_leading_ws(src, i);
    }
    Ok(())
}

fn lex(src: &str) -> Result<Vec<(Tok, usize)>, String> {
    let bytes = src.as_bytes();
    let mut toks = Vec::new();
    let mut text = String::new();
    let mut i = 0;

    let flush = |text: &mut String, toks: &mut Vec<(Tok, usize)>, at: usize| {
        if !text.is_empty() {
            toks.push((Tok::Text(std::mem::take(text)), at));
        }
    };

    while i < bytes.len() {
        let rest = &src[i..];
        if rest.starts_with("@@") {
            text.push('@');
            i += 2;
        } else if rest.starts_with("@{{") {
            text.push_str("{{");
            i += 3;
        } else if rest.starts_with("{!!") {
            lex_interp(src, &mut i, "{!!", "!!}", true, &mut text, &mut toks)?;
        } else if rest.starts_with("{{") {
            lex_interp(src, &mut i, "{{", "}}", false, &mut text, &mut toks)?;
        } else if let Some(tok_len) = directive(rest) {
            flush(&mut text, &mut toks, i);
            let (tok, len) = tok_len;
            let tok = tok.map_err(|e| format!("line {}: {e}", line_of(src, i)))?;
            toks.push((tok, i));
            i += len;
        } else {
            // Advance one char (not byte — keep UTF-8 intact).
            let c = rest.chars().next().unwrap();
            text.push(c);
            i += c.len_utf8();
        }
    }
    flush(&mut text, &mut toks, i);
    Ok(toks)
}

/// Try to lex a `@directive` at the start of `rest`.
fn directive(rest: &str) -> Option<(Result<Tok, String>, usize)> {
    if !rest.starts_with('@') {
        return None;
    }
    let arg_of = |kw: &str| -> Option<(Result<String, String>, usize)> {
        let after = rest.strip_prefix(kw)?;
        // kw ends with `(`; find the *matching* close paren, honoring
        // nesting (`@if(!(a == b))`) and string literals (`@if(a == "x)")`).
        let mut depth = 1usize;
        let mut quote: Option<char> = None;
        let mut len = 0;
        for c in after.chars() {
            match quote {
                Some(q) => {
                    if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    '"' | '\'' => quote = Some(c),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((
                                Ok(after[..len].trim().to_string()),
                                kw.len() + len + c.len_utf8(),
                            ));
                        }
                    }
                    _ => {}
                },
            }
            len += c.len_utf8();
        }
        Some((Err(format!("unclosed {kw}…)")), kw.len()))
    };
    let word_ends = |kw: &str| {
        rest.strip_prefix(kw)
            .is_some_and(|a| !a.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    };

    if let Some((arg, len)) = arg_of("@if(") {
        return Some((arg.map(Tok::If), len));
    }
    if let Some((arg, len)) = arg_of("@foreach(") {
        return Some((arg.map(Tok::Foreach), len));
    }
    if let Some((arg, len)) = arg_of("@include(") {
        return Some((
            arg.map(|a| Tok::Include(a.trim_matches(['"', '\'']).to_string())),
            len,
        ));
    }
    if word_ends("@endforeach") {
        return Some((Ok(Tok::EndForeach), "@endforeach".len()));
    }
    if word_ends("@endif") {
        return Some((Ok(Tok::EndIf), "@endif".len()));
    }
    if word_ends("@else") {
        return Some((Ok(Tok::Else), "@else".len()));
    }
    None // a literal '@'; caller pushes it as text
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

enum Stop {
    Else,
    EndIf,
    EndForeach,
}

fn parse(
    toks: &[(Tok, usize)],
    pos: &mut usize,
    until: Option<&[Stop]>,
    src: &str,
    depth: usize,
) -> Result<Vec<Node>, String> {
    if depth > MAX_PARSE_DEPTH {
        return Err(format!(
            "template nesting exceeds the limit of {MAX_PARSE_DEPTH}"
        ));
    }
    let mut nodes = Vec::new();
    while *pos < toks.len() {
        let (tok, at) = &toks[*pos];
        let line = line_of(src, *at);
        match tok {
            Tok::Else | Tok::EndIf | Tok::EndForeach => {
                let matched = until.is_some_and(|stops| {
                    stops.iter().any(|s| {
                        matches!(
                            (s, tok),
                            (Stop::Else, Tok::Else)
                                | (Stop::EndIf, Tok::EndIf)
                                | (Stop::EndForeach, Tok::EndForeach)
                        )
                    })
                });
                if matched {
                    return Ok(nodes); // caller consumes the stop token
                }
                let what = match tok {
                    Tok::Else => "@else",
                    Tok::EndIf => "@endif",
                    _ => "@endforeach",
                };
                return Err(format!("line {line}: unexpected {what}"));
            }
            Tok::Text(t) => {
                nodes.push(Node::Text(t.clone()));
                *pos += 1;
            }
            Tok::Interp { expr, raw } => {
                let (path, filters) =
                    parse_interp(expr).map_err(|e| format!("line {line}: {e}"))?;
                nodes.push(Node::Interp {
                    path,
                    filters,
                    raw: *raw,
                });
                *pos += 1;
            }
            Tok::Include(name) => {
                if name.is_empty() {
                    return Err(format!("line {line}: @include needs a template name"));
                }
                nodes.push(Node::Include(name.clone()));
                *pos += 1;
            }
            Tok::If(cond) => {
                let cond = parse_cond(cond).map_err(|e| format!("line {line}: {e}"))?;
                *pos += 1;
                let then = parse(toks, pos, Some(&[Stop::Else, Stop::EndIf]), src, depth + 1)?;
                let mut els = Vec::new();
                match toks.get(*pos).map(|(t, _)| t) {
                    Some(Tok::Else) => {
                        *pos += 1;
                        els = parse(toks, pos, Some(&[Stop::EndIf]), src, depth + 1)?;
                        match toks.get(*pos).map(|(t, _)| t) {
                            Some(Tok::EndIf) => *pos += 1,
                            _ => return Err(format!("line {line}: @if without @endif")),
                        }
                    }
                    Some(Tok::EndIf) => *pos += 1,
                    _ => return Err(format!("line {line}: @if without @endif")),
                }
                nodes.push(Node::If { cond, then, els });
            }
            Tok::Foreach(header) => {
                let (path, var) = header
                    .split_once(" as ")
                    .map(|(p, v)| (p.trim(), v.trim()))
                    .ok_or_else(|| format!("line {line}: @foreach expects `items as item`"))?;
                if path.is_empty() || var.is_empty() {
                    return Err(format!("line {line}: @foreach expects `items as item`"));
                }
                *pos += 1;
                let body = parse(toks, pos, Some(&[Stop::EndForeach]), src, depth + 1)?;
                match toks.get(*pos).map(|(t, _)| t) {
                    Some(Tok::EndForeach) => *pos += 1,
                    _ => return Err(format!("line {line}: @foreach without @endforeach")),
                }
                nodes.push(Node::Foreach {
                    path: parse_path(path),
                    var: var.to_string(),
                    body,
                });
            }
        }
    }
    if until.is_some() {
        return Err("unexpected end of template inside a block".to_string());
    }
    Ok(nodes)
}

fn parse_path(expr: &str) -> Vec<String> {
    expr.split('.').map(|s| s.trim().to_string()).collect()
}

/// Split on `|` outside quotes: `name | upper | default("a|b")` is three
/// segments, the quoted pipe intact.
fn split_pipes(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) => {
                cur.push(c);
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '|' {
                    out.push(std::mem::take(&mut cur));
                } else {
                    if c == '"' || c == '\'' {
                        quote = Some(c);
                    }
                    cur.push(c);
                }
            }
        }
    }
    out.push(cur);
    out
}

/// Parse `path | filter | filter("arg")` into the dot path and the filter
/// chain. Errors are line-less; the parser caller adds the line number.
fn parse_interp(expr: &str) -> Result<(Vec<String>, Vec<Filter>), String> {
    let mut parts = split_pipes(expr).into_iter();
    let path = parse_path(parts.next().unwrap_or_default().trim());
    if path.is_empty() || path.iter().any(String::is_empty) {
        return Err("empty interpolation".to_string());
    }
    let mut filters = Vec::new();
    for p in parts {
        filters.push(parse_filter(p.trim())?);
    }
    Ok((path, filters))
}

fn parse_filter(s: &str) -> Result<Filter, String> {
    if s.is_empty() {
        return Err("empty filter (trailing or doubled `|`)".to_string());
    }
    if let Some(rest) = s.strip_prefix("default") {
        let inner = rest
            .trim()
            .strip_prefix('(')
            .and_then(|a| a.strip_suffix(')'))
            .ok_or_else(|| "default needs an argument: default(\"…\")".to_string())?;
        let lit = parse_literal(inner.trim())
            .ok_or_else(|| format!("default argument must be a literal: {inner}"))?;
        return Ok(Filter::Default(lit));
    }
    match s {
        "upper" => Ok(Filter::Upper),
        "lower" => Ok(Filter::Lower),
        "trim" => Ok(Filter::Trim),
        "url" => Ok(Filter::Url),
        other => Err(format!("unknown filter: {other}")),
    }
}

/// A literal operand: quoted string, `true`/`false`/`null`, or a number.
fn parse_literal(s: &str) -> Option<Json> {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return Some(Json::str(&s[1..s.len() - 1]));
    }
    match s {
        "true" => Some(Json::Bool(true)),
        "false" => Some(Json::Bool(false)),
        "null" => Some(Json::Null),
        _ => s.parse::<f64>().ok().map(Json::num),
    }
}

/// Find the first comparison operator outside quotes. Longest operators are
/// matched first so `>=` is not found as `>` followed by `=`.
fn split_compare(s: &str) -> Option<(String, CmpOp, String)> {
    let ops = [
        ("==", CmpOp::Eq),
        ("!=", CmpOp::Ne),
        (">=", CmpOp::Ge),
        ("<=", CmpOp::Le),
        (">", CmpOp::Gt),
        ("<", CmpOp::Lt),
    ];
    let mut quote: Option<char> = None;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else {
                    for (pat, op) in &ops {
                        if s[i..].starts_with(pat) {
                            return Some((
                                s[..i].trim().to_string(),
                                *op,
                                s[i + pat.len()..].trim().to_string(),
                            ));
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Parse an `@if(…)` argument: truthy (`x`, `!x`) or a comparison
/// (`a == b`, `count > 0`, `plan == "pro"`; a leading `!` negates it).
fn parse_cond(s: &str) -> Result<Cond, String> {
    let (negated, rest) = match s.strip_prefix('!') {
        Some(r) => (true, r.trim()),
        None => (false, s),
    };
    if rest.is_empty() {
        return Err("@if needs a value path".to_string());
    }
    // `@if(!(a == b))` — the negated-comparison form unwraps one pair of
    // wrapping parens so the comparison parser sees `a == b`.
    let rest = if rest.len() >= 2 && rest.starts_with('(') && rest.ends_with(')') {
        rest[1..rest.len() - 1].trim()
    } else {
        rest
    };
    if let Some((lhs, op, rhs)) = split_compare(rest) {
        if lhs.is_empty() || rhs.is_empty() {
            return Err("comparison needs two operands".to_string());
        }
        return Ok(Cond::Compare {
            left: parse_operand(&lhs),
            op,
            right: parse_operand(&rhs),
            negated,
        });
    }
    Ok(Cond::Truthy {
        path: parse_path(rest),
        negated,
    })
}

fn parse_operand(s: &str) -> Operand {
    match parse_literal(s) {
        Some(lit) => Operand::Lit(lit),
        None => Operand::Path(parse_path(s)),
    }
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

/// The mutable render state: the root context, the loop-variable scope
/// stack, the registry `@include` resolves through, and the strictness flag.
struct Render<'a> {
    root: &'a Json,
    scopes: Vec<(String, Json)>,
    registry: Option<&'a Templates>,
    strict: bool,
}

impl<'a> Render<'a> {
    fn new(root: &'a Json, registry: Option<&'a Templates>, strict: bool) -> Render<'a> {
        Render {
            root,
            scopes: Vec::new(),
            registry,
            strict,
        }
    }

    fn nodes(&mut self, nodes: &[Node], depth: usize, out: &mut String) -> Result<(), String> {
        for node in nodes {
            match node {
                Node::Text(t) => out.push_str(t),
                Node::Interp { path, filters, raw } => {
                    let value = lookup_opt(path, self.root, &self.scopes);
                    if self.strict && value.is_none() && !filters.iter().any(Filter::is_default) {
                        return Err(format!("missing value: {}", path.join(".")));
                    }
                    let s = apply_filters(value, filters);
                    if *raw {
                        out.push_str(&s);
                    } else {
                        out.push_str(&html_escape(&s));
                    }
                }
                Node::If { cond, then, els } => {
                    let truthy = match cond {
                        Cond::Truthy { path, negated } => {
                            let t = is_truthy(&lookup(path, self.root, &self.scopes));
                            t != *negated
                        }
                        Cond::Compare {
                            left,
                            op,
                            right,
                            negated,
                        } => {
                            let l = self.resolve_operand(left)?;
                            let r = self.resolve_operand(right)?;
                            let t = eval_compare(&l, *op, &r);
                            t != *negated
                        }
                    };
                    let branch = if truthy { then } else { els };
                    self.nodes(branch, depth, out)?;
                }
                Node::Foreach { path, var, body } => {
                    let value = lookup(path, self.root, &self.scopes);
                    let items = match value {
                        Json::Arr(items) => items,
                        Json::Null => Vec::new(),
                        other => {
                            return Err(format!(
                                "@foreach over non-array value ({})",
                                kind_of(&other)
                            ));
                        }
                    };
                    let len = items.len();
                    for (idx, item) in items.into_iter().enumerate() {
                        self.scopes.push((var.clone(), item));
                        self.scopes.push((
                            "loop".to_string(),
                            Json::obj(vec![
                                ("index", Json::int(idx as i64)),
                                ("iteration", Json::int(idx as i64 + 1)),
                                ("first", Json::Bool(idx == 0)),
                                ("last", Json::Bool(idx + 1 == len)),
                            ]),
                        ));
                        let r = self.nodes(body, depth, out);
                        self.scopes.pop();
                        self.scopes.pop();
                        r?;
                    }
                }
                Node::Include(name) => {
                    let registry = self
                        .registry
                        .ok_or_else(|| format!("@include({name}) needs a Templates registry"))?;
                    if depth >= MAX_INCLUDE_DEPTH {
                        return Err(format!("@include({name}): include depth limit reached"));
                    }
                    let t = registry
                        .map
                        .get(name)
                        .ok_or_else(|| format!("@include: unknown template {name}"))?;
                    self.nodes(&t.nodes, depth + 1, out)?;
                }
            }
        }
        Ok(())
    }

    fn resolve_operand(&self, operand: &Operand) -> Result<Json, String> {
        match operand {
            Operand::Lit(l) => Ok(l.clone()),
            Operand::Path(path) => {
                let v = lookup_opt(path, self.root, &self.scopes);
                if self.strict && v.is_none() {
                    return Err(format!("missing value: {}", path.join(".")));
                }
                Ok(v.unwrap_or(Json::Null))
            }
        }
    }
}

/// Resolve a dot path: the first segment tries loop/scope variables
/// (innermost first), then the root context.
fn lookup(path: &[String], root: &Json, scopes: &[(String, Json)]) -> Json {
    lookup_opt(path, root, scopes).unwrap_or(Json::Null)
}

/// Like [`lookup`] but distinguishes *missing* (`None`) from present-`null`
/// — the strict renderer and the `default` filter care about the difference.
fn lookup_opt(path: &[String], root: &Json, scopes: &[(String, Json)]) -> Option<Json> {
    let first = path.first()?;
    let mut current = scopes
        .iter()
        .rev()
        .find(|(name, _)| name == first)
        .map(|(_, v)| v.clone())
        .or_else(|| root.get(first).cloned())?;
    for seg in &path[1..] {
        current = current.get(seg).cloned()?;
    }
    Some(current)
}

fn display(v: &Json) -> String {
    match v {
        Json::Null => String::new(),
        Json::Str(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Run the filter chain. `None` (a missing value) and `null` both let a
/// `default` filter materialize its argument; the string filters then run
/// left-to-right over whatever is on the wire.
fn apply_filters(value: Option<Json>, filters: &[Filter]) -> String {
    let missing = matches!(value, None | Some(Json::Null));
    let v = value.unwrap_or(Json::Null);
    let mut out = String::new();
    let mut started = false;
    for f in filters {
        match f {
            Filter::Default(d) => {
                if !started && missing {
                    out = display(d);
                    started = true;
                }
            }
            other => {
                if !started {
                    out = display(&v);
                    started = true;
                }
                out = apply_str_filter(other, &out);
            }
        }
    }
    if !started {
        out = display(&v);
    }
    out
}

fn apply_str_filter(f: &Filter, s: &str) -> String {
    match f {
        Filter::Upper => s.to_uppercase(),
        Filter::Lower => s.to_lowercase(),
        Filter::Trim => s.trim().to_string(),
        Filter::Url => url_encode(s),
        Filter::Default(_) => s.to_string(), // handled in apply_filters
    }
}

/// RFC 3986 percent-encoding: unreserved characters pass through, everything
/// else becomes `%XX`. Safe for query-string values and URL path segments.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn is_truthy(v: &Json) -> bool {
    match v {
        Json::Null => false,
        Json::Bool(b) => *b,
        Json::Num(n) => *n != 0.0,
        Json::Str(s) => !s.is_empty(),
        Json::Arr(a) => !a.is_empty(),
        Json::Obj(_) => true,
    }
}

fn kind_of(v: &Json) -> &'static str {
    match v {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::Num(_) => "number",
        Json::Str(_) => "string",
        Json::Arr(_) => "array",
        Json::Obj(_) => "object",
    }
}

/// Type-aware equality: `1 == "1"` is false, `null == null` is true.
fn json_eq(a: &Json, b: &Json) -> bool {
    a == b
}

fn eval_compare(l: &Json, op: CmpOp, r: &Json) -> bool {
    match op {
        CmpOp::Eq => json_eq(l, r),
        CmpOp::Ne => !json_eq(l, r),
        CmpOp::Gt | CmpOp::Lt | CmpOp::Ge | CmpOp::Le => {
            let ord = match (l, r) {
                (Json::Num(a), Json::Num(b)) => a.partial_cmp(b),
                (Json::Str(a), Json::Str(b)) => a.partial_cmp(b),
                _ => None,
            };
            matches!(
                (ord, op),
                (Some(std::cmp::Ordering::Greater), CmpOp::Gt | CmpOp::Ge)
                    | (Some(std::cmp::Ordering::Less), CmpOp::Lt | CmpOp::Le)
                    | (Some(std::cmp::Ordering::Equal), CmpOp::Ge | CmpOp::Le)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(pairs: Vec<(&str, Json)>) -> Json {
        Json::obj(pairs)
    }

    fn render(src: &str, c: &Json) -> String {
        Template::compile(src).unwrap().render(c).unwrap()
    }

    #[test]
    fn interpolation_escapes_by_default() {
        let c = ctx(vec![("name", Json::str("<b>Eneko & co</b>"))]);
        assert_eq!(
            render("Hi {{ name }}!", &c),
            "Hi &lt;b&gt;Eneko &amp; co&lt;/b&gt;!"
        );
        assert_eq!(render("Hi {!! name !!}!", &c), "Hi <b>Eneko & co</b>!");
    }

    #[test]
    fn dot_paths_and_missing_values() {
        let c = ctx(vec![(
            "user",
            Json::obj(vec![("name", Json::str("Vera")), ("age", Json::int(30))]),
        )]);
        assert_eq!(
            render("{{ user.name }} is {{ user.age }}", &c),
            "Vera is 30"
        );
        assert_eq!(render("[{{ user.missing.deep }}]", &c), "[]");
        assert_eq!(render("[{{ ghost }}]", &c), "[]");
    }

    #[test]
    fn filters_apply_in_order() {
        let c = ctx(vec![("name", Json::str("  kaixo  "))]);
        assert_eq!(render("{{ name | trim | upper }}", &c), "KAIXO");
        assert_eq!(render("{{ name | trim | lower }}", &c), "kaixo");
        assert_eq!(render("{{ name | upper }}", &c), "  KAIXO  ");
        // Escaping happens after filters.
        let c2 = ctx(vec![("tag", Json::str("<b>ok</b>"))]);
        assert_eq!(render("{{ tag | upper }}", &c2), "&lt;B&gt;OK&lt;/B&gt;");
    }

    #[test]
    fn default_filter_materializes_missing_and_null() {
        let c = ctx(vec![("here", Json::str("yes")), ("nil", Json::Null)]);
        assert_eq!(render("[{{ gone | default(\"x\") }}]", &c), "[x]");
        assert_eq!(render("[{{ nil | default(\"x\") }}]", &c), "[x]");
        assert_eq!(render("[{{ here | default(\"x\") }}]", &c), "[yes]");
        // Chains keep working after the default.
        assert_eq!(render("{{ gone | default(\"hey\") | upper }}", &c), "HEY");
        // Quoted pipes inside the argument survive.
        assert_eq!(render("{{ gone | default(\"a|b\") }}", &c), "a|b");
    }

    #[test]
    fn url_filter_percent_encodes() {
        let c = ctx(vec![("q", Json::str("a b&c=d"))]);
        assert_eq!(render("{{ q | url }}", &c), "a%20b%26c%3Dd");
        assert_eq!(render("{{ q | url | upper }}", &c), "A%20B%26C%3DD");
    }

    #[test]
    fn if_else_and_negation() {
        let t = "@if(admin)yes@else no@endif";
        assert_eq!(render(t, &ctx(vec![("admin", Json::Bool(true))])), "yes");
        assert_eq!(render(t, &ctx(vec![("admin", Json::Bool(false))])), " no");
        assert_eq!(render(t, &ctx(vec![])), " no");
        assert_eq!(
            render("@if(!name)anon@endif", &ctx(vec![("name", Json::str(""))])),
            "anon"
        );
    }

    #[test]
    fn comparisons_against_literals_and_paths() {
        let c = ctx(vec![
            ("count", Json::int(3)),
            ("plan", Json::str("pro")),
            ("name", Json::str("vera")),
            ("other", Json::str("vera")),
            ("admin", Json::Bool(true)),
        ]);
        let cases = [
            ("@if(count > 0)t@else f@endif", "t"),
            ("@if(count >= 3)t@else f@endif", "t"),
            ("@if(count < 2)t@else f@endif", " f"),
            ("@if(count == 3)t@else f@endif", "t"),
            ("@if(count != 3)t@else f@endif", " f"),
            ("@if(plan == \"pro\")t@else f@endif", "t"),
            ("@if(plan == 'pro')t@else f@endif", "t"),
            ("@if(name == other)t@else f@endif", "t"),
            ("@if(admin == true)t@else f@endif", "t"),
            ("@if(plan != \"free\")t@else f@endif", "t"),
            // Lexicographic string ordering.
            ("@if(name > \"v\")t@else f@endif", "t"),
            // Mixed types never order and only `!=` holds.
            ("@if(count > \"2\")t@else f@endif", " f"),
            ("@if(count == \"3\")t@else f@endif", " f"),
            ("@if(count != \"3\")t@else f@endif", "t"),
            // Negated comparison.
            ("@if(!(count == 3))t@else f@endif", " f"),
        ];
        for (src, expect) in cases {
            assert_eq!(render(src, &c), expect, "{src}");
        }
        // null == null, missing == null.
        assert_eq!(render("@if(gone == null)t@else f@endif", &ctx(vec![])), "t");
        assert_eq!(
            render(
                "@if(nil == null)t@else f@endif",
                &ctx(vec![("nil", Json::Null)])
            ),
            "t"
        );
        // Operators inside quoted literals are not parsed as comparisons.
        assert_eq!(render("@if(plan == \"a>b\")t@else f@endif", &c), " f");
    }

    #[test]
    fn truthiness_rules() {
        for (v, expect) in [
            (Json::int(0), "f"),
            (Json::int(7), "t"),
            (Json::str(""), "f"),
            (Json::str("x"), "t"),
            (Json::arr(vec![]), "f"),
            (Json::arr(vec![Json::int(1)]), "t"),
            (Json::Null, "f"),
        ] {
            assert_eq!(
                render("@if(v)t@else f@endif", &ctx(vec![("v", v)])).trim(),
                expect
            );
        }
    }

    #[test]
    fn foreach_with_loop_meta() {
        let c = ctx(vec![(
            "items",
            Json::arr(vec![Json::str("a"), Json::str("b"), Json::str("c")]),
        )]);
        assert_eq!(
            render(
                "@foreach(items as it){{ loop.index }}:{{ it }}@if(!loop.last), @endif@endforeach",
                &c
            ),
            "0:a, 1:b, 2:c"
        );
        // 1-based iteration joins the 0-based index.
        assert_eq!(
            render("@foreach(items as it){{ loop.iteration }}@endforeach", &c),
            "123"
        );
        // Nested loops restore outer scope.
        let c2 = ctx(vec![(
            "rows",
            Json::arr(vec![Json::arr(vec![Json::int(1), Json::int(2)])]),
        )]);
        assert_eq!(
            render(
                "@foreach(rows as r)@foreach(r as n){{ n }}@endforeach|{{ loop.first }}@endforeach",
                &c2
            ),
            "12|true"
        );
        // Missing collection renders nothing; scalars error.
        assert_eq!(render("@foreach(nope as x)x@endforeach", &ctx(vec![])), "");
        assert!(
            Template::compile("@foreach(v as x)x@endforeach")
                .unwrap()
                .render(&ctx(vec![("v", Json::int(3))]))
                .is_err()
        );
    }

    #[test]
    fn includes_resolve_through_registry() {
        let mut ts = Templates::new();
        ts.add("button", "<a href=\"{{ url }}\">{{ label }}</a>")
            .unwrap();
        ts.add("page", "before @include(button) after").unwrap();
        let out = ts
            .render(
                "page",
                &ctx(vec![
                    ("url", Json::str("https://x.test/?a=1&b=2")),
                    ("label", Json::str("Go")),
                ]),
            )
            .unwrap();
        assert_eq!(
            out,
            "before <a href=\"https://x.test/?a=1&amp;b=2\">Go</a> after"
        );

        // Includes without a registry, and unknown names, error clearly.
        assert!(
            Template::compile("@include(x)")
                .unwrap()
                .render(&ctx(vec![]))
                .is_err()
        );
        assert!(ts.render("nope", &ctx(vec![])).is_err());
    }

    #[test]
    fn registry_render_errors_carry_the_template_name() {
        let mut ts = Templates::new();
        ts.add("broken", "@foreach(v as x)x@endforeach").unwrap();
        let err = ts
            .render("broken", &ctx(vec![("v", Json::int(3))]))
            .unwrap_err();
        assert!(err.contains("template broken"), "{err}");
    }

    #[test]
    fn include_cycles_are_capped() {
        let mut ts = Templates::new();
        ts.add("a", "@include(b)").unwrap();
        ts.add("b", "@include(a)").unwrap();
        let err = ts.render("a", &ctx(vec![])).unwrap_err();
        assert!(err.contains("depth limit"));
    }

    #[test]
    fn escapes_for_literals() {
        assert_eq!(render("a@@if b", &ctx(vec![])), "a@if b");
        assert_eq!(render("show @{{ name }}", &ctx(vec![])), "show {{ name }}");
        assert_eq!(
            render("email @example.com", &ctx(vec![])),
            "email @example.com"
        );
    }

    #[test]
    fn whitespace_trim_markers() {
        // `{{-` eats the whitespace before the value…
        let c = ctx(vec![("x", Json::str("v"))]);
        assert_eq!(render("a\n\n{{- x }}", &c), "av");
        // …`-}}` eats the whitespace after it…
        assert_eq!(render("{{ x -}}\n  b", &c), "vb");
        // …and the raw form supports both (`{!!-` trims the preceding "\n").
        assert_eq!(render("a\n{!!- x -!!}\nb", &c), "avb");
        // Text-only templates are untouched by the markers elsewhere.
        assert_eq!(render("a {{- x }} b", &c), "av b");
    }

    #[test]
    fn strict_mode_errors_on_missing_interpolation() {
        let t = Template::compile("[{{ here }}|{{ gone }}]").unwrap();
        let c = ctx(vec![("here", Json::str("y"))]);
        assert_eq!(t.render(&c).unwrap(), "[y|]");
        let err = t.render_strict(&c).unwrap_err();
        assert!(err.contains("missing value: gone"), "{err}");
        // A default filter covers the absence.
        let t2 = Template::compile("{{ gone | default(\"x\") }}").unwrap();
        assert_eq!(t2.render_strict(&c).unwrap(), "x");
        // Registry variant, with the name in the error.
        let mut ts = Templates::new();
        ts.add("page", "{{ gone }}").unwrap();
        let err = ts.render_strict("page", &c).unwrap_err();
        assert!(err.contains("template page"), "{err}");
        // Truthy @if and empty @foreach stay forgiving under strict.
        let t3 =
            Template::compile("@if(gone)t@else f@endif @foreach(none as x)x@endforeach").unwrap();
        assert_eq!(t3.render_strict(&c).unwrap(), " f ");
    }

    #[test]
    fn compile_errors_carry_lines() {
        for (src, needle) in [
            ("a\nb {{ oops", "line 2"),
            ("{!! x", "unclosed"),
            ("@if(x) no end", "end of template"),
            ("@endif", "unexpected @endif"),
            ("x @foreach(items) y @endforeach", "items as item"),
            ("@if() y @endif", "needs a value path"),
            ("{{ }}", "empty interpolation"),
            ("{{ x | }}", "empty filter"),
            ("{{ x | frobnicate }}", "unknown filter"),
            ("{{ x | default }}", "default(\"…\")"),
            ("@if(a == )y@endif", "two operands"),
        ] {
            let err = Template::compile(src)
                .err()
                .or_else(|| {
                    Template::compile(src)
                        .unwrap()
                        .render(&Json::obj(vec![]))
                        .err()
                })
                .unwrap_or_default();
            assert!(err.contains(needle), "{src:?} → {err:?}");
        }
    }

    #[test]
    fn utf8_text_survives() {
        let c = ctx(vec![("who", Json::str("mundu"))]);
        assert_eq!(
            render("Kaixo {{ who }} — ¡güenas! 🚀", &c),
            "Kaixo mundu — ¡güenas! 🚀"
        );
    }
}
