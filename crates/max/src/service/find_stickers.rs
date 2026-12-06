//! `find_stickers`: the stickers whose captions have the keywords the
//! program asks for, by their handles; the reply sends one by writing its
//! handle. See "Sending images".

use max_core::item::Image;
use max_core::message::MediaKind;
use max_db::stickers;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::keywords::{self, MOST_TERMS};
use super::tool::Tool;
use super::{Context, Failure};

const DEFAULT: u8 = 5;
const MOST: u8 = 10;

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
    limit: Option<u8>,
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
        let terms = keywords::terms(Self::NAME, &query)?;
        let patterns: Vec<String> = terms.iter().map(|term| keywords::pattern(term)).collect();
        let limit = limit.unwrap_or(DEFAULT);
        let mut conn = context.services.pool.acquire().await?;
        let found = stickers::matching(&mut conn, &patterns, limit).await?;
        let stickers = found
            .into_iter()
            .map(|sticker| {
                let image = Image {
                    kind: MediaKind::Sticker,
                    message: sticker.message,
                    ordinal: sticker.ordinal,
                };
                Sticker {
                    handle: image.handle(),
                    description: sticker.caption,
                }
            })
            .collect();
        Ok(Found { stickers })
    }
}
