//! What a model reads of the conversation's ledger, made here from the
//! rows max gives.
//!
//! max keeps the ledger and gives its rows and who its people are, over
//! the bus; what a turn's model reads of them is the agent's own to make:
//! the base a turn starts from ([`base`]), a row that comes while it runs
//! ([`shown`]), and what the classifier asks its model about ([`question`]).
//! The layout and the rendering are `max-core`'s; this module asks for the
//! rows and the people they take, and puts among them the wakes the agent
//! keeps itself, each where it came ([`crate::db`]). Where the tail begins
//! is the conversation's own state, a file of its directory ([`Tail`]).
//! See `docs/design/storage-and-context.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Offset as _, Utc};
use color_eyre::eyre::Result;
use max_core::command::{self, Rank};
use max_core::ids::{IdentityId, MessageId, PrincipalId, TurnId};
use max_core::intent::classify;
use max_core::item::{Item, ItemKind};
use max_core::message::{Content, ConversationKind, Delivery, Message, PlatformLimits};
use max_core::project::{self, Budgets, Known, Principals, Volatile};
use max_core::prompt;
use max_core::render::{Mark, Render};
use max_core::run::{Context, Input, Wake};
use max_proto::ledger::Info;
use max_proto::ledger::{Ledger as _, PAGE, Row};
use max_proto::members::Members as _;

use crate::bus::{self, Conn};
use crate::db::{Db, Place, Woke};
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

/// A line of the tail: a row's or a wake's, at its place among them.
struct Line {
    place: Place,
    at: DateTime<Utc>,
    text: String,
    /// What the line costs, in tokens.
    cost: u32,
}

/// What a base is made of, as it was read back from its end.
struct Back {
    /// The rows that woke the turn.
    triggers: Vec<Read>,
    /// The wakes that woke the turn.
    wakes: Vec<Woke>,
    /// The tail's rows, oldest first.
    tail: Vec<Read>,
    /// The tail's lines, its rows' and its wakes', in their order.
    lines: Vec<Line>,
    /// The oldest row that was read, if any was.
    oldest: Option<i64>,
}

/// Where a base begins and ends, and what woke its turn.
struct Span<'a> {
    /// The row and the wake the tail begins after.
    after: (Option<MessageId>, i64),
    /// The last row of the base.
    upto: MessageId,
    /// The rows and the wakes that woke the turn, apart from the tail.
    woke: &'a BTreeSet<MessageId>,
    woke_wakes: &'a [i64],
}

/// The system prompt of a turn in the chat `about` is of: the persona, the
/// rules, `maxx`'s commands, and what the host says of the platform and of
/// the APIs it calls, told as the prompt tells them.
pub(crate) fn system(persona: &str, about: &Info) -> String {
    let limits = PlatformLimits {
        recall_minutes: about.platform.recall_minutes,
        mute_days: about.platform.mute_days,
    };
    let platform = about.platform.name.parse();
    let platform = platform.map_or_else(|_| String::new(), |on| prompt::platform(on, limits));
    let apis = prompt::apis(about.apis.iter().map(|api| prompt::Api {
        name: &api.name,
        base_url: &api.base_url,
        about: &api.about,
        allow: api.allow.as_deref(),
        per_hour: api.per_hour,
    }));
    prompt::system(persona, &crate::maxx::declarations(), &platform, &apis)
}

/// A wake's line and what it costs: its beginning, if the whole is over
/// `single` tokens.
pub(crate) fn wake_line<P: max_core::render::People>(
    render: &Render<'_, P>,
    woke: &Woke,
    single: u32,
) -> (String, u32) {
    let line = render.wake(woke.at, &woke.source, &woke.text, true);
    let cost = tokens::count(&line);
    if cost <= single {
        return (line, cost);
    }
    let line = render.wake(woke.at, &woke.source, &woke.text, false);
    let cost = tokens::count(&line);
    (line, cost)
}

