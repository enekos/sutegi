//! A small **Blade-style template engine** over [`sutegi_json::Json`]
//! contexts. Compile once, render many times.
//!
//! ```text
//! {{ user.name }}          HTML-escaped interpolation (dot paths; items.0 indexes)
//! {!! body_html !!}        raw interpolation (trusted content only)
//! {{ name | upper }}       filters: upper · lower · trim · capitalize · url ·
//!                          safe_url · length · join(", ") · json · default("…")
//! {{- x -}}                trims whitespace around the interpolation
//! {{-- note --}}           comment, never rendered
//! @if(cond) … @elseif(cond) … @else … @endif
//! @unless(cond) … @else … @endunless
//!     cond: a path (truthiness), a comparison (count > 0, plan == "pro"),
//!     combined with !, &&, || and parentheses
//! @foreach(items as item) … @endforeach      arrays, or object values
//! @foreach(items as key => item) … @endforeach   with the index or key
//! @forelse(items as item) … @empty … @endforelse
//!     loop.index · iteration · count · remaining · first · last · even ·
//!     odd · depth inside any loop
//! @include(partial)        render another registered template here
//! @extends(layout)         render `layout` with our sections in its yields
//! @section(name) … @endsection     content for the layout's @yield(name);
//!                          @parent inside it renders the layout's own section
//! @section(name, "value")  inline section (escaped)
//! @yield(name, "default")  the layout's slot; the default is optional
//! @@ and @{{               escape to a literal `@` / `{{`
//! ```
//!
//! `{{ }}` escaping knows one context beyond HTML text: an interpolation
//! that starts a URL attribute value (`href`, `src`, `action`, `formaction`,
//! `poster`, `cite`, `background`, `ping`, `manifest`) is scheme-checked
//! first, so `<a href="{{ url }}">` renders `about:invalid` for
//! `javascript:` and `data:` URLs — see [`sanitize_url`]. Elsewhere, pipe
//! through `safe_url` yourself. `json` output is safe inside `<script>`
//! (`<`, `>`, `&`, `'`, U+2028/2029 become `\uXXXX`). One render is
//! bounded in nodes visited and bytes produced, so include or section
//! fan-out cannot run away.
//!
//! Missing values render as empty (Blade-forgiving); truthiness is JSON-ish:
//! `null`, `false`, `0`, `""`, and `[]` are false, everything else true.
//! [`Templates::render_strict`] / [`Template::render_strict`] instead error on
//! a missing interpolation or comparison path, and on a `@yield` with neither
//! a section nor a default — the CI-friendly mode that catches misspelled keys
//! before the mail leaves the building. [`Templates::check`] verifies that
//! every `@include` and `@extends` resolves, at startup rather than at the
//! first render.
//!
//! ```
//! use sutegi_template::Templates;
//! use sutegi_json::Json;
//!
//! let mut t = Templates::new();
//! t.add("layout", "<main>@yield(content)</main>").unwrap();
//! t.add("hello", "@extends(layout)@section(content)Hi {{ name }}!@endsection").unwrap();
//! t.check().unwrap();
//! let out = t.render("hello", &Json::obj(vec![("name", Json::str("Eneko"))])).unwrap();
//! assert_eq!(out, "<main>Hi Eneko!</main>");
//! ```

mod error;
mod expr;
mod filter;
mod lex;
mod parse;
mod render;

use std::borrow::Cow;
use std::collections::BTreeMap;
use sutegi_json::Json;

pub use error::TemplateError;
use parse::Ast;
use render::Render;

/// A compiled template. Compile with [`Template::compile`]; render with
/// [`Template::render`] (no `@include` / `@extends`) or through a
/// [`Templates`] registry.
pub struct Template {
    ast: Ast,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Template>();
    assert_send_sync::<Templates>();
};

impl std::fmt::Debug for Template {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Template")
            .field("extends", &self.ast.extends.as_ref().map(|(name, _)| name))
            .finish_non_exhaustive()
    }
}

impl Template {
    /// Compile a source string.
    ///
    /// # Errors
    ///
    /// A syntax error, with its line number.
    pub fn compile(src: &str) -> Result<Template, TemplateError> {
        let ast = parse::parse(lex::lex(src)?)?;
        Ok(Template { ast })
    }

    /// Render against a context. `@include` and `@extends` need a registry —
    /// use [`Templates::render`] for those.
    ///
    /// # Errors
    ///
    /// `@foreach` over a scalar, or an `@include` / `@extends`.
    pub fn render(&self, ctx: &Json) -> Result<String, TemplateError> {
        self.render_with(ctx, false)
    }

    /// Strict render: a missing interpolation or comparison path is an error
    /// instead of empty output. `@if` truthiness and `@foreach` over a missing
    /// collection stay forgiving (absent means false/empty).
    ///
    /// # Errors
    ///
    /// As [`Template::render`], plus any missing value.
    pub fn render_strict(&self, ctx: &Json) -> Result<String, TemplateError> {
        self.render_with(ctx, true)
    }

    fn render_with(&self, ctx: &Json, strict: bool) -> Result<String, TemplateError> {
        let mut out = String::new();
        Render::new(ctx, None, strict).view(self, None, 0, &mut out)?;
        Ok(out)
    }
}

/// A named-template registry: partials and layouts resolve through it.
#[derive(Default)]
pub struct Templates {
    map: BTreeMap<String, Template>,
}

impl std::fmt::Debug for Templates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.map.keys()).finish()
    }
}

impl Templates {
    pub fn new() -> Templates {
        Templates::default()
    }

