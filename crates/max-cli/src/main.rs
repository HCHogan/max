//! The `max` binary.
//!
//! - `max run`: runs the host.
//! - `max check-config`: checks a configuration without reading its
//!   secrets, as the NixOS module does when it builds.
//! - `max vm-check`: boots a VM of its own and runs a command in it.
//! - `max migrate-v1`: copies a v1 database into a new v2 one.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use color_eyre::config::{HookBuilder, Theme};
use color_eyre::eyre::{Result, WrapErr, bail};
use max::config::Config;
use max::source::Adapter;
use max_wire::Platform;

mod migrate;

/// How long blocking work may hold the process up once the host stopped.
const SHUTDOWN: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(name = "max", about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Run(Args),
    CheckConfig(Args),
    VmCheck {
        #[command(flatten)]
        args: Args,
        #[arg(long, default_value = "uname -a")]
        command: String,
    },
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

#[derive(clap::Args)]
struct Args {
    #[arg(long)]
    config: PathBuf,
}

fn main() -> Result<()> {
    // No colours where stderr is no terminal, as under journald.
    let theme = if std::io::stderr().is_terminal() {
        Theme::dark()
    } else {
        Theme::new()
    };
    HookBuilder::new().theme(theme).install()?;
    match Cli::parse().command {
        Command::Run(args) => {
            let (config, platforms) = load(&args.config)?;
            logging(&config.log.level)?;
            runtime(async move {
                let mut adapters: Vec<Arc<dyn Adapter>> = Vec::new();
                if let Some(qq) = &platforms.qq {
                    adapters.push(Arc::new(max_qq::Qq::connect(qq).await?));
                }
                if let Some(discord) = &platforms.discord {
                    adapters.push(Arc::new(max_discord::Discord::connect(discord).await?));
                }
                max::run(config, adapters).await
            })
        }
        Command::CheckConfig(args) => load(&args.config).map(drop),
        Command::VmCheck { args, command } => {
            let (config, _) = load(&args.config)?;
            logging(&config.log.level)?;
            let out = runtime(max::vm_check(config, &command))?;
            #[expect(clippy::print_stdout, reason = "the command's report")]
            {
                print!("{out}");
            }
            Ok(())
        }
        Command::MigrateV1 { from, to, owners } => {
            let owners = match owners {
                Some(path) => listed(&path)?,
                None => HashSet::new(),
            };
            let copied = runtime(migrate::migrate(&from, &to, &owners))?;
            #[expect(clippy::print_stdout, reason = "the command's report")]
            {
                println!("{copied:?}");
            }
            Ok(())
        }
    }
}

fn runtime<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let done = runtime.block_on(work);
    // Not dropped: a blocking task that hangs mustn't hold the exit up.
    runtime.shutdown_timeout(SHUTDOWN);
    done
}

#[derive(Debug, Default)]
struct Platforms {
    qq: Option<max_qq::Config>,
    discord: Option<max_discord::Config>,
}

fn load(path: &Path) -> Result<(Config, Platforms)> {
    let config = Config::load(path)?;
    let mut platforms = Platforms::default();
    for (name, section) in &config.platforms {
        let within = || format!("invalid platforms.{name} in {}", path.display());
        let section = toml::Value::Table(section.clone());
        match name.as_str() {
            "qq" => platforms.qq = Some(section.try_into().wrap_err_with(within)?),
            "discord" => platforms.discord = Some(section.try_into().wrap_err_with(within)?),
            _ => bail!("{}: unknown platform {name:?}", path.display()),
        }
    }
    Ok((config, platforms))
}

fn logging(level: &str) -> Result<()> {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let filter: tracing_subscriber::filter::Targets = level
        .parse()
        .wrap_err_with(|| format!("log.level {level:?}"))?;
    let fmt = tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal());
    // journald puts its own time on each line.
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        let fmt = fmt.without_time();
        tracing_subscriber::registry().with(fmt).with(filter).init();
    } else {
        tracing_subscriber::registry().with(fmt).with(filter).init();
    }
    Ok(())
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
