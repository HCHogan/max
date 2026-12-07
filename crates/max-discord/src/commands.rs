//! Discord slash commands, autocomplete, interactive component cards, modals,
//! and `[ask]` question controls.
//!
//! Global commands are generated from `max::command::SPECS` and registered at
//! startup. Confirmed slash commands and interactive picks are posted publicly
//! as bot messages and ingested as inbound command rows attributed to the
//! invoking user so replies quote them like typed commands.
//! See `docs/design/platforms.md`.

pub(crate) mod interactive;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::{ConversationId, IdentityId, MessageId};
use max_core::limits::Setting;
use max_core::message::{Node, Platform, Role};
use max_db::PgPool;
use max_db::ledger::{self, AskCard};
use max_db::links::{self, Peer};
use max_db::platform::{self, ConversationKind, Endpoint, Settings};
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
use twilight_model::application::interaction::message_component::MessageComponentInteractionData;
use twilight_model::application::interaction::modal::ModalInteractionData;
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::channel::message::{AllowedMentions, Component, Message, MessageFlags};
use twilight_model::guild::Permissions;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::Id;
use twilight_model::id::marker::{ApplicationMarker, ChannelMarker, MessageMarker, UserMarker};

use crate::Chat;
use crate::guilds::Guilds;
use crate::markdown::LIMIT as MESSAGE_LIMIT;
use max::command::{Arg, ArgKind, EFFORTS, SPECS, Spec, Suggestions};
use max::inbound::{Chat as InChat, InEvent, InNode, Inbound, Person, Quote};

/// Bounded ring buffer capacity for [`Commands::answering`] and
/// [`Commands::picking`] duplicate-click guards.
const ANSWERING: usize = 64;

/// Maximum number of autocomplete choices Discord accepts per response.
const SUGGESTED: usize = 25;

/// Shared state for handling Discord slash commands and message interactions.
#[derive(Debug)]
pub struct Commands {
    pub client: Arc<Client>,
    /// Separate HTTP client with Twilight's ratelimiter disabled for interaction
    /// callbacks. Twilight places all interaction responses in one bucket, so a
    /// slow callback could otherwise push concurrent interactions past Discord's
    /// 3-second deadline; each interaction token is answered at most once.
    pub answers: Client,
    pub application: Id<ApplicationMarker>,
    /// Configured model references (`provider/model`) offered by `/model`.
    pub models: Vec<String>,
    /// Default model reference displayed on the `/model` card.
    pub default_model: String,
    pub pool: PgPool,
    /// Bot's Discord identity ID, used to look up bound channel endpoints.
    pub me: IdentityId,
    /// Recently answered `[ask]` question IDs (oldest first) to guard against
    /// concurrent duplicate answers before the first commits to the ledger.
    pub answering: Mutex<VecDeque<MessageId>>,
    /// Recently resolved command card message IDs (oldest first) to prevent
    /// concurrent double-selection on the same interactive card.
    pub picking: Mutex<VecDeque<Id<MessageMarker>>>,
}

/// Serializes `max::command::SPECS` into Discord's global application command
/// JSON payload (guild + bot DM contexts). Admin-only commands set
/// `default_member_permissions` to `ADMINISTRATOR`; finer role checks are
/// enforced by the actor.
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

