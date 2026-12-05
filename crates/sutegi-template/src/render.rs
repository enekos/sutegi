//! The render walk. Values are borrowed from the context wherever possible:
//! a lookup or a loop variable is a reference into the caller's `Json`, not a
//! clone of the subtree, so rendering a large context allocates little more
//! than the output string.

use std::borrow::Cow;
use std::collections::BTreeMap;
use sutegi_json::Json;

use crate::error::TemplateError;
use crate::expr::{Expr, Operand, compare, is_truthy};
use crate::filter::{Filter, apply, display};
use crate::parse::Node;
use crate::{Template, Templates, html_escape_into, sanitize_url};

/// Maximum nesting of `@include`, `@extends` and `@yield`. Stops include and
/// layout cycles, and a section that yields itself.
const MAX_INCLUDE_DEPTH: usize = 32;

/// Total nodes one render may visit. Depth caps alone do not bound work: a
/// partial that includes the next one twice, or a section that yields
/// another twice, doubles per level — 2^31 renders within the depth cap.
const MAX_RENDER_STEPS: usize = 1 << 22;

/// Total output one render may produce (32 MiB).
const MAX_OUTPUT_BYTES: usize = 32 << 20;

static NULL: Json = Json::Null;

enum Scope<'a> {
    Borrowed(&'a str, &'a Json),
    /// A loop key, or an item of a collection that was itself computed.
    Owned(&'a str, Json),
    Loop {
        index: usize,
        count: usize,
        depth: usize,
    },
}

#[derive(Clone, Copy)]
struct SectionRef<'a> {
    owner: Option<&'a str>,
    body: &'a [Node],
}

/// The sections of one `@extends` chain, keyed by name. Each chain runs from
/// the most-derived template to the base layout; `@yield` renders the first
/// entry and `@parent` steps to the next.
type Frame<'a> = BTreeMap<&'a str, Vec<SectionRef<'a>>>;

pub(crate) struct Render<'a> {
    root: &'a Json,
    registry: Option<&'a Templates>,
    strict: bool,
    scopes: Vec<Scope<'a>>,
    frames: Vec<Frame<'a>>,
    /// The sections being rendered, innermost last, as (name, chain index).
    current: Vec<(&'a str, usize)>,
    /// Nodes visited so far, against [`MAX_RENDER_STEPS`].
    steps: usize,
}

fn named(e: TemplateError, name: Option<&str>) -> TemplateError {
    match name {
        Some(n) => e.in_template(n),
        None => e,
    }
}

