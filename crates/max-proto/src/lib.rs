//! The Varlink interfaces max serves on its bus, where the programs of a
//! conversation reach it: the types of each call, its errors, and the proxy
//! a client in Rust calls it by.
//!
//! The service is in `max` (`vm/bus.rs`). A client that isn't in Rust speaks
//! Varlink itself: a JSON object and a NUL for each message, as
//! `varlinkctl` does. See `docs/design/vm-and-jobs.md`.

pub mod ledger;
