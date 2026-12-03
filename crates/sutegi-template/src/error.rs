use std::fmt;

/// Why a template failed to compile, check, or render.
///
/// `Display` reads `template <name>: line <n>: <message>`, leaving out the
/// parts that are unknown. Both the name and the line point at the innermost
/// failure: an error inside an `@include`d partial names the partial and its
/// line, not the page that included it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateError {
    template: Option<String>,
    line: Option<usize>,
    message: String,
}

impl TemplateError {
    pub(crate) fn new(message: impl Into<String>) -> TemplateError {
        TemplateError {
            template: None,
            line: None,
            message: message.into(),
        }
    }

    pub(crate) fn at(line: usize, message: impl Into<String>) -> TemplateError {
        TemplateError::new(message).with_line(line)
    }

    pub(crate) fn with_line(mut self, line: usize) -> TemplateError {
        self.line.get_or_insert(line);
        self
    }

    pub(crate) fn in_template(mut self, name: &str) -> TemplateError {
        if self.template.is_none() {
            self.template = Some(name.to_string());
        }
        self
    }

    /// The registered name of the template that failed, when it went through
    /// a [`Templates`](crate::Templates) registry.
    pub fn template(&self) -> Option<&str> {
        self.template.as_deref()
    }

    /// The 1-based source line of the failure, when known.
    pub fn line(&self) -> Option<usize> {
        self.line
    }

    /// The failure itself, without the name and line prefix.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(name) = &self.template {
            write!(f, "template {name}: ")?;
        }
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for TemplateError {}

/// Keeps `?` working in callers that report errors as `String`.
impl From<TemplateError> for String {
    fn from(e: TemplateError) -> String {
        e.to_string()
    }
}