/// Converts a command [`Arg`] into a Discord string option JSON object.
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
    /// Overwrites all global slash commands with the current command specs.
    ///
    /// # Errors
    ///
    /// Returns an error if serializing the request or updating commands via
    /// Discord fails.
    pub async fn declare(&self) -> Result<()> {
        let route = Route::SetGlobalCommands {
            application_id: self.application.get(),
        };
        let request = Request::builder(&route).json(&declared()).build()?;
        self.client.request::<ListBody<Command>>(request).await?;
        Ok(())
    }

    /// Dispatches a Discord interaction (slash command, autocomplete,
    /// message component, or modal submission) and logs any response failure.
    pub async fn interaction(
        &self,
        interaction: Interaction,
        guilds: &Guilds,
        table: &UnboundedSender<Inbound>,
    ) {
        let Some(data) = interaction.data.as_ref() else {
            return;
        };
        let started = std::time::Instant::now();
        // Extract creation timestamp from the snowflake's upper bits (ms since Discord epoch).
        let made = i64::try_from((interaction.id.get() >> 22) + 1_420_070_400_000).unwrap_or(0);
        let age = Utc::now().timestamp_millis() - made;
        let (label, done) = match (interaction.kind, data) {
            (
                InteractionType::ApplicationCommandAutocomplete,
                InteractionData::ApplicationCommand(cmd),
            ) => (cmd.name.as_str(), self.suggest(&interaction, cmd).await),
            (InteractionType::ApplicationCommand, InteractionData::ApplicationCommand(cmd)) => (
                cmd.name.as_str(),
                self.command(&interaction, cmd, guilds, table).await,
            ),
            (InteractionType::MessageComponent, InteractionData::MessageComponent(comp)) => (
                comp.custom_id.as_str(),
                self.component(&interaction, comp, guilds, table).await,
            ),
            (InteractionType::ModalSubmit, InteractionData::ModalSubmit(modal)) => (
                modal.custom_id.as_str(),
                self.modal(&interaction, modal, guilds, table).await,
            ),
            _ => return,
        };
        if let Err(error) = done {
            warn!(
                interaction = label,
                age_ms = age,
                took_ms = started.elapsed().as_millis(),
                error = max::causes::chain(&*error),
                "Discord didn't take the answer to an interaction"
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

    /// Handles a slash command interaction. Bare configuration commands open an
    /// interactive card or modal; commands with arguments are posted publicly
    /// and ingested as inbound rows (with an `@Max` mention in guilds).
    async fn command(
        &self,
        interaction: &Interaction,
        data: &CommandData,
        guilds: &Guilds,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(place) = self
            .resolve_place(interaction, guilds, data.name == "bind")
            .await?
        else {
            return Ok(());
        };
        if data.options.is_empty() {
            match data.name.as_str() {
                // Fall through to the text command when the model list exceeds Discord's select-menu limits.
                "model" => {
                    let settings = self.settings(place.endpoint).await?;
                    if let Some(response) = interactive::model_card(
                        &self.models,
                        &self.default_model,
                        settings.model.as_deref(),
                    ) {
                        return self.respond(interaction, &response).await;
                    }
                }
                "effort" => {
                    let settings = self.settings(place.endpoint).await?;
                    let response = interactive::effort_card(settings.effort.as_deref());
                    return self.respond(interaction, &response).await;
                }
                "proactive" => {
                    let settings = self.settings(place.endpoint).await?;
                    let response = interactive::proactive_card(settings.proactive);
                    return self.respond(interaction, &response).await;
                }
                "unlink" => {
                    let peers = self.linked_peers(place.endpoint).await?;
                    if peers.is_empty() {
                        return self.tell(interaction, "No linked conversations.").await;
                    }
                    let response = interactive::unlink_card(&peers);
                    return self.respond(interaction, &response).await;
                }
                // Fall through to the text command if the current persona exceeds Discord's modal input limit.
                "persona" if can_edit(interaction, place.owner) => {
                    let settings = self.settings(place.endpoint).await?;
                    let persona = settings.persona.as_deref();
                    if persona.is_none_or(|persona| {
                        persona.chars().count() <= interactive::MAX_MODAL_TEXT
                    }) {
                        let response = interactive::persona_modal(persona);
                        return self.respond(interaction, &response).await;
                    }
                }
                "config" => {
                    let settings = self.settings(place.endpoint).await?;
                    let response = interactive::config_card(&settings.overrides);
                    return self.respond(interaction, &response).await;
                }
                "clear" => {
                    return self
                        .submit(
                            interaction,
                            place.chat,
                            place.owner,
                            &["/clear".to_owned()],
                            Some(vec![interactive::unclear_row()]),
                            table,
                        )
                        .await;
                }
                _ => {}
            }
        }
        let text = text(data);
        self.submit(interaction, place.chat, place.owner, &[text], None, table)
            .await
    }

    /// Handles a button click or select-menu choice: program-owned components,
    /// `[ask]` question controls, `/clear` Undo, or interactive command cards.
    async fn component(
        &self,
        interaction: &Interaction,
        data: &MessageComponentInteractionData,
        guilds: &Guilds,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(place) = self.resolve_place(interaction, guilds, false).await? else {
            return Ok(());
        };
        if !data.custom_id.starts_with(interactive::OURS) {
            return self.used(interaction, data, &place, table).await;
        }
        if let Some(ask) = interactive::parse_ask_id(&data.custom_id) {
            return Box::pin(self.ask_component(interaction, ask, data, &place, table)).await;
        }
        let command = match data.custom_id.as_str() {
            interactive::MODEL => {
                let Some(chosen) = data.values.first() else {
                    return Ok(());
                };
                format!("/model {chosen}")
            }
            interactive::UNLINK => {
                let Some(chosen) = data.values.first() else {
                    return Ok(());
                };
                format!("/unlink {chosen}")
            }
            interactive::UNCLEAR => {
                return self.unclear(interaction, &place, table).await;
            }
            other => {
                if let Some(level) = other.strip_prefix(interactive::EFFORT_PREFIX) {
                    format!("/effort {level}")
                } else if let Some(state) = other.strip_prefix(interactive::PROACTIVE_PREFIX) {
                    format!("/proactive {state}")
                } else if let Some(setting) = other.strip_prefix(interactive::CONFIG_PREFIX) {
                    let Some(value) = data.values.first() else {
                        return Ok(());
                    };
                    format!("/config {setting} {value}")
                } else {
                    return Ok(());
                }
            }
        };
        self.picked(interaction, &command, &place, table).await
    }

    /// Handles the Undo button attached to a `/clear` message: removes the
    /// button and submits `/unclear` if that `/clear` is still the active cutoff.
    async fn unclear(
        &self,
        interaction: &Interaction,
        place: &ResolvedPlace,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(shown) = &interaction.message else {
            return Ok(());
        };
        if !can_edit(interaction, place.owner) {
            return self
                .tell(interaction, "Only server admins can undo /clear.")
                .await;
        }
        // Only allow undoing if this message is still the conversation's active `cleared_upto` row.
        let last = match place.endpoint {
            Some(endpoint) => {
                let mut conn = self.pool.acquire().await?;
                let clear =
                    ledger::by_native_id(&mut conn, endpoint.id, &shown.id.to_string()).await?;
                let settings = platform::settings(&mut conn, endpoint.conversation).await?;
                clear.is_some() && clear == settings.cleared_upto
            }
            None => false,
        };
        let answer = if !last {
            self.tell(
                interaction,
                "This /clear has already been undone or superseded.",
            )
            .await
        } else {
            let command = "/unclear".to_owned();
            self.submit(
                interaction,
                place.chat,
                place.owner,
                &[command],
                None,
                table,
            )
            .await
        };
        if let Err(error) = self.controls(shown.channel_id, shown.id, Vec::new()).await {
            warn!(%error, "couldn't take a /clear's Undo button off");
        }
        answer
    }

    /// Commits a selection on an interactive command card: replaces the card
    /// with the chosen command text and ingests it as a command row for the
    /// actor to validate and execute. Concurrent picks on the same card are rejected.
    async fn picked(
        &self,
        interaction: &Interaction,
        command: &str,
        place: &ResolvedPlace,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(card) = &interaction.message else {
            return Ok(());
        };
        if !self.take_card(card.id) {
            return self.tell(interaction, "Already chosen.").await;
        }
        let response = interactive::chosen(command, &name_of(interaction));
        if let Err(error) = self.respond(interaction, &response).await {
            self.release_card(card.id);
            return Err(error);
        }
        let Some(entered) = said_by(interaction, place.chat, place.owner, card, command) else {
            return Ok(());
        };
        info!(command, "a command chosen on its card");
        let _ = table.send(entered);
        Ok(())
    }

    /// Replaces action-row controls on a bot message with `rows` while
    /// preserving its non-row Components V2 elements (fetched first because
    /// Discord requires the full component tree on update).
    async fn controls(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        rows: Vec<Component>,
    ) -> Result<()> {
        let shown = self.client.message(channel, message).await?.model().await?;
        let mut components: Vec<Component> = shown
            .components
            .into_iter()
            .filter(|component| !matches!(component, Component::ActionRow(_)))
            .collect();
        components.extend(rows);
        self.client
            .update_message(channel, message)
            .components(Some(&components))
            .await?;
        Ok(())
    }

    /// Handles a component interaction on a program-authored `send_components`
    /// message. Acknowledges Discord immediately with `DeferredUpdateMessage`
    /// (since background programs cannot respond within Discord's 3-second
    /// deadline) and always ingests a `Use` event row even if the ack fails.
    async fn used(
        &self,
        interaction: &Interaction,
        data: &MessageComponentInteractionData,
        place: &ResolvedPlace,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let acknowledged = InteractionResponse {
            kind: InteractionResponseType::DeferredUpdateMessage,
            data: None,
        };
        let answered = self.respond(interaction, &acknowledged).await;
        if let (Some(message), Some(mut used)) = (
            &interaction.message,
            by(interaction, place.chat, place.owner),
        ) {
            used.event = Some(InEvent::Use {
                target: message.id.to_string(),
                control: data.custom_id.clone(),
                values: data.values.clone(),
            });
            used.raw = serde_json::to_value(data).unwrap_or_default();
            info!(control = data.custom_id, "a control used");
            let _ = table.send(used);
        }
        answered
    }

    /// Handles modal submissions for `/persona` edits and `[ask]` "Other…" answers.
    async fn modal(
        &self,
        interaction: &Interaction,
        data: &ModalInteractionData,
        guilds: &Guilds,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(place) = self.resolve_place(interaction, guilds, false).await? else {
            return Ok(());
        };
        if let Some((message, interactive::Ask::Modal)) = interactive::parse_ask_id(&data.custom_id)
        {
            return Box::pin(self.ask_modal(interaction, message, data, &place, table)).await;
        }
        match data.custom_id.as_str() {
            interactive::PERSONA_MODAL => {
                let command = interactive::persona_submit(data);
                let current = self.settings(place.endpoint).await?.persona;
                let current = format!("/persona {}", current.as_deref().unwrap_or("default"));
                if command == current {
                    return self.tell(interaction, "No change.").await;
                }
                self.submit(
                    interaction,
                    place.chat,
                    place.owner,
                    &[command],
                    None,
                    table,
                )
                .await
            }
            _ => Ok(()),
        }
    }

    /// Resolves the chat and endpoint for `interaction`, replying ephemerally
    /// if invoked in a thread or an unbound guild channel (unless `allow_unbound`
    /// is true for `/bind`).
    async fn resolve_place(
        &self,
        interaction: &Interaction,
        guilds: &Guilds,
        allow_unbound: bool,
    ) -> Result<Option<ResolvedPlace>> {
        let Some(channel) = interaction.channel.as_ref().map(|channel| channel.id) else {
            return Ok(None);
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
            self.tell(
                interaction,
                "Threads are not supported; use a server text channel.",
            )
            .await?;
            return Ok(None);
        };
        let mut conn = self.pool.acquire().await?;
        let endpoint =
            platform::find_endpoint(&mut conn, Platform::Discord, &chat.native_id(), self.me)
                .await?;
        drop(conn);
        if matches!(chat, Chat::Channel { .. }) && !allow_unbound && endpoint.is_none() {
            self.tell(
                interaction,
                "This channel is not bound. Run /bind in DM to get a code, then /bind <code> here.",
            )
            .await?;
            return Ok(None);
        }
        Ok(Some(ResolvedPlace {
            chat,
            owner,
            endpoint,
        }))
    }

    async fn settings(&self, endpoint: Option<Endpoint>) -> Result<Settings> {
        let Some(endpoint) = endpoint else {
            return Ok(Settings::default());
        };
        let mut conn = self.pool.acquire().await?;
        Ok(platform::settings(&mut conn, endpoint.conversation).await?)
    }

    async fn linked_peers(&self, endpoint: Option<Endpoint>) -> Result<Vec<Peer>> {
        let Some(endpoint) = endpoint else {
            return Ok(Vec::new());
        };
        let mut conn = self.pool.acquire().await?;
        let mut peers: BTreeMap<ConversationId, Peer> = BTreeMap::new();
        for peer in links::enterable(&mut conn, endpoint.conversation).await? {
            peers.insert(peer.conversation, peer);
        }
        for peer in links::enterers(&mut conn, endpoint.conversation).await? {
            peers.entry(peer.conversation).or_insert(peer);
        }
        Ok(peers.into_values().collect())
    }

    /// Posts each command string as a public interaction response (with
    /// optional `components` on the first message and follow-ups for any
    /// remaining ones) and ingests each posted message as an inbound row.
    async fn submit(
        &self,
        interaction: &Interaction,
        chat: Chat,
        owner: Option<Id<UserMarker>>,
        commands: &[String],
        mut components: Option<Vec<Component>>,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let none = AllowedMentions::default();
        for (n, text) in commands.iter().enumerate() {
            let shown_text = clamp_message(text);
            let shown = if n == 0 {
                // Use a Components V2 layout when attaching action rows alongside text.
                let data = match components.take() {
                    Some(rows) => InteractionResponseData {
                        allowed_mentions: Some(none.clone()),
                        components: Some(
                            std::iter::once(interactive::text(&shown_text))
                                .chain(rows)
                                .collect(),
                        ),
                        flags: Some(MessageFlags::IS_COMPONENTS_V2),
                        ..InteractionResponseData::default()
                    },
                    None => InteractionResponseData {
                        content: Some(shown_text),
                        allowed_mentions: Some(none.clone()),
                        ..InteractionResponseData::default()
                    },
                };
                let response = InteractionResponse {
                    kind: InteractionResponseType::ChannelMessageWithSource,
                    data: Some(data),
                };
                let answered = self
                    .answers
                    .interaction(self.application)
                    .create_response(interaction.id, &interaction.token, &response)
                    .with_response()
                    .await?
                    .model()
                    .await?;
                answered.resource.and_then(|resource| resource.message)
            } else {
                let followed = self
                    .answers
                    .interaction(self.application)
                    .create_followup(&interaction.token)
                    .content(&shown_text)
                    .allowed_mentions(Some(&none))
                    .await?
                    .model()
                    .await?;
                Some(followed)
            };
            let Some(shown) = shown else {
                warn!(
                    command = text,
                    "Discord didn't say which message shows a command interaction"
                );
                return Ok(());
            };
            let Some(entered) = said_by(interaction, chat, owner, &shown, text) else {
                return Ok(());
            };
            info!(command = text, "a slash command");
            let _ = table.send(entered);
        }
        Ok(())
    }

    async fn respond(
        &self,
        interaction: &Interaction,
        response: &InteractionResponse,
    ) -> Result<()> {
        self.answers
            .interaction(self.application)
            .create_response(interaction.id, &interaction.token, response)
            .await?;
        Ok(())
    }

    /// Handles an `[ask]` button click, select-menu pick, or "Other…" modal trigger.
    async fn ask_component(
        &self,
        interaction: &Interaction,
        (message, action): (MessageId, interactive::Ask),
        data: &MessageComponentInteractionData,
        place: &ResolvedPlace,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(card) = self.open_ask(interaction, place, message).await? else {
            return Ok(());
        };
        let picked = match action {
            interactive::Ask::Pick(picked) => picked,
            interactive::Ask::Select => {
                let Some(picked) = data.values.first().and_then(|value| value.parse().ok()) else {
                    return Ok(());
                };
                picked
            }
            interactive::Ask::Other => {
                return self
                    .respond(interaction, &interactive::ask_modal(message))
                    .await;
            }
            interactive::Ask::Modal => return Ok(()),
        };
        let Some(option) = card.options.get(picked) else {
            return Ok(());
        };
        let shown = format!("-# {} chose: {option}", name_of(interaction));
        let locked = interactive::AskLocked::Picked(picked);
        self.answer_ask(interaction, place, &card, locked, shown, option, table)
            .await
    }

    /// Handles submission of an `[ask]` question's "Other…" free-text modal.
    async fn ask_modal(
        &self,
        interaction: &Interaction,
        message: MessageId,
        data: &ModalInteractionData,
        place: &ResolvedPlace,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        let Some(answer) = interactive::ask_modal_submit(data) else {
            return self.tell(interaction, "Answer cannot be empty.").await;
        };
        let Some(card) = self.open_ask(interaction, place, message).await? else {
            return Ok(());
        };
        let shown = format!("-# {} answered:\n{answer}", name_of(interaction));
        let locked = interactive::AskLocked::Other;
        self.answer_ask(interaction, place, &card, locked, shown, &answer, table)
            .await
    }

    /// Loads an unanswered [`AskCard`] for `message`, or replies ephemerally
    /// if the question does not exist or has already been answered.
    async fn open_ask(
        &self,
        interaction: &Interaction,
        place: &ResolvedPlace,
        message: MessageId,
    ) -> Result<Option<AskCard>> {
        let card = match &place.endpoint {
            Some(endpoint) => {
                let mut conn = self.pool.acquire().await?;
                ledger::ask_card(&mut conn, endpoint.id, message).await?
            }
            None => None,
        };
        match card {
            None => self.tell(interaction, "Question not found.").await?,
            Some(card) if card.answer.is_none() => return Ok(Some(card)),
            Some(_) => self.tell(interaction, "Already answered.").await?,
        }
        Ok(None)
    }

    /// Records an interactive answer to `card`: acknowledges the interaction
    /// silently (`DeferredUpdateMessage` to avoid Discord rendering a reply
    /// header), posts `shown` in the channel, locks the card's controls, and
    /// ingests `answer` as a reply quoting the question.
    #[expect(clippy::too_many_arguments, reason = "the answer's parts")]
    async fn answer_ask(
        &self,
        interaction: &Interaction,
        place: &ResolvedPlace,
        card: &AskCard,
        locked: interactive::AskLocked,
        shown: String,
        answer: &str,
        table: &UnboundedSender<Inbound>,
    ) -> Result<()> {
        if !self.take_ask(card.message) {
            return self.tell(interaction, "Already answered.").await;
        }
        let acknowledged = InteractionResponse {
            kind: InteractionResponseType::DeferredUpdateMessage,
            data: None,
        };
        let posted = match self.respond(interaction, &acknowledged).await {
            Ok(()) => self
                .client
                .create_message(place.chat.channel())
                .content(&clamp_message(&shown))
                .allowed_mentions(Some(&AllowedMentions::default()))
                .await
                .map_err(Into::into),
            Err(error) => Err(error),
        };
        let shown = match posted {
            Ok(posted) => posted.model().await?,
            Err(error) => {
                self.release_ask(card.message);
                return Err(error);
            }
        };
        self.lock_ask(place.chat.channel(), card, locked).await;
        let text = vec![InNode::Node(Node::Text {
            text: answer.to_owned(),
        })];
        let Some(mut entered) = entered(interaction, place.chat, place.owner, &shown, text) else {
            return Ok(());
        };
        entered.quote = Some(Quote {
            quote_id: Some(card.native_id.clone()),
            ..Quote::default()
        });
        info!(question = %card.message, "a question's answer");
        let _ = table.send(entered);
        Ok(())
    }

    /// Locks an `[ask]` card's controls when `inbound` is the first external
    /// chat reply quoting that question (button/modal answers lock it directly).
    pub async fn lock_answered(&self, inbound: &Inbound) {
        let Some(quote_id) = inbound.quote.as_ref().and_then(|q| q.quote_id.as_deref()) else {
            return;
        };
        let Some(chat) = Chat::parse(&inbound.chat.native_id) else {
            return;
        };
        let card = async {
            let mut conn = self.pool.acquire().await?;
            let native = &inbound.chat.native_id;
            let Some(endpoint) =
                platform::find_endpoint(&mut conn, Platform::Discord, native, self.me).await?
            else {
                return Ok(None);
            };
            ledger::ask_card_by_native(&mut conn, endpoint.id, quote_id).await
        };
        let card: sqlx::Result<_> = card.await;
        let card = match card {
            Ok(Some(card)) => card,
            Ok(None) => return,
            Err(error) => {
                warn!(%error, "couldn't read what a message quotes");
                return;
            }
        };
        let earlier = card
            .answer
            .as_ref()
            .is_some_and(|answer| *answer != inbound.native_id);
        if earlier || !self.take_ask(card.message) {
            return;
        }
        self.lock_ask(chat.channel(), &card, interactive::AskLocked::Replied)
            .await;
    }

    /// Updates `card`'s message on Discord to disable its controls and mark
    /// the selected answer.
    async fn lock_ask(
        &self,
        channel: Id<ChannelMarker>,
        card: &AskCard,
        locked: interactive::AskLocked,
    ) {
        let Some(id) = card
            .native_id
            .parse()
            .ok()
            .and_then(Id::<MessageMarker>::new_checked)
        else {
            return;
        };
        let rows = interactive::ask_components(card.message, &card.options, Some(locked));
        if let Err(error) = self.controls(channel, id, rows).await {
            warn!(
                question = %card.message,
                discord_message = %card.native_id,
                %error,
                "Discord didn't lock a question's controls"
            );
        }
    }

    /// Claims exclusive in-process ownership of resolving command card `card`,
    /// returning `false` if already claimed.
    fn take_card(&self, card: Id<MessageMarker>) -> bool {
        let mut picking = self.picking.lock().unwrap_or_else(PoisonError::into_inner);
        if picking.contains(&card) {
            return false;
        }
        if picking.len() == ANSWERING {
            picking.pop_front();
        }
        picking.push_back(card);
        true
    }

    fn release_card(&self, card: Id<MessageMarker>) {
        self.picking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|taken| *taken != card);
    }

    /// Claims exclusive in-process ownership of answering question `message`,
    /// returning `false` if already claimed.
    fn take_ask(&self, message: MessageId) -> bool {
        let mut answering = self
            .answering
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if answering.contains(&message) {
            return false;
        }
        if answering.len() == ANSWERING {
            answering.pop_front();
        }
        answering.push_back(message);
        true
    }

    fn release_ask(&self, message: MessageId) {
        self.answering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|taken| *taken != message);
    }

    /// Sends an ephemeral response visible only to the invoking user.
    async fn tell(&self, interaction: &Interaction, what: &str) -> Result<()> {
        let response = InteractionResponse {
            kind: InteractionResponseType::ChannelMessageWithSource,
            data: Some(InteractionResponseData {
                content: Some(what.to_owned()),
                flags: Some(MessageFlags::EPHEMERAL),
                ..InteractionResponseData::default()
            }),
        };
        self.respond(interaction, &response).await
    }
}

