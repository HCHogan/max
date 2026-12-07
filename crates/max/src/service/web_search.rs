//! `web_search` tool: queries the configured web search backend.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure};
use crate::search::{Error, Found, SNIPPET};

const DEFAULT: u8 = 5;
const MOST: u8 = 10;

pub(super) struct WebSearch;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(length(min = 1))]
    query: String,
    #[schemars(range(min = 1, max = MOST), description = format!("how many, {DEFAULT} by default"))]
    limit: Option<u8>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Results {
    results: Vec<Found>,
}

impl Tool for WebSearch {
    const NAME: &'static str = "web_search";
    const DESCRIPTION: &'static str = "Searches the web: the first results' titles, links, summaries and publication dates. What you know ends with your training: search first for anything that may have changed since.";

    type Args = Args;
    type Output = Results;

    // Declared directly in the turn system prompt so the model searches for
    // current facts rather than answering stale questions from training memory.
    fn guide() -> String {
        format!(
            "Searches the web (knowledge ends at training, before [现在]; prefer results nearest [现在] for recent facts). limit 1..={MOST} (default {DEFAULT}); snippets up to {SNIPPET} chars. Use tools.webread({{url}}) to read a page in full."
        )
    }

    async fn run(context: &Context, Args { query, limit }: Args) -> Result<Results, Failure> {
        let Some(search) = &context.services.search else {
            return Err(Failure::new(
                "unavailable",
                "web search isn't configured here",
            ));
        };
        let query = query.trim();
        if query.is_empty() {
            return Err(Failure::new("bad_arguments", "web_search: query is empty"));
        }
        match search.search(query, limit.unwrap_or(DEFAULT)).await {
            Ok(results) => Ok(Results { results }),
            Err(error) => {
                let code = match error {
                    Error::RateLimited => "rate_limited",
                    Error::BadQuery(_) => "bad_query",
                    Error::Unavailable(_) => "unavailable",
                };
                Err(Failure::new(code, error.to_string()))
            }
        }
    }
}