/// Reads what a base is made of back from its last row, a page of rows at
/// a time with the wakes that came among them: the rows and wakes after
/// where the tail begins, those that woke the turn apart from the tail. It
/// stops before the tail's beginning is reached once the tail is over its
/// budget, which is when the tail is cut and the cut kept, so that the next
/// base begins there. What a base reads is so bounded by the tail's
/// budget, wherever the tail begins: at nothing, in a conversation whose
/// file is new or gone, or at a row far behind. It is never the whole
/// ledger.
async fn back(
    calls: &mut Conn,
    db: &Db,
    about: &Info,
    budgets: &Budgets,
    span: Span<'_>,
) -> Result<Back> {
    let (after, after_wake) = span.after;
    let after = after.map_or(0, MessageId::get);
    let offset = offset(about);
    let mut pages = Vec::new();
    let mut oldest = None;
    let mut before = span.upto.get() + 1;
    let mut cost = 0_u64;
    loop {
        let page = calls.rows(None, Some(before), None, true, PAGE).await;
        let page = bus::sent(page)?.map_err(bus::refused)?;
        let first = page.rows.first().map(|row| row.id);
        // The last page: the ledger begins in it, or the tail's beginning
        // is in it or before it.
        let last = first.is_none_or(|first| page.rows.len() < PAGE as usize || first <= after);
        // The wakes that came after one of the page's rows; in the last
        // page, those from before its rows too, back to where the tail
        // begins. The wake the tail begins after may be far behind that
        // row, where a tail was cut at rows with no wake among them.
        let from = first.filter(|_| !last).unwrap_or(after);
        let came = db.wakes(after_wake, Some(from), before).await?;
        if let Some(first) = first {
            before = first;
            oldest = Some(first);
        }
        let rows = chat(page.rows).into_iter();
        let (triggers, tail): (Vec<Read>, Vec<Read>) = rows
            .filter(|row| row.message.id.get() > after)
            .partition(|row| span.woke.contains(&row.message.id));
        let (wakes, among): (Vec<Woke>, Vec<Woke>) = came
            .into_iter()
            .partition(|woke| span.woke_wakes.contains(&woke.id));
        // A line names only the people of its own row, so a page's lines
        // are what the whole tail's would be.
        let people = people(calls, about, tail.iter().map(|row| &row.message)).await?;
        let render = Render {
            people: &people,
            offset,
        };
        let of_row = |row: &Read| {
            let (message, mark) = (&row.message, row.own_mark());
            let count = tokens::count;
            let (text, cost) = project::counted_line(&render, message, mark, budgets.single, count);
            Line {
                place: (message.id.get(), 0),
                at: message.at,
                text,
                cost,
            }
        };
        let of_wake = |woke: &Woke| {
            let (text, cost) = wake_line(&render, woke, budgets.single);
            Line {
                place: woke.place(),
                at: woke.at,
                text,
                cost,
            }
        };
        let mut lines: Vec<Line> = tail.iter().map(of_row).collect();
        lines.extend(among.iter().map(of_wake));
        lines.sort_by_key(|line| line.place);
        cost += lines.iter().map(|line| u64::from(line.cost)).sum::<u64>();
        pages.push((triggers, wakes, tail, lines));
        if last || cost > u64::from(budgets.tail_high) {
            break;
        }
    }
    let mut read = Back {
        triggers: Vec::new(),
        wakes: Vec::new(),
        tail: Vec::new(),
        lines: Vec::new(),
        oldest,
    };
    for (triggers, wakes, tail, lines) in pages.into_iter().rev() {
        read.triggers.extend(triggers);
        read.wakes.extend(wakes);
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
    about: &Info,
    messages: impl Iterator<Item = &'m Message>,
) -> Result<Principals> {
    let identities = project::identities(messages, IdentityId::new(about.me));
    let identities: Vec<i64> = identities.into_iter().map(IdentityId::get).collect();
    let known = bus::sent(calls.get(&identities, &[]).await)?.map_err(bus::refused)?;
    let person = |person: &max_proto::members::Person| {
        let identity = IdentityId::new(person.identity);
        (identity, PrincipalId::new(person.principal))
    };
    Ok(known.people.iter().map(person).collect())
}

/// The line of a conversation a VM link is with.
fn peer(peer: &max_proto::ledger::Peer) -> String {
    project::peer_line(peer.conversation, peer.title.as_deref())
}

/// The people `principals` as the chat knows them.
async fn roster(calls: &mut Conn, principals: &BTreeSet<PrincipalId>) -> Result<Vec<Known>> {
    if principals.is_empty() {
        return Ok(Vec::new());
    }
    let principals: Vec<i64> = principals.iter().map(|principal| principal.get()).collect();
    let roster = bus::sent(calls.get(&[], &principals).await)?.map_err(bus::refused)?;
    let known = |known: max_proto::members::Known| Known {
        principal: PrincipalId::new(known.principal),
        name: known.name,
        role: known.role.and_then(|role| role.parse().ok()),
    };
    Ok(roster.known.into_iter().map(known).collect())
}

/// The rank of whoever sent `message` in the chat: a bot owner anywhere,
/// the peer of a direct chat, or what the platform says the sender is in a
/// group. One max doesn't know is anyone. A command is checked against it.
pub(crate) async fn rank(calls: &mut Conn, about: &Info, message: &Message) -> Result<Rank> {
    let identity = message.sender.identity.get();
    let known = bus::sent(calls.get(&[identity], &[]).await)?.map_err(bus::refused)?;
    let owner = known.people.iter().any(|person| person.owner);
    let kind = match about.group {
        true => ConversationKind::Group,
        false => ConversationKind::Direct,
    };
    Ok(command::rank(owner, kind, message.sender.role))
}

/// The chat's clock, as max told it.
fn offset(about: &Info) -> FixedOffset {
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
    pub(crate) about: &'a Info,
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
/// last the block that changes, with the rows of `wakes` and the wakes
/// `woke`, which the agent keeps.
///
/// A tail over its budget is cut, and where it begins now is saved, so
/// that the next turn's begins there too.
///
/// # Errors
///
/// Returns an error if max can't be asked, or the agent's database read.
pub(crate) async fn base(
    calls: &mut Conn,
    db: &Db,
    look: Look<'_>,
    turn: TurnId,
    from: MessageId,
    wakes: &[Wake],
    woke: &[i64],
) -> Result<Context> {
    let about = look.about;
    let me = IdentityId::new(about.me);
    let offset = offset(about);
    let budgets = Budgets::for_window(look.window);
    let mut kept = Tail::load(look.work).await;
    let cursor = kept.tail_after.max(kept.cleared_upto);
    let cursor_wake = kept.tail_after_wake.max(kept.cleared_upto_wake);

    let trigger_ids: BTreeSet<MessageId> = wakes
        .iter()
        .flat_map(|wake| wake.ids.iter().copied())
        .collect();
    let span = Span {
        after: (cursor, cursor_wake.unwrap_or(0)),
        upto: from,
        woke: &trigger_ids,
        woke_wakes: woke,
    };
    let read = back(calls, db, about, &budgets, span).await?;
    let (triggers, mut tail, mut tail_lines) = (read.triggers, read.tail, read.lines);
    // Where the rows that were read begin: the turns that ended before it
    // cut nothing of this tail.
    let began = read.oldest.map_or(from.get(), |oldest| oldest - 1);
    let began = began.max(cursor.map_or(0, MessageId::get));

    // Trim the tail before computing roster and quotes so dropped rows are
    // excluded from the roster and pulled into `[quoted]` if referenced.
    let costs: Vec<u32> = tail_lines.iter().map(|line| line.cost).collect();
    let start = project::tail_start(&costs, &budgets);
    if let Some(last_cut) = start.checked_sub(1).and_then(|last| tail_lines.get(last)) {
        // What is cut stays cut: the rows and the wakes before the place.
        let cut = last_cut.place;
        let cut_lines = tail_lines[..start].iter();
        let wake = cut_lines
            .map(|line| line.place.1)
            .max()
            .filter(|id| *id > 0);
        kept.tail_after = Some(MessageId::new(cut.0)).max(kept.tail_after);
        kept.tail_after_wake = wake.max(kept.tail_after_wake);
        kept.save(look.work).await?;
        tail.retain(|row| (row.message.id.get(), 0) > cut);
    }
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
    let lines: Vec<(Place, DateTime<Utc>, String)> = tail_lines
        .into_iter()
        .map(|line| (line.place, line.at, line.text))
        .collect();
    let ends = db.ends(turn.get(), began).await?;
    let pieces = project::pieces(&render, &lines, &ends);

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
        first_lines.push((row.message.at, line));
    }
    // A wake comes after the rows it is for.
    for woke in &read.wakes {
        first_lines.push((woke.at, wake_line(&render, woke, budgets.single).0));
    }
    let last_shown = lines.last().map(|(_, at, _)| *at);
    let first_text = render.joined(first_lines, last_shown);

    let quoted_lines = quoted.iter().map(|row| {
        let line = line(&render, &row.message, Mark::None, budgets.single);
        (row.message.at, line)
    });
    let quoted_text = render.joined(quoted_lines, None);

    let my_principal = PrincipalId::new(about.principal);
    let mut everyone: BTreeSet<PrincipalId> = people.values().copied().collect();
    everyone.insert(my_principal);
    let known = roster(calls, &everyone).await?;
    let volatile = Volatile {
        now: look.now,
        roster: project::roster_lines(&known, my_principal, project::roster_line),
        enterable: about.enterable.iter().map(peer).collect(),
        enterers: about.enterers.iter().map(peer).collect(),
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

/// Renders the wake `woke`, kept since the turn began, as the turn's model
/// reads it and as a later turn's base will have it. `after` is when the
/// last row the turn read or said was.
pub(crate) fn woke(about: &Info, window: u32, after: Option<DateTime<Utc>>, woke: &Woke) -> Input {
    let people = Principals::new();
    let render = Render {
        people: &people,
        offset: offset(about),
    };
    let single = Budgets::for_window(window).single;
    let (line, _) = wake_line(&render, woke, single);
    let text = render.joined([(woke.at, line)], after);
    let text = text.trim_end().to_owned();
    let tokens = tokens::count(&text);
    Input::Messages {
        ids: Vec::new(),
        item: Item::new(ItemKind::user(text), tokens),
        people: Vec::new(),
    }
}

/// What an open turn has read, by which a row that comes is rendered.
pub(crate) struct Reading<'a> {
    pub(crate) about: &'a Info,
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
    about: &Info,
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
    let before = calls.rows(None, Some(first.get()), None, true, CONTEXT_LINES);
    let before = before.await;
    let before = bus::sent(before)?.map_err(bus::refused)?;
    let context: Vec<(Message, Mark)> = chat(before.rows)
        .into_iter()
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
