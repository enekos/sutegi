//! Validation, two ways — both producing the same structured, agent-readable
//! error shape (`{ field: [messages] }`).
//!
//! * [`Ruleset`] — a fluent, `Validator`-style rule builder for request
//!   bodies: `Ruleset::new().field("email", &[Rule::Required, Rule::Email])`.
//! * [`validate_schema`] — interprets a useful subset of JSON Schema, so an AI
//!   tool's declared `input_schema` doubles as its validator with no extra code.
//!
//! Zero dependencies beyond `sutegi-json`.

use std::collections::BTreeMap;
use sutegi_json::Json;

/// Accumulated validation failures, keyed by (dotted) field path.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ValidationErrors(BTreeMap<String, Vec<String>>);

impl ValidationErrors {
    pub fn new() -> ValidationErrors {
        ValidationErrors(BTreeMap::new())
    }

    pub fn add(&mut self, field: &str, message: impl Into<String>) {
        self.0
            .entry(field.to_string())
            .or_default()
            .push(message.into());
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Collapse into a `Result`, so callers can `?` on validation.
    pub fn into_result(self) -> Result<(), ValidationErrors> {
        if self.is_empty() { Ok(()) } else { Err(self) }
    }

    /// `{ "field": ["message", ...], ... }` — ready to return to an agent.
    pub fn to_json(&self) -> Json {
        let pairs: Vec<(&str, Json)> = self
            .0
            .iter()
            .map(|(k, msgs)| {
                (
                    k.as_str(),
                    Json::arr(msgs.iter().map(|m| Json::str(m.clone())).collect()),
                )
            })
            .collect();
        Json::obj(pairs)
    }
}

/// A single validation rule.
#[derive(Clone, Debug)]
pub enum Rule {
    Required,
    Str,
    Integer,
    Number,
    Bool,
    Email,
    /// Letters only.
    Alpha,
    /// Letters and digits only.
    AlphaNum,
    /// An `http(s)://host…` URL.
    Url,
    /// Minimum numeric value.
    Min(f64),
    /// Maximum numeric value.
    Max(f64),
    /// Inclusive numeric range `[min, max]`.
    Between(f64, f64),
    /// Minimum length (string chars or array items).
    MinLen(usize),
    /// Maximum length (string chars or array items).
    MaxLen(usize),
    /// Value (as a string) must be one of these.
    In(Vec<String>),
    /// Must equal the value of another field (e.g. password confirmation).
    Same(String),
}

/// A type that carries its own [`Ruleset`], so an incoming request body can be
/// validated against the model it will be hydrated into. Implement it by hand,
/// or derive it with `#[derive(Validate)]` plus `#[validate(...)]` field
/// attributes. Consumed by `Ctx::validated::<T>()` in `sutegi-web`.
///
/// ```ignore
/// #[derive(Model, Validate)]
/// struct Todo {
///     #[model(primary)] id: i64,
///     #[validate(required, min_len = 1, max_len = 200)] title: String,
///     done: bool,
/// }
/// ```
pub trait Validate {
    /// The rules this type's incoming JSON must satisfy.
    fn rules() -> Ruleset;
}

/// A set of `field -> rules` mappings, validated against a JSON object.
#[derive(Default)]
pub struct Ruleset {
    fields: Vec<(String, Vec<Rule>)>,
}

impl Ruleset {
    pub fn new() -> Ruleset {
        Ruleset { fields: Vec::new() }
    }

    pub fn field(mut self, name: &str, rules: &[Rule]) -> Ruleset {
        self.fields.push((name.to_string(), rules.to_vec()));
        self
    }

    /// Validate `data` (expected to be a JSON object).
    pub fn validate(&self, data: &Json) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        for (name, rules) in &self.fields {
            let value = data.get(name);
            let present = !matches!(value, None | Some(Json::Null));
            let required = rules.iter().any(|r| matches!(r, Rule::Required));

            if !present {
                if required {
                    errors.add(name, format!("The {} field is required.", name));
                }
                // Absent + optional → nothing else to check.
                continue;
            }

            let value = value.unwrap();
            for rule in rules {
                // `Same` needs sibling-field access, so it's handled here.
                if let Rule::Same(other) = rule {
                    if data.get(other) != Some(value) {
                        errors.add(name, format!("The {} must match {}.", name, other));
                    }
                } else {
                    check_rule(name, rule, value, &mut errors);
                }
            }
        }
        errors.into_result()
    }
}

