//! Strongly typed database and protocol identifiers.
//!
//! Database identifiers wrap `i64` to match PostgreSQL `bigint` columns.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! ids {
    ($($(#[$doc:meta])* $name:ident($inner:ty);)*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name($inner);

        impl $name {
            /// Wraps a raw database identifier.
            #[must_use]
            pub const fn new(id: $inner) -> Self {
                Self(id)
            }

            /// Returns the raw database identifier.
            #[must_use]
            pub const fn get(self) -> $inner {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    )*};
}

ids! {
    /// A message row in the ledger. Within a conversation, IDs increase in
    /// the order the conversation actor committed them.
    MessageId(i64);
    /// A conversation timeline shared across any number of chat endpoints.
    ConversationId(i64);
    /// A platform-specific chat endpoint belonging to a conversation.
    EndpointId(i64);
    /// A person. The model addresses principals rather than platform accounts.
    PrincipalId(i64);
    /// A platform-specific user account. Stored in the ledger and mapped to a
    /// principal during rendering.
    IdentityId(i64);
    /// A single turn of the core state machine, from trigger to completion.
    TurnId(i64);
}

/// Opaque provider-assigned identifier for a tool call.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallId(String);

impl CallId {
    /// Creates a `CallId` from a provider-assigned string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the underlying string identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
