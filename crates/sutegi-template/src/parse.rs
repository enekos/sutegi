use crate::error::TemplateError;
use crate::expr::{Expr, Path, parse_expr, parse_literal, parse_path};
use crate::filter::{Filter, display, parse_interp};
use crate::html_escape;
use crate::lex::{Lexed, Tok};

/// Maximum nesting of block directives. Guards the recursive-descent parser
/// (and the matching recursive render) against a stack-overflow abort from
/// pathologically nested input.
const MAX_PARSE_DEPTH: usize = 128;

pub(crate) enum Node {
    Text(String),
    Interp {
        path: Path,
        filters: Vec<Filter>,
        raw: bool,
        /// Opens a URL attribute value: scheme-checked before escaping.
        url: bool,
        line: usize,
    },
    If {
        cond: Expr,
        then: Vec<Node>,
        els: Vec<Node>,
        line: usize,
    },
    Foreach {
        path: Path,
        key: Option<String>,
        var: String,
        body: Vec<Node>,
        /// `@forelse … @empty … @endforelse`: rendered when nothing iterates.
        empty: Vec<Node>,
        line: usize,
    },
    Include {
        name: String,
        line: usize,
    },
    Yield {
        name: String,
        default: Option<String>,
        line: usize,
    },
    /// `@parent` inside a `@section`: the overridden layout section.
    Parent {
        line: usize,
    },
}

pub(crate) struct Section {
    pub(crate) name: String,
    pub(crate) body: Vec<Node>,
}

/// One compiled source: either a plain body, or — for a template that
/// `@extends` a layout — the layout name plus the sections it fills.
pub(crate) struct Ast {
    pub(crate) nodes: Vec<Node>,
    pub(crate) extends: Option<(String, usize)>,
    pub(crate) sections: Vec<Section>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    ElseIf,
    Else,
    EndIf,
    EndUnless,
    EndForeach,
    Empty,
    EndForelse,
    EndSection,
}

impl Stop {
    fn of(tok: &Tok) -> Option<Stop> {
        Some(match tok {
            Tok::ElseIf(_) => Stop::ElseIf,
            Tok::Else => Stop::Else,
            Tok::EndIf => Stop::EndIf,
            Tok::EndUnless => Stop::EndUnless,
            Tok::EndForeach => Stop::EndForeach,
            Tok::Empty => Stop::Empty,
            Tok::EndForelse => Stop::EndForelse,
            Tok::EndSection => Stop::EndSection,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Stop::ElseIf => "@elseif",
            Stop::Else => "@else",
            Stop::EndIf => "@endif",
            Stop::EndUnless => "@endunless",
            Stop::EndForeach => "@endforeach",
            Stop::Empty => "@empty",
            Stop::EndForelse => "@endforelse",
            Stop::EndSection => "@endsection",
        }
    }
}

/// A parsed block and the stop directive that ended it (`None` at the end
/// of the input).
type Block = (Vec<Node>, Option<(Stop, Lexed)>);

struct Parser {
    toks: std::vec::IntoIter<Lexed>,
    peeked: Option<Lexed>,
    extends: Option<(String, usize)>,
    sections: Vec<Section>,
    in_section: bool,
}

pub(crate) fn parse(toks: Vec<Lexed>) -> Result<Ast, TemplateError> {
    let mut p = Parser {
        toks: toks.into_iter(),
        peeked: None,
        extends: None,
        sections: Vec::new(),
        in_section: false,
    };
    let (nodes, _) = p.block(&[], 0, 0)?;
    if p.extends.is_some() {
        if let Some(node) = nodes.iter().find(|n| !is_blank(n)) {
            let e = TemplateError::new(
                "a template that @extends a layout may only hold @section blocks",
            );
            return Err(match node_line(node) {
                Some(line) => e.with_line(line),
                None => e,
            });
        }
        return Ok(Ast {
            nodes: Vec::new(),
            extends: p.extends,
            sections: p.sections,
        });
    }
    if let Some(s) = p.sections.first() {
        return Err(TemplateError::new(format!(
            "@section({}) without @extends: sections fill a layout's @yield",
            s.name
        )));
    }
    Ok(Ast {
        nodes,
        extends: None,
        sections: Vec::new(),
    })
}

fn is_blank(node: &Node) -> bool {
    matches!(node, Node::Text(t) if t.trim().is_empty())
}

fn node_line(node: &Node) -> Option<usize> {
    match node {
        Node::Text(_) => None,
        Node::Interp { line, .. }
        | Node::If { line, .. }
        | Node::Foreach { line, .. }
        | Node::Include { line, .. }
        | Node::Yield { line, .. }
        | Node::Parent { line } => Some(*line),
    }
}

impl Parser {
    fn next(&mut self) -> Option<Lexed> {
        self.peeked.take().or_else(|| self.toks.next())
    }

