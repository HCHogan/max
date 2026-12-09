//! Discord interactive components and modals for Max's slash commands and
//! `[ask]` questions.
//!
//! Public cards present buttons or select menus; selecting an option updates
//! the card in place and ingests the corresponding command row into the ledger.
//! See `docs/design/platforms.md`.

use std::collections::HashMap;

use max::command::EFFORTS;
use max_core::ids::MessageId;
use max_core::limits::{Overrides, Setting};
use max_db::links::Peer;
use twilight_model::application::interaction::modal::{
    ModalInteractionComponent, ModalInteractionData,
};
use twilight_model::channel::message::AllowedMentions;
use twilight_model::channel::message::MessageFlags;
use twilight_model::channel::message::component::{
    ActionRow, Button, ButtonStyle, Component, Label, SelectMenu, SelectMenuOption, SelectMenuType,
    TextDisplay, TextInput, TextInputStyle,
};
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};

/// Maximum number of options Discord allows in a select menu.
const MAX_OPTIONS: usize = 25;
/// Maximum character length for a select option's label, value, or description.
const MAX_OPTION_TEXT: usize = 100;
/// Maximum character length for a Discord modal text input.
pub(super) const MAX_MODAL_TEXT: usize = 4000;

/// Custom ID prefix reserved for Max's built-in controls; all other custom IDs
/// belong to program-authored `send_components` messages and emit `Use` rows.
pub(super) const OURS: &str = max::adapter::OWN_CONTROLS;
pub(super) const MODEL: &str = "max:model";
pub(super) const EFFORT_PREFIX: &str = "max:effort:";
pub(super) const PROACTIVE_PREFIX: &str = "max:proactive:";
pub(super) const UNLINK: &str = "max:unlink";
pub(super) const UNCLEAR: &str = "max:unclear";
pub(super) const PERSONA_MODAL: &str = "max:persona";
pub(super) const CONFIG_PREFIX: &str = "max:config:";
const ASK_PREFIX: &str = "max:ask:";
const PERSONA_FIELD: &str = "persona";
const ASK_OTHER_FIELD: &str = "answer";
/// Maximum character length for a Discord button label.
const MAX_BUTTON_LABEL: usize = 80;
/// Maximum character length accepted by the `[ask]` "Other…" modal so the
/// posted answer message (including its author header) fits under 2,000 chars.
const MAX_ANSWER: u16 = 1800;

/// Resolution state used to render locked `[ask]` controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AskLocked {
    /// Option at index `n` was selected via button or select menu.
    Picked(usize),
    /// A custom answer was submitted via the "Other…" modal.
    Other,
    /// Answered via a regular Discord reply to the question message.
    Replied,
}

/// Action encoded in an `[ask]` component or modal `custom_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// Button click for option index `n`.
    Pick(usize),
    /// Select-menu submission carrying the chosen index in `values`.
    Select,
    /// "Other…" button click (opens the free-text modal).
    Other,
    /// "Other…" modal submission.
    Modal,
}

/// Parses an `[ask]` custom ID of the form `max:ask:<message_id>:<action>`.
pub(super) fn parse_ask_id(custom_id: &str) -> Option<(MessageId, Ask)> {
    let (id, ask) = custom_id.strip_prefix(ASK_PREFIX)?.split_once(':')?;
    let ask = match ask {
        "select" => Ask::Select,
        "other" => Ask::Other,
        "modal" => Ask::Modal,
        n => Ask::Pick(n.parse().ok()?),
    };
    Some((MessageId::new(id.parse().ok()?), ask))
}

