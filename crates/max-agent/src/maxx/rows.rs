//! `rows`: the chat's records as data, for a program that makes its own
//! text of them. `history` gives the same rows as the text a model reads.

use std::collections::{BTreeMap, BTreeSet};

use max_core::ids::{IdentityId, PrincipalId};
use max_core::message::{Content, MentionTarget, Message, Node};
use max_proto::ledger::{Ledger as _, PAGE, Row};
use max_proto::members::Members as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::tool::Tool;
use super::{Context, Failure, answered};

/// Default and maximum number of rows returned per call.
const DEFAULT: usize = 100;
const MOST: usize = 1000;

pub(super) struct Rows;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "the rows after this message, 123 for #123: the first of them")]
    after: Option<i64>,
    #[schemars(description = "the rows before this message; without after, the newest of them")]
    before: Option<i64>,
    #[schemars(
        range(min = 1, max = MOST),
        description = format!("how many, {DEFAULT} by default")
    )]
    limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Read {
    /// In the timeline's order, each as [`data`] writes it.
    #[schemars(with = "Vec<Shape>")]
    rows: Vec<Value>,
    /// Whose each account in the rows is, as [`known`] writes them.
    people: BTreeMap<String, i64>,
    /// The timeline's last row; 0 while it has none.
    head: i64,
}

impl Tool for Rows {
    const NAME: &'static str = "rows";
    const DESCRIPTION: &'static str = "This chat's records as data, for a program: each row as it is stored, its content in nodes. history gives the same rows as the text a model reads.";
    const TURN: bool = false;

    type Args = Args;
    type Output = Read;

    fn guide() -> String {
        format!(
            "Reads this chat's records as data, for a program that makes its own text of them; to read them yourself, use history. rows are in order of time: with after, the first limit rows after that message, and so on from the last of them; without, the newest limit rows, before before if it is given. limit is {DEFAULT} by default and at most {MOST}. head is the last row there is.\n  \
            A row is {{id, conversation, at, sender: {{identity, name, role}}, content, addressed, raw, command, delivery}}: at is UTC; addressed is true for a message that addressed you (in a private chat, with an @ of you, or as a reply to you); raw.said_by is program or host for a row of your account that you didn't say, with raw.tool the tool that said a program's; command is true for a /command and its answer; delivery is sent, failed or unknown for what your account sent, once that is known.\n  \
            content is {{type: \"message\", reply_to, nodes}}; {{type: \"edit\", target, nodes}}, the new content of an earlier row; {{type: \"unsend\", target}}; {{type: \"react\", target, nodes, removed}}, a reaction put on an earlier row, or taken off it if removed; or {{type: \"use\", target, control, values}}, someone's use of a button or a menu of an earlier row, control its custom_id. A node is {{type: \"text\", text}}; {{type: \"mention\", target: {{identity}} or \"all\", display}}; {{type: \"media\", media, meta: {{kind, mime, size, name, description}}}}, whose handle is kind#id.n, n counting the row's media from 0; {{type: \"emote\", platform, id, name}}; {{type: \"card\", tag, title, subtitle, url}}; {{type: \"forward\", native_id, count}}; or {{type: \"unsupported\", source, description}}.\n  \
            people has, for each identity among the senders and the mentioned, the person's number: what [mention#…] takes."
        )
    }

    async fn run(context: &Context, args: Args) -> Result<Read, Failure> {
        let mut bus = context.bus().await?;
        let limit = args.limit.unwrap_or(DEFAULT);
        // Forward from `after`, or the newest rows when there is none: a
        // page of the bus's at a time, from the end that was asked for.
        let newest = args.after.is_none();
        let mut from = args.after.map(|id| id.saturating_add(1));
        let mut until = args.before;
        let mut rows: Vec<Row> = Vec::new();
        while rows.len() < limit {
            let count = (limit - rows.len()).min(PAGE as usize);
            let count = u32::try_from(count).unwrap_or(PAGE);
            let mut page = answered(bus.rows(from, until, None, newest, count).await)?.rows;
            let whole = page.len() >= count as usize;
            if newest {
                until = page.first().map(|row| row.id).or(until);
                page.append(&mut rows);
                rows = page;
            } else {
                from = page.last().map(|row| row.id.saturating_add(1)).or(from);
                rows.append(&mut page);
            }
            if !whole {
                break;
            }
        }
        let identities: BTreeSet<IdentityId> =
            rows.iter().flat_map(|row| named(&row.message.0)).collect();
        let identities: Vec<i64> = identities.into_iter().map(IdentityId::get).collect();
        let got = answered(bus.get(&identities, &[]).await)?;
        let people: BTreeMap<IdentityId, PrincipalId> = got
            .people
            .iter()
            .map(|person| {
                let identity = IdentityId::new(person.identity);
                (identity, PrincipalId::new(person.principal))
            })
            .collect();
        let head = answered(bus.head().await)?;
        Ok(Read {
            people: rows
                .iter()
                .flat_map(|row| known(&row.message.0, &people))
                .collect(),
            rows: rows.iter().map(data).collect(),
            head: head.id,
        })
    }
}

