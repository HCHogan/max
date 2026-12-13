//! What runs in a sandbox's VM: the default agent, which runs Max's turns;
//! the classifier (`max-intent`), which wakes Max when the chat may want
//! it; and `maxx`, the commands of the model's shell and of the VM's
//! programs.
//!
//! It knows the host only by the HTTP API at `MAX_URL`, in `max-wire`'s
//! terms: it follows the sandbox's events, keeps them in its own SQLite
//! database under `/work/.max`, and sends what a turn says as any program
//! of the sandbox would.

pub mod agent;
pub mod db;
pub mod host;
pub mod intent;
pub mod item;
pub mod llm;
pub mod media;
pub mod project;
pub mod prompt;
pub mod render;
pub mod run;
pub mod settings;
pub mod shell;
pub mod speak;
pub mod split;
#[cfg(test)]
mod testing;
pub mod tools;
pub mod watchdog;
pub mod web;