fn check_rule(field: &str, rule: &Rule, value: &Json, errors: &mut ValidationErrors) {
    match rule {
        Rule::Required => {} // presence handled before per-rule checks
        Rule::Str => {
            if value.as_str().is_none() {
                errors.add(field, format!("The {} must be a string.", field));
            }
        }
        Rule::Integer => {
            let ok = matches!(value, Json::Num(n) if n.is_integer());
            if !ok {
                errors.add(field, format!("The {} must be an integer.", field));
            }
        }
        Rule::Number => {
            if !value.as_f64().is_some_and(f64::is_finite) {
                errors.add(field, format!("The {} must be a number.", field));
            }
        }
        Rule::Bool => {
            if value.as_bool().is_none() {
                errors.add(field, format!("The {} must be true or false.", field));
            }
        }
        Rule::Email => {
            let ok = value.as_str().map(is_email).unwrap_or(false);
            if !ok {
                errors.add(
                    field,
                    format!("The {} must be a valid email address.", field),
                );
            }
        }
        Rule::Alpha => {
            let ok = value
                .as_str()
                .map(|s| !s.is_empty() && s.chars().all(|c| c.is_alphabetic()))
                .unwrap_or(false);
            if !ok {
                errors.add(field, format!("The {} may only contain letters.", field));
            }
        }
        Rule::AlphaNum => {
            let ok = value
                .as_str()
                .map(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric()))
                .unwrap_or(false);
            if !ok {
                errors.add(
                    field,
                    format!("The {} may only contain letters and numbers.", field),
                );
            }
        }
        Rule::Url => {
            let ok = value.as_str().map(is_url).unwrap_or(false);
            if !ok {
                errors.add(field, format!("The {} must be a valid URL.", field));
            }
        }
        Rule::Between(min, max) => {
            if let Some(n) = value.as_f64()
                && !(n >= *min && n <= *max)
            {
                errors.add(
                    field,
                    format!("The {} must be between {} and {}.", field, min, max),
                );
            }
        }
        // Handled in `Ruleset::validate` (needs sibling-field access).
        Rule::Same(_) => {}
        Rule::Min(min) => {
            if let Some(n) = value.as_f64()
                && !(n >= *min && n.is_finite())
            {
                errors.add(field, format!("The {} must be at least {}.", field, min));
            }
        }
        Rule::Max(max) => {
            if let Some(n) = value.as_f64()
                && !(n <= *max && n.is_finite())
            {
                errors.add(
                    field,
                    format!("The {} must not be greater than {}.", field, max),
                );
            }
        }
        Rule::MinLen(min) => {
            if let Some(len) = length_of(value)
                && len < *min
            {
                errors.add(
                    field,
                    format!("The {} must be at least {} long.", field, min),
                );
            }
        }
        Rule::MaxLen(max) => {
            if let Some(len) = length_of(value)
                && len > *max
            {
                errors.add(
                    field,
                    format!("The {} must not be longer than {}.", field, max),
                );
            }
        }
        Rule::In(allowed) => {
            let as_str = match value {
                Json::Str(s) => Some(s.clone()),
                Json::Num(_) | Json::Bool(_) => Some(value.to_string()),
                _ => None,
            };
            let ok = as_str
                .map(|s| allowed.iter().any(|a| a == &s))
                .unwrap_or(false);
            if !ok {
                errors.add(field, format!("The selected {} is invalid.", field));
            }
        }
    }
}

fn length_of(value: &Json) -> Option<usize> {
    match value {
        Json::Str(s) => Some(s.chars().count()),
        Json::Arr(a) => Some(a.len()),
        _ => None,
    }
}

