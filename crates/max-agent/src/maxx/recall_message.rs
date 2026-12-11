//! `recall_message`: recalls a message of the chat.

use max_proto::chat::Chat as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

pub(super) struct RecallMessage;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "the message's number: 123 for #123")]
    id: i64,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Recalled {
    recalled: i64,
}

impl Tool for RecallMessage {
    const NAME: &'static str = "recall_message";
    const DESCRIPTION: &'static str = "Recalls a message of this chat while the platform still lets it: your own, or someone else's when you are an admin of the group.";

    type Args = Args;
    type Output = Recalled;

    fn guide() -> String {
        "Recalls message #id (your own, or others' in a group if admin; platform limits apply). Multi-segment replies are recalled one message at a time."
            .to_owned()
    }

    async fn run(context: &Context, Args { id }: Args) -> Result<Recalled, Failure> {
        let mut bus = context.bus().await?;
        answered(bus.recall(id).await)?;
        Ok(Recalled { recalled: id })
    }
}
