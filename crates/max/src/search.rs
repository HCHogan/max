//! Web search for the guests, `POST /web/search`, with the host's keys. Tries Exa's keyless MCP endpoint first
//! while available, then falls back through configured API keys in order.
//! See `docs/design/tools.md`.

use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use reqwest::header::{ACCEPT, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::{debug, warn};

/// Exa API search endpoint (requires an API key).
pub const EXA: &str = "https://api.exa.ai/search";
/// Exa keyless MCP search endpoint (rate-limited per IP without published quotas).
pub const EXA_FREE: &str = "https://mcp.exa.ai/mcp";
/// Maximum concurrent searches across all conversations.
const AT_ONCE: usize = 4;
/// Maximum concurrent keyless searches (Exa allows ~2/sec at ~0.5s latency).
const FREE_AT_ONCE: usize = 1;
/// Cooldown duration for an API key returning 401/402/403 before retrying.
const SPENT: Duration = Duration::from_secs(3600);
/// Default cooldown durations on HTTP 429 when `Retry-After` is absent.
const FREE_REST: Duration = Duration::from_secs(60);
const KEY_REST: Duration = Duration::from_secs(1);
/// Upper bound applied to server-supplied `Retry-After` durations.
const LONGEST_REST: Duration = Duration::from_secs(24 * 3600);
/// Minimum cooldown duration logged at `WARN` instead of `DEBUG`.
const LOGGED_REST: Duration = Duration::from_secs(60);
/// Character limits for returned result fields. Kept compact so batched
/// searches fit within a call's a tool result's budget.
const TITLE: usize = 200;
const SNIPPET: usize = 400;
/// Maximum characters retained from an upstream error response body.
const SAID: usize = 200;

/// Ordered pool of Exa search sources with shared concurrency limiting.
pub struct Search {
    http: Client,
    sources: Vec<Source>,
    slots: Semaphore,
}

/// Single search backend (either the keyless MCP endpoint or one API key).
struct Source {
    /// Log identifier (`free`, `key 1`, etc.); never contains the raw API key.
    name: String,
    how: How,
    /// Per-source concurrency limit.
    slots: Semaphore,
    /// Cooldown deadline while rate-limited or out of credit.
    out: Mutex<Option<Instant>>,
}

enum How {
    /// Keyless MCP server URL.
    Free(String),
    /// Keyed search API URL and API key.
    Key(String, String),
}

/// Internal classification of a failed search attempt against one source.
enum Failed {
    /// Invalid query rejected by the API; do not fall back to other sources.
    Query(String),
    /// Rate-limited or out of credit; put this source on cooldown for `Duration`.
    Out(Duration, Error),
    /// Network, server, or parse error; try the next source.
    Down(String),
}

/// Logs only source names, omitting API keys.
impl fmt::Debug for Search {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sources: Vec<&str> = self.sources.iter().map(|source| &*source.name).collect();
        f.debug_struct("Search")
            .field("sources", &sources)
            .finish_non_exhaustive()
    }
}

/// Single web search result.
#[derive(Debug)]
pub struct Found {
    /// Page title.
    pub title: String,
    /// Page URL.
    pub url: String,
    /// Relevant text excerpt.
    pub snippet: String,
    /// Publication date (`YYYY-MM-DD`), if known by Exa.
    pub published: Option<String>,
}

/// Why a search gave no results.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// All tried sources were rate-limited.
    #[error("searching too fast: wait a while and search again")]
    RateLimited,
    /// Exa rejected the query as invalid.
    #[error("the search service doesn't take this query: {0}")]
    BadQuery(String),
    /// Exa is unreachable, errored, or all sources are exhausted.
    #[error("the search service can't be used right now: {0}")]
    Unavailable(String),
}

#[derive(Deserialize)]
struct Answer {
    results: Vec<Exa>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Exa {
    #[serde(default)]
    title: Option<String>,
    url: String,
    #[serde(default)]
    published_date: Option<String>,
    #[serde(default)]
    highlights: Vec<String>,
    #[serde(default)]
    text: Option<String>,
}

/// JSON-RPC response envelope from Exa's MCP server (only fields we read).
#[derive(Deserialize)]
struct Rpc {
    result: Option<Called>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Called {
    #[serde(default)]
    content: Vec<Content>,
    #[serde(default)]
    is_error: bool,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    text: String,
}

/// How long one source has for its whole answer. A source that takes a
/// connection and says nothing would hold its caller and a place among
/// the searches at once for good: the bus doesn't end a call whose
/// caller left.
const ANSWER: Duration = Duration::from_secs(30);

impl Search {
    /// Creates a search client trying `free` (if provided) followed by `keys`
    /// against `keyed` in order.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client fails to build.
    pub fn new(free: Option<&str>, keyed: &str, keys: Vec<String>) -> reqwest::Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(ANSWER)
            .build()?;
        let source = |name: String, how, at_once| Source {
            name,
            how,
            slots: Semaphore::new(at_once),
            out: Mutex::new(None),
        };
        let free =
            free.map(|url| source("free".to_owned(), How::Free(url.to_owned()), FREE_AT_ONCE));
        let keys = keys.into_iter().enumerate().map(|(n, key)| {
            let how = How::Key(keyed.to_owned(), key);
            source(format!("key {}", n + 1), how, AT_ONCE)
        });
        Ok(Self {
            http,
            sources: free.into_iter().chain(keys).collect(),
            slots: Semaphore::new(AT_ONCE),
        })
    }

