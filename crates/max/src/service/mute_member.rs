//! `mute_member` tool: mutes or unmutes a group member via the platform
//! adapter. See `docs/design/platforms.md`.
//!
//! Rejects private chats, self-mutes, and unknown speakers before delegating
//! platform-specific checks and execution to the adapter. Mutes are logged
//! rather than recorded as ledger rows.

use chrono::{DateTime, TimeDelta, Utc};
use max_core::ids::PrincipalId;
use max_db::platform::{self, ConversationKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::info;

use super::tool::Tool;
use super::{Context, Failure};

#[derive(Debug)]
pub struct MuteMember;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Args {
    #[schemars(description = "the number in [mention#number]")]
    member: i64,
    #[schemars(range(min = 0), description = "seconds to mute for; 0 lifts the mute")]
    seconds: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Muted {
    member: i64,
    /// None when lifted.
    until: Option<String>,
}

impl Tool for MuteMember {
    const NAME: &'static str = "mute_member";
    const DESCRIPTION: &'static str =
        "Mutes a member of this group, or lifts a mute; you have to be an admin of the group.";

    type Args = Args;
    type Output = Muted;

    fn guide() -> String {
        "Mutes member ([mention#N]) in this group for seconds from now (0 lifts; requires admin, platform limits apply; not in private chats or on yourself)."
            .to_owned()
    }

    async fn run(context: &Context, args: Args) -> Result<Muted, Failure> {
        mute(context, args).await
    }
}

async fn mute(context: &Context, Args { member, seconds }: Args) -> Result<Muted, Failure> {
    let until = muted(context, member, seconds).await?.map(|until| {
        until
            .with_timezone(&context.services.offset)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    });
    Ok(Muted { member, until })
}

/// Mutes the person `member` in the context's group for `seconds` from now,
/// or lifts their mute with 0: when the mute ends.
pub(super) async fn muted(
    context: &Context,
    member: i64,
    seconds: i64,
) -> Result<Option<DateTime<Utc>>, Failure> {
    // Ask the conversation actor before calling the adapter directly so
    // `/stop` can block autonomous moderation actions.
    if let Some(conversation) = context.poster.as_ref() {
        let allowed = conversation.act_alone().await;
        allowed.map_err(|why| Failure::new("refused", why.to_string()))?;
    }
    let place = &context.place;
    let Some(adapter) = context.services.platforms.get(&place.platform) else {
        return Err(Failure::new("unavailable", "nobody can be muted from here"));
    };
    let refused = |why: &str| Err(Failure::new("refused", why));
    if place.kind == ConversationKind::Direct {
        return refused("there is no muting in a private chat");
    }
    if PrincipalId::new(member) == place.me.principal {
        return refused("you can't mute yourself");
    }
    let mut conn = context.services.db.read().await?;
    let speaker = platform::speaker(&mut conn, place.endpoint, PrincipalId::new(member)).await?;
    drop(conn);
    let Some(speaker) = speaker else {
        return Err(Failure::new(
            "not_found",
            format!("[mention#{member}] hasn't spoken in this group, and can't be muted"),
        ));
    };
    if speaker.identity == place.me.identity {
        return refused("you can't mute yourself");
    }
    let until = if seconds > 0 {
        let after = TimeDelta::try_seconds(seconds);
        let until = after.and_then(|after| Utc::now().checked_add_signed(after));
        Some(until.ok_or_else(|| Failure::new("refused", "no mute is that long"))?)
    } else {
        None
    };
    adapter.mute(place, &speaker, until).await?;
    info!(conversation = %place.conversation, member, seconds, "muted");
    Ok(until)
}
