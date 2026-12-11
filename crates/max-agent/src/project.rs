//! What a model reads of the conversation's ledger, made here from the
//! rows max gives.
//!
//! max keeps the ledger and gives its rows and who its people are, over
//! the bus; what a turn's model reads of them is the agent's own to make:
//! the base a turn starts from ([`base`]), a row that comes while it runs
//! ([`shown`]), and what the classifier asks its model about ([`question`]).
//! The layout and the rendering are `max-core`'s; this module asks for the
//! rows and the people they take. Where the tail begins is the
//! conversation's own state, a file of its directory ([`Tail`]).
//! See `docs/design/storage-and-context.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Offset as _, Utc};
use color_eyre::eyre::Result;
use max_core::ids::{IdentityId, MessageId, PrincipalId, TurnId};
use max_core::intent::classify;
use max_core::item::{Item, ItemKind};
use max_core::message::{Content, Delivery, Message};
use max_core::project::{self, Budgets, Known, Principals, TailEnd, Volatile};
use max_core::render::{Mark, Render};
use max_core::run::{Context, Input, Wake};
use max_proto::chat::{About, Chat as _};
use max_proto::ledger::{Ledger as _, PAGE, Row};
use max_proto::turn::Turn as _;

use crate::bus::{self, Conn};
use crate::settings::Tail;
use crate::tokens;

/// How many rows before the ones it judges the classifier is shown.
const CONTEXT_LINES: u32 = 15;

/// A row as it is rendered: the message, and what became of it if it was
/// sent to the chat.
struct Read {
    message: Message,
    delivery: Option<Delivery>,
}

impl Read {
    fn of(row: Row) -> Self {
        Self {
            delivery: row.delivery.and_then(|delivery| delivery.parse().ok()),
            message: row.message.0,
        }
    }

    fn own_mark(&self) -> Mark {
        project::own_mark(&self.message, self.delivery)
    }
}

/// What a command ordered is for those who act on it, and no line of the
/// chat.
fn chat(rows: Vec<Row>) -> Vec<Read> {
    let rows = rows.into_iter().map(Read::of);
    rows.filter(|row| !matches!(row.message.content, Content::Order { .. }))
        .collect()
}

/// The rows a base is made of, as they were read back from its end.
struct Back {
    /// The rows that woke the turn.
    triggers: Vec<Read>,
    /// The tail's rows, oldest first.
    tail: Vec<Read>,
    /// Each of the tail's rows as its line, and what the line costs.
    lines: Vec<(String, u32)>,
    /// The oldest row that was read, if any was.
    oldest: Option<i64>,
}

/// Reads the rows of a base back from its last, `upto`, a page at a time:
/// the rows after `after`, those in `woke` apart from the tail. It stops
/// before `after` is reached once the tail is over its budget, which is
/// when the tail is cut and the cut kept, so that the next base begins
/// there. What a base reads is so bounded by the tail's budget, whatever
/// `after` is: nothing, in a conversation whose file is new or gone, or a
/// row far behind. It is never the whole ledger.
async fn back(
    calls: &mut Conn,
    about: &About,
    budgets: &Budgets,
    after: Option<MessageId>,
    upto: MessageId,
    woke: &BTreeSet<MessageId>,
) -> Result<Back> {
    let after = after.map_or(0, MessageId::get);
    let offset = offset(about);
    let mut pages = Vec::new();
    let mut oldest = None;
    let mut before = upto.get() + 1;
    let mut cost = 0_u64;
    loop {
        let page = bus::sent(calls.before(before, PAGE).await)?.map_err(bus::refused)?;
        let Some(first) = page.rows.first().map(|row| row.id) else {
            break;
        };
        // The last page: the ledger begins in it, or `after` is in it or
        // before it.
        let last = page.rows.len() < PAGE as usize || first <= after;
        before = first;
        oldest = Some(first);
        let rows = chat(page.rows).into_iter();
        let (triggers, tail): (Vec<Read>, Vec<Read>) = rows
            .filter(|row| row.message.id.get() > after)
            .partition(|row| woke.contains(&row.message.id));
        // A line names only the people of its own row, so a page's lines
        // are what the whole tail's would be.
        let people = people(calls, about, tail.iter().map(|row| &row.message)).await?;
        let render = Render {
            people: &people,
            offset,
        };
        let counted = |row: &Read| {
            let (message, mark) = (&row.message, row.own_mark());
            project::counted_line(&render, message, mark, budgets.single, tokens::count)
        };
        let lines: Vec<(String, u32)> = tail.iter().map(counted).collect();
        cost += lines.iter().map(|(_, cost)| u64::from(*cost)).sum::<u64>();
        pages.push((triggers, tail, lines));
        if last || cost > u64::from(budgets.tail_high) {
            break;
        }
    }
    let mut read = Back {
        triggers: Vec::new(),
        tail: Vec::new(),
        lines: Vec::new(),
        oldest,
    };
    for (triggers, tail, lines) in pages.into_iter().rev() {
        read.triggers.extend(triggers);
        read.tail.extend(tail);
        read.lines.extend(lines);
    }
    Ok(read)
}

