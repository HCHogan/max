//! Shared keyword parsing and SQL `LIKE` escaping for `history` and
//! `find_stickers` (case-insensitive substring matching without word
//! segmentation). See `docs/design/storage-and-context.md`.

use super::Failure;

/// Maximum number of space-separated keywords in a query.
pub(super) const MOST_TERMS: usize = 8;
/// Maximum character length of a single keyword or sender filter.
pub(super) const TERM_CHARS: usize = 50;

/// Splits `query` on whitespace into deduplicated, case-folded keywords,
/// validating count and length limits for `tool`.
pub(super) fn terms(tool: &str, query: &str) -> Result<Vec<String>, Failure> {
    let mut terms: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let word: String = fold(word).into_iter().collect();
        if word.chars().count() > TERM_CHARS {
            return Err(Failure::new(
                "bad_arguments",
                format!("a keyword is at most {TERM_CHARS} characters"),
            ));
        }
        if !terms.contains(&word) {
            terms.push(word);
        }
    }
    if terms.is_empty() {
        return Err(Failure::new(
            "bad_arguments",
            format!("{tool}: query is empty"),
        ));
    }
    if terms.len() > MOST_TERMS {
        return Err(Failure::new(
            "bad_arguments",
            format!("at most {MOST_TERMS} keywords"),
        ));
    }
    Ok(terms)
}

/// Lowercases `text` one character at a time (matching PostgreSQL `lower()`)
/// so character indices remain aligned with the original string.
pub(super) fn fold(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// Escapes `term` into a substring SQL `LIKE` pattern (`%...%`).
pub(super) fn pattern(term: &str) -> String {
    let mut out = String::from("%");
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}