    /// Executes `query` returning up to `limit` results from the first
    /// available source. Rate-limited or exhausted sources enter cooldown and
    /// fall through to the next source.
    ///
    /// # Errors
    ///
    /// Returns the last [`Error`] encountered if no source succeeds.
    pub async fn search(&self, query: &str, limit: u8) -> Result<Vec<Found>, Error> {
        let _slot = self.slots.acquire().await;
        let mut last = None;
        for source in &self.sources {
            // Queue on the free source's semaphore rather than skipping it so
            // keyless searches are preferred over paid API keys.
            let _own = source.slots.acquire().await;
            if source.is_out() {
                continue;
            }
            let name = &*source.name;
            match source.ask(&self.http, query, limit).await {
                Ok(found) => return Ok(found),
                Err(Failed::Query(why)) => return Err(Error::BadQuery(why)),
                Err(Failed::Out(rest, error)) => {
                    source.rest(rest);
                    if rest >= LOGGED_REST {
                        warn!(
                            source = name,
                            secs = rest.as_secs(),
                            "a search source is out: {error}"
                        );
                    } else {
                        debug!(source = name, "a search source is asked too fast");
                    }
                    last = Some(error);
                }
                Err(Failed::Down(why)) => {
                    warn!(source = name, "a search source failed: {why}");
                    last = Some(Error::Unavailable(why));
                }
            }
        }
        Err(last.unwrap_or_else(|| {
            Error::Unavailable("every way to search is used up for now".to_owned())
        }))
    }
}

impl Source {
    fn is_out(&self) -> bool {
        let out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        out.is_some_and(|until| Instant::now() < until)
    }

    /// Places this source on cooldown for `rest`.
    fn rest(&self, rest: Duration) {
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        *out = Some(Instant::now() + rest);
    }

    async fn ask(&self, http: &Client, query: &str, limit: u8) -> Result<Vec<Found>, Failed> {
        let down = |error: reqwest::Error| Failed::Down(error.to_string());
        match &self.how {
            How::Key(url, key) => {
                let body = json!({
                    "query": query,
                    "numResults": limit,
                    "type": "auto",
                    "contents": { "highlights": true },
                });
                let asked = http.post(url).header("x-api-key", key).json(&body);
                let response = asked.send().await.map_err(down)?;
                let status = response.status();
                if !status.is_success() {
                    let rest = retry_after(&response);
                    let why = said(&response.text().await.unwrap_or_default());
                    let code = format!("HTTP {}", status.as_u16());
                    return Err(match status {
                        StatusCode::TOO_MANY_REQUESTS => {
                            Failed::Out(rest.unwrap_or(KEY_REST), Error::RateLimited)
                        }
                        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                            Failed::Query(why)
                        }
                        // Exhausted credits or invalid/unauthorized key.
                        StatusCode::PAYMENT_REQUIRED
                        | StatusCode::UNAUTHORIZED
                        | StatusCode::FORBIDDEN => Failed::Out(SPENT, Error::Unavailable(code)),
                        _ => Failed::Down(format!("{code}: {why}")),
                    });
                }
                let answer: Answer = response.json().await.map_err(down)?;
                let results = answer.results.into_iter().take(usize::from(limit));
                Ok(results.map(found).collect())
            }
            How::Free(url) => {
                let body = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "web_search_exa",
                        "arguments": { "query": query, "numResults": limit },
                    },
                });
                let asked = http
                    .post(url)
                    .header(ACCEPT, "application/json, text/event-stream")
                    .json(&body);
                let response = asked.send().await.map_err(down)?;
                let status = response.status();
                if status == StatusCode::TOO_MANY_REQUESTS {
                    let rest = retry_after(&response).unwrap_or(FREE_REST);
                    return Err(Failed::Out(rest, Error::RateLimited));
                }
                let text = response.text().await.map_err(down)?;
                if !status.is_success() {
                    return Err(Failed::Down(format!(
                        "HTTP {}: {}",
                        status.as_u16(),
                        said(&text)
                    )));
                }
                // Handle either a plain JSON body or the last `data:` SSE event.
                let mut events = text.lines().filter_map(|line| line.strip_prefix("data:"));
                let answer = events.next_back().unwrap_or(&text);
                let rpc: Rpc = serde_json::from_str(answer)
                    .map_err(|error| Failed::Down(format!("{error}: {}", said(&text))))?;
                let Some(called) = rpc.result else {
                    let why = rpc.error.map(|error| error.message).unwrap_or_default();
                    return Err(Failed::Down(said(&why)));
                };
                let texts: Vec<String> = called.content.into_iter().map(|part| part.text).collect();
                let text = texts.join("\n");
                if called.is_error {
                    return Err(Failed::Down(said(&text)));
                }
                Ok(listed(&text).into_iter().take(usize::from(limit)).collect())
            }
        }
    }
}

