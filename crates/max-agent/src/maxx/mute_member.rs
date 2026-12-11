//! `mute_member`: mutes a member of the group, or lifts a mute.

use chrono::{DateTime, FixedOffset};
use max_proto::ledger::Ledger as _;
use max_proto::members::Members as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

#[derive(Debug)]
pub(super) struct MuteMember;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "the number in [mention#number]")]
    member: i64,
    #[schemars(range(min = 0), description = "seconds to mute for; 0 lifts the mute")]
    seconds: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Muted {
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

    async fn run(context: &Context, Args { member, seconds }: Args) -> Result<Muted, Failure> {
        let mut bus = context.bus().await?;
        let muted = answered(bus.mute(member, seconds).await)?;
        let Some(until) = muted.until_secs else {
            return Ok(Muted {
                member,
                until: None,
            });
        };
        // Said by the chat's clock, as the records' times are.
        let info = answered(bus.info().await)?;
        let offset = FixedOffset::east_opt(info.offset_secs);
        let until = DateTime::from_timestamp(until, 0).zip(offset);
        let until = until.map(|(until, offset)| {
            let local = until.with_timezone(&offset);
            local.format("%Y-%m-%d %H:%M").to_string()
        });
        Ok(Muted { member, until })
    }
}