    /// Compile and register `src` under `name` (replacing any previous one).
    ///
    /// # Errors
    ///
    /// A syntax error, carrying `name` and the line.
    pub fn add(&mut self, name: &str, src: &str) -> Result<(), TemplateError> {
        let t = Template::compile(src).map_err(|e| e.in_template(name))?;
        self.map.insert(name.to_string(), t);
        Ok(())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// The registered names, in sorted order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(String::as_str)
    }

    fn entry(&self, name: &str) -> Option<(&str, &Template)> {
        self.map.get_key_value(name).map(|(k, t)| (k.as_str(), t))
    }

    /// Verify the registry as a whole: every `@include` and `@extends` names
    /// a registered template, and no layout chain loops. Call it once after
    /// registering everything, so a typo fails at startup instead of on the
    /// first request that happens to reach it.
    ///
    /// # Errors
    ///
    /// The first unresolved name or layout cycle, with template and line.
    pub fn check(&self) -> Result<(), TemplateError> {
        for (name, t) in &self.map {
            let mut refs = Vec::new();
            parse::references(&t.ast.nodes, &mut refs);
            for s in &t.ast.sections {
                parse::references(&s.body, &mut refs);
            }
            if let Some((missing, line)) = refs.into_iter().find(|(r, _)| !self.contains(r)) {
                return Err(TemplateError::at(
                    line,
                    format!("@include: unknown template {missing}"),
                )
                .in_template(name));
            }
            let mut chain = vec![name.as_str()];
            let (mut owner, mut extends) = (name.as_str(), t.ast.extends.as_ref());
            while let Some((layout, line)) = extends {
                let Some((layout, lt)) = self.entry(layout) else {
                    return Err(TemplateError::at(
                        *line,
                        format!("@extends: unknown template {layout}"),
                    )
                    .in_template(owner));
                };
                if chain.contains(&layout) {
                    chain.push(layout);
                    return Err(TemplateError::at(
                        *line,
                        format!("@extends cycle: {}", chain.join(" → ")),
                    )
                    .in_template(owner));
                }
                chain.push(layout);
                (owner, extends) = (layout, lt.ast.extends.as_ref());
            }
        }
        Ok(())
    }

    /// Render a registered template; `@include` and `@extends` resolve
    /// against this registry.
    ///
    /// # Errors
    ///
    /// An unknown name, or a render failure carrying the template name and
    /// line where it happened.
    pub fn render(&self, name: &str, ctx: &Json) -> Result<String, TemplateError> {
        self.render_named(name, ctx, false)
    }

    /// Strict variant of [`Templates::render`] — see
    /// [`Template::render_strict`].
    ///
    /// # Errors
    ///
    /// As [`Templates::render`], plus any missing value or unfilled `@yield`.
    pub fn render_strict(&self, name: &str, ctx: &Json) -> Result<String, TemplateError> {
        self.render_named(name, ctx, true)
    }

    fn render_named(&self, name: &str, ctx: &Json, strict: bool) -> Result<String, TemplateError> {
        let (name, t) = self
            .entry(name)
            .ok_or_else(|| TemplateError::new(format!("unknown template: {name}")))?;
        let mut out = String::new();
        Render::new(ctx, Some(self), strict).view(t, Some(name), 0, &mut out)?;
        Ok(out)
    }
}

/// What a scheme-checked URL becomes when its scheme is not allowed.
pub const INVALID_URL: &str = "about:invalid";

/// Is `url` safe to put in a link or resource attribute: relative (no
/// scheme), or `http`, `https`, `mailto` or `tel`? Parsed the way browsers
/// do — leading spaces and controls are skipped and tabs and newlines
/// ignored, so `" java\tscript:"` is still `javascript:`. Any `:` before the
/// first `/`, `?` or `#` counts as a scheme separator.
pub fn is_safe_url(url: &str) -> bool {
    const ALLOWED: [&str; 4] = ["http", "https", "mailto", "tel"];
    const LONGEST: usize = 6;
    let mut scheme = [0u8; LONGEST];
    let mut len = 0usize;
    for c in url.trim_start_matches(|c: char| c <= ' ').chars() {
        match c {
            '\t' | '\n' | '\r' => {}
            ':' => {
                let scheme = scheme.get(..len).unwrap_or_default();
                return len <= LONGEST
                    && ALLOWED
                        .iter()
                        .any(|a| a.as_bytes().eq_ignore_ascii_case(scheme));
            }
            '/' | '?' | '#' => return true,
            c => {
                if let Some(slot) = scheme.get_mut(len) {
                    *slot = u8::try_from(c).unwrap_or(0);
                }
                len = len.saturating_add(1);
            }
        }
    }
    true
}

/// `url` itself when [`is_safe_url`], otherwise [`INVALID_URL`]. Applied
/// automatically to `{{ }}` at the start of a URL attribute value, and by
/// the `safe_url` filter.
pub fn sanitize_url(url: &str) -> Cow<'_, str> {
    if is_safe_url(url) {
        Cow::Borrowed(url)
    } else {
        Cow::Borrowed(INVALID_URL)
    }
}

/// HTML-escape `&`, `<`, `>`, `"`, `'`.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    html_escape_into(&mut out, s);
    out
}

/// Append `s` HTML-escaped. Runs that need no escaping are copied whole.
pub(crate) fn html_escape_into(out: &mut String, s: &str) {
    let mut run = 0;
    for (i, b) in s.bytes().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        out.push_str(&s[run..i]);
        out.push_str(esc);
        run = i + 1;
    }
    out.push_str(&s[run..]);
}
