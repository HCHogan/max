//! Interactive Discord components and modals for Max's commands: pickers
//! (Select Menus, Buttons) and Modals act as input UI, and every confirmed
//! choice enters the ledger publicly as the corresponding command row. See
//! "Slash commands" in docs/design/discord.md.

use std::collections::HashMap;

use max::command::EFFORTS;
use max_core::ids::MessageId;
use max_core::limits::{Overrides, Setting};
use max_db::links::Peer;
use max_db::platform::Settings;
use twilight_model::application::interaction::modal::{
    ModalInteractionComponent, ModalInteractionData,
};
use twilight_model::channel::message::MessageFlags;
use twilight_model::channel::message::component::{
    ActionRow, Button, ButtonStyle, Component, Label, SelectMenu, SelectMenuOption, SelectMenuType,
    TextInput, TextInputStyle,
};
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};

/// Discord's limit on options in a select menu.
const MAX_OPTIONS: usize = 25;
/// Discord's limit on a select option's label, value, or description.
const MAX_OPTION_TEXT: usize = 100;
/// Discord's limit on a modal text input's length.
pub(super) const MAX_MODAL_TEXT: usize = 4000;

pub(super) const MODEL: &str = "max:model";
pub(super) const EFFORT_PREFIX: &str = "max:effort:";
pub(super) const PROACTIVE_PREFIX: &str = "max:proactive:";
pub(super) const UNLINK: &str = "max:unlink";
pub(super) const UNCLEAR: &str = "max:unclear";
pub(super) const PERSONA_MODAL: &str = "max:persona";
pub(super) const CONFIG_MODAL: &str = "max:config";
const ASK_PREFIX: &str = "max:ask:";
const PERSONA_FIELD: &str = "persona";
/// Discord's limit on a button's label.
const MAX_BUTTON_LABEL: usize = 80;

/// How a question's controls show once it is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AskLocked {
    /// Someone picked option `n`, from the buttons or the menu.
    Picked(usize),
}

/// What a question's control or modal was used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// Option `n`'s button.
    Pick(usize),
    /// The menu, which holds the pick.
    Select,
}

/// The question and use a `custom_id` of `max:ask:<message id>:<use>`
/// names.
pub(super) fn parse_ask_id(custom_id: &str) -> Option<(MessageId, Ask)> {
    let (id, ask) = custom_id.strip_prefix(ASK_PREFIX)?.split_once(':')?;
    let ask = match ask {
        "select" => Ask::Select,
        n => Ask::Pick(n.parse().ok()?),
    };
    Some((MessageId::new(id.parse().ok()?), ask))
}

/// The controls of question `message`: up to four options are buttons on
/// one row; more are a menu. Once it is answered, as `locked` says, every
/// control is disabled and the answer is marked.
pub(crate) fn ask_components(
    message: MessageId,
    options: &[String],
    locked: Option<AskLocked>,
) -> Vec<Component> {
    let id = message.get();
    let disabled = locked.is_some();
    if options.len() <= 4 {
        let buttons: Vec<Component> = options
            .iter()
            .enumerate()
            .map(|(n, option)| {
                let picked = locked == Some(AskLocked::Picked(n));
                marked(format!("{ASK_PREFIX}{id}:{n}"), option, picked, disabled)
            })
            .collect();
        return vec![action_row(buttons)];
    }
    let picked = match locked {
        Some(AskLocked::Picked(n)) => options.get(n),
        _ => None,
    };
    let menu = Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id: format!("{ASK_PREFIX}{id}:select"),
        default_values: None,
        disabled,
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(
            options
                .iter()
                .enumerate()
                .map(|(n, option)| SelectMenuOption {
                    default: picked == Some(option),
                    description: None,
                    emoji: None,
                    label: truncate(option, MAX_OPTION_TEXT),
                    value: n.to_string(),
                })
                .collect(),
        ),
        placeholder: Some(match picked {
            Some(option) => truncate(&format!("✓ {option}"), MAX_OPTION_TEXT),
            None => "Choose…".to_owned(),
        }),
        required: None,
    });
    vec![action_row(vec![menu])]
}

/// A question's button, marked ✓ when it is the answer.
fn marked(custom_id: String, label: &str, answer: bool, disabled: bool) -> Component {
    let (label, style) = if answer {
        (format!("✓ {label}"), ButtonStyle::Success)
    } else {
        (label.to_owned(), ButtonStyle::Secondary)
    };
    button_state(
        custom_id,
        truncate(&label, MAX_BUTTON_LABEL),
        style,
        disabled,
    )
}