/// Builds action rows for `[ask]` question `message`.
///
/// Renders up to 4 options plus "Other…" as a single button row; 5 or more
/// options use a select menu with "Other…" on a second row. When `locked` is
/// `Some`, all controls are disabled and the chosen option is highlighted.
pub(crate) fn ask_components(
    message: MessageId,
    options: &[String],
    locked: Option<AskLocked>,
) -> Vec<Component> {
    let id = message.get();
    let disabled = locked.is_some();
    let other = marked(
        format!("{ASK_PREFIX}{id}:other"),
        "Other…",
        locked == Some(AskLocked::Other),
        disabled,
    );
    if options.len() <= 4 {
        let mut buttons: Vec<Component> = options
            .iter()
            .enumerate()
            .map(|(n, option)| {
                let picked = locked == Some(AskLocked::Picked(n));
                marked(format!("{ASK_PREFIX}{id}:{n}"), option, picked, disabled)
            })
            .collect();
        buttons.push(other);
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
                    // Match by index so duplicate option labels never mark multiple defaults.
                    default: locked == Some(AskLocked::Picked(n)),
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
    vec![action_row(vec![menu]), action_row(vec![other])]
}

/// Builds an `[ask]` button, styling it green with a `✓` prefix when it is the selected answer.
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

/// Builds the free-text modal opened by an `[ask]` card's "Other…" button.
pub(crate) fn ask_modal(message: MessageId) -> InteractionResponse {
    #[expect(
        deprecated,
        reason = "Discord replaced TextInput.label with Component::Label"
    )]
    let input = TextInput {
        custom_id: ASK_OTHER_FIELD.to_owned(),
        id: None,
        label: None,
        max_length: Some(MAX_ANSWER),
        min_length: Some(1),
        placeholder: None,
        required: Some(true),
        style: TextInputStyle::Paragraph,
        value: None,
    };
    let field = Component::Label(Label {
        component: Box::new(Component::TextInput(input)),
        description: None,
        id: None,
        label: "Answer".to_owned(),
    });
    InteractionResponse {
        kind: InteractionResponseType::Modal,
        data: Some(InteractionResponseData {
            custom_id: Some(format!("{ASK_PREFIX}{}:modal", message.get())),
            title: Some("Your answer".to_owned()),
            components: Some(vec![field]),
            ..InteractionResponseData::default()
        }),
    }
}

/// Extracts the trimmed non-empty answer from a submitted `[ask]` "Other…" modal.
pub(crate) fn ask_modal_submit(data: &ModalInteractionData) -> Option<String> {
    let values = modal_values(data);
    let text = values.get(ASK_OTHER_FIELD).copied().unwrap_or("").trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Builds an `UpdateMessage` response replacing a command card with the chosen
/// `command` and attribution (`chosen by {by}`, since Discord's interaction
/// header shows whoever opened the card rather than whoever clicked).
pub(super) fn chosen(command: &str, by: &str) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::UpdateMessage,
        data: Some(InteractionResponseData {
            allowed_mentions: Some(AllowedMentions::default()),
            components: Some(vec![text(command), text(&format!("-# chosen by {by}"))]),
            ..InteractionResponseData::default()
        }),
    }
}

/// Button row attached to `/clear` so an admin can undo it in one click.
pub(super) fn unclear_row() -> Component {
    action_row(vec![button(
        UNCLEAR.to_owned(),
        "Undo (/unclear)".to_owned(),
        ButtonStyle::Secondary,
    )])
}

/// Builds the select-menu card for bare `/model`, returning `None` if the
/// model list exceeds Discord's 25-option or 100-character limits.
pub(super) fn model_card(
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
    Some(card(
        format!("Current model: `{shown}`\nSelect a model to switch:"),
        vec![action_row(vec![menu])],
    ))
}

/// Button rows for bare `/effort`.
pub(super) fn effort_card(current: Option<&str>) -> InteractionResponse {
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
    card(
        format!("Current effort: `{active}`\nPick a reasoning effort:"),
        rows,
    )
}

/// Toggle buttons for bare `/proactive`.
pub(super) fn proactive_card(proactive: bool) -> InteractionResponse {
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
    card(
        format!("Proactive replies: `{state}`"),
        vec![action_row(vec![on, off])],
    )
}

