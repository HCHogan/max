//! `io.maxx.Web`: the web search the host does with its keys.

use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Web";

/// The most pages one search answers with.
pub const PAGES: u32 = 10;

/// A page a search found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Page {
    pub title: String,
    pub url: String,
    /// The part of its text the search took it for.
    pub snippet: String,
    /// The day it was published (`YYYY-MM-DD`), if the search service
    /// knows.
    pub published: Option<String>,
}

/// What a search found, the best first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Pages {
    pub pages: Vec<Page>,
}

/// Why a call wasn't answered.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Web")]
pub enum Refused {
    /// The caller isn't a program of a conversation: max knows no VM it
    /// called from.
    NoConversation,
    /// The conversation didn't answer, or stopped.
    Unavailable,
    /// The search wasn't done: `code` names why (`unavailable`,
    /// `rate_limited`, `bad_query`), and `message` says it.
    Failed { code: String, message: String },
}

/// The calls of `io.maxx.Web`.
#[proxy("io.maxx.Web")]
pub trait Web {
    /// Searches the web for `query`: `count` pages, [`PAGES`] at most.
    async fn search(&mut self, query: &str, count: u32) -> zlink::Result<Result<Pages, Refused>>;
}
