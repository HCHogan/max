//! `io.maxx.Media`: what the host keeps of pictures besides the rows they
//! came in.
//!
//! A file's bytes go and come by HTTP (`/media`); what a row's picture is
//! described as is in the row. This is the library that isn't a
//! conversation's: the stickers the host has seen, anywhere.

use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Media";

/// The most stickers one call answers with.
pub const STICKERS: u32 = 10;

/// A sticker of the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Sticker {
    /// The latest row that sent it, and its place among that row's media,
    /// from 0: what a draft sends it again by.
    pub message: i64,
    pub ordinal: u32,
    /// What it is described as.
    pub description: String,
}

/// Some stickers: those with the most of the terms first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Stickers {
    pub stickers: Vec<Sticker>,
}

/// Why a call wasn't answered.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Media")]
pub enum Refused {
    /// The caller isn't a program of a conversation: max knows no VM it
    /// called from.
    NoConversation,
    /// The conversation didn't answer, or stopped.
    Unavailable,
    /// The library couldn't be read.
    Failed,
    /// What was asked for is not something the library is searched by: no
    /// term, too many, or one too long (as `io.maxx.Ledger`'s `Search`
    /// takes them).
    Invalid,
}

/// The calls of `io.maxx.Media`.
#[proxy("io.maxx.Media")]
pub trait Media {
    /// The stickers whose descriptions have any of `terms`, without regard
    /// to case: `count` of them, [`STICKERS`] at most.
    async fn stickers(
        &mut self,
        terms: &[&str],
        count: u32,
    ) -> zlink::Result<Result<Stickers, Refused>>;
}
