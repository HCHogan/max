//! `max-call`: one tool call, run as the agent runs a turn's.
//!
//! `max-call <tool> <arguments>` takes the tool's name and its arguments
//! as JSON, as a model gives them, and prints what the model would be
//! shown, as JSON. It is how `max vm-check` checks a guest's calls, and a
//! call can be tried by hand with it. `MAX_VIDEO=1` has it take videos.

use std::io::Write;
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(tool), Some(arguments), None) = (args.next(), args.next(), args.next()) else {
        let _ = writeln!(
            std::io::stderr(),
            "usage: max-call <tool> <arguments as JSON>"
        );
        return ExitCode::from(2);
    };
    match max_agent::call(&tool, &arguments).await {
        Ok(output) => match writeln!(std::io::stdout(), "{output}") {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "{error:#}");
            ExitCode::FAILURE
        }
    }
}
