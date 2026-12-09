//! Shared keyword parsing for `history` and `find_stickers`
//! (case-insensitive substring matching without word segmentation). See `docs/design/storage-and-context.md`.

pub(super) use max_db::recall::{fold, pattern};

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