/// Select menu for bare `/unlink`.
pub(super) fn unlink_card(peers: &[Peer]) -> InteractionResponse {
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
    card(
        "Select a linked conversation to unlink:".to_owned(),
        vec![action_row(vec![menu])],
    )
}

/// Builds the modal for bare `/persona`, pre-filled with the current persona
/// (caller ensures it fits within [`MAX_MODAL_TEXT`]).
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

/// Builds the select-menu card for bare `/config`, showing each setting's
/// current override and preset choices.
pub(super) fn config_card(overrides: &Overrides) -> InteractionResponse {
    let rows = Setting::ALL
        .into_iter()
        .map(|setting| {
            let current = overrides.get(setting);
            let mut options = vec![SelectMenuOption {
                default: current.is_none(),
                description: None,
                emoji: None,
                label: "default".to_owned(),
                value: "default".to_owned(),
            }];
            let mut presets: Vec<u64> = presets(setting).to_vec();
            if let Some(current) = current.filter(|value| !presets.contains(value)) {
                presets.push(current);
                presets.sort_unstable();
            }
            options.extend(presets.into_iter().map(|secs| SelectMenuOption {
                default: current == Some(secs),
                description: None,
                emoji: None,
                label: duration(secs),
                value: secs.to_string(),
            }));
            action_row(vec![Component::SelectMenu(SelectMenu {
                channel_types: None,
                custom_id: format!("{CONFIG_PREFIX}{}", setting.as_str()),
                default_values: None,
                disabled: false,
                id: None,
                kind: SelectMenuType::Text,
                max_values: Some(1),
                min_values: Some(1),
                options: Some(options),
                placeholder: Some(setting.as_str().to_owned()),
                required: None,
            })])
        })
        .collect();
    let shown: Vec<String> = Setting::ALL
        .into_iter()
        .map(|setting| match overrides.get(setting) {
            Some(secs) => format!("{}: `{}`", setting.as_str(), duration(secs)),
            None => format!("{}: `default`", setting.as_str()),
        })
        .collect();
    card(
        format!(
            "Chat limits\n{}\nSelect a preset, or run `/config <setting> <seconds>` for a custom value.",
            shown.join("\n")
        ),
        rows,
    )
}

/// Returns preset values (in seconds) offered in the `/config` card for `setting`.
fn presets(setting: Setting) -> &'static [u64] {
    match setting {
        Setting::IdleWindowSecs => &[300, 900, 1800, 3600, 7200],
        Setting::CallTimeSecs => &[30, 60, 120, 300, 600],
    }
}

/// Formats a duration in seconds into a short human-readable label (`90s`, `15 min`, `2 h`).
fn duration(secs: u64) -> String {
    if secs.is_multiple_of(3600) {
        format!("{} h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Formats a submitted `/persona` modal into a `/persona …` command string
/// (blank input resets to `default`).
pub(super) fn persona_submit(data: &ModalInteractionData) -> String {
    let values = modal_values(data);
    match values.get(PERSONA_FIELD).copied().unwrap_or("").trim() {
        "" => "/persona default".to_owned(),
        text => format!("/persona {text}"),
    }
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

/// Builds a public Components V2 card containing `content` above `rows` of
/// interactive controls, with all mentions suppressed.
fn card(content: String, rows: Vec<Component>) -> InteractionResponse {
    let mut components = vec![text(&content)];
    components.extend(rows);
    InteractionResponse {
        kind: InteractionResponseType::ChannelMessageWithSource,
        data: Some(InteractionResponseData {
            allowed_mentions: Some(AllowedMentions::default()),
            components: Some(components),
            flags: Some(MessageFlags::IS_COMPONENTS_V2),
            ..InteractionResponseData::default()
        }),
    }
}

/// Wraps `content` in a Components V2 `TextDisplay` component.
pub(super) fn text(content: &str) -> Component {
    Component::TextDisplay(TextDisplay {
        content: content.to_owned(),
        id: None,
    })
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
