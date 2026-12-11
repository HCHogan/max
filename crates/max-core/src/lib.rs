//! Pure domain logic for Max: message types, prompt rendering, response
//! segmentation, core and intent state machines, and request construction.
//!
//! This crate performs no I/O and does not read the system clock. Allowed
//! dependencies are restricted to `serde`, `serde_json`, `thiserror`, and
//! `chrono` (without its `clock` feature), enforced by the flake's
//! `max-core-deps` check.

pub mod command;
pub mod ids;
pub mod intent;
pub mod item;
pub mod limits;
pub mod message;
pub mod names;
pub mod notice;
pub mod project;
pub mod prompt;
pub mod recall;
pub mod render;
pub mod run;
pub mod segment;
pub mod tools;
