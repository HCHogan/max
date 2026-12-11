//! `max-intent`: the classifier of the conversation whose VM it runs in.

use max_agent::Program;

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    max_agent::main(Program::Judge).await
}