/// A deliberately small, dependency-free email check: one `@`, non-empty
/// local part, and a dotted domain with no spaces.
fn is_email(s: &str) -> bool {
    let mut parts = s.split('@');
    let (local, domain) = match (parts.next(), parts.next(), parts.next()) {
        (Some(l), Some(d), None) => (l, d),
        _ => return false,
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !s.contains(char::is_whitespace)
}

/// A minimal URL check: `http(s)://` followed by a non-empty, space-free host.
fn is_url(s: &str) -> bool {
    let rest = match s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
    {
        Some(r) => r,
        None => return false,
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.contains(char::is_whitespace)
}

// ---- JSON Schema subset validator -----------------------------------------

/// Keywords that only describe a schema; they constrain nothing.
const ANNOTATIONS: &[&str] = &[
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "$schema",
    "$id",
    "$comment",
];

const TYPES: &[&str] = &[
    "object", "array", "string", "integer", "number", "boolean", "null",
];

/// The `format` values this validator enforces.
const FORMATS: &[&str] = &["email", "uri", "date"];

/// A schema uses a keyword (or a keyword value) [`validate_schema`] cannot
/// enforce. Refused rather than ignored: a constraint the validator skips is
/// a constraint the tool author believes holds and does not.
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaError {
    /// Where in the schema, as a JSON-pointer-like path (`""` = the root).
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = if self.path.is_empty() {
            "/"
        } else {
            &self.path
        };
        write!(f, "unsupported schema at {at}: {}", self.message)
    }
}

impl std::error::Error for SchemaError {}

/// Check that every keyword in `schema` is one [`validate_schema`] enforces.
///
/// Supported: `type` (a name or an array of names), `enum`, `const`,
/// `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`,
/// `minLength`, `maxLength`, `format` (`email`, `uri`, `date`), `required`,
/// `properties`, `additionalProperties` (bool or schema), `items` (one
/// schema), `minItems`, `maxItems`, `uniqueItems`, `allOf`, `anyOf`,
/// `oneOf`, `not`, boolean schemas, and annotations (`title`,
/// `description`, `default`, …). Anything else — `pattern`, `$ref`,
/// `patternProperties`, tuple `items`, an unknown `type` — is an error.
///
/// # Errors
/// The first unsupported keyword or malformed keyword value found.
pub fn check_schema(schema: &Json) -> Result<(), SchemaError> {
    check_node(schema, Pointer::Root)
}

/// Where a schema node sits, as borrowed segments: rendering it allocates, so
/// it only happens when there is an error to report. A schema that checks
/// clean (every call of [`validate_schema`]) costs no allocation at all.
#[derive(Clone, Copy)]
enum Pointer<'a> {
    Root,
    Key(&'a Pointer<'a>, &'a str),
    Index(&'a Pointer<'a>, usize),
}

impl Pointer<'_> {
    fn render(&self) -> String {
        match self {
            Pointer::Root => String::new(),
            Pointer::Key(parent, key) => format!("{}/{key}", parent.render()),
            Pointer::Index(parent, i) => format!("{}/{i}", parent.render()),
        }
    }
}

fn schema_error(path: &Pointer<'_>, message: impl Into<String>) -> SchemaError {
    SchemaError {
        path: path.render(),
        message: message.into(),
    }
}

fn check_node(schema: &Json, path: Pointer<'_>) -> Result<(), SchemaError> {
    let map = match schema {
        Json::Bool(_) => return Ok(()),
        Json::Obj(map) => map,
        _ => {
            return Err(schema_error(
                &path,
                "a schema must be an object or a boolean",
            ));
        }
    };
    for (key, value) in map {
        let at = Pointer::Key(&path, key);
        match key.as_str() {
            "const" => {}
            "type" => {
                let names = match value {
                    Json::Str(_) => std::slice::from_ref(value),
                    Json::Arr(names) if !names.is_empty() => names.as_slice(),
                    _ => return Err(schema_error(&at, "must be a type name or array of them")),
                };
                for name in names {
                    match name.as_str() {
                        Some(n) if TYPES.contains(&n) => {}
                        _ => return Err(schema_error(&at, format!("unknown type {name}"))),
                    }
                }
            }
            "enum" => {
                if !matches!(value, Json::Arr(_)) {
                    return Err(schema_error(&at, "must be an array"));
                }
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                if !value.as_f64().is_some_and(f64::is_finite) {
                    return Err(schema_error(&at, "must be a finite number"));
                }
            }
            "minLength" | "maxLength" | "minItems" | "maxItems" => {
                if !value.as_f64().is_some_and(|n| n >= 0.0 && n.fract() == 0.0) {
                    return Err(schema_error(&at, "must be a non-negative integer"));
                }
            }
            "uniqueItems" => {
                if value.as_bool().is_none() {
                    return Err(schema_error(&at, "must be a boolean"));
                }
            }
            "format" => match value.as_str() {
                Some(f) if FORMATS.contains(&f) => {}
                _ => {
                    return Err(schema_error(
                        &at,
                        format!("only formats {} are enforced", FORMATS.join(", ")),
                    ));
                }
            },
            "required" => {
                let ok =
                    matches!(value, Json::Arr(names) if names.iter().all(|n| n.as_str().is_some()));
                if !ok {
                    return Err(schema_error(&at, "must be an array of property names"));
                }
            }
            "properties" => {
                let Json::Obj(props) = value else {
                    return Err(schema_error(&at, "must be an object of schemas"));
                };
                for (name, sub) in props {
                    check_node(sub, Pointer::Key(&at, name))?;
                }
            }
            "additionalProperties" | "items" | "not" => check_node(value, at)?,
            "allOf" | "anyOf" | "oneOf" => {
                let Json::Arr(subs) = value else {
                    return Err(schema_error(&at, "must be an array of schemas"));
                };
                if subs.is_empty() {
                    return Err(schema_error(&at, "must not be empty"));
                }
                for (i, sub) in subs.iter().enumerate() {
                    check_node(sub, Pointer::Index(&at, i))?;
                }
            }
            "pattern" => {
                return Err(schema_error(
                    &at,
                    "`pattern` is not enforced (no regex engine): use `enum`, `format`, \
                     or validate in the handler",
                ));
            }
            k if ANNOTATIONS.contains(&k) => {}
            other => {
                return Err(schema_error(
                    &at,
                    format!("keyword `{other}` is not enforced"),
                ));
            }
        }
    }
    Ok(())
}

