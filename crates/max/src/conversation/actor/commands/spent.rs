//! Token usage and cost aggregation for `/status` over a time window.

use std::fmt;

use max_db::usage::Used;

use crate::config::Price;

/// Aggregated token usage and USD cost over a time window.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Spent {
    input: i64,
    /// Portion of `input` served from prompt cache.
    cached: i64,
    output: i64,
    /// Total cost in USD across calls whose model has configured pricing.
    cost: f64,
    /// `true` if any call lacked configured pricing (making `cost` a lower bound).
    unpriced: bool,
}

impl Spent {
    /// Sums token counts and USD costs across `used` using the `price` lookup.
    pub(super) fn sum(used: &[Used], price: impl Fn(&str, &str) -> Option<Price>) -> Self {
        let mut spent = Self::default();
        for used in used {
            spent.input += used.input;
            spent.cached += used.cached;
            spent.output += used.output;
            match price(&used.provider, &used.model) {
                Some(price) => spent.cost += cost(used, price),
                None => spent.unpriced = true,
            }
        }
        spent
    }
}

/// Computes USD cost for a single usage record, applying the cache read and
/// write rates when configured and the regular input rate otherwise.
fn cost(used: &Used, price: Price) -> f64 {
    let fresh = (used.input - used.cached - used.written).max(0) as f64;
    let cached = used.cached as f64 * price.cached.unwrap_or(price.input);
    let written = used.written as f64 * price.written.unwrap_or(price.input);
    (fresh * price.input + cached + written + used.output as f64 * price.output) / 1e6
}

/// Formats usage as `` `$5.31` · 34.2M / 360k · 79.8% cache ``, prefixing the
/// cost with `≥` when unpriced calls were omitted.
impl fmt::Display for Spent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.input == 0 && self.output == 0 {
            return f.write_str("none");
        }
        let floor = if self.unpriced { "≥" } else { "" };
        write!(
            f,
            "`{floor}${:.2}` · {} / {}",
            self.cost,
            tokens(self.input),
            tokens(self.output)
        )?;
        if self.input > 0 {
            let rate = self.cached as f64 * 100.0 / self.input as f64;
            write!(f, " · {rate:.1}% cache")?;
        }
        Ok(())
    }
}

/// Formats a token count to three significant figures (e.g., `950`, `1.23k`, `12.3k`, `437M`).
fn tokens(count: i64) -> String {
    let count = u64::try_from(count).unwrap_or(0);
    super::figures(count, 1000.0, &["k", "M", "B"])
}
