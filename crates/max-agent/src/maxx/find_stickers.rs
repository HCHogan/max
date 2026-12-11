//! `find_stickers`: searches the host's library of stickers.

use max_proto::ledger::TERMS as MOST_TERMS;
use max_proto::media::{Media as _, STICKERS as MOST};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered, keywords};

const DEFAULT: u32 = 5;

pub(super) struct FindStickers;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1),
        description = format!("keywords separated by spaces, at most {MOST_TERMS}, such as “无语 翻白眼 猫”")
    )]
    query: String,
    #[schemars(range(min = 1, max = MOST), description = format!("how many, {DEFAULT} by default"))]
    limit: Option<u32>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Found {
    stickers: Vec<Sticker>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Sticker {
    handle: String,
    description: String,
}

impl Tool for FindStickers {
    const NAME: &'static str = "find_stickers";
    const DESCRIPTION: &'static str = "Finds stickers in the library by keywords in their descriptions: their handles and descriptions. It finds, and doesn't send.";

    type Args = Args;
    type Output = Found;

    fn guide() -> String {
        format!(
            "Searches the cross-chat sticker library by up to {MOST_TERMS} space-separated keywords (keep Chinese terms 2–3 chars, include synonyms like 无语 无奈 翻白眼); limit 1..={MOST} (default {DEFAULT}). Does not send: write a returned handle as [sticker#…] in your reply."
        )
    }

    async fn run(context: &Context, Args { query, limit }: Args) -> Result<Found, Failure> {
        let terms = keywords(Self::NAME, &query)?;
        let terms: Vec<&str> = terms.iter().map(String::as_str).collect();
        let mut bus = context.bus().await?;
        let found = bus.stickers(&terms, limit.unwrap_or(DEFAULT)).await;
        let sticker = |sticker: max_proto::media::Sticker| Sticker {
            handle: format!("sticker#{}.{}", sticker.message, sticker.ordinal),
            description: sticker.description,
        };
        Ok(Found {
            stickers: answered(found)?.stickers.into_iter().map(sticker).collect(),
        })
    }
}