/// Validate a value against a JSON Schema subset (see [`check_schema`] for
/// the supported keywords). Errors are keyed by dotted path.
///
/// Fails closed: a schema [`check_schema`] refuses rejects every value with
/// an error under `"schema"`, so an unenforceable constraint never passes
/// silently. Check schemas once up front (as `App::tool` does) to surface
/// that at startup instead.
pub fn validate_schema(schema: &Json, value: &Json) -> Result<(), ValidationErrors> {
    let mut errors = ValidationErrors::new();
    if let Err(e) = check_schema(schema) {
        errors.add("schema", e.to_string());
        return Err(errors);
    }
    validate_node(schema, value, "", &mut errors);
    errors.into_result()
}

fn path_label(path: &str) -> &str {
    if path.is_empty() { "value" } else { path }
}

fn type_matches(ty: &str, value: &Json) -> bool {
    match ty {
        "object" => matches!(value, Json::Obj(_)),
        "array" => matches!(value, Json::Arr(_)),
        "string" => matches!(value, Json::Str(_)),
        "integer" => matches!(value, Json::Num(n) if n.is_integer()),
        "number" => matches!(value, Json::Num(n) if n.as_f64().is_finite()),
        "boolean" => matches!(value, Json::Bool(_)),
        "null" => matches!(value, Json::Null),
        _ => false,
    }
}