/// What [`data`] writes, for the tool's schema: a row's own fields. What
/// its content is, the guide says. A test holds the two together.
#[derive(JsonSchema)]
#[cfg_attr(test, derive(Deserialize))]
#[expect(dead_code, reason = "a schema, never a value")]
struct Shape {
    id: i64,
    conversation: i64,
    sender: Sender,
    at: String,
    content: Map<String, Value>,
    addressed: bool,
    raw: Option<Map<String, Value>>,
    command: bool,
    delivery: Option<String>,
}

#[derive(JsonSchema)]
#[cfg_attr(test, derive(Deserialize))]
#[expect(dead_code, reason = "a schema, never a value")]
struct Sender {
    identity: i64,
    name: String,
    role: Option<String>,
}

/// A row as a program gets it: the message's own fields, with `command`
/// and `delivery`. Only ever added to: the programs Max leaves running
/// read the fields by their names.
pub(super) fn data(row: &Row) -> Value {
    let mut data = serde_json::to_value(&row.message.0).expect("a message is JSON");
    data["command"] = json!(row.command);
    data["delivery"] = json!(row.delivery);
    data
}

/// The accounts a message names: its sender, and whoever it mentions.
fn named(message: &Message) -> Vec<IdentityId> {
    let nodes = match &message.content {
        Content::Message { nodes, .. } | Content::Edit { nodes, .. } => &nodes[..],
        Content::Unsend { .. }
        | Content::React { .. }
        | Content::Use { .. }
        | Content::Order { .. } => &[],
    };
    let mentioned = nodes.iter().filter_map(|node| match node {
        Node::Mention {
            target: MentionTarget::Identity(identity),
            ..
        } => Some(*identity),
        _ => None,
    });
    std::iter::once(message.sender.identity)
        .chain(mentioned)
        .collect()
}

/// Whose each account `message` names is, by the identity's number as text:
/// what `[mention#N]` takes.
pub(super) fn known(
    message: &Message,
    people: &BTreeMap<IdentityId, PrincipalId>,
) -> BTreeMap<String, i64> {
    named(message)
        .into_iter()
        .filter_map(|identity| Some((identity.to_string(), people.get(&identity)?.get())))
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use max_core::ids::{ConversationId, MessageId};
    use max_core::message::{self, Role};
    use max_proto::Opaque;

    use super::*;

    /// The shape `rows` declares is what a row is written as: the same
    /// fields, each of the type declared.
    #[test]
    fn a_row_is_written_as_it_is_declared() {
        let message = Message {
            id: MessageId::new(7),
            conversation: ConversationId::new(1),
            sender: message::Sender {
                identity: IdentityId::new(3),
                name: "小明".into(),
                role: Some(Role::Member),
            },
            at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            content: Content::Message {
                reply_to: None,
                nodes: vec![Node::Text { text: "早".into() }],
            },
            addressed: true,
            raw: json!({ "said_by": "program" }),
        };
        let row = Row {
            id: 7,
            message: Opaque(message),
            command: false,
            delivery: Some("sent".into()),
        };
        let written = data(&row);
        serde_json::from_value::<Shape>(written.clone()).unwrap();
        let declared = &crate::maxx::find("rows").unwrap().output["properties"]["rows"]["items"];
        let fields = |value: &Value| -> BTreeSet<String> {
            value.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(fields(&written), fields(&declared["properties"]));
        assert_eq!(
            fields(&written["sender"]),
            fields(&declared["properties"]["sender"]["properties"])
        );
    }
}
