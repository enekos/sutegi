//! `@if` / `@elseif` / `@unless` conditions: `!`, `&&`, `||`, parentheses,
//! and comparisons between dot paths and literals. `&&` binds tighter than
//! `||`, as in Rust and PHP.

use std::cmp::Ordering;
use sutegi_json::Json;

/// Paren and `!` nesting allowed inside one condition; bounds the recursive
/// descent.
const MAX_EXPR_DEPTH: usize = 64;

/// `&&` / `||` operators allowed in one condition. Chains build a left-deep
/// tree that evaluation and drop walk recursively, so they are bounded too.
const MAX_EXPR_OPS: usize = 256;

pub(crate) type Path = Vec<String>;

pub(crate) enum Expr {
    /// A bare operand, tested for JSON-ish truthiness.
    Value(Operand),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Compare(Operand, CmpOp, Operand),
}

pub(crate) enum Operand {
    Path(Path),
    Lit(Json),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
}

#[derive(PartialEq)]
enum Tok {
    Atom(String),
    Str(String),
    Cmp(CmpOp),
    Not,
    And,
    Or,
    Open,
    Close,
}

/// Parse a dot path, rejecting empty segments (`a..b`, `.a`, `a.`).
pub(crate) fn parse_path(s: &str) -> Result<Path, String> {
    let path: Path = s.split('.').map(|seg| seg.trim().to_string()).collect();
    if path.iter().any(String::is_empty) {
        return Err(format!("invalid path: `{s}`"));
    }
    Ok(path)
}

/// A literal: quoted string, `true`/`false`/`null`, or a number. A number
/// must start with a digit or `-digit`, so keys like `inf` stay paths.
pub(crate) fn parse_literal(s: &str) -> Option<Json> {
    if s.len() >= 2 {
        for q in ['"', '\''] {
            if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
                return Some(Json::str(inner));
            }
        }
    }
    match s {
        "true" => return Some(Json::Bool(true)),
        "false" => return Some(Json::Bool(false)),
        "null" => return Some(Json::Null),
        _ => {}
    }
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.starts_with(|c: char| c.is_ascii_digit()) {
        return s.parse::<f64>().ok().map(Json::num);
    }
    None
}

fn tokenize(s: &str) -> Result<Vec<Tok>, String> {
    let mut toks = Vec::new();
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        let two = |want: char| next == Some(want);
        match c {
            c if c.is_whitespace() => {}
            '(' => toks.push(Tok::Open),
            ')' => toks.push(Tok::Close),
            '"' | '\'' => {
                let body = &s[i + 1..];
                let end = body
                    .find(c)
                    .ok_or_else(|| format!("unclosed string literal in `{s}`"))?;
                toks.push(Tok::Str(body[..end].to_string()));
                while chars.next_if(|&(j, _)| j <= i + end + 1).is_some() {}
            }
            '!' if two('=') => {
                chars.next();
                toks.push(Tok::Cmp(CmpOp::Ne));
            }
            '!' => toks.push(Tok::Not),
            '=' if two('=') => {
                chars.next();
                toks.push(Tok::Cmp(CmpOp::Eq));
            }
            '=' => return Err("use `==` to compare".to_string()),
            '>' | '<' => {
                let eq = two('=');
                if eq {
                    chars.next();
                }
                toks.push(Tok::Cmp(match (c, eq) {
                    ('>', true) => CmpOp::Ge,
                    ('>', false) => CmpOp::Gt,
                    ('<', true) => CmpOp::Le,
                    _ => CmpOp::Lt,
                }));
            }
            '&' if two('&') => {
                chars.next();
                toks.push(Tok::And);
            }
            '|' if two('|') => {
                chars.next();
                toks.push(Tok::Or);
            }
            '&' | '|' => return Err(format!("use `{c}{c}` for a logical operator")),
            _ => {
                let mut end = s.len();
                while let Some(&(j, n)) = chars.peek() {
                    if n.is_whitespace() || "()!=<>&|\"'".contains(n) {
                        end = j;
                        break;
                    }
                    chars.next();
                }
                toks.push(Tok::Atom(s[i..end].to_string()));
            }
        }
    }
    Ok(toks)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
    ops: usize,
}