impl<'a> Render<'a> {
    pub(crate) fn new(root: &'a Json, registry: Option<&'a Templates>, strict: bool) -> Render<'a> {
        Render {
            root,
            registry,
            strict,
            scopes: Vec::new(),
            frames: Vec::new(),
            current: Vec::new(),
            steps: 0,
        }
    }

    pub(crate) fn view(
        &mut self,
        t: &'a Template,
        name: Option<&'a str>,
        depth: usize,
        out: &mut String,
    ) -> Result<(), TemplateError> {
        if t.ast.extends.is_none() {
            return self
                .nodes(&t.ast.nodes, depth, out)
                .map_err(|e| named(e, name));
        }
        let registry = self.registry.ok_or_else(|| {
            named(
                TemplateError::new("@extends needs a Templates registry"),
                name,
            )
        })?;
        let mut frame = Frame::new();
        let (mut cur, mut cur_name, mut depth) = (t, name, depth);
        while let Some((layout, line)) = &cur.ast.extends {
            for s in &cur.ast.sections {
                frame.entry(s.name.as_str()).or_default().push(SectionRef {
                    owner: cur_name,
                    body: &s.body,
                });
            }
            depth += 1;
            if depth > MAX_INCLUDE_DEPTH {
                let e = TemplateError::at(
                    *line,
                    format!("@extends({layout}): layout depth limit reached"),
                );
                return Err(named(e, cur_name));
            }
            let (layout_name, layout) = registry.entry(layout).ok_or_else(|| {
                named(
                    TemplateError::at(*line, format!("@extends: unknown template {layout}")),
                    cur_name,
                )
            })?;
            cur = layout;
            cur_name = Some(layout_name);
        }
        self.frames.push(frame);
        let r = self.nodes(&cur.ast.nodes, depth, out);
        self.frames.pop();
        r.map_err(|e| named(e, cur_name))
    }

    fn nodes(
        &mut self,
        nodes: &'a [Node],
        depth: usize,
        out: &mut String,
    ) -> Result<(), TemplateError> {
        nodes.iter().try_for_each(|n| self.node(n, depth, out))
    }

    fn node(
        &mut self,
        node: &'a Node,
        depth: usize,
        out: &mut String,
    ) -> Result<(), TemplateError> {
        self.steps += 1;
        if self.steps > MAX_RENDER_STEPS {
            return Err(TemplateError::new(format!(
                "render budget exceeded: more than {MAX_RENDER_STEPS} nodes"
            )));
        }
        self.node_inner(node, depth, out)?;
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(TemplateError::new(format!(
                "render budget exceeded: output over {MAX_OUTPUT_BYTES} bytes"
            )));
        }
        Ok(())
    }

    fn node_inner(
        &mut self,
        node: &'a Node,
        depth: usize,
        out: &mut String,
    ) -> Result<(), TemplateError> {
        match node {
            Node::Text(t) => out.push_str(t),
            Node::Interp {
                path,
                filters,
                raw,
                url,
                line,
            } => {
                let value = self.lookup(path);
                if self.strict && value.is_none() && !filters.iter().any(Filter::is_default) {
                    return Err(TemplateError::at(
                        *line,
                        format!("missing value: {}", path.join(".")),
                    ));
                }
                let value = if filters.is_empty() {
                    value.unwrap_or(Cow::Borrowed(&NULL))
                } else {
                    apply(value, filters)
                };
                let s = display(&value);
                if *raw {
                    out.push_str(&s);
                } else if *url {
                    html_escape_into(out, &sanitize_url(&s));
                } else {
                    html_escape_into(out, &s);
                }
            }
            Node::If {
                cond,
                then,
                els,
                line,
            } => {
                let truthy = self.eval(cond).map_err(|e| e.with_line(*line))?;
                self.nodes(if truthy { then } else { els }, depth, out)?;
            }
            Node::Foreach {
                path,
                key,
                var,
                body,
                empty,
                line,
            } => {
                let iterated = self.foreach(path, key.as_deref(), var, body, depth, out, *line)?;
                if iterated == 0 {
                    self.nodes(empty, depth, out)?;
                }
            }
            Node::Include { name, line } => {
                let registry = self.registry.ok_or_else(|| {
                    TemplateError::at(
                        *line,
                        format!("@include({name}) needs a Templates registry"),
                    )
                })?;
                if depth >= MAX_INCLUDE_DEPTH {
                    return Err(TemplateError::at(
                        *line,
                        format!("@include({name}): include depth limit reached"),
                    ));
                }
                let (name, t) = registry.entry(name).ok_or_else(|| {
                    TemplateError::at(*line, format!("@include: unknown template {name}"))
                })?;
                self.view(t, Some(name), depth + 1, out)?;
            }
            Node::Yield {
                name,
                default,
                line,
            } => {
                let section = self
                    .frames
                    .last()
                    .and_then(|f| f.get(name.as_str()))
                    .and_then(|chain| chain.first())
                    .copied();
                match (section, default) {
                    (Some(s), _) => self.section(name, 0, s, depth, *line, out)?,
                    (None, Some(d)) => html_escape_into(out, d),
                    (None, None) if self.strict => {
                        return Err(TemplateError::at(
                            *line,
                            format!("no @section fills @yield({name})"),
                        ));
                    }
                    (None, None) => {}
                }
            }
            Node::Parent { line } => {
                let Some(&(name, idx)) = self.current.last() else {
                    return Ok(());
                };
                let parent = self
                    .frames
                    .last()
                    .and_then(|f| f.get(name))
                    .and_then(|chain| chain.get(idx + 1))
                    .copied();
                if let Some(s) = parent {
                    self.section(name, idx + 1, s, depth, *line, out)?;
                }
            }
        }
        Ok(())
    }

    fn section(
        &mut self,
        name: &'a str,
        idx: usize,
        s: SectionRef<'a>,
        depth: usize,
        line: usize,
        out: &mut String,
    ) -> Result<(), TemplateError> {
        if depth >= MAX_INCLUDE_DEPTH {
            return Err(TemplateError::at(
                line,
                format!("@yield({name}): depth limit reached"),
            ));
        }
        self.current.push((name, idx));
        let r = self.nodes(s.body, depth + 1, out);
        self.current.pop();
        r.map_err(|e| named(e, s.owner))
    }

    /// Render a loop body once per item; returns how many items there were.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call site, all borrowed node fields"
    )]
    fn foreach(
        &mut self,
        path: &[String],
        key: Option<&'a str>,
        var: &'a str,
        body: &'a [Node],
        depth: usize,
        out: &mut String,
        line: usize,
    ) -> Result<usize, TemplateError> {
        let loop_depth = 1 + self
            .scopes
            .iter()
            .filter(|s| matches!(s, Scope::Loop { .. }))
            .count();
        let mut each = |r: &mut Self, index: usize, count: usize, k: Json, v: Cow<'a, Json>| {
            let base = r.scopes.len();
            if let Some(key) = key {
                r.scopes.push(Scope::Owned(key, k));
            }
            r.scopes.push(match v {
                Cow::Borrowed(v) => Scope::Borrowed(var, v),
                Cow::Owned(v) => Scope::Owned(var, v),
            });
            r.scopes.push(Scope::Loop {
                index,
                count,
                depth: loop_depth,
            });
            let res = r.nodes(body, depth, out);
            r.scopes.truncate(base);
            res
        };
        let index_key = |i: usize, want: bool| {
            if want {
                Json::num(i as f64)
            } else {
                Json::Null
            }
        };
        let want_key = key.is_some();
        match self.lookup(path) {
            None => Ok(0),
            Some(Cow::Borrowed(v)) => match v {
                Json::Null => Ok(0),
                Json::Arr(items) => {
                    for (i, item) in items.iter().enumerate() {
                        each(
                            self,
                            i,
                            items.len(),
                            index_key(i, want_key),
                            Cow::Borrowed(item),
                        )?;
                    }
                    Ok(items.len())
                }
                Json::Obj(map) => {
                    for (i, (k, item)) in map.iter().enumerate() {
                        each(
                            self,
                            i,
                            map.len(),
                            Json::str(k.as_str()),
                            Cow::Borrowed(item),
                        )?;
                    }
                    Ok(map.len())
                }
                other => Err(not_iterable(other, line)),
            },
            Some(Cow::Owned(v)) => match v {
                Json::Null => Ok(0),
                Json::Arr(items) => {
                    let n = items.len();
                    for (i, item) in items.into_iter().enumerate() {
                        each(self, i, n, index_key(i, want_key), Cow::Owned(item))?;
                    }
                    Ok(n)
                }
                Json::Obj(map) => {
                    let n = map.len();
                    for (i, (k, item)) in map.into_iter().enumerate() {
                        each(self, i, n, Json::Str(k), Cow::Owned(item))?;
                    }
                    Ok(n)
                }
                other => Err(not_iterable(&other, line)),
            },
        }
    }

    /// Resolve a dot path: the first segment tries loop variables (innermost
    /// first), then the root context. `None` means missing, as distinct from
    /// a present `null`.
    fn lookup(&self, path: &[String]) -> Option<Cow<'a, Json>> {
        let (first, rest) = path.split_first()?;
        let mut cur = None;
        for scope in self.scopes.iter().rev() {
            match scope {
                Scope::Borrowed(name, v) if name == first => {
                    cur = Some(Cow::Borrowed(*v));
                    break;
                }
                Scope::Owned(name, v) if name == first => {
                    cur = Some(Cow::Owned(v.clone()));
                    break;
                }
                Scope::Loop {
                    index,
                    count,
                    depth,
                } if first == "loop" => {
                    return loop_meta(*index, *count, *depth, rest).map(Cow::Owned);
                }
                _ => {}
            }
        }
        let mut cur = match cur {
            Some(v) => v,
            None => Cow::Borrowed(self.root.get(first)?),
        };
        for seg in rest {
            cur = match cur {
                Cow::Borrowed(v) => Cow::Borrowed(child(v, seg)?),
                Cow::Owned(v) => Cow::Owned(child(&v, seg)?.clone()),
            };
        }
        Some(cur)
    }

    fn eval(&self, e: &'a Expr) -> Result<bool, TemplateError> {
        Ok(match e {
            Expr::Value(op) => is_truthy(&*self.operand(op, false)?),
            Expr::Not(inner) => !self.eval(inner)?,
            Expr::And(a, b) => self.eval(a)? && self.eval(b)?,
            Expr::Or(a, b) => self.eval(a)? || self.eval(b)?,
            Expr::Compare(l, op, r) => {
                compare(&*self.operand(l, true)?, *op, &*self.operand(r, true)?)
            }
        })
    }

    /// Truthiness tests stay forgiving under strict rendering (absent means
    /// false); a comparison against a missing path is an error there.
    fn operand(&self, op: &'a Operand, strict: bool) -> Result<Cow<'a, Json>, TemplateError> {
        match op {
            Operand::Lit(l) => Ok(Cow::Borrowed(l)),
            Operand::Path(p) => match self.lookup(p) {
                Some(v) => Ok(v),
                None if self.strict && strict => Err(TemplateError::new(format!(
                    "missing value: {}",
                    p.join(".")
                ))),
                None => Ok(Cow::Owned(Json::Null)),
            },
        }
    }
}

