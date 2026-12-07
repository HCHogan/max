//! Token count estimation for model inputs.
//!
//! Context blocks, new ledger rows, and tool outputs are estimated here before
//! entering `max-core`. The core sums these estimates and overrides them with
//! provider-reported token counts whenever available. See `docs/design/runtime.md`.

/// Estimates the token count of `text` using the `o200k_base` (GPT-5) tokenizer.
/// Serves as an approximation for other providers until actual usage is reported.
#[must_use]
pub fn count(text: &str) -> u32 {
    let tokens = tiktoken_rs::o200k_base_singleton().encode_ordinary(text);
    u32::try_from(tokens.len()).unwrap_or(u32::MAX)
}
