//! What the host itself renders of the ledger: the lines `history` gives a
//! program, and the people of the rows a program reads.
//!
//! What a turn's model reads is projected by the agent, in the
//! conversation's VM, from the rows the bus gives it; the layout and the
//! rendering are `max-core`'s. This module reads the database for the
//! host's own renderings.

use std::collections::{BTreeMap, BTreeSet};

use max_core::ids::{IdentityId, PrincipalId};
use max_core::message::{Message, Role};
use max_core::project;
use max_core::render::{Mark, Render};
use max_db::Conn;
use max_db::ledger::Row;
use max_db::platform;

use super::Place;
use crate::tokens;

/// Returns the prompt [`Mark`] for a ledger row: delivery failure status if
/// delivery failed or is uncertain, otherwise who wrote it.
#[must_use]
pub fn own_mark(row: &Row) -> Mark {
    project::own_mark(&row.message, row.delivery)
}

/// Renders a message line, as an excerpt if it is over `single` tokens.
pub(crate) fn shown_line<P: max_core::render::People>(
    render: &Render<'_, P>,
    message: &Message,
    mark: Mark,
    single: u32,
) -> String {
    project::counted_line(render, message, mark, single, tokens::count).0
}

/// Resolves every sender and mentioned identity across `messages` (plus Max) to
/// its [`PrincipalId`].
pub(crate) async fn people<'m>(
    conn: &mut Conn,
    messages: impl Iterator<Item = &'m Message>,
    place: &Place,
) -> sqlx::Result<BTreeMap<IdentityId, PrincipalId>> {
    let identities: Vec<IdentityId> = project::identities(messages, place.me.identity)
        .into_iter()
        .collect();
    platform::principals(conn, &identities).await
}

/// Renders roster entries for `people` using `line(principal, name, role, is_max)`.
pub(crate) async fn roster_lines(
    conn: &mut Conn,
    place: &Place,
    people: &BTreeSet<PrincipalId>,
    line: fn(PrincipalId, &str, Option<Role>, bool) -> String,
) -> sqlx::Result<Vec<String>> {
    if people.is_empty() {
        return Ok(Vec::new());
    }
    let people: Vec<PrincipalId> = people.iter().copied().collect();
    let known = platform::roster(conn, place.endpoint, &people).await?;
    Ok(project::roster_lines(&known, place.me.principal, line))
}
