use crate::error::TemplateError;

pub(crate) enum Tok {
    Text(String),
    /// `url`: an escaped interpolation that opens a URL attribute value
    /// (`href="{{ x }}"`), where the scheme is decided — see [`UrlContext`].
    Interp {
        expr: String,
        raw: bool,
        url: bool,
    },
    If(String),
    ElseIf(String),
    Else,
    EndIf,
    Unless(String),
    EndUnless,
    Foreach(String),
    EndForeach,
    Forelse(String),
    Empty,
    EndForelse,
    Include(String),
    Extends(String),
    Section(String),
    EndSection,
    Yield(String),
    Parent,
}

pub(crate) struct Lexed {
    pub(crate) tok: Tok,
    pub(crate) line: usize,
}

/// Byte offset → 1-based line, by binary search over the line starts. Keeps
/// compile linear: counting newlines from the top per token was quadratic.
struct Lines {
    starts: Vec<usize>,
}

impl Lines {
    fn new(src: &str) -> Lines {
        let mut starts = vec![0];
        starts.extend(src.match_indices('\n').map(|(i, _)| i + 1));
        Lines { starts }
    }

    fn line(&self, offset: usize) -> usize {
        self.starts.partition_point(|&s| s <= offset)
    }
}

type ArgDirective = (&'static str, fn(String) -> Tok);
type BareDirective = (&'static str, fn() -> Tok);

/// Directives that take a parenthesised argument. No keyword is a prefix of
/// another, so the order does not matter.
const ARG_DIRECTIVES: [ArgDirective; 9] = [
    ("@if(", Tok::If),
    ("@elseif(", Tok::ElseIf),
    ("@unless(", Tok::Unless),
    ("@foreach(", Tok::Foreach),
    ("@forelse(", Tok::Forelse),
    ("@include(", Tok::Include),
    ("@extends(", Tok::Extends),
    ("@section(", Tok::Section),
    ("@yield(", Tok::Yield),
];

/// Bare directives. A directive only matches when the next character cannot
/// continue a word, so `@endforeach` never lexes as `@endforelse` and
/// `@elsewhere` stays text.
const BARE_DIRECTIVES: [BareDirective; 8] = [
    ("@endforeach", || Tok::EndForeach),
    ("@endforelse", || Tok::EndForelse),
    ("@endunless", || Tok::EndUnless),
    ("@endsection", || Tok::EndSection),
    ("@endif", || Tok::EndIf),
    ("@else", || Tok::Else),
    ("@empty", || Tok::Empty),
    ("@parent", || Tok::Parent),
];

struct Lexer<'s> {
    src: &'s str,
    lines: Lines,
    i: usize,
    text: String,
    text_at: usize,
    toks: Vec<Lexed>,
    url: UrlContext,
}

/// Attributes whose value is a URL that a browser may navigate to or fetch.
const URL_ATTRIBUTES: [&str; 9] = [
    "href",
    "src",
    "action",
    "formaction",
    "poster",
    "cite",
    "background",
    "ping",
    "manifest",
];

/// How much literal text is kept to recognise `name="` before an
/// interpolation.
const TAIL_BYTES: usize = 256;

/// Tracks whether the output is at the start of a URL attribute value — the
/// position that decides the URL's scheme. An interpolation there is
/// scheme-checked at render time, so `href="{{ url }}"` can never become
/// `javascript:`. Literal text closes the position; interpolations keep it
/// open (`href="{{ a }}{{ b }}"` checks both, since `a` may render empty).
/// Block directives are followed branch by branch, so every branch that can
/// render first in the value is checked.
#[derive(Default)]
struct UrlContext {
    /// The last literal text, at most [`TAIL_BYTES`].
    tail: String,
    open: bool,
    /// Per open block: (state when the block opened, any branch ended open).
    blocks: Vec<(bool, bool)>,
}

impl UrlContext {
    fn text(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.tail.push_str(s);
        if self.tail.len() > TAIL_BYTES {
            let mut cut = self.tail.len() - TAIL_BYTES;
            while !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail.drain(..cut);
        }
        self.open = opens_url_value(&self.tail);
    }

    fn directive(&mut self, tok: &Tok) {
        match tok {
            Tok::If(_) | Tok::Unless(_) | Tok::Foreach(_) | Tok::Forelse(_) => {
                self.blocks.push((self.open, false));
            }
            Tok::ElseIf(_) | Tok::Else | Tok::Empty => {
                if let Some((start, ended_open)) = self.blocks.last_mut() {
                    *ended_open |= self.open;
                    self.open = *start;
                }
            }
            Tok::EndIf | Tok::EndUnless | Tok::EndForeach | Tok::EndForelse => {
                if let Some((start, ended_open)) = self.blocks.pop() {
                    // A conditional can render nothing; a loop, zero times.
                    self.open |= ended_open || start;
                }
            }
            // A section renders wherever its @yield sits, not here.
            Tok::Section(_) | Tok::EndSection => self.open = false,
            _ => {}
        }
    }
}

/// Does `tail` end with `<url attribute> = ["']`, i.e. is the next output the
/// start of a URL attribute value?
fn opens_url_value(tail: &str) -> bool {
    let s = tail.trim_end();
    let s = s.strip_suffix(['"', '\'']).map_or(s, str::trim_end);
    let Some(s) = s.strip_suffix('=') else {
        return false;
    };
    let s = s.trim_end();
    URL_ATTRIBUTES.iter().any(|attr| {
        s.len() > attr.len()
            && s.is_char_boundary(s.len() - attr.len())
            && s[s.len() - attr.len()..].eq_ignore_ascii_case(attr)
            && s[..s.len() - attr.len()]
                .ends_with(|c: char| c.is_ascii_whitespace() || c == '/' || c == ':')
    })
}

pub(crate) fn lex(src: &str) -> Result<Vec<Lexed>, TemplateError> {
    let mut lx = Lexer {
        src,
        lines: Lines::new(src),
        i: 0,
        text: String::new(),
        text_at: 0,
        toks: Vec::new(),
        url: UrlContext::default(),
    };
    lx.run()?;
    Ok(lx.toks)
}

impl Lexer<'_> {
    fn run(&mut self) -> Result<(), TemplateError> {
        let src = self.src;
        while self.i < src.len() {
            let rest = &src[self.i..];
            let Some(special) = rest.find(['@', '{']) else {
                self.push_text(rest);
                self.i = src.len();
                break;
            };
            self.push_text(&rest[..special]);
            self.i += special;
            let rest = &src[self.i..];
            if rest.starts_with("@@") {
                self.push_text("@");
                self.i += 2;
            } else if rest.starts_with("@{{") {
                self.push_text("{{");
                self.i += 3;
            } else if rest.starts_with("{{--") {
                self.comment()?;
            } else if rest.starts_with("{!!") {
                self.interp("{!!", "!!}", true)?;
            } else if rest.starts_with("{{") {
                self.interp("{{", "}}", false)?;
            } else if !self.directive()? {
                // A lone `@` or `{`: both are ASCII, so one byte is one char.
                self.push_text(&rest[..1]);
                self.i += 1;
            }
        }
        self.flush();
        Ok(())
    }

    fn line(&self, offset: usize) -> usize {
        self.lines.line(offset)
    }

    fn push_text(&mut self, s: &str) {
        self.url.text(s);
        if self.text.is_empty() {
            self.text_at = self.i;
        }
        self.text.push_str(s);
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            let line = self.line(self.text_at);
            self.toks.push(Lexed {
                tok: Tok::Text(std::mem::take(&mut self.text)),
                line,
            });
        }
    }

    fn push(&mut self, tok: Tok, at: usize) {
        self.url.directive(&tok);
        self.flush();
        let line = self.line(at);
        self.toks.push(Lexed { tok, line });
    }

    /// `{{-- … --}}` disappears from the output, newlines and all.
    fn comment(&mut self) -> Result<(), TemplateError> {
        let body = &self.src[self.i + 4..];
        let end = body
            .find("--}}")
            .ok_or_else(|| TemplateError::at(self.line(self.i), "unclosed {{-- … --}}"))?;
        self.i += 4 + end + 4;
        Ok(())
    }

    /// One interpolation, escaped `{{ }}` or raw `{!! !!}`, honoring the
    /// `{{-` / `-}}` whitespace-trim markers.
    fn interp(&mut self, open: &str, close: &str, raw: bool) -> Result<(), TemplateError> {
        let start = self.i;
        let mut body = &self.src[start + open.len()..];
        let mut open_len = open.len();
        let trim_left = body.starts_with('-');
        if trim_left {
            body = &body[1..];
            open_len += 1;
        }
        let end = find_close(body, close).ok_or_else(|| {
            TemplateError::at(self.line(start), format!("unclosed {open} … {close}"))
        })?;
        let expr = &body[..end];
        let (expr, trim_right) = match expr.strip_suffix('-') {
            Some(e) => (e, true),
            None => (expr, false),
        };
        if trim_left {
            let kept = self.text.trim_end().len();
            self.text.truncate(kept);
        }
        self.push(
            Tok::Interp {
                expr: expr.trim().to_string(),
                raw,
                url: !raw && self.url.open,
            },
            start,
        );
        self.i = start + open_len + end + close.len();
        if trim_right {
            let rest = &self.src[self.i..];
            self.i += rest.len() - rest.trim_start().len();
        }
        Ok(())
    }

    /// Lex a `@directive` at the cursor. `Ok(false)` means the `@` is literal
    /// text (`email@example.com`, `@media`).
    fn directive(&mut self) -> Result<bool, TemplateError> {
        let at = self.i;
        let rest = &self.src[at..];
        for (kw, make) in ARG_DIRECTIVES {
            if let Some(after) = rest.strip_prefix(kw) {
                let len = matching_paren(after)
                    .ok_or_else(|| TemplateError::at(self.line(at), format!("unclosed {kw}…)")))?;
                let arg = after[..len].trim().to_string();
                self.push(make(arg), at);
                self.i = at + kw.len() + len + 1;
                return Ok(true);
            }
        }
        for (kw, make) in BARE_DIRECTIVES {
            if let Some(after) = rest.strip_prefix(kw)
                && !after.starts_with(|c: char| c.is_alphanumeric() || c == '_')
            {
                self.push(make(), at);
                self.i = at + kw.len();
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Offset of the delimiter that closes an interpolation, skipping quoted
/// filter arguments: `{{ x | default("}}") }}` closes at the last `}}`. A
/// stray unbalanced quote falls back to the first delimiter.
fn find_close(body: &str, close: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in body.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if body[i..].starts_with(close) => return Some(i),
            None => {}
        }
    }
    body.find(close)
}

/// Byte length up to the `)` that closes an already-opened paren, honoring
/// nesting (`@if(!(a == b))`) and quoted literals (`@if(a == "x)")`).
fn matching_paren(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_one_based_and_count_newlines_before_the_offset() {
        let l = Lines::new("a\nbc\n\nd");
        assert_eq!(l.line(0), 1);
        assert_eq!(l.line(1), 1);
        assert_eq!(l.line(2), 2);
        assert_eq!(l.line(5), 3);
        assert_eq!(l.line(6), 4);
    }
}
