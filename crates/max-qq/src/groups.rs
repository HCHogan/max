//! QQ group member muting.
//!
//! Pre-validates constraints that QQ always rejects (private chats, muting
//! owners/admins, durations beyond 30 days), then calls the REST API directly
//! rather than going through the outbound sender. Mutes do not produce timeline
//! rows and are idempotent, so ordering with chat messages is unnecessary.
//! Bot admin permissions are enforced by QQ and surfaced from its API error.

use chrono::{DateTime, FixedOffset, SecondsFormat, TimeDelta, Utc};
use max_core::message::Role;
use max_db::platform::Speaker;
use qqbot::api::{self, Mute, MuteOp, Refusal};

use super::group;
use max::conversation::Place;
use max::service::Failure;

/// Maximum mute duration permitted by QQ.
pub(super) const LONGEST: TimeDelta = TimeDelta::days(30);

pub(super) async fn mute(
    client: &qqbot::Client,
    place: &Place,
    member: &Speaker,
    until: Option<DateTime<Utc>>,
) -> Result<(), Failure> {
    let refused = |why: String| Err(Failure::new("refused", why));
    let Some(group) = group(&place.native_id) else {
        return refused("there is no muting in a private chat".to_owned());
    };
    if matches!(member.role, Some(Role::Owner | Role::Admin)) {
        return refused("QQ doesn't let a bot mute the owner or an admin".to_owned());
    }
    let openid = member.native_user_id.as_str();
    let mute = match until {
        None => Mute {
            op: MuteOp::Del,
            member_openid: openid,
            mute_expire_at: String::new(),
        },
        Some(until) if until - Utc::now() > LONGEST => {
            return refused(format!("QQ mutes for at most {} days", LONGEST.num_days()));
        }
        Some(until) => {
            // QQ distinguishes creating a new mute (`Add`) from extending an active one (`Update`).
            let muted = client.muted(group).await.map_err(|e| not_muted(&e))?;
            let running = muted.iter().any(|muted| muted.member_openid == openid);
            Mute {
                op: if running { MuteOp::Update } else { MuteOp::Add },
                member_openid: openid,
                mute_expire_at: until
                    .with_timezone(&qq_time())
                    .to_rfc3339_opts(SecondsFormat::Secs, false),
            }
        }
    };
    client.mute(group, &mute).await.map_err(|e| not_muted(&e))
}

/// Fixed UTC+08:00 offset expected by QQ's mute expiration timestamps.
fn qq_time() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("+08:00 is in range")
}

/// Converts a QQ API error into a user-facing mute [`Failure`].
fn not_muted(error: &api::Error) -> Failure {
    let why = match (error.refusal(), error) {
        (Some(Refusal::NotAnAdmin), _) => {
            "QQ says the bot isn't an admin of the group (40011030), so it can't mute".to_owned()
        }
        (_, api::Error::Api { code, message, .. }) => format!("QQ refused: {code} {message}"),
        (_, error) => {
            format!("it isn't known whether QQ did it; doing it again does no harm: {error}")
        }
    };
    Failure::new("not_muted", why)
}
