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
    let options = options
        .iter()
        .enumerate()
        .map(|(n, label)| {
            // Match by index so duplicate option labels never mark multiple defaults.
            let picked = locked == Some(AskLocked::Picked(n));
            option(truncate(label, MAX_OPTION_TEXT), n.to_string(), picked)
        })
        .collect();
    let placeholder = match picked {
        Some(option) => truncate(&format!("✓ {option}"), MAX_OPTION_TEXT),
        None => "Choose…".to_owned(),
    };
    let menu = menu(
        format!("{ASK_PREFIX}{id}:select"),
        options,
        placeholder,
        disabled,
    );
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
    let input = TextInput {
        min_length: Some(1),
        ..paragraph(ASK_OTHER_FIELD, MAX_ANSWER, true)
    };
    modal(
        format!("{ASK_PREFIX}{}:modal", message.get()),
        "Your answer",
        "Answer",
        None,
        input,
    )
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
        description: Some(truncate(default_model, MAX_OPTION_TEXT)),
        ..option(
            "default".to_owned(),
            "default".to_owned(),
            current.is_none(),
        )
    });
    for reference in models {
        let chosen = current == Some(reference.as_str());
        options.push(option(reference.clone(), reference.clone(), chosen));
    }
    let shown = match current {
        Some(model) => model.to_owned(),
        None => format!("default ({default_model})"),
    };
    let menu = menu(
        MODEL.to_owned(),
        options,
        "Choose a model…".to_owned(),
        false,
    );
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
    let buttons = [("on", "On", true), ("off", "Off", false)]
        .into_iter()
        .map(|(value, label, on)| {
            let style = if on == proactive {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            button(
                format!("{PROACTIVE_PREFIX}{value}"),
                label.to_owned(),
                style,
            )
        })
        .collect();
    card(
        format!("Proactive replies: `{state}`"),
        vec![action_row(buttons)],
    )
}

/// Select menu for bare `/unlink`.
pub(super) fn unlink_card(peers: &[Peer]) -> InteractionResponse {
    let options = peers
        .iter()
        .take(MAX_OPTIONS)
        .map(|peer| {
            let label = truncate(&peer.to_string(), MAX_OPTION_TEXT);
            option(label, format!("c#{}", peer.conversation), false)
        })
        .collect();
    let menu = menu(
        UNLINK.to_owned(),
        options,
        "Choose a conversation to unlink…".to_owned(),
        false,
    );
    card(
        "Select a linked conversation to unlink:".to_owned(),
        vec![action_row(vec![menu])],
    )
}

/// Builds the modal for bare `/persona`, pre-filled with the current persona
/// (caller ensures it fits within [`MAX_MODAL_TEXT`]).
pub(super) fn persona_modal(current: Option<&str>) -> InteractionResponse {
    let max = u16::try_from(MAX_MODAL_TEXT).unwrap_or(u16::MAX);
    let input = TextInput {
        placeholder: Some("Leave empty or write \"default\" for the default persona".to_owned()),
        value: current.map(str::to_owned),
        ..paragraph(PERSONA_FIELD, max, false)
    };
    modal(
        PERSONA_MODAL.to_owned(),
        "Edit Persona",
        "Persona",
        Some("Leave empty or write \"default\" to reset to the default persona."),
        input,
    )
}

/// A paragraph text input with no label of its own (the modal's
/// `Component::Label` carries it).
fn paragraph(custom_id: &str, max_length: u16, required: bool) -> TextInput {
    #[expect(
        deprecated,
        reason = "Discord replaced TextInput.label with Component::Label"
    )]
    TextInput {
        custom_id: custom_id.to_owned(),
        id: None,
        label: None,
        max_length: Some(max_length),
        min_length: None,
        placeholder: None,
        required: Some(required),
        style: TextInputStyle::Paragraph,
        value: None,
    }
}

/// A modal holding `input` as its one field, under `label`.
fn modal(
    custom_id: String,
    title: &str,
    label: &str,
    description: Option<&str>,
    input: TextInput,
) -> InteractionResponse {
    let field = Component::Label(Label {
        component: Box::new(Component::TextInput(input)),
        description: description.map(str::to_owned),
        id: None,
        label: label.to_owned(),
    });
    InteractionResponse {
        kind: InteractionResponseType::Modal,
        data: Some(InteractionResponseData {
            custom_id: Some(custom_id),
            title: Some(title.to_owned()),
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
            let default = current.is_none();
            let mut options = vec![option("default".to_owned(), "default".to_owned(), default)];
            let mut presets: Vec<u64> = presets(setting).to_vec();
            if let Some(current) = current.filter(|value| !presets.contains(value)) {
                presets.push(current);
                presets.sort_unstable();
            }
            options.extend(
                presets
                    .into_iter()
                    .map(|secs| option(duration(secs), secs.to_string(), current == Some(secs))),
            );
            action_row(vec![menu(
                format!("{CONFIG_PREFIX}{}", setting.as_str()),
                options,
                setting.as_str().to_owned(),
                false,
            )])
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

/// A one-choice text select menu.
fn menu(
    custom_id: String,
    options: Vec<SelectMenuOption>,
    placeholder: String,
    disabled: bool,
) -> Component {
    Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id,
        default_values: None,
        disabled,
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(options),
        placeholder: Some(placeholder),
        required: None,
    })
}

fn option(label: String, value: String, default: bool) -> SelectMenuOption {
    SelectMenuOption {
        default,
        description: None,
        emoji: None,
        label,
        value,
    }
}

/// Cuts `text` to at most `max` characters, ending a cut one with `…`.
pub(super) fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}
