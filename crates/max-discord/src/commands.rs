//! Max's commands as Discord's slash commands, made from Max's list of
//! them (`max::command::SPECS`): declared to Discord as Max starts, with
//! their options' suggestions, and taken as a typed command
//! is. Discord's answer to the interaction is a message of the bot's that
//! shows the command; it is the command's row, sent by whoever used it, and
//! Max's answer quotes it as it would a typed one. See "Slash commands" in
//! docs/design/discord.md.

use std::sync::Arc;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::IdentityId;
use max_core::limits::Setting;
use max_core::message::{Node, Platform, Role};
use max_db::PgPool;
use max_db::platform::{self, ConversationKind};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};
use twilight_http::Client;
use twilight_http::request::Request;
use twilight_http::response::marker::ListBody;
use twilight_http::routing::Route;
use twilight_model::application::command::{
    Command, CommandOptionChoice, CommandOptionChoiceValue,
};
use twilight_model::application::interaction::application_command::{
    CommandData, CommandOptionValue,
};
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::channel::message::{AllowedMentions, MessageFlags};
use twilight_model::guild::Permissions;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::Id;
use twilight_model::id::marker::ApplicationMarker;

use crate::Chat;
use crate::guilds::Guilds;
use max::command::{Arg, ArgKind, EFFORTS, SPECS, Spec, Suggestions};
use max::inbound::{Chat as InChat, InNode, Inbound, Person};

/// The most suggestions Discord shows.
const SUGGESTED: usize = 25;

/// What the commands need of Discord and of Max's configuration.
#[derive(Debug)]
pub struct Commands {
    pub client: Arc<Client>,
    /// The same token, without twilight's ratelimiter, for answering
    /// interactions: they share one bucket there, so one slow answer
    /// would hold the rest past their 3 seconds, and each is answered
    /// once, so there is nothing to limit.
    pub answers: Client,
    pub application: Id<ApplicationMarker>,
    /// The models `/model` suggests, `provider/model`.
    pub models: Vec<String>,
    pub pool: PgPool,
    /// Max's own identity on Discord, to check whether a channel is bound.
    pub me: IdentityId,
}

/// The commands, as Discord's JSON, from Max's list: in a server and in
/// the bot's private chats. Those only admins may run at all are shown
/// only to them; the rest Max refuses in words, as it does a typed one.
fn declared() -> Value {
    let commands: Vec<Value> = SPECS
        .iter()
        .map(|spec| {
            let options: Vec<Value> = spec.args.iter().map(option).collect();
            let mut command = json!({
                "name": spec.name,
                "description": spec.about,
                "type": 1,
                "contexts": [0, 1],
                "integration_types": [0],
                "options": options,
            });
            if spec.admins_only() {
                command["default_member_permissions"] =
                    Permissions::ADMINISTRATOR.bits().to_string().into();
            }
            command
        })
        .collect();
    Value::Array(commands)
}

/// An argument as a string option.
fn option(arg: &Arg) -> Value {
    let mut option = json!({
        "type": 3,
        "name": arg.name,
        "description": arg.about,
    });
    match arg.kind {
        ArgKind::Text => {}
        ArgKind::Suggested(_) => option["autocomplete"] = true.into(),
        ArgKind::OneOf(words) => {
            let choices: Vec<Value> = words
                .iter()
                .map(|word| json!({ "name": word, "value": word }))
                .collect();
            option["choices"] = choices.into();
        }
    }
    option
}

impl Commands {
    /// Declares the commands, in place of any declared before.
    ///
    /// # Errors
    ///
    /// If Discord doesn't take them.
    pub async fn declare(&self) -> Result<()> {
        let route = Route::SetGlobalCommands {
            application_id: self.application.get(),
        };
        let request = Request::builder(&route).json(&declared()).build()?;
        self.client.request::<ListBody<Command>>(request).await?;
        Ok(())
    }

