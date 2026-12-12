//! The `max` binary.
//!
//! - `max migrate-v1`: copies a v1 database into a new v2 one.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use color_eyre::eyre::{Result, WrapErr, bail};
use max_wire::Platform;

mod migrate;

#[derive(Parser)]
#[command(name = "max", about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Copy a v1 database into a new, empty v2 database.
    MigrateV1 {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        to: PathBuf,
        /// The bot's owners, one `platform:native_id` per line.
        #[arg(long)]
        owners: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    color_eyre::install()?;
    match Cli::parse().command {
        Command::MigrateV1 { from, to, owners } => {
            let owners = match owners {
                Some(path) => listed(&path)?,
                None => HashSet::new(),
            };
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let copied = runtime.block_on(migrate::migrate(&from, &to, &owners))?;
            #[expect(clippy::print_stdout, reason = "the command's report")]
            {
                println!("{copied:?}");
            }
            Ok(())
        }
    }
}

/// Accounts listed one `platform:native_id` per line; `#` starts a comment.
fn listed(path: &Path) -> Result<HashSet<(Platform, String)>> {
    let text =
        std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))?;
    let mut accounts = HashSet::new();
    for line in text
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
    {
        if line.is_empty() {
            continue;
        }
        let Some((platform, native)) = line.split_once(':') else {
            bail!("{}: {line:?} isn't platform:native_id", path.display());
        };
        let platform = match platform {
            "qq" => Platform::Qq,
            "discord" => Platform::Discord,
            _ => bail!("{}: unknown platform {platform:?}", path.display()),
        };
        accounts.insert((platform, native.to_owned()));
    }
    Ok(accounts)
}