struct ResolvedPlace {
    chat: Chat,
    owner: Option<Id<UserMarker>>,
    endpoint: Option<Endpoint>,
}

/// Returns `true` if the interaction author can edit chat settings on Discord
/// (DM user, guild owner, or member with `ADMINISTRATOR`). Gates the `/persona`
/// modal and `/clear` Undo button; final privilege checks remain in the actor.
fn can_edit(interaction: &Interaction, owner: Option<Id<UserMarker>>) -> bool {
    let Some(owner) = owner else {
        return true;
    };
    let Some(user) = interaction.author() else {
        return false;
    };
    if user.id == owner {
        return true;
    }
    interaction
        .member
        .as_ref()
        .and_then(|member| member.permissions)
        .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
}

/// Returns the display name (guild nick, global name, or username) of the
/// interaction author.
fn name_of(interaction: &Interaction) -> String {
    let Some(user) = interaction.author() else {
        return String::new();
    };
    interaction
        .member
        .as_ref()
        .and_then(|member| member.nick.clone())
        .or_else(|| user.global_name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| user.name.clone())
}

/// Builds an [`Inbound`] command row attributed to the interaction author for
/// posted message `shown`, prefixing an `@Max` mention in guild channels.
fn said_by(
    interaction: &Interaction,
    chat: Chat,
    owner: Option<Id<UserMarker>>,
    shown: &Message,
    text: &str,
) -> Option<Inbound> {
    let mut nodes = Vec::new();
    if owner.is_some() {
        nodes.push(InNode::MentionMe {
            display: shown
                .author
                .global_name
                .clone()
                .unwrap_or(shown.author.name.clone()),
        });
        nodes.push(InNode::Node(Node::Text { text: " ".into() }));
    }
    nodes.push(InNode::Node(Node::Text {
        text: text.to_owned(),
    }));
    entered(interaction, chat, owner, shown, nodes)
}