fn matches_schema(schema: &Json, value: &Json) -> bool {
    let mut scratch = ValidationErrors::new();
    validate_node(schema, value, "", &mut scratch);
    scratch.is_empty()
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !digits(0..4)
        || !digits(5..7)
        || !digits(8..10)
    {
        return false;
    }
    let month = (b[5] - b'0') * 10 + (b[6] - b'0');
    let day = (b[8] - b'0') * 10 + (b[9] - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// One pass over the schema's own keywords (a node has a handful) instead of
/// probing for every keyword the validator knows: this runs on every tool
/// call, so the walk is the hot path.
fn validate_node(schema: &Json, value: &Json, path: &str, errors: &mut ValidationErrors) {
    let label = path_label(path);
    let map = match schema {
        Json::Bool(allowed) => {
            if !allowed {
                errors.add(label, "is not allowed");
            }
            return;
        }
        Json::Obj(map) => map,
        _ => return,
    };

    if let Json::Num(n) = value
        && !n.as_f64().is_finite()
    {
        errors.add(label, "must be a finite number");
        return;
    }

    if let Some(ty) = map.get("type") {
        let names = match ty {
            Json::Arr(names) => names.as_slice(),
            _ => std::slice::from_ref(ty),
        };
        if !names
            .iter()
            .any(|name| name.as_str().is_some_and(|name| type_matches(name, value)))
        {
            let names: Vec<&str> = names.iter().filter_map(Json::as_str).collect();
            errors.add(label, format!("expected type '{}'", names.join("' or '")));
            // Type is wrong: deeper checks would just add noise.
            return;
        }
    }

    let mut properties = None;
    let mut additional = None;
    for (key, keyword) in map {
        match (key.as_str(), value) {
            ("enum", _) => {
                if let Json::Arr(allowed) = keyword
                    && !allowed.iter().any(|a| a == value)
                {
                    let opts: Vec<String> = allowed.iter().map(|a| a.to_string()).collect();
                    errors.add(label, format!("must be one of: {}", opts.join(", ")));
                }
            }
            ("const", _) => {
                if keyword != value {
                    errors.add(label, format!("must be {keyword}"));
                }
            }
            ("allOf", _) => {
                if let Json::Arr(subs) = keyword {
                    for sub in subs {
                        validate_node(sub, value, path, errors);
                    }
                }
            }
            ("anyOf", _) => {
                if let Json::Arr(subs) = keyword
                    && !subs.iter().any(|sub| matches_schema(sub, value))
                {
                    errors.add(label, "must match at least one of the anyOf schemas");
                }
            }
            ("oneOf", _) => {
                if let Json::Arr(subs) = keyword {
                    let matched = subs.iter().filter(|sub| matches_schema(sub, value)).count();
                    if matched != 1 {
                        errors.add(
                            label,
                            format!(
                                "must match exactly one of the oneOf schemas (matched {matched})"
                            ),
                        );
                    }
                }
            }
            ("not", _) => {
                if matches_schema(keyword, value) {
                    errors.add(label, "must not match the `not` schema");
                }
            }
            (
                bound @ ("minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"),
                Json::Num(n),
            ) => {
                let (Some(limit), n) = (keyword.as_f64(), n.as_f64()) else {
                    continue;
                };
                let (ok, op) = match bound {
                    "minimum" => (n >= limit, ">="),
                    "maximum" => (n <= limit, "<="),
                    "exclusiveMinimum" => (n > limit, ">"),
                    _ => (n < limit, "<"),
                };
                if !ok {
                    errors.add(label, format!("must be {op} {limit}"));
                }
            }
            (bound @ ("minLength" | "maxLength"), Json::Str(s)) => {
                let Some(limit) = keyword.as_f64() else {
                    continue;
                };
                let len = s.chars().count() as f64;
                if bound == "minLength" && len < limit {
                    errors.add(label, format!("must be at least {} characters", limit));
                } else if bound == "maxLength" && len > limit {
                    errors.add(label, format!("must be at most {} characters", limit));
                }
            }
            ("format", Json::Str(s)) => {
                let format = keyword.as_str().unwrap_or("");
                let ok = match format {
                    "email" => is_email(s),
                    "uri" => is_url(s),
                    "date" => is_date(s),
                    _ => true,
                };
                if !ok {
                    errors.add(label, format!("must be a valid {format}"));
                }
            }
            ("required", Json::Obj(_)) => {
                if let Json::Arr(required) = keyword {
                    for field in required {
                        if let Json::Str(name) = field
                            && value.get(name).is_none()
                        {
                            errors.add(&join_path(path, name), "is required");
                        }
                    }
                }
            }
            ("properties", Json::Obj(_)) => {
                if let Json::Obj(props) = keyword {
                    properties = Some(props);
                }
            }
            ("additionalProperties", Json::Obj(_)) => additional = Some(keyword),
            (bound @ ("minItems" | "maxItems"), Json::Arr(items)) => {
                let Some(limit) = keyword.as_f64() else {
                    continue;
                };
                let len = items.len() as f64;
                if bound == "minItems" && len < limit {
                    errors.add(label, format!("must have at least {} items", limit));
                } else if bound == "maxItems" && len > limit {
                    errors.add(label, format!("must have at most {} items", limit));
                }
            }
            ("uniqueItems", Json::Arr(items)) => {
                if keyword == &Json::Bool(true) {
                    // Canonical serialisation (sorted keys) makes equal values
                    // equal strings: O(n) instead of pairwise comparison.
                    let mut seen = std::collections::HashSet::with_capacity(items.len());
                    if !items.iter().all(|item| seen.insert(item.to_string())) {
                        errors.add(label, "must not contain duplicate items");
                    }
                }
            }
            ("items", Json::Arr(items)) => {
                for (i, item) in items.iter().enumerate() {
                    validate_node(keyword, item, &format!("{}[{}]", label, i), errors);
                }
            }
            _ => {}
        }
    }

    if let Json::Obj(fields) = value
        && (properties.is_some() || additional.is_some())
    {
        for (name, child_value) in fields {
            let subschema = properties.and_then(|p| p.get(name)).or(additional);
            if let Some(subschema) = subschema {
                validate_node(subschema, child_value, &join_path(path, name), errors);
            }
        }
    }
}

fn join_path(parent: &str, child: &str) -> String {
    if parent.is_empty() {
        child.to_string()
    } else {
        format!("{}.{}", parent, child)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ruleset_reports_per_field_errors() {
        let rules = Ruleset::new()
            .field("email", &[Rule::Required, Rule::Email])
            .field("age", &[Rule::Integer, Rule::Min(18.0)])
            .field("name", &[Rule::Required, Rule::Str, Rule::MaxLen(3)]);

        let data = Json::obj(vec![
            ("email", Json::str("not-an-email")),
            ("age", Json::num(15)),
            ("name", Json::str("toolong")),
        ]);

        let errs = rules.validate(&data).unwrap_err();
        let j = errs.to_json();
        assert!(j.get("email").is_some());
        assert!(j.get("age").is_some());
        assert!(j.get("name").is_some());
    }

    #[test]
    fn ruleset_passes_valid_input() {
        let rules = Ruleset::new()
            .field("email", &[Rule::Required, Rule::Email])
            .field("role", &[Rule::In(vec!["admin".into(), "user".into()])]);
        let data = Json::obj(vec![
            ("email", Json::str("a@b.com")),
            ("role", Json::str("admin")),
        ]);
        assert!(rules.validate(&data).is_ok());
    }

    #[test]
    fn new_rules() {
        let rules = Ruleset::new()
            .field("slug", &[Rule::AlphaNum])
            .field("site", &[Rule::Url])
            .field("age", &[Rule::Between(0.0, 120.0)])
            .field("password", &[Rule::Required])
            .field("password_confirmation", &[Rule::Same("password".into())]);

        let bad = Json::obj(vec![
            ("slug", Json::str("no spaces!")),
            ("site", Json::str("ftp://x")),
            ("age", Json::num(200)),
            ("password", Json::str("secret")),
            ("password_confirmation", Json::str("typo")),
        ]);
        let j = rules.validate(&bad).unwrap_err().to_json();
        assert!(j.get("slug").is_some());
        assert!(j.get("site").is_some());
        assert!(j.get("age").is_some());
        assert!(j.get("password_confirmation").is_some());

        let good = Json::obj(vec![
            ("slug", Json::str("hello123")),
            ("site", Json::str("https://join.com/path")),
            ("age", Json::num(30)),
            ("password", Json::str("secret")),
            ("password_confirmation", Json::str("secret")),
        ]);
        assert!(rules.validate(&good).is_ok());
    }

    #[test]
    fn schema_validates_types_and_required() {
        let schema = Json::obj(vec![
            ("type", Json::str("object")),
            (
                "properties",
                Json::obj(vec![
                    (
                        "title",
                        Json::obj(vec![
                            ("type", Json::str("string")),
                            ("minLength", Json::num(1)),
                        ]),
                    ),
                    (
                        "count",
                        Json::obj(vec![
                            ("type", Json::str("integer")),
                            ("minimum", Json::num(0)),
                        ]),
                    ),
                ]),
            ),
            ("required", Json::arr(vec![Json::str("title")])),
        ]);

        // missing required + wrong type + below minimum
        let bad = Json::obj(vec![("count", Json::num(-1))]);
        let errs = validate_schema(&schema, &bad).unwrap_err();
        assert!(errs.to_json().get("title").is_some());
        assert!(errs.to_json().get("count").is_some());

        let good = Json::obj(vec![("title", Json::str("ok")), ("count", Json::num(3))]);
        assert!(validate_schema(&schema, &good).is_ok());
    }

    #[test]
    fn scalar_type_rules() {
        let rules = Ruleset::new()
            .field("n", &[Rule::Number])
            .field("i", &[Rule::Integer])
            .field("b", &[Rule::Bool])
            .field("s", &[Rule::Str])
            .field("a", &[Rule::Alpha]);
        // All wrong types.
        let bad = Json::obj(vec![
            ("n", Json::str("x")),
            ("i", Json::num(1.5)),
            ("b", Json::str("x")),
            ("s", Json::num(1)),
            ("a", Json::str("a1")),
        ]);
        let j = bad.clone();
        let errs = rules.validate(&j).unwrap_err().to_json();
        for f in ["n", "i", "b", "s", "a"] {
            assert!(errs.get(f).is_some(), "{f} should fail");
        }
        // All correct types.
        let good = Json::obj(vec![
            ("n", Json::num(1.5)),
            ("i", Json::num(7)),
            ("b", Json::Bool(true)),
            ("s", Json::str("hi")),
            ("a", Json::str("abc")),
        ]);
        assert!(rules.validate(&good).is_ok());
    }

    #[test]
    fn numeric_and_length_bounds() {
        let rules = Ruleset::new()
            .field("score", &[Rule::Min(0.0), Rule::Max(100.0)])
            .field("tags", &[Rule::MinLen(1), Rule::MaxLen(2)]);
        let bad = Json::obj(vec![
            ("score", Json::num(150)),
            (
                "tags",
                Json::arr(vec![Json::str("a"), Json::str("b"), Json::str("c")]),
            ),
        ]);
        let errs = rules.validate(&bad).unwrap_err().to_json();
        assert!(errs.get("score").is_some());
        assert!(errs.get("tags").is_some()); // MaxLen counts array items
        // In-bounds passes; MinLen also counts array length.
        let good = Json::obj(vec![
            ("score", Json::num(50)),
            ("tags", Json::arr(vec![Json::str("a")])),
        ]);
        assert!(rules.validate(&good).is_ok());
    }

    #[test]
    fn absent_optional_field_passes_but_required_fails() {
        let rules = Ruleset::new()
            .field("opt", &[Rule::Str, Rule::MaxLen(3)])
            .field("req", &[Rule::Required]);
        // `opt` absent + optional → fine; `req` absent → error.
        let errs = rules.validate(&Json::obj(vec![])).unwrap_err().to_json();
        assert!(errs.get("opt").is_none());
        assert!(errs.get("req").is_some());
        // Explicit null is treated as absent.
        let null_req = Json::obj(vec![("req", Json::Null)]);
        assert!(rules.validate(&null_req).is_err());
    }

    #[test]
    fn in_rule_accepts_numbers_and_strings() {
        let rules = Ruleset::new().field(
            "level",
            &[Rule::In(vec!["1".into(), "2".into(), "3".into()])],
        );
        // A numeric value stringifies and matches.
        assert!(
            rules
                .validate(&Json::obj(vec![("level", Json::num(2))]))
                .is_ok()
        );
        assert!(
            rules
                .validate(&Json::obj(vec![("level", Json::num(9))]))
                .is_err()
        );
    }

    #[test]
    fn email_and_url_edge_cases() {
        assert!(is_email("a@b.co"));
        assert!(!is_email("a@b")); // no dotted domain
        assert!(!is_email("@b.co")); // empty local
        assert!(!is_email("a b@c.co")); // whitespace
        assert!(!is_email("a@@b.co")); // two @
        assert!(is_url("https://join.com/x?y#z"));
        assert!(is_url("http://localhost"));
        assert!(!is_url("ftp://x")); // wrong scheme
        assert!(!is_url("http:// host")); // space in host
    }

    #[test]
    fn schema_enum_nested_arrays_and_string_length() {
        let schema = Json::obj(vec![
            ("type", Json::str("object")),
            (
                "properties",
                Json::obj(vec![
                    (
                        "role",
                        Json::obj(vec![(
                            "enum",
                            Json::arr(vec![Json::str("admin"), Json::str("user")]),
                        )]),
                    ),
                    (
                        "name",
                        Json::obj(vec![
                            ("type", Json::str("string")),
                            ("maxLength", Json::num(3)),
                        ]),
                    ),
                    (
                        "tags",
                        Json::obj(vec![
                            ("type", Json::str("array")),
                            ("items", Json::obj(vec![("type", Json::str("integer"))])),
                        ]),
                    ),
                ]),
            ),
        ]);
        let bad = Json::obj(vec![
            ("role", Json::str("root")),                             // not in enum
            ("name", Json::str("toolong")),                          // > maxLength
            ("tags", Json::arr(vec![Json::num(1), Json::str("x")])), // items[1] wrong type
        ]);
        let errs = validate_schema(&schema, &bad).unwrap_err().to_json();
        assert!(errs.get("role").is_some());
        assert!(errs.get("name").is_some());
        assert!(errs.get("tags[1]").is_some(), "nested item path expected");

        let good = Json::obj(vec![
            ("role", Json::str("user")),
            ("name", Json::str("ok")),
            ("tags", Json::arr(vec![Json::num(1), Json::num(2)])),
        ]);
        assert!(validate_schema(&schema, &good).is_ok());
    }

    #[test]
    fn validation_errors_helpers() {
        let mut e = ValidationErrors::new();
        assert!(e.is_empty());
        e.add("x", "bad");
        e.add("x", "also bad");
        assert!(!e.is_empty());
        // Two messages collected under the same field.
        let arr = e.to_json();
        assert_eq!(arr.get("x").and_then(Json::as_array).map(Vec::len), Some(2));
        assert!(e.into_result().is_err());
    }
    fn schema(pairs: Vec<(&str, Json)>) -> Json {
        Json::obj(pairs)
    }

    #[test]
    fn non_finite_numbers_fail_numeric_rules() {
        let rules = Ruleset::new()
            .field("n", &[Rule::Number])
            .field("i", &[Rule::Integer])
            .field("lo", &[Rule::Min(0.0)])
            .field("hi", &[Rule::Max(10.0)])
            .field("mid", &[Rule::Between(0.0, 10.0)]);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let data = Json::obj(vec![
                ("n", Json::num(bad)),
                ("i", Json::num(bad)),
                ("lo", Json::num(bad)),
                ("hi", Json::num(bad)),
                ("mid", Json::num(bad)),
            ]);
            let errs = rules.validate(&data).unwrap_err().to_json();
            for f in ["n", "i", "lo", "hi", "mid"] {
                assert!(errs.get(f).is_some(), "{f} must reject {bad}");
            }
        }
        let number = schema(vec![("type", Json::str("number"))]);
        assert!(validate_schema(&number, &Json::num(f64::NAN)).is_err());
        let bounded = schema(vec![("maximum", Json::num(1))]);
        assert!(validate_schema(&bounded, &Json::num(f64::NAN)).is_err());
    }

    #[test]
    fn unenforceable_schemas_are_rejected_not_ignored() {
        for (name, bad) in [
            ("pattern", schema(vec![("pattern", Json::str("^a+$"))])),
            ("format", schema(vec![("format", Json::str("ipv6"))])),
            ("$ref", schema(vec![("$ref", Json::str("#/defs/x"))])),
            ("unknown type", schema(vec![("type", Json::str("strnig"))])),
            (
                "nested",
                schema(vec![(
                    "properties",
                    Json::obj(vec![(
                        "a",
                        schema(vec![("patternProperties", Json::obj(vec![]))]),
                    )]),
                )]),
            ),
            ("tuple items", schema(vec![("items", Json::arr(vec![]))])),
        ] {
            assert!(check_schema(&bad).is_err(), "{name} must be refused");
            // Validation fails closed rather than accepting everything.
            assert!(validate_schema(&bad, &Json::str("b")).is_err(), "{name}");
        }
        let annotated = schema(vec![
            ("type", Json::str("string")),
            ("description", Json::str("d")),
            ("title", Json::str("t")),
            ("default", Json::str("x")),
        ]);
        assert!(check_schema(&annotated).is_ok());
    }

    #[test]
    fn schema_enforces_the_common_keywords() {
        let s = schema(vec![
            ("type", Json::str("object")),
            (
                "properties",
                Json::obj(vec![
                    ("kind", schema(vec![("const", Json::str("todo"))])),
                    (
                        "id",
                        schema(vec![(
                            "type",
                            Json::arr(vec![Json::str("integer"), Json::str("string")]),
                        )]),
                    ),
                    (
                        "score",
                        schema(vec![
                            ("exclusiveMinimum", Json::num(0)),
                            ("exclusiveMaximum", Json::num(1)),
                        ]),
                    ),
                    (
                        "tags",
                        schema(vec![
                            ("type", Json::str("array")),
                            ("minItems", Json::num(1)),
                            ("maxItems", Json::num(2)),
                            ("uniqueItems", Json::Bool(true)),
                        ]),
                    ),
                    (
                        "email",
                        schema(vec![
                            ("type", Json::str("string")),
                            ("format", Json::str("email")),
                        ]),
                    ),
                    (
                        "either",
                        schema(vec![(
                            "anyOf",
                            Json::arr(vec![
                                schema(vec![("type", Json::str("boolean"))]),
                                schema(vec![("type", Json::str("null"))]),
                            ]),
                        )]),
                    ),
                    (
                        "one",
                        schema(vec![(
                            "oneOf",
                            Json::arr(vec![
                                schema(vec![("type", Json::str("integer"))]),
                                schema(vec![("type", Json::str("number"))]),
                            ]),
                        )]),
                    ),
                    (
                        "all",
                        schema(vec![(
                            "allOf",
                            Json::arr(vec![
                                schema(vec![("minimum", Json::num(1))]),
                                schema(vec![("maximum", Json::num(3))]),
                            ]),
                        )]),
                    ),
                ]),
            ),
            ("additionalProperties", Json::Bool(false)),
        ]);
        let good = Json::obj(vec![
            ("kind", Json::str("todo")),
            ("id", Json::str("a1")),
            ("score", Json::num(0.5)),
            ("tags", Json::arr(vec![Json::str("a"), Json::str("b")])),
            ("email", Json::str("a@b.co")),
            ("either", Json::Null),
            ("one", Json::num(1.5)),
            ("all", Json::num(2)),
        ]);
        assert_eq!(validate_schema(&s, &good), Ok(()));
        let bad = Json::obj(vec![
            ("kind", Json::str("note")),
            ("id", Json::Bool(true)),
            ("score", Json::num(1)),
            ("tags", Json::arr(vec![Json::str("a"), Json::str("a")])),
            ("email", Json::str("nope")),
            ("either", Json::num(1)),
            // An integer matches both branches: oneOf wants exactly one.
            ("one", Json::num(2)),
            ("all", Json::num(4)),
            ("extra", Json::Bool(true)),
        ]);
        let errs = validate_schema(&s, &bad).unwrap_err().to_json();
        for f in [
            "kind", "id", "score", "tags", "email", "either", "one", "all", "extra",
        ] {
            assert!(errs.get(f).is_some(), "{f} should fail: {errs:?}");
        }
        let too_many = Json::obj(vec![(
            "tags",
            Json::arr(vec![Json::str("a"), Json::str("b"), Json::str("c")]),
        )]);
        assert!(validate_schema(&s, &too_many).is_err());
        let typed_extra = schema(vec![(
            "additionalProperties",
            schema(vec![("type", Json::str("integer"))]),
        )]);
        assert!(validate_schema(&typed_extra, &Json::obj(vec![("x", Json::num(1))])).is_ok());
        assert!(validate_schema(&typed_extra, &Json::obj(vec![("x", Json::str("1"))])).is_err());
    }
}