/// Parse an `@if(…)` argument.
pub(crate) fn parse_expr(s: &str) -> Result<Expr, String> {
    if s.trim().is_empty() {
        return Err("@if needs a value path".to_string());
    }
    let toks = tokenize(s)?;
    let mut p = Parser {
        toks,
        pos: 0,
        depth: 0,
        ops: 0,
    };
    let expr = p.or()?;
    if p.pos < p.toks.len() {
        return Err(format!("unexpected trailing input in condition `{s}`"));
    }
    Ok(expr)
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == Some(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn count_op(&mut self) -> Result<(), String> {
        self.ops += 1;
        if self.ops > MAX_EXPR_OPS {
            return Err(format!(
                "condition has more than {MAX_EXPR_OPS} `&&`/`||` operators"
            ));
        }
        Ok(())
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut left = self.and()?;
        while self.eat(&Tok::Or) {
            self.count_op()?;
            left = Expr::Or(Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut left = self.unary()?;
        while self.eat(&Tok::And) {
            self.count_op()?;
            left = Expr::And(Box::new(left), Box::new(self.unary()?));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err(format!(
                "condition nesting exceeds the limit of {MAX_EXPR_DEPTH}"
            ));
        }
        let r = if self.eat(&Tok::Not) {
            self.unary().map(|e| Expr::Not(Box::new(e)))
        } else if self.eat(&Tok::Open) {
            let inner = self.or()?;
            if !self.eat(&Tok::Close) {
                return Err("unbalanced `(` in condition".to_string());
            }
            Ok(inner)
        } else {
            self.comparison()
        };
        self.depth -= 1;
        r
    }

    fn comparison(&mut self) -> Result<Expr, String> {
        let left = self.operand()?;
        if let Some(Tok::Cmp(op)) = self.peek() {
            let op = *op;
            self.pos += 1;
            let right = self.operand()?;
            return Ok(Expr::Compare(left, op, right));
        }
        Ok(Expr::Value(left))
    }

    fn operand(&mut self) -> Result<Operand, String> {
        let tok = self.toks.get(self.pos);
        let operand = match tok {
            Some(Tok::Str(s)) => Operand::Lit(Json::str(s.as_str())),
            Some(Tok::Atom(a)) => match parse_literal(a) {
                Some(lit) => Operand::Lit(lit),
                None => Operand::Path(parse_path(a)?),
            },
            _ => return Err("comparison needs two operands".to_string()),
        };
        self.pos += 1;
        Ok(operand)
    }
}

pub(crate) fn is_truthy(v: &Json) -> bool {
    match v {
        Json::Null => false,
        Json::Bool(b) => *b,
        Json::Num(n) => n.as_f64() != 0.0,
        Json::Str(s) => !s.is_empty(),
        Json::Arr(a) => !a.is_empty(),
        Json::Obj(_) => true,
    }
}

/// Type-aware: `1 == "1"` is false, `null == null` is true, and ordering
/// only exists between two numbers or two strings.
pub(crate) fn compare(l: &Json, op: CmpOp, r: &Json) -> bool {
    match op {
        CmpOp::Eq => l == r,
        CmpOp::Ne => l != r,
        CmpOp::Gt | CmpOp::Lt | CmpOp::Ge | CmpOp::Le => {
            let ord = match (l, r) {
                (Json::Num(a), Json::Num(b)) => a.partial_cmp(b),
                (Json::Str(a), Json::Str(b)) => Some(a.cmp(b)),
                _ => None,
            };
            matches!(
                (ord, op),
                (Some(Ordering::Greater), CmpOp::Gt | CmpOp::Ge)
                    | (Some(Ordering::Less), CmpOp::Lt | CmpOp::Le)
                    | (Some(Ordering::Equal), CmpOp::Ge | CmpOp::Le)
            )
        }
    }
}
