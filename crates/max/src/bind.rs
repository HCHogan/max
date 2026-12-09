//! One-time `/bind` codes issued in a DM and redeemed in a group on the same
//! platform, which becomes a new conversation.

use max_core::ids::PrincipalId;

use crate::code::Codes;

/// Active `/bind` codes, each with the owner who asked for it; their group
/// account is merged into this principal.
pub type Binds = Codes<PrincipalId>;
