//! Max's commands as Discord's slash commands: declared to Discord as Max
//! starts, with their options' suggestions, and taken as a typed command
//! is. Discord's answer to the interaction is a message of the bot's that
//! shows the command; it is the command's row, sent by whoever used it, and
//! Max's answer quotes it as it would a typed one. See "Slash commands" in
//! docs/design/discord.md.

use std::sync::Arc;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::limits::Setting;
use max_core::message::{Node, Platform, Role};
use max_db::platform::ConversationKind;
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
    CommandData, CommandDataOption, CommandOptionValue,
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
use max::inbound::{Chat as InChat, InNode, Inbound, Person};

/// The most suggestions Discord shows.
const SUGGESTED: usize = 25;
/// The efforts a model is usually asked for, as suggestions: `/effort`
/// takes any word, as the provider spells it.
const EFFORTS: [&str; 6] = ["default", "low", "medium", "high", "xhigh", "max"];

/// What the commands need of Discord and of Max's configuration.
#[derive(Debug)]
pub struct Commands {
    pub client: Arc<Client>,
    pub application: Id<ApplicationMarker>,
    /// The models `/model` suggests, `provider/model`.
    pub models: Vec<String>,
}

/// A string option, and whether words are suggested as it is typed.
fn option(name: &str, description: &str, autocomplete: bool) -> Value {
    json!({
        "type": 3,
        "name": name,
        "description": description,
        "autocomplete": autocomplete,
    })
}

/// The commands, as Discord's JSON: in a server and in the bot's
/// private chats. Those only admins may run are shown only to them; the
/// rest Max refuses in words, as it does a typed one.
fn declared() -> Value {
    let command = |name: &str, description: &str, options: Vec<Value>, admins: bool| {
        let mut command = json!({
            "name": name,
            "description": description,
            "type": 1,
            "contexts": [0, 1],
            "integration_types": [0],
            "options": options,
        });
        if admins {
            command["default_member_permissions"] =
                Permissions::ADMINISTRATOR.bits().to_string().into();
        }
        command
    };
    let proactive = json!({
        "type": 3,
        "name": "state",
        "description": "on: Max may join in unasked; off: only when @-ed or replied to",
        "choices": [
            { "name": "on", "value": "on" },
            { "name": "off", "value": "off" },
            { "name": "default", "value": "default" },
        ],
    });
    let all = json!({
        "type": 5,
        "name": "all",
        "description": "true: earlier messages leave Max's context",
    });
    json!([
        command("status", "How Max is here", vec![], false),
        command("kill", "End the running turn", vec![], true),
        command(
            "stop",
            "Max records messages but doesn't reply, until /start",
            vec![],
            true
        ),
        command("start", "Max replies again", vec![], true),
        command(
            "model",
            "Show the models, or switch",
            vec![option("model", "provider/model, list or default", true)],
            false
        ),
        command(
            "effort",
            "Show the reasoning effort, or set it",
            vec![option(
                "level",
                "as the provider spells it, or default",
                true
            )],
            false
        ),
        command(
            "proactive",
            "Whether Max joins in unasked",
            vec![proactive],
            false
        ),
        command(
            "persona",
            "Show the persona, or set it",
            vec![option("persona", "the new persona, or default", false)],
            false
        ),
        command(
            "clear",
            "Take earlier messages out of Max's context",
            vec![all],
            false
        ),
        command("unclear", "Take /clear back", vec![], true),
        command(
            "config",
            "The limits this chat sets for itself",
            vec![
                option("name", "the setting", true),
                option("value", "what to set it to, or default", false),
            ],
            false
        ),
        command(
            "bind",
            "Bind this chat to Max, with a code",
            vec![option("code", "the code Max gave", false)],
            false
        ),
        command(
            "link",
            "Let Max enter another chat's VM",
            vec![option("code", "the code from the other chat", false)],
            false
        ),
        command(
            "unlink",
            "Undo a link",
            vec![option("chat", "c#N", false)],
            false
        ),
    ])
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
            warn!(command = data.name, %error, "Discord didn't take the answer to a slash command");
        }
    }

    async fn suggest(&self, interaction: &Interaction, data: &CommandData) -> Result<()> {
        let Some((name, typed)) = data.options.iter().find_map(|option| match &option.value {
            CommandOptionValue::Focused(typed, _) => Some((option.name.as_str(), typed)),
            _ => None,
        }) else {
            return Ok(());
        };
        let words: Vec<String> = match (data.name.as_str(), name) {
            ("model", _) => ["list", "default"]
                .into_iter()
                .map(str::to_owned)
                .chain(self.models.iter().cloned())
                .collect(),
            ("effort", _) => EFFORTS.map(str::to_owned).to_vec(),
            ("config", "name") => Setting::ALL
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
        self.client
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
        let response = InteractionResponse {
            kind: InteractionResponseType::ChannelMessageWithSource,
            data: Some(InteractionResponseData {
                content: Some(text.clone()),
                allowed_mentions: Some(AllowedMentions::default()),
                ..InteractionResponseData::default()
            }),
        };
        let answered = self
            .client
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
        self.client
            .interaction(self.application)
            .create_response(interaction.id, &interaction.token, &response)
            .await?;
        Ok(())
    }
}

/// The command as it would be typed: `/clear --all` for `/clear all:
/// true`, and the other options' words after the name, in order.
fn text(data: &CommandData) -> String {
    let mut text = format!("/{}", data.name);
    for CommandDataOption { value, .. } in &data.options {
        match value {
            CommandOptionValue::String(word) => {
                text.push(' ');
                text.push_str(word.trim());
            }
            CommandOptionValue::Boolean(true) if data.name == "clear" => text.push_str(" --all"),
            _ => {}
        }
    }
    text
}
