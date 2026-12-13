//! [`ReflectError`]: what went wrong, and *where* in the value tree.
//!
//! These messages are read by people in an editor *and* by LLMs over MCP, so each one
//! says (1) the path (`translation.x`), (2) what was expected, (3) what was found, and
//! when possible (4) what would have been valid ("fields: translation, rotation, scale",
//! "did you mean `scale`?"). An LLM fixes its call far more reliably from such a message
//! than from "invalid input".

use std::fmt;

use crate::value::Value;

/// A reflection error with the path to the offending value.
#[derive(Debug, Clone, PartialEq)]
pub struct ReflectError {
    /// Path segments, *outermost first*. Built while the error bubbles up: the innermost
    /// conversion creates the error with an empty path, and each enclosing struct/list
    /// conversion prepends its field name / index with [`ReflectError::at`].
    path: Vec<String>,
    message: String,
}

impl ReflectError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            path: Vec::new(),
            message: message.into(),
        }
    }

    /// "Expected X, found `<what the value is>`".
    #[must_use]
    pub fn type_mismatch(expected: &str, found: &Value) -> Self {
        Self::new(format!("expected {expected}, found {}", found.describe()))
    }

    /// Prepend a path segment (a field name, list index or variant name).
    #[must_use]
    pub fn at(mut self, segment: impl Into<String>) -> Self {
        self.path.insert(0, segment.into());
        self
    }

    /// Prepend several segments (e.g. a whole path a caller navigated through).
    #[must_use]
    pub fn at_path(mut self, segments: &[String]) -> Self {
        let mut path = segments.to_vec();
        path.append(&mut self.path);
        self.path = path;
        self
    }

    /// The dotted path, e.g. `translation.x`; empty for the root.
    #[must_use]
    pub fn path(&self) -> String {
        self.path.join(".")
    }

    /// Rewrite the message, keeping the path.
    #[must_use]
    pub fn map_message(mut self, f: impl FnOnce(&str) -> String) -> Self {
        self.message = f(&self.message);
        self
    }

    /// The message without the path.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ReflectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "at `{}`: {}", self.path(), self.message)
        }
    }
}

impl std::error::Error for ReflectError {}

/// Suggest the candidate closest to `input` (by edit distance), if it is close enough to
/// be a plausible typo: "Transfrom" -> "Transform". Case-insensitive match wins outright.
#[must_use]
pub fn did_you_mean<'a>(
    input: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let lower = input.to_lowercase();
    let mut best: Option<(usize, &str)> = None;
    for c in candidates {
        if c.to_lowercase() == lower {
            return Some(c);
        }
        let d = edit_distance(&lower, &c.to_lowercase());
        if best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, c));
        }
    }
    // Allow ~1 typo per 3 characters, at least 2.
    // Never suggest when the "typo" would be the whole word (`w` -> `x`).
    let len = input.chars().count();
    let limit = (len / 3).max(2);
    best.filter(|(d, _)| *d <= limit && *d < len)
        .map(|(_, c)| c)
}

/// Levenshtein distance: the number of single-character insertions, deletions or
/// substitutions turning `a` into `b`. Classic dynamic programming, one row at a time.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// " (did you mean `x`?)" or "".
#[must_use]
pub fn suggestion_suffix<'a>(input: &str, candidates: impl IntoIterator<Item = &'a str>) -> String {
    did_you_mean(input, candidates)
        .map(|s| format!(" (did you mean `{s}`?)"))
        .unwrap_or_default()
}