/// Those of the rows `ids` the conversation has.
async fn picked(calls: &mut Conn, ids: impl Iterator<Item = MessageId>) -> Result<Vec<Read>> {
    let ids: Vec<i64> = ids.map(MessageId::get).collect();
    let mut rows = Vec::new();
    // max gives a page's worth of rows to a call.
    for ids in ids.chunks(PAGE as usize) {
        let page = bus::sent(calls.picked(ids).await)?.map_err(bus::refused)?;
        rows.extend(page.rows.into_iter().map(Read::of));
    }
    Ok(rows)
}

/// Whose the identities `messages` show are, Max's account among them.
async fn people<'m>(
    calls: &mut Conn,
    about: &About,
    messages: impl Iterator<Item = &'m Message>,
) -> Result<Principals> {
    let identities = project::identities(messages, IdentityId::new(about.me));
    let identities: Vec<i64> = identities.into_iter().map(IdentityId::get).collect();
    let known = bus::sent(calls.principals(&identities).await)?.map_err(bus::refused)?;
    let person = |person: &max_proto::chat::Person| {
        let identity = IdentityId::new(person.identity);
        (identity, PrincipalId::new(person.principal))
    };
    Ok(known.people.iter().map(person).collect())
}

/// The people `principals` as the chat knows them.
async fn roster(calls: &mut Conn, principals: &BTreeSet<PrincipalId>) -> Result<Vec<Known>> {
    if principals.is_empty() {
        return Ok(Vec::new());
    }
    let principals: Vec<i64> = principals.iter().map(|principal| principal.get()).collect();
    let roster = bus::sent(calls.roster(&principals).await)?.map_err(bus::refused)?;
    let known = |known: max_proto::chat::Known| Known {
        principal: PrincipalId::new(known.principal),
        name: known.name,
        role: known.role.and_then(|role| role.parse().ok()),
    };
    Ok(roster.known.into_iter().map(known).collect())
}

/// The chat's clock, as max told it.
fn offset(about: &About) -> FixedOffset {
    FixedOffset::east_opt(about.offset_secs).unwrap_or_else(|| Utc.fix())
}

fn line<P: max_core::render::People>(
    render: &Render<'_, P>,
    message: &Message,
    mark: Mark,
    single: u32,
) -> String {
    project::counted_line(render, message, mark, single, tokens::count).0
}

/// What a turn's base is projected with.
pub(crate) struct Look<'a> {
    pub(crate) about: &'a About,
    /// The conversation's directory, where the tail's beginning is kept.
    pub(crate) work: &'a Path,
    pub(crate) system: String,
    /// The model's context window in tokens, which the tail is cut for.
    pub(crate) window: u32,
    /// The conversation's memory file, as it is shown.
    pub(crate) memory: String,
    pub(crate) now: DateTime<Utc>,
}