/// Button row attached to `/clear` so an admin can undo it in one click.
pub(super) fn unclear_row() -> Component {
    action_row(vec![button(
        UNCLEAR.to_owned(),
        "Undo (/unclear)".to_owned(),
        ButtonStyle::Secondary,
    )])
}

/// Ephemeral select menu for bare `/model`; none when the models don't fit
/// in one, past its 25 options or an option's 100 characters.
pub(super) fn model_picker(
    models: &[String],
    default_model: &str,
    current: Option<&str>,
) -> Option<InteractionResponse> {
    if models.len() >= MAX_OPTIONS
        || models
            .iter()
            .any(|model| model.chars().count() > MAX_OPTION_TEXT)
    {
        return None;
    }
    let mut options = Vec::with_capacity(models.len() + 1);
    options.push(SelectMenuOption {
        default: current.is_none(),
        description: Some(truncate(default_model, MAX_OPTION_TEXT)),
        emoji: None,
        label: "default".to_owned(),
        value: "default".to_owned(),
    });
    for reference in models {
        options.push(SelectMenuOption {
            default: current == Some(reference.as_str()),
            description: None,
            emoji: None,
            label: reference.clone(),
            value: reference.clone(),
        });
    }
    let shown = match current {
        Some(model) => model.to_owned(),
        None => format!("default ({default_model})"),
    };
    let menu = Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id: MODEL.to_owned(),
        default_values: None,
        disabled: false,
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(options),
        placeholder: Some("Choose a model…".to_owned()),
        required: None,
    });
    Some(ephemeral(
        format!("Current model: `{shown}`\nSelect a model to switch:"),
        vec![action_row(vec![menu])],
    ))
}

/// Ephemeral button rows for bare `/effort`.
pub(super) fn effort_picker(current: Option<&str>) -> InteractionResponse {
    let active = current.unwrap_or("default");
    let rows = EFFORTS
        .chunks(3)
        .map(|chunk| {
            let buttons = chunk
                .iter()
                .map(|&level| {
                    let style = if level == active {
                        ButtonStyle::Primary
                    } else {
                        ButtonStyle::Secondary
                    };
                    button(format!("{EFFORT_PREFIX}{level}"), level.to_owned(), style)
                })
                .collect();
            action_row(buttons)
        })
        .collect();
    ephemeral(
        format!("Current effort: `{active}`\nPick a reasoning effort:"),
        rows,
    )
}

/// Ephemeral toggle buttons for bare `/proactive`.
pub(super) fn proactive_picker(proactive: bool) -> InteractionResponse {
    let state = if proactive { "on" } else { "off" };
    let on = button(
        format!("{PROACTIVE_PREFIX}on"),
        "On".to_owned(),
        if proactive {
            ButtonStyle::Primary
        } else {
            ButtonStyle::Secondary
        },
    );
    let off = button(
        format!("{PROACTIVE_PREFIX}off"),
        "Off".to_owned(),
        if proactive {
            ButtonStyle::Secondary
        } else {
            ButtonStyle::Primary
        },
    );
    ephemeral(
        format!("Proactive replies: `{state}`"),
        vec![action_row(vec![on, off])],
    )
}

/// Ephemeral select menu for bare `/unlink`.
pub(super) fn unlink_picker(peers: &[Peer]) -> InteractionResponse {
    let options: Vec<SelectMenuOption> = peers
        .iter()
        .take(MAX_OPTIONS)
        .map(|peer| SelectMenuOption {
            default: false,
            description: None,
            emoji: None,
            label: truncate(&peer.to_string(), MAX_OPTION_TEXT),
            value: format!("c#{}", peer.conversation),
        })
        .collect();
    let menu = Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id: UNLINK.to_owned(),
        default_values: None,
        disabled: false,
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(options),
        placeholder: Some("Choose a conversation to unlink…".to_owned()),
        required: None,
    });
    ephemeral(
        "Select a linked conversation to unlink:".to_owned(),
        vec![action_row(vec![menu])],
    )
}

/// Modal for bare `/persona`, pre-filled with the conversation's current
/// persona, which fits in it.
pub(super) fn persona_modal(current: Option<&str>) -> InteractionResponse {
    #[expect(
        deprecated,
        reason = "Discord replaced TextInput.label with Component::Label"
    )]
    let input = TextInput {
        custom_id: PERSONA_FIELD.to_owned(),
        id: None,
        label: None,
        max_length: Some(u16::try_from(MAX_MODAL_TEXT).unwrap_or(u16::MAX)),
        min_length: None,
        placeholder: Some("Leave empty or write \"default\" for the default persona".to_owned()),
        required: Some(false),
        style: TextInputStyle::Paragraph,
        value: current.map(str::to_owned),
    };
    let field = Component::Label(Label {
        component: Box::new(Component::TextInput(input)),
        description: Some(
            "Leave empty or write \"default\" to reset to the default persona.".to_owned(),
        ),
        id: None,
        label: "Persona".to_owned(),
    });
    InteractionResponse {
        kind: InteractionResponseType::Modal,
        data: Some(InteractionResponseData {
            custom_id: Some(PERSONA_MODAL.to_owned()),
            title: Some("Edit Persona".to_owned()),
            components: Some(vec![field]),
            ..InteractionResponseData::default()
        }),
    }
}