    /// Answers an interaction: a command is shown in the channel and
    /// entered, a word being typed is given suggestions.
    pub async fn interaction(
        &self,
        interaction: Interaction,
        guilds: &Guilds,
        table: &UnboundedSender<Inbound>,
    ) {
        let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
            return;
        };
        let started = std::time::Instant::now();
        // An id's top bits are when Discord made it, in ms since 2015.
        let made = i64::try_from((interaction.id.get() >> 22) + 1_420_070_400_000).unwrap_or(0);
        let age = Utc::now().timestamp_millis() - made;
        let done = match interaction.kind {
            InteractionType::ApplicationCommandAutocomplete => {
                self.suggest(&interaction, data).await
            }
            InteractionType::ApplicationCommand => {
                self.command(&interaction, data, guilds, table).await
            }
            _ => return,
        };
        if let Err(error) = done {
            warn!(
                command = data.name,
                age_ms = age,
                took_ms = started.elapsed().as_millis(),
                error = max::causes::chain(&*error),
                "Discord didn't take the answer to a slash command"
            );
        }
    }

    async fn suggest(&self, interaction: &Interaction, data: &CommandData) -> Result<()> {
        let Some((name, typed)) = data.options.iter().find_map(|option| match &option.value {
            CommandOptionValue::Focused(typed, _) => Some((option.name.as_str(), typed)),
            _ => None,
        }) else {
            return Ok(());
        };
        let kind = spec(&data.name)
            .and_then(|spec| spec.args.iter().find(|arg| arg.name == name))
            .map(|arg| arg.kind);
        let words: Vec<String> = match kind {
            Some(ArgKind::Suggested(Suggestions::Models)) => ["list", "default"]
                .into_iter()
                .map(str::to_owned)
                .chain(self.models.iter().cloned())
                .collect(),
            Some(ArgKind::Suggested(Suggestions::Efforts)) => EFFORTS.map(str::to_owned).to_vec(),
            Some(ArgKind::Suggested(Suggestions::Settings)) => Setting::ALL
                .map(|setting| setting.as_str().to_owned())
                .to_vec(),
            _ => Vec::new(),
        };
        let typed = typed.to_lowercase();
        let choices = words
            .into_iter()
            .filter(|word| word.to_lowercase().contains(&typed))
            .take(SUGGESTED)
            .map(|word| CommandOptionChoice {
                name: word.clone(),
                name_localizations: None,
                value: CommandOptionChoiceValue::String(word),
            })
            .collect();
        let response = InteractionResponse {
            kind: InteractionResponseType::ApplicationCommandAutocompleteResult,
            data: Some(InteractionResponseData {
                choices: Some(choices),
                ..InteractionResponseData::default()
            }),
        };
        self.answers
            .interaction(self.application)
            .create_response(interaction.id, &interaction.token, &response)
            .await?;
        Ok(())
    }

    /// The command shown in the channel, by the bot for whoever used it,
    /// and entered as their message saying it, an @ of Max in a server.
    async fn command(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guilds: &Guilds,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let text = text(data);
        let Some(channel) = interaction.channel.as_ref().map(|channel| channel.id) else {
            return Ok(());
        };
        let place = match interaction.guild_id {
            Some(guild) => {
                let known = guilds.with(guild, |known| {
                    let chat = known
                        .channels
                        .get(&channel)
                        .is_some_and(|channel| channel.is_chat());
                    (chat, known.owner)
                });
                match known {
                    Some((true, owner)) => Some((Chat::Channel { guild, channel }, Some(owner))),
                    _ => None,
                }
            }
            None => Some((Chat::Direct(channel), None)),
        };
        let Some((chat, owner)) = place else {
            return self
                .tell(
                    interaction,
                    "Max reads only the server's text channels, not threads",
                )
                .await;
        };
        if matches!(chat, Chat::Channel { .. }) && data.name != "bind" {
            let mut conn = self.pool.acquire().await?;
            let bound =
                platform::find_endpoint(&mut conn, Platform::Discord, &chat.native_id(), self.me)
                    .await?
                    .is_some();
            drop(conn);
            if !bound {
                return self
                    .tell(
                        interaction,
                        "This channel isn't bound to Max yet (use /bind with a code from a DM)",
                    )
                    .await;
            }
        }
        let response = InteractionResponse {
            kind: InteractionResponseType::ChannelMessageWithSource,
            data: Some(InteractionResponseData {
                content: Some(text.clone()),
                allowed_mentions: Some(AllowedMentions::default()),
                ..InteractionResponseData::default()
            }),
        };
        let answered = self
            .answers
            .interaction(self.application)
            .create_response(interaction.id, &interaction.token, &response)
            .with_response()
            .await?
            .model()
            .await?;
        let Some(shown) = answered.resource.and_then(|resource| resource.message) else {
            warn!(
                command = data.name,
                "Discord didn't say which message shows a slash command"
            );
            return Ok(());
        };
        let Some(user) = interaction.author() else {
            return Ok(());
        };
        let member = interaction.member.as_ref();
        let name = member
            .and_then(|member| member.nick.clone())
            .or_else(|| user.global_name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| user.name.clone());
        let (kind, role, mut nodes) = match owner {
            Some(owner) => {
                let admin = member
                    .and_then(|member| member.permissions)
                    .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR));
                let role = if user.id == owner {
                    Role::Owner
                } else if admin {
                    Role::Admin
                } else {
                    Role::Member
                };
                let me = InNode::MentionMe {
                    display: shown
                        .author
                        .global_name
                        .clone()
                        .unwrap_or(shown.author.name.clone()),
                };
                (
                    ConversationKind::Group,
                    Some(role),
                    vec![me, InNode::Node(Node::Text { text: " ".into() })],
                )
            }
            None => (ConversationKind::Direct, None, Vec::new()),
        };
        nodes.push(InNode::Node(Node::Text { text: text.clone() }));
        info!(command = text, "a slash command");
        let _ = table.send(Inbound {
            platform: Platform::Discord,
            chat: InChat {
                native_id: chat.native_id(),
                kind,
            },
            native_id: shown.id.to_string(),
            quote_id: None,
            sender: Person {
                native_user_id: user.id.to_string(),
                name,
                role,
            },
            at: Utc::now(),
            quote: None,
            nodes,
            raw: serde_json::to_value(&shown).unwrap_or_default(),
            event: None,
        });
        Ok(())
    }

    /// Says `what` to whoever used the command, alone.
    async fn tell(&self, interaction: &Interaction, what: &str) -> Result<()> {
        let response = InteractionResponse {
            kind: InteractionResponseType::ChannelMessageWithSource,
            data: Some(InteractionResponseData {
                content: Some(what.to_owned()),
                flags: Some(MessageFlags::EPHEMERAL),
                ..InteractionResponseData::default()
            }),
        };
        self.answers
            .interaction(self.application)
            .create_response(interaction.id, &interaction.token, &response)
            .await?;
        Ok(())
    }
}

fn spec(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|spec| spec.name == name)
}

/// The command as it would be typed: its name, then its arguments in the
/// list's order.
fn text(data: &CommandData) -> String {
    let mut text = format!("/{}", data.name);
    let args = spec(&data.name).map_or(&[][..], |spec| spec.args);
    for arg in args {
        let given = data.options.iter().find(|option| option.name == arg.name);
        if let Some(CommandOptionValue::String(word)) = given.map(|option| &option.value) {
            text.push(' ');
            text.push_str(word.trim());
        }
    }
    text
}
