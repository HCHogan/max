//! `maxx web-search`: Exa's keyless MCP endpoint, asked from the VM, and
//! when it refuses or fails, Exa's search API through the host's API
//! named `exa` (`/api/exa/search`), whose keys the host holds and rests.
//! Which search engine it is stays the guest's.

use std::time::Duration;

use reqwest::header::ACCEPT;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::host::{self, Host};

/// Exa's keyless MCP endpoint, limited by address without a published quota.
const FREE: &str = "https://mcp.exa.ai/mcp";
/// The host's API that has Exa's keys.
const KEYED: &str = "/api/exa/search";
/// How long a search has for its answer.
const ANSWER: Duration = Duration::from_secs(30);
/// The most pages a search gives.
pub const PAGES: u32 = 10;
/// Characters kept of a page's title and excerpt, so that a few searches
/// fit in a call's result.
const TITLE: usize = 200;
const SNIPPET: usize = 400;
/// Characters kept of an error's body.
const SAID: usize = 200;

/// A page found.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Page {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// `YYYY-MM-DD`, if Exa knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

/// Why a search found nothing.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the search service doesn't take this query: {0}")]
    BadQuery(String),
    #[error("searching too fast: wait a while and search again")]
    RateLimited,
    #[error("the search service can't be used right now: {0}")]
    Unavailable(String),
}

/// Searches for `query`, up to `limit` pages.
///
/// # Errors
///
/// [`Error`] when neither way finds anything.
pub async fn search(host: &Host, query: &str, limit: u32) -> Result<Vec<Page>, Error> {
    let limit = limit.clamp(1, PAGES);
    let free = match free(query, limit).await {
        Ok(pages) => return Ok(pages),
        Err(why) => why,
    };
    let body = json!({
        "query": query,
        "numResults": limit,
        "type": "auto",
        "contents": { "highlights": true },
    });
    let asked = host
        .request(Method::POST, KEYED)
        .timeout(ANSWER)
        .json(&body);
    let answer: Answer = match host::json(asked).await {
        Ok(answer) => answer,
        Err(error) => {
            return Err(match error.code() {
                max_wire::ErrorCode::BadRequest => Error::BadQuery(error.to_string()),
                max_wire::ErrorCode::RateLimited => Error::RateLimited,
                _ => Error::Unavailable(format!("{free}; with the host's keys, {error}")),
            });
        }
    };
    let pages = answer.results.into_iter().take(limit as usize);
    Ok(pages.map(Exa::page).collect())
}

/// What Exa's search API answers.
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

impl Exa {
    fn page(self) -> Page {
        let snippet = if self.highlights.is_empty() {
            self.text.unwrap_or_default()
        } else {
            self.highlights.join("\n")
        };
        Page {
            title: cut(self.title.unwrap_or_default().trim(), TITLE),
            url: self.url,
            snippet: cut(snippet.trim(), SNIPPET),
            published: self
                .published_date
                .and_then(|date| date.get(..10).map(str::to_owned)),
        }
    }
}

/// Asks the keyless endpoint, a JSON-RPC call of its `web_search_exa`
/// tool answered as JSON or as server-sent events, and reads the pages
/// from its text. Why it gave none, otherwise.
async fn free(query: &str, limit: u32) -> Result<Vec<Page>, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "web_search_exa",
            "arguments": { "query": query, "numResults": limit },
        },
    });
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(ANSWER)
        .build()
        .map_err(|error| error.to_string())?;
    let asked = client
        .post(FREE)
        .header(ACCEPT, "application/json, text/event-stream")
        .json(&body);
    let down = |error: reqwest::Error| format!("Exa's keyless search: {error}");
    let response = asked.send().await.map_err(down)?;
    let status = response.status();
    let text = response.text().await.map_err(down)?;
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err("Exa's keyless search is asked too fast".to_owned());
    }
    if !status.is_success() {
        return Err(format!(
            "Exa's keyless search: HTTP {status}: {}",
            said(&text)
        ));
    }
    let mut events = text.lines().filter_map(|line| line.strip_prefix("data:"));
    let answer = events.next_back().unwrap_or(&text);
    let rpc: serde_json::Value = serde_json::from_str(answer.trim())
        .map_err(|error| format!("Exa's keyless search: {error}: {}", said(&text)))?;
    let result = &rpc["result"];
    if result.is_null() {
        let why = rpc["error"]["message"].as_str().unwrap_or_default();
        return Err(format!("Exa's keyless search: {}", said(why)));
    }
    let parts = result["content"].as_array().into_iter().flatten();
    let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
    let text = texts.join("\n");
    if result["isError"] == true {
        return Err(format!("Exa's keyless search: {}", said(&text)));
    }
    Ok(listed(&text).into_iter().take(limit as usize).collect())
}

/// The pages of the keyless endpoint's text: each begins with four lines,
/// `Title:`, `URL:`, `Published:` and `Author:`, then its `Highlights:` or
/// `Text:` and a `---`. A page is found by its four lines, since an excerpt
/// may have a `---` of its own.
fn listed(text: &str) -> Vec<Page> {
    const HEAD: [&str; 4] = ["Title: ", "URL: ", "Published: ", "Author: "];
    let lines: Vec<&str> = text.lines().collect();
    let starts_at = |at: usize| {
        let mut head = HEAD.iter().enumerate();
        head.all(|(n, key)| lines.get(at + n).is_some_and(|line| line.starts_with(key)))
    };
    let starts: Vec<usize> = (0..lines.len()).filter(|&at| starts_at(at)).collect();
    // Exa writes `N/A` for what it doesn't know.
    let known = |value: &str| (value != "N/A").then(|| value.to_owned());
    let page = |(n, &start): (usize, &usize)| {
        let end = starts.get(n + 1).copied().unwrap_or(lines.len());
        let field = |n: usize| lines[start + n][HEAD[n].len()..].trim();
        let excerpt = lines[start + HEAD.len()..end].join("\n");
        let excerpt = excerpt.trim();
        let excerpt = excerpt.strip_suffix("---").unwrap_or(excerpt);
        let excerpt = ["Highlights:", "Text:"]
            .iter()
            .find_map(|label| excerpt.strip_prefix(label))
            .unwrap_or(excerpt);
        Page {
            title: cut(&known(field(0)).unwrap_or_default(), TITLE),
            url: field(1).to_owned(),
            snippet: cut(excerpt.trim(), SNIPPET),
            published: known(field(2)).and_then(|date| date.get(..10).map(str::to_owned)),
        }
    };
    starts.iter().enumerate().map(page).collect()
}

fn said(text: &str) -> String {
    text.trim().chars().take(SAID).collect()
}

fn cut(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keyless_text_is_read_as_pages() {
        let text = "Title: 一\nURL: https://a.example/\nPublished: 2026-12-01T00:00:00.000Z\nAuthor: N/A\nHighlights:\n第一段\n---\n还是第一段\n---\nTitle: N/A\nURL: https://b.example/\nPublished: N/A\nAuthor: x\nText: 第二段\n---";
        assert_eq!(
            listed(text),
            [
                Page {
                    title: "一".into(),
                    url: "https://a.example/".into(),
                    snippet: "第一段\n---\n还是第一段".into(),
                    published: Some("2026-12-01".into()),
                },
                Page {
                    title: String::new(),
                    url: "https://b.example/".into(),
                    snippet: "第二段".into(),
                    published: None,
                },
            ]
        );
        assert_eq!(listed("no results"), []);
    }
}
