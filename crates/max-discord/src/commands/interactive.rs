//! Interactive Discord components for Max's commands: pickers (select
//! menus and buttons) act as input UI, and every confirmed
//! choice enters the ledger publicly as the corresponding command row. See
//! "Slash commands" in docs/design/discord.md.

use max::command::EFFORTS;
use max_db::links::Peer;
use twilight_model::channel::message::MessageFlags;
use twilight_model::channel::message::component::{
    ActionRow, Button, ButtonStyle, Component, SelectMenu, SelectMenuOption, SelectMenuType,
};
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};

/// Discord's limit on options in a select menu.
const MAX_OPTIONS: usize = 25;
/// Discord's limit on a select option's label, value, or description.
const MAX_OPTION_TEXT: usize = 100;

pub(super) const MODEL: &str = "max:model";
pub(super) const EFFORT_PREFIX: &str = "max:effort:";
pub(super) const PROACTIVE_PREFIX: &str = "max:proactive:";
pub(super) const UNLINK: &str = "max:unlink";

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
    Component::Button(Button {
        custom_id: Some(custom_id),
        disabled: false,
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
