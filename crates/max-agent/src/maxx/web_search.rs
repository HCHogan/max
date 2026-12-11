//! `web_search`: the web search the host does with its keys.

use max_proto::web::{PAGES as MOST, Page, Web as _};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

const DEFAULT: u32 = 5;
/// The most characters of a result's summary, as the host cuts it.
const SNIPPET: usize = 400;

pub(super) struct WebSearch;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(length(min = 1))]
    query: String,
    #[schemars(range(min = 1, max = MOST), description = format!("how many, {DEFAULT} by default"))]
    limit: Option<u32>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Results {
    results: Vec<Found>,
}

/// A page found.
#[derive(Serialize, JsonSchema)]
struct Found {
    title: String,
    url: String,
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    published: Option<String>,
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
        let mut bus = context.bus().await?;
        let found = bus.search(query.trim(), limit.unwrap_or(DEFAULT)).await;
        let found = answered(found)?;
        let result = |page: Page| Found {
            title: page.title,
            url: page.url,
            snippet: page.snippet,
            published: page.published,
        };
        Ok(Results {
            results: found.pages.into_iter().map(result).collect(),
        })
    }
}
