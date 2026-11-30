//! Muting, as Discord's timeout: what Discord would refuse anyway is
//! refused here, with the reason, and the rest is asked of Discord straight
//! away, not through the sender. A mute leaves no row on the timeline, and
//! doing one twice does no harm. Whether Max may time people out isn't
//! asked: Discord's refusal comes back in words.

use chrono::{DateTime, TimeDelta, Utc};
use max_core::message::Role;
use max_db::platform::Speaker;
use twilight_model::util::Timestamp;

use crate::Chat;
use crate::send::{Error, MISSING_PERMISSIONS, error};
use max::conversation::Place;
use max::service::Failure;

/// Discord's longest timeout.
pub(super) const LONGEST: TimeDelta = TimeDelta::days(28);

pub(super) async fn mute(
    client: &twilight_http::Client,
    place: &Place,
    member: &Speaker,
    until: Option<DateTime<Utc>>,
) -> Result<(), Failure> {
    let refused = |why: String| Err(Failure::new("refused", why));
    let Some(Chat::Channel { guild, .. }) = Chat::parse(&place.native_id) else {
        return refused("there is no muting in a private chat".to_owned());
    };
    if matches!(member.role, Some(Role::Owner | Role::Admin)) {
        return refused(
            "Discord doesn't let a bot time out the server's owner or an admin".to_owned(),
        );
    }
    if until.is_some_and(|until| until - Utc::now() > LONGEST) {
        return refused(format!(
            "Discord times out for at most {} days",
            LONGEST.num_days()
        ));
    }
    let Ok(user) = member.native_user_id.parse() else {
        return refused("not a Discord user".to_owned());
    };
    let until = match until {
        Some(until) => match Timestamp::from_secs(until.timestamp()) {
            Ok(until) => Some(until),
            Err(e) => return refused(e.to_string()),
        },
        None => None,
    };
    client
        .update_guild_member(guild, user)
        .communication_disabled_until(until)
        .await
        .map(|_| ())
        .map_err(|e| not_muted(&error(&e)))
}

/// What Discord's refusal, or its silence, tells Max.
fn not_muted(error: &Error) -> Failure {
    let why = match error {
        Error::Refused {
            code: MISSING_PERMISSIONS,
            ..
        } => "Discord says Max lacks a permission (50013): timing someone out needs Moderate Members, and a role above theirs".to_owned(),
        Error::Refused { .. } | Error::Unsent(_) => error.to_string(),
        Error::Lost(_) => {
            format!("it isn't known whether Discord did it; doing it again does no harm: {error}")
        }
    };
    Failure::new("not_muted", why)
}