/// Builds an [`Inbound`] row with `nodes` and metadata from posted message `shown`.
fn entered(
    interaction: &Interaction,
    chat: Chat,
    owner: Option<Id<UserMarker>>,
    shown: &Message,
    nodes: Vec<InNode>,
) -> Option<Inbound> {
    let mut entered = by(interaction, chat, owner)?;
    entered.native_id = shown.id.to_string();
    entered.nodes = nodes;
    entered.raw = serde_json::to_value(shown).unwrap_or_default();
    Some(entered)
}

/// Builds an empty [`Inbound`] shell attributed to the interaction author
/// with their guild role (if any).
fn by(interaction: &Interaction, chat: Chat, owner: Option<Id<UserMarker>>) -> Option<Inbound> {
    let user = interaction.author()?;
    let (kind, role) = match owner {
        Some(owner) => {
            let admin = interaction
                .member
                .as_ref()
                .and_then(|member| member.permissions)
                .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR));
            let role = if user.id == owner {
                Role::Owner
            } else if admin {
                Role::Admin
            } else {
                Role::Member
            };
            (ConversationKind::Group, Some(role))
        }
        None => (ConversationKind::Direct, None),
    };
    Some(Inbound {
        platform: Platform::Discord,
        chat: InChat {
            native_id: chat.native_id(),
            kind,
        },
        native_id: String::new(),
        quote_id: None,
        sender: Person {
            native_user_id: user.id.to_string(),
            name: name_of(interaction),
            role,
        },
        at: Utc::now(),
        quote: None,
        nodes: Vec::new(),
        raw: Value::Null,
        event: None,
    })
}

fn clamp_message(text: &str) -> String {
    if text.chars().count() <= MESSAGE_LIMIT {
        text.to_owned()
    } else {
        let cut: String = text.chars().take(MESSAGE_LIMIT - 1).collect();
        format!("{cut}…")
    }
}

fn spec(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|spec| spec.name == name)
}

/// Reconstructs a slash command invocation as its equivalent typed `/cmd arg…`
/// string, ordering arguments according to `SPECS`.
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
