//! One-time `/bind` codes issued in a DM (for an existing or new conversation)
//! and redeemed in a group on the same platform.

use max_core::ids::{ConversationId, PrincipalId};

use crate::code::Codes;

/// Target conversation and owner associated with a pending `/bind` code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pending {
    /// Target conversation, or `None` to create a new conversation.
    pub conversation: Option<ConversationId>,
    /// Owner who requested the code; their group account is merged into this principal.
    pub owner: PrincipalId,
}

/// Active `/bind` codes.
pub type Binds = Codes<Pending>;