/// Projects the base of the open turn `turn`, which ends at the row
/// `from`: the chat's tail up to it, in the blocks earlier turns had, and
/// last the block that changes, with the rows of `wakes`.
///
/// A tail over its budget is cut, and where it begins now is saved, so
/// that the next turn's begins there too.
///
/// # Errors
///
/// Returns an error if max can't be asked.
pub(crate) async fn base(
    calls: &mut Conn,
    look: Look<'_>,
    turn: TurnId,
    from: MessageId,
    wakes: &[Wake],
) -> Result<Context> {
    let about = look.about;
    let me = IdentityId::new(about.me);
    let offset = offset(about);
    let budgets = Budgets::for_window(look.window);
    let mut kept = Tail::load(look.work).await;
    let cursor = kept.tail_after.max(kept.cleared_upto);

    let trigger_ids: BTreeSet<MessageId> = wakes
        .iter()
        .flat_map(|wake| wake.ids.iter().copied())
        .collect();
    let read = back(calls, about, &budgets, cursor, from, &trigger_ids).await?;
    let (triggers, mut tail, mut tail_lines) = (read.triggers, read.tail, read.lines);
    // Where the rows that were read begin: the turns that ended before it
    // cut nothing of this tail.
    let began = read.oldest.map_or(from.get(), |oldest| oldest - 1);
    let began = began.max(cursor.map_or(0, MessageId::get));

    // Trim the tail before computing roster and quotes so dropped rows are
    // excluded from the roster and pulled into `[quoted]` if referenced.
    let costs: Vec<u32> = tail_lines.iter().map(|(_, tokens)| *tokens).collect();
    let start = project::tail_start(&costs, &budgets);
    if let Some(last_cut) = start.checked_sub(1).and_then(|last| tail.get(last)) {
        kept.tail_after = Some(last_cut.message.id);
        kept.save(look.work).await?;
    }
    tail.drain(..start);
    tail_lines.drain(..start);

    let shown: BTreeSet<MessageId> = tail
        .iter()
        .chain(&triggers)
        .map(|row| row.message.id)
        .collect();
    let quoted_ids: BTreeSet<MessageId> = tail
        .iter()
        .chain(&triggers)
        .filter_map(|row| project::quotes(&row.message))
        .filter(|id| !shown.contains(id))
        .collect();
    let quoted = picked(calls, quoted_ids.into_iter()).await?;

    let messages = tail.iter().chain(&triggers).chain(&quoted);
    let people = people(calls, about, messages.map(|row| &row.message)).await?;
    let render = Render {
        people: &people,
        offset,
    };

    // Reuse tail lines rendered during trimming: each line only references
    // identities from its own row, which are present in both maps.
    let lines: Vec<(&Message, String)> = tail
        .iter()
        .zip(tail_lines)
        .map(|(row, (line, _))| (&row.message, line))
        .collect();
    let ends = bus::sent(calls.ends(turn.get(), began).await)?.map_err(bus::refused)?;
    let end = |end: &max_proto::turn::End| TailEnd {
        from: MessageId::new(end.from),
        woken: end.woken.map(MessageId::new),
    };
    let ends: Vec<TailEnd> = ends.ends.iter().map(end).collect();
    let placed: Vec<(MessageId, DateTime<Utc>, String)> = lines
        .iter()
        .map(|(message, line)| (message.id, message.at, line.clone()))
        .collect();
    let pieces = project::pieces(&render, &placed, &ends);

    // Whoever a row replies to is among the rows read: in the tail, among
    // those that woke, or quoted.
    let senders: BTreeMap<MessageId, IdentityId> = tail
        .iter()
        .chain(&triggers)
        .chain(&quoted)
        .map(|row| (row.message.id, row.message.sender.identity))
        .collect();
    let mut first_lines = Vec::new();
    for row in &triggers {
        // Preserve internal wake marks; for user messages, compute direct-address mark.
        // A direct chat's rows are unmarked: every one of them addresses Max.
        let mark = match row.own_mark() {
            Mark::None if about.group => {
                project::direct_mark(&row.message, me, |id| senders.get(&id).copied())
            }
            own => own,
        };
        let line = line(&render, &row.message, mark, budgets.single);
        first_lines.push((&row.message, line));
    }
    let last_shown = lines.last().map(|(message, _)| message.at);
    let timed = |lines: &[(&Message, String)]| -> Vec<(DateTime<Utc>, String)> {
        let timed = lines
            .iter()
            .map(|(message, line)| (message.at, line.clone()));
        timed.collect()
    };
    let first_text = render.joined(timed(&first_lines), last_shown);

    let quoted_lines: Vec<(&Message, String)> = quoted
        .iter()
        .map(|row| {
            let line = line(&render, &row.message, Mark::None, budgets.single);
            (&row.message, line)
        })
        .collect();
    let quoted_text = render.joined(timed(&quoted_lines), None);

    let my_principal = PrincipalId::new(about.principal);
    let mut everyone: BTreeSet<PrincipalId> = people.values().copied().collect();
    everyone.insert(my_principal);
    let known = roster(calls, &everyone).await?;
    let volatile = Volatile {
        now: look.now,
        roster: project::roster_lines(&known, my_principal, project::roster_line),
        enterable: about.enterable.clone(),
        enterers: about.enterers.clone(),
        memory: look.memory,
        quoted: quoted_text,
        first: first_text,
    };
    let blocks = pieces.into_iter().chain([volatile.render(offset)]);
    let mut context = project::context(look.system, blocks, everyone, tokens::count);
    // Attach images from trigger rows and any rows they quote to the
    // volatile block (earlier tail images were rendered as captions only).
    if let Some(volatile) = context.items.last_mut() {
        let wanted: BTreeSet<MessageId> = triggers
            .iter()
            .filter_map(|row| project::quotes(&row.message))
            .collect();
        let quoted_in_tail = tail.iter().filter(|row| wanted.contains(&row.message.id));
        let messages = triggers
            .iter()
            .chain(&quoted)
            .chain(quoted_in_tail)
            .map(|row| &row.message);
        // Newly created `Arc` has refcount 1, so `make_mut` mutates in place.
        project::attach(Arc::make_mut(volatile), messages);
    }
    Ok(context)
}