/// Parses a numeric `Retry-After` header in seconds, clamped to `[1s, LONGEST_REST]`.
fn retry_after(response: &Response) -> Option<Duration> {
    let seconds = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    let rest = Duration::from_secs(seconds.trim().parse().ok()?);
    Some(rest.clamp(Duration::from_secs(1), LONGEST_REST))
}

/// Truncates a response body to [`SAID`] characters for error reporting.
fn said(text: &str) -> String {
    text.trim().chars().take(SAID).collect()
}

/// Filters out Exa's `"N/A"` placeholder value.
fn known(value: &str) -> Option<&str> {
    (value != "N/A").then_some(value)
}

/// Parses plain-text results returned by Exa's MCP server.
///
/// Each entry begins with four header lines (`Title:`, `URL:`, `Published:`,
/// `Author:`), followed by `Highlights:` or `Text:` content and a `---`
/// separator. Entries are delimited by the four-line header sequence rather
/// than `---` alone because excerpts may contain `---`. Text with no matching
/// headers yields an empty list.
fn listed(text: &str) -> Vec<Found> {
    const HEAD: [&str; 4] = ["Title: ", "URL: ", "Published: ", "Author: "];
    let lines: Vec<&str> = text.lines().collect();
    let starts_at = |at: usize| {
        let mut head = HEAD.iter().enumerate();
        head.all(|(n, key)| lines.get(at + n).is_some_and(|line| line.starts_with(key)))
    };
    let starts: Vec<usize> = (0..lines.len()).filter(|&at| starts_at(at)).collect();
    let result = |(n, &start): (usize, &usize)| {
        let end = starts.get(n + 1).copied().unwrap_or(lines.len());
        let field = |n: usize| lines[start + n][HEAD[n].len()..].trim();
        let excerpt = lines[start + HEAD.len()..end].join("\n");
        let excerpt = excerpt.trim();
        let excerpt = excerpt.strip_suffix("---").unwrap_or(excerpt);
        let excerpt = ["Highlights:", "Text:"]
            .iter()
            .find_map(|label| excerpt.strip_prefix(label))
            .unwrap_or(excerpt);
        Found {
            title: cut(known(field(0)).unwrap_or_default(), TITLE),
            url: field(1).to_owned(),
            snippet: cut(excerpt.trim(), SNIPPET),
            published: known(field(2)).and_then(|date| date.get(..10).map(str::to_owned)),
        }
    };
    starts.iter().enumerate().map(result).collect()
}

fn found(exa: Exa) -> Found {
    let snippet = if exa.highlights.is_empty() {
        exa.text.unwrap_or_default()
    } else {
        exa.highlights.join("\n")
    };
    Found {
        title: cut(exa.title.unwrap_or_default().trim(), TITLE),
        url: exa.url,
        snippet: cut(snippet.trim(), SNIPPET),
        published: exa
            .published_date
            .and_then(|date| date.get(..10).map(str::to_owned)),
    }
}

fn cut(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// The most pages a search gives.
const PAGES: u32 = 10;

/// The `/web/search` route.
pub fn router(search: Option<std::sync::Arc<Search>>) -> axum::Router {
    axum::Router::new()
        .route("/web/search", axum::routing::post(searched))
        .with_state(search)
}

async fn searched(
    axum::extract::State(search): axum::extract::State<Option<std::sync::Arc<Search>>>,
    crate::http::Calling(_): crate::http::Calling,
    body: axum::body::Bytes,
) -> Result<axum::Json<max_wire::WebPages>, crate::failure::Failure> {
    use crate::failure::Failure;
    use max_wire::ErrorCode;
    let max_wire::WebSearch { query, limit } = serde_json::from_slice(&body)
        .map_err(|error| Failure::bad(format!("the body: {error}")))?;
    let search = search
        .ok_or_else(|| Failure::new(ErrorCode::Unavailable, "web search isn't configured here"))?;
    let query = query.trim();
    if query.is_empty() {
        return Err(Failure::bad("the query is empty"));
    }
    let limit = u8::try_from(limit.unwrap_or(PAGES).clamp(1, PAGES)).unwrap_or(u8::MAX);
    let found = search.search(query, limit).await.map_err(|error| {
        let code = match error {
            Error::RateLimited => ErrorCode::RateLimited,
            Error::BadQuery(_) => ErrorCode::BadRequest,
            Error::Unavailable(_) => ErrorCode::Unavailable,
        };
        Failure::new(code, error.to_string())
    })?;
    let page = |found: Found| max_wire::WebPage {
        title: found.title,
        url: found.url,
        snippet: found.snippet,
        published: found.published,
    };
    Ok(axum::Json(max_wire::WebPages {
        pages: found.into_iter().map(page).collect(),
    }))
}
