//! Max's host: the conversation actors that write the ledger, the media
//! workers, the VMs and what their programs reach (the bus and the HTTP
//! service), and the [`adapter::Adapter`] trait implemented by chat
//! platforms. Max's turns are run by the agent in each conversation's VM
//! (`max-agent`), not here. `max-cli` is a thin CLI wrapper around this
//! crate.

/// Build version formatted as UTC date and commit hash (e.g.,
/// `20261123.4999d8f`), injected via `MAX_VERSION` by the Nix flake, or
/// `"dev"` for local Cargo builds.
pub const VERSION: &str = match option_env!("MAX_VERSION") {
    Some(version) => version,
    None => "dev",
};

pub mod adapter;
pub mod bind;
pub mod causes;
pub mod code;
pub mod command;
pub mod config;
pub mod conversation;
pub mod inbound;
pub mod llm;
pub mod media;
pub mod scope;
pub mod search;
pub mod service;
pub mod table;
#[cfg(test)]
pub(crate) mod testing;
pub mod vm;
pub mod worker;