/// What an open turn has read, by which a row that comes is rendered.
pub(crate) struct Reading<'a> {
    pub(crate) about: &'a About,
    /// The last row the turn's base has.
    pub(crate) from: MessageId,
    /// The model's context window in tokens.
    pub(crate) window: u32,
    /// Whom the turn has roster lines of.
    pub(crate) seen: &'a BTreeSet<PrincipalId>,
    /// When the last row the turn read or said was, for the date between
    /// rows of different days.
    pub(crate) after: Option<DateTime<Utc>>,
}

/// Renders `row`, committed since the turn began, as the turn's model
/// reads it and as a later turn's base will have it: marked by who wrote
/// it or how it addresses Max, with a roster line for whoever the turn
/// hasn't met, and with the pictures of a row it quotes from before the
/// turn began, which the base has as captions only.
///
/// # Errors
///
/// Returns an error if max can't be asked.
pub(crate) async fn shown(calls: &mut Conn, reading: Reading<'_>, row: &Row) -> Result<Input> {
    let about = reading.about;
    let read = Read {
        message: row.message.0.clone(),
        delivery: row.delivery.as_deref().and_then(|name| name.parse().ok()),
    };
    let message = &read.message;
    let quoted = picked(calls, project::quotes(message).into_iter()).await?;
    let quoted = quoted.first().map(|row| &row.message);
    let mut mark = read.own_mark();
    if mark == Mark::None && about.group {
        let me = IdentityId::new(about.me);
        mark = project::direct_mark(message, me, |_| quoted.map(|row| row.sender.identity));
    }
    let single = Budgets::for_window(reading.window).single;
    let people = people(calls, about, std::iter::once(message)).await?;
    let render = Render {
        people: &people,
        offset: offset(about),
    };
    let new: BTreeSet<PrincipalId> = people
        .values()
        .copied()
        .filter(|principal| !reading.seen.contains(principal))
        .collect();
    let known = roster(calls, &new).await?;
    let my_principal = PrincipalId::new(about.principal);
    let mut text = String::new();
    for line in project::roster_lines(&known, my_principal, project::roster_line) {
        text.push_str("[上下文里的人] ");
        text.push_str(&line);
        text.push('\n');
    }
    let lines = [(message.at, line(&render, message, mark, single))];
    text.push_str(&render.joined(lines, reading.after));
    let text = text.trim_end().to_owned();
    let tokens = tokens::count(&text);
    let mut item = Item::new(ItemKind::user(text), tokens);
    let before = quoted.filter(|quoted| quoted.id <= reading.from);
    project::attach(&mut item, std::iter::once(message).chain(before));
    Ok(Input::Messages {
        ids: vec![message.id],
        item,
        people: new.into_iter().collect(),
    })
}