    /// Parse nodes until one of `stops` (returned, consumed) or the end of
    /// input (only legal at the top level, where `stops` is empty).
    fn block(
        &mut self,
        stops: &[Stop],
        depth: usize,
        open_line: usize,
    ) -> Result<Block, TemplateError> {
        if depth > MAX_PARSE_DEPTH {
            return Err(TemplateError::at(
                open_line,
                format!("template nesting exceeds the limit of {MAX_PARSE_DEPTH}"),
            ));
        }
        let mut nodes = Vec::new();
        while let Some(lexed) = self.next() {
            let line = lexed.line;
            if let Some(stop) = Stop::of(&lexed.tok) {
                if stops.contains(&stop) {
                    return Ok((nodes, Some((stop, lexed))));
                }
                return Err(TemplateError::at(
                    line,
                    format!("unexpected {}", stop.name()),
                ));
            }
            match lexed.tok {
                Tok::Text(t) => nodes.push(Node::Text(t)),
                Tok::Interp { expr, raw, url } => {
                    let (path, filters) =
                        parse_interp(&expr).map_err(|e| TemplateError::at(line, e))?;
                    nodes.push(Node::Interp {
                        path,
                        filters,
                        raw,
                        url,
                        line,
                    });
                }
                Tok::Include(arg) => {
                    let name =
                        name_arg(&arg, "@include").map_err(|e| TemplateError::at(line, e))?;
                    nodes.push(Node::Include { name, line });
                }
                Tok::If(cond) => nodes.push(self.if_chain(&cond, false, depth, line)?),
                Tok::Unless(cond) => nodes.push(self.if_chain(&cond, true, depth, line)?),
                Tok::Foreach(header) => nodes.push(self.foreach(&header, false, depth, line)?),
                Tok::Forelse(header) => nodes.push(self.foreach(&header, true, depth, line)?),
                Tok::Yield(arg) => {
                    let (name, default) =
                        name_and_literal(&arg, "@yield").map_err(|e| TemplateError::at(line, e))?;
                    nodes.push(Node::Yield {
                        name,
                        default,
                        line,
                    });
                }
                Tok::Parent => {
                    if !self.in_section {
                        return Err(TemplateError::at(line, "@parent outside a @section"));
                    }
                    nodes.push(Node::Parent { line });
                }
                Tok::Extends(arg) => {
                    if depth > 0 {
                        return Err(TemplateError::at(line, "@extends must be at the top level"));
                    }
                    if self.extends.is_some() {
                        return Err(TemplateError::at(line, "a template can @extends only once"));
                    }
                    let name =
                        name_arg(&arg, "@extends").map_err(|e| TemplateError::at(line, e))?;
                    self.extends = Some((name, line));
                }
                Tok::Section(arg) => self.section(&arg, depth, line)?,
                _ => unreachable!("stop tokens are handled above"),
            }
        }
        match stops.first() {
            None => Ok((nodes, None)),
            Some(stop) => Err(TemplateError::at(
                open_line,
                format!(
                    "unexpected end of template inside a block (missing {})",
                    stop.name()
                ),
            )),
        }
    }

    /// `@if` / `@unless` with any `@elseif`s and an optional `@else`.
    fn if_chain(
        &mut self,
        cond: &str,
        unless: bool,
        depth: usize,
        line: usize,
    ) -> Result<Node, TemplateError> {
        let mut cond = parse_expr(cond).map_err(|e| TemplateError::at(line, e))?;
        if unless {
            cond = Expr::Not(Box::new(cond));
        }
        let end = if unless { Stop::EndUnless } else { Stop::EndIf };
        let stops: &[Stop] = if unless {
            &[Stop::Else, Stop::EndUnless]
        } else {
            &[Stop::ElseIf, Stop::Else, Stop::EndIf]
        };
        let (then, stop) = self.block(stops, depth + 1, line)?;
        let els = match stop {
            Some((Stop::ElseIf, lexed)) => {
                let Tok::ElseIf(next) = lexed.tok else {
                    unreachable!("Stop::ElseIf comes from Tok::ElseIf")
                };
                vec![self.if_chain(&next, false, depth + 1, lexed.line)?]
            }
            Some((Stop::Else, _)) => self.block(&[end], depth + 1, line)?.0,
            _ => Vec::new(),
        };
        Ok(Node::If {
            cond,
            then,
            els,
            line,
        })
    }