/// An object key, or an array index (`items.0`).
fn child<'v>(v: &'v Json, seg: &str) -> Option<&'v Json> {
    match v {
        Json::Arr(items) => items.get(seg.parse::<usize>().ok()?),
        _ => v.get(seg),
    }
}

fn loop_meta(index: usize, count: usize, depth: usize, rest: &[String]) -> Option<Json> {
    let iteration = index + 1;
    let field = |name: &str| -> Option<Json> {
        Some(match name {
            "index" => Json::num(index as f64),
            "iteration" => Json::num(iteration as f64),
            "count" => Json::num(count as f64),
            "remaining" => Json::num(count.saturating_sub(iteration) as f64),
            "depth" => Json::num(depth as f64),
            "first" => Json::Bool(index == 0),
            "last" => Json::Bool(iteration == count),
            "even" => Json::Bool(iteration.is_multiple_of(2)),
            "odd" => Json::Bool(!iteration.is_multiple_of(2)),
            _ => return None,
        })
    };
    match rest {
        [] => {
            let names = [
                "index",
                "iteration",
                "count",
                "remaining",
                "depth",
                "first",
                "last",
                "even",
                "odd",
            ];
            Some(Json::Obj(
                names
                    .iter()
                    .filter_map(|n| Some((n.to_string(), field(n)?)))
                    .collect(),
            ))
        }
        [name] => field(name),
        _ => None,
    }
}

fn not_iterable(v: &Json, line: usize) -> TemplateError {
    let kind = match v {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::Num(_) => "number",
        Json::Str(_) => "string",
        Json::Arr(_) => "array",
        Json::Obj(_) => "object",
    };
    TemplateError::at(line, format!("@foreach over a non-iterable value ({kind})"))
}
