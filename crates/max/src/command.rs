//! Slash commands as the host takes them: the table, its parser and the
//! ranks are `max-core`'s (`max_core::command`), which the programs of a
//! conversation share. Here is what needs the host: a command in what a
//! platform delivered. The rank of whoever sent one is told by the ledger's
//! followers (`Follow::rank`).

pub use max_core::command::*;
use max_db::platform::ConversationKind;

use crate::inbound::Inbound;

/// Parses a command from `inbound`, requiring an @-mention in group chats.
#[must_use]
pub fn given(inbound: &Inbound) -> Option<Command> {
    if inbound.chat.kind == ConversationKind::Group && !inbound.mentions_me() {
        return None;
    }
    inbound.plain_text().parse().ok()
}