/// The classifier's question about the rows `batch`: the chat's lines
/// before them and their own, as the classifier's prompt has them,
/// rendered within the budget of a model with `window`. `None` if the
/// conversation has none of them.
///
/// # Errors
///
/// Returns an error if max can't be asked.
pub(crate) async fn question(
    calls: &mut Conn,
    about: &About,
    window: u32,
    batch: &[MessageId],
) -> Result<Option<String>> {
    let Some(first) = batch.first() else {
        return Ok(None);
    };
    let me = IdentityId::new(about.me);
    let new = picked(calls, batch.iter().copied()).await?;
    if new.is_empty() {
        return Ok(None);
    }
    let replied = new.iter().filter_map(|row| project::quotes(&row.message));
    let replied = picked(calls, replied).await?;
    let senders: BTreeMap<MessageId, IdentityId> = replied
        .iter()
        .map(|row| (row.message.id, row.message.sender.identity))
        .collect();
    let new: Vec<(Message, Mark)> = new
        .into_iter()
        .map(|row| {
            let mark = project::direct_mark(&row.message, me, |id| senders.get(&id).copied());
            (row.message, mark)
        })
        .collect();
    let before = calls.before(first.get(), CONTEXT_LINES).await;
    let before = bus::sent(before)?.map_err(bus::refused)?;
    let context: Vec<(Message, Mark)> = chat(before.rows)
        .into_iter()
        // Exclude internal rows (wakes, VM notices, failures) not visible in chat.
        .filter(|row| !row.message.internal)
        .map(|row| (row.message, Mark::None))
        .collect();
    let messages = context.iter().chain(&new).map(|(message, _)| message);
    let people = people(calls, about, messages).await?;
    let render = Render {
        people: &people,
        offset: offset(about),
    };
    let single = Budgets::for_window(window).single;
    let lines = |rows: &[(Message, Mark)]| {
        rows.iter()
            .map(|(message, mark)| line(&render, message, *mark, single))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (context, new) = (lines(&context), lines(&new));
    // Resolve mentioned principal IDs to display names for the classifier prompt.
    let mentioned = project::mentioned(&format!("{context}\n{new}"));
    let known = roster(calls, &mentioned).await?;
    let mut names: BTreeMap<PrincipalId, String> = known
        .into_iter()
        .map(|known| (known.principal, known.name))
        .collect();
    names.insert(PrincipalId::new(about.principal), about.name.clone());
    Ok(Some(classify::user(
        &classify::named(&context, &names),
        &classify::named(&new, &names),
    )))
}
