//! Token count estimation for what the agent puts before the model itself:
//! a tool's output, a reply that was cut off, the memory file. The host
//! counts what it projects.

/// Estimates the token count of `text` using the `o200k_base` tokenizer.
#[must_use]
pub(crate) fn count(text: &str) -> u32 {
    let tokens = tiktoken_rs::o200k_base_singleton().encode_ordinary(text);
    u32::try_from(tokens.len()).unwrap_or(u32::MAX)
}