    fn foreach(
        &mut self,
        header: &str,
        forelse: bool,
        depth: usize,
        line: usize,
    ) -> Result<Node, TemplateError> {
        let what = if forelse { "@forelse" } else { "@foreach" };
        let bad = || {
            TemplateError::at(
                line,
                format!("{what} expects `items as item` or `items as key => item`"),
            )
        };
        let (path, binding) = header.split_once(" as ").ok_or_else(bad)?;
        let (key, var) = match binding.split_once("=>") {
            Some((k, v)) => (Some(k.trim()), v.trim()),
            None => (None, binding.trim()),
        };
        let ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !ident(var) || key.is_some_and(|k| !ident(k)) {
            return Err(bad());
        }
        let path = parse_path(path.trim()).map_err(|e| TemplateError::at(line, e))?;
        let (body, empty) = if forelse {
            let (body, stop) = self.block(&[Stop::Empty, Stop::EndForelse], depth + 1, line)?;
            let empty = match stop {
                Some((Stop::Empty, _)) => self.block(&[Stop::EndForelse], depth + 1, line)?.0,
                _ => Vec::new(),
            };
            (body, empty)
        } else {
            (
                self.block(&[Stop::EndForeach], depth + 1, line)?.0,
                Vec::new(),
            )
        };
        Ok(Node::Foreach {
            path,
            key: key.map(str::to_string),
            var: var.to_string(),
            body,
            empty,
            line,
        })
    }

    /// `@section(name) … @endsection` or the inline `@section(name, "value")`.
    fn section(&mut self, arg: &str, depth: usize, line: usize) -> Result<(), TemplateError> {
        if depth > 0 || self.in_section {
            return Err(TemplateError::at(line, "@section must be at the top level"));
        }
        let (name, inline) =
            name_and_literal(arg, "@section").map_err(|e| TemplateError::at(line, e))?;
        if self.sections.iter().any(|s| s.name == name) {
            return Err(TemplateError::at(
                line,
                format!("duplicate @section({name})"),
            ));
        }
        let body = match inline {
            Some(value) => vec![Node::Text(html_escape(&value))],
            None => {
                self.in_section = true;
                let r = self.block(&[Stop::EndSection], depth + 1, line);
                self.in_section = false;
                r?.0
            }
        };
        self.sections.push(Section { name, body });
        Ok(())
    }
}

/// A template or section name: bare (`card`) or quoted (`"card"`).
fn name_arg(arg: &str, what: &str) -> Result<String, String> {
    let name = arg.trim().trim_matches(['"', '\'']).trim();
    if name.is_empty() {
        return Err(format!("{what} needs a template name"));
    }
    Ok(name.to_string())
}

/// `name` or `name, "literal"` — the literal displayed as a string.
fn name_and_literal(arg: &str, what: &str) -> Result<(String, Option<String>), String> {
    let Some((name, lit)) = split_top_comma(arg) else {
        return Ok((name_arg(arg, what)?, None));
    };
    let value = parse_literal(lit.trim())
        .ok_or_else(|| format!("{what} value must be a literal: {}", lit.trim()))?;
    Ok((name_arg(name, what)?, Some(display(&value).into_owned())))
}

fn split_top_comma(s: &str) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == ',' => return Some((&s[..i], &s[i + 1..])),
            None => {}
        }
    }
    None
}

/// Every template a node tree names, for [`crate::Templates::check`].
pub(crate) fn references<'a>(nodes: &'a [Node], out: &mut Vec<(&'a str, usize)>) {
    for node in nodes {
        match node {
            Node::Include { name, line } => out.push((name, *line)),
            Node::If { then, els, .. } => {
                references(then, out);
                references(els, out);
            }
            Node::Foreach { body, empty, .. } => {
                references(body, out);
                references(empty, out);
            }
            _ => {}
        }
    }
}
