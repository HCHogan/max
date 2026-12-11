//! Muting or unmuting a group member via the platform adapter, for
//! `io.maxx.Members.Mute`. See `docs/design/platforms.md`.
//!
//! Rejects private chats, self-mutes, and unknown speakers before delegating
//! platform-specific checks and execution to the adapter. Mutes are logged
//! rather than recorded as ledger rows.

use chrono::{DateTime, TimeDelta, Utc};
use max_core::ids::PrincipalId;
use max_db::platform::{self, ConversationKind};
use tracing::info;

use super::{Context, Failure};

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
