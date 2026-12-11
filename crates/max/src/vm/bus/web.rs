//! `io.maxx.Web` on the bus: the web search max does with its keys.

use max_proto::web::{PAGES, Page, Pages, Refused};
use tokio::sync::mpsc::UnboundedSender;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::Caller;
use crate::conversation::Signal;
use crate::search::Error;
use crate::vm::events;

/// `io.maxx.Web`, for whichever conversation calls.
pub(super) struct Web {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
}

#[interface("io.maxx.Web")]
impl<Sock> Web
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// Searches the web for `query`. The search has its own limits of how
    /// many run at once, among all conversations.
    async fn search(
        &self,
        query: String,
        count: u32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Pages, Refused> {
        let conversation = self.caller.of(&mut peer).await;
        let conversation = conversation.ok_or(Refused::NoConversation)?;
        let failed = |code: &str, message: String| Refused::Failed {
            code: code.to_owned(),
            message,
        };
        let follow = events::follow(&self.signals, conversation).await;
        let follow = follow.ok_or(Refused::Unavailable)?;
        let Some(search) = &follow.shared.services.search else {
            let message = "web search isn't configured here".to_owned();
            return Err(failed("unavailable", message));
        };
        let query = query.trim();
        if query.is_empty() {
            return Err(failed("bad_query", "the query is empty".to_owned()));
        }
        let count = u8::try_from(count.clamp(1, PAGES)).unwrap_or(u8::MAX);
        let found = search.search(query, count).await.map_err(|error| {
            let code = match error {
                Error::RateLimited => "rate_limited",
                Error::BadQuery(_) => "bad_query",
                Error::Unavailable(_) => "unavailable",
            };
            failed(code, error.to_string())
        })?;
        let page = |found: crate::search::Found| Page {
            title: found.title,
            url: found.url,
            snippet: found.snippet,
            published: found.published,
        };
        Ok(Pages {
            pages: found.into_iter().map(page).collect(),
        })
    }
}