/// Modal for bare `/config`, pre-filled with each setting's current override.
pub(super) fn config_modal(overrides: &Overrides) -> InteractionResponse {
    let fields: Vec<Component> = Setting::ALL
        .into_iter()
        .map(|setting| {
            let range = setting.range();
            let current = overrides.get(setting).map(|v| v.to_string());
            #[expect(
                deprecated,
                reason = "Discord replaced TextInput.label with Component::Label"
            )]
            let input = TextInput {
                custom_id: setting.as_str().to_owned(),
                id: None,
                label: None,
                max_length: Some(32),
                min_length: None,
                placeholder: Some("default".to_owned()),
                required: Some(false),
                style: TextInputStyle::Short,
                value: current,
            };
            Component::Label(Label {
                component: Box::new(Component::TextInput(input)),
                description: Some(format!(
                    "{}–{} seconds; leave empty or \"default\" to reset",
                    range.start(),
                    range.end()
                )),
                id: None,
                label: setting.as_str().to_owned(),
            })
        })
        .collect();
    InteractionResponse {
        kind: InteractionResponseType::Modal,
        data: Some(InteractionResponseData {
            custom_id: Some(CONFIG_MODAL.to_owned()),
            title: Some("Chat Limits".to_owned()),
            components: Some(fields),
            ..InteractionResponseData::default()
        }),
    }
}

/// The command a submitted `/persona` modal says: an empty one, the
/// default.
pub(super) fn persona_submit(data: &ModalInteractionData) -> String {
    let values = modal_values(data);
    match values.get(PERSONA_FIELD).copied().unwrap_or("").trim() {
        "" => "/persona default".to_owned(),
        text => format!("/persona {text}"),
    }
}

/// Commands produced by submitting the `/config` modal: only settings whose
/// submitted value differs from `current` emit a `/config` command.
pub(super) fn config_submit(data: &ModalInteractionData, current: &Settings) -> Vec<String> {
    let values = modal_values(data);
    let mut commands = Vec::new();
    for setting in Setting::ALL {
        let Some(&raw) = values.get(setting.as_str()) else {
            continue;
        };
        let submitted = raw.trim();
        let existing = current.overrides.get(setting);
        if submitted.is_empty() || submitted.eq_ignore_ascii_case("default") {
            if existing.is_some() {
                commands.push(format!("/config {} default", setting.as_str()));
            }
        } else if existing.map(|v| v.to_string()).as_deref() != Some(submitted) {
            commands.push(format!("/config {} {submitted}", setting.as_str()));
        }
    }
    commands
}

/// Extracts `custom_id -> value` from all text inputs in a submitted modal.
fn modal_values(data: &ModalInteractionData) -> HashMap<&str, &str> {
    fn collect<'a>(
        components: &'a [ModalInteractionComponent],
        out: &mut HashMap<&'a str, &'a str>,
    ) {
        for component in components {
            match component {
                ModalInteractionComponent::TextInput(input) => {
                    out.insert(input.custom_id.as_str(), input.value.as_str());
                }
                ModalInteractionComponent::Label(label) => {
                    collect(std::slice::from_ref(&*label.component), out);
                }
                ModalInteractionComponent::ActionRow(row) => {
                    collect(&row.components, out);
                }
                _ => {}
            }
        }
    }
    let mut out = HashMap::new();
    collect(&data.components, &mut out);
    out
}

fn ephemeral(content: String, components: Vec<Component>) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::ChannelMessageWithSource,
        data: Some(InteractionResponseData {
            content: Some(content),
            components: Some(components),
            flags: Some(MessageFlags::EPHEMERAL),
            ..InteractionResponseData::default()
        }),
    }
}

fn action_row(components: Vec<Component>) -> Component {
    Component::ActionRow(ActionRow {
        components,
        id: None,
    })
}

fn button(custom_id: String, label: String, style: ButtonStyle) -> Component {
    button_state(custom_id, label, style, false)
}

fn button_state(custom_id: String, label: String, style: ButtonStyle, disabled: bool) -> Component {
    Component::Button(Button {
        custom_id: Some(custom_id),
        disabled,
        emoji: None,
        id: None,
        label: Some(label),
        sku_id: None,
        style,
        url: None,
    })
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}
