//! Single-line error cause chain formatting for logs and chat error messages.

use std::error::Error;

/// Formats `error` and its `source()` chain on one line separated by `: `,
/// matching `{:#}` on `eyre::Report`. Skips any source whose string
/// representation is already a suffix of the accumulated message (e.g., `sqlx`
/// database errors).
pub fn chain(error: &(dyn Error + 'static)) -> String {
    let mut line = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let said = cause.to_string();
        if !line.ends_with(&said) {
            line.push_str(": ");
            line.push_str(&said);
        }
        source = cause.source();
    }
    line
}
