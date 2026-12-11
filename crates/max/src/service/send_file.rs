//! The name a sent file has in the chat. See `docs/design/platforms.md`.

use super::Failure;

/// Maximum filename length in characters.
const LONGEST_NAME: usize = 100;

/// Validates a single-component display filename with no slashes or control
/// characters.
pub(super) fn named(name: &str) -> Result<String, Failure> {
    let name = name.trim();
    let bad = |why: String| Failure::new("bad_name", format!("the file name {why}"));
    if name.is_empty() || name == "." || name == ".." {
        return Err(bad("can't be empty".into()));
    }
    if name.chars().count() > LONGEST_NAME {
        return Err(bad(format!("is at most {LONGEST_NAME} characters")));
    }
    if name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        return Err(bad("can't have /, \\ or control characters".into()));
    }
    Ok(name.to_owned())
}
