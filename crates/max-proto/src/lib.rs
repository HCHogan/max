//! The Varlink interfaces max serves on its bus, where the programs of a
//! conversation reach it: the types of each call, its errors, and the proxy
//! a client in Rust calls it by. Beside them, what `/llm` tells an agent of
//! the models ([`llm`]), and the one interface that isn't max's: what a
//! conversation's programs ask its agent, in the VM ([`agent`]).
//!
//! max's service is in `max` (`vm/bus.rs`). A client that isn't in Rust speaks
//! Varlink itself: a JSON object and a NUL for each message, as
//! `varlinkctl` does. See `docs/design/vm-and-jobs.md`.

use serde::{Deserialize, Serialize};
use zlink::idl;
use zlink::introspect::Type;

pub mod agent;
pub mod chat;
pub mod ledger;
pub mod llm;
pub mod media;
pub mod members;
pub mod turn;
pub mod web;

/// A value as `max-core` has it, which an interface describes as an object
/// without saying what is in it: its shape is `max-core`'s to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Opaque<T>(pub T);

impl<T> Type for Opaque<T> {
    const TYPE: &'static idl::Type<'static> = &idl::Type::ForeignObject;
}
