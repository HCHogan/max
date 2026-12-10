//! CLI entry point for Max.
//!
//! - `max run`: starts the bot server.
//! - `max check-config`: validates a configuration file's schema without
//!   reading secret files (used by the NixOS module at build time).
//! - `max vm-check`: boots a VM and runs end-to-end tool checks (see `vm_check`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use color_eyre::config::{HookBuilder, Theme};
use color_eyre::eyre::{Result, WrapErr, bail};
use max_core::ids::{ConversationId, PrincipalId};
use max_db::Db;
use max_db::platform;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use max::adapter::{self, Adapter, Adapters};
use max::config::{self, Config};
use max::conversation::Shared;
use max::llm::Models;
use max::media::caption::Captioner;
use max::media::download::Download;
use max::media::fetch;
use max::media::pictures::Pictures;
use max::media::store::Store;
use max::scope::Scope;
use max::search::{self, Search};
use max::service;
use max::table::{self, Me, Table};
use max::vm::{Reached, Vms};
use max::worker::Rows;
use max_core::message::Platform;
use max_discord::Discord;
use max_qq::Qq;

mod vm_check;

use self::vm_check::vm_check;

// Ordered shutdown budget within systemd's 75s TimeoutStopSec:
// 5s intake + 30s conversations + 20s senders + 10s runtime shutdown.
// The middle two stages include a 5s outer scope buffer beyond their inner grace periods.
/// Grace period for platform gateways to stop listening and save session state.
const INTAKE_GRACE: Duration = Duration::from_secs(5);
/// Grace period for an in-flight conversation turn before interrupting it.
const STOP_GRACE: Duration = Duration::from_secs(20);
/// Grace period for the conversation table to stop all active conversations.
const CONVERSATIONS_GRACE: Duration = Duration::from_secs(25);
/// Grace period for platform senders to flush and record queued outbound messages.
const DRAIN: Duration = Duration::from_secs(15);
/// Timeout for remaining blocking tasks during Tokio runtime shutdown.
const SHUTDOWN: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(name = "max", version = max::VERSION, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the bot server.
    Run(Args),
    /// Validate a config file without reading secret files.
    CheckConfig(Args),
    /// Boot a VM on the last slot and run end-to-end tool checks.
    VmCheck {
        #[command(flatten)]
        args: Args,
        #[arg(long, default_value = "uname -a")]
        command: String,
    },
}

#[derive(clap::Args)]
struct Args {
    /// Path to the config file.
    #[arg(long)]
    config: PathBuf,
}

fn main() -> Result<()> {
    // Disable ANSI color codes when stderr is not a TTY (e.g., journald).
    let theme = if std::io::stderr().is_terminal() {
        Theme::dark()
    } else {
        Theme::new()
    };
    HookBuilder::new().theme(theme).install()?;
    match Cli::parse().command {
        Command::CheckConfig(args) => load(&args.config).map(drop),
        Command::Run(args) => run(&args.config),
        Command::VmCheck { args, command } => vm_check(&args.config, command),
    }
}

fn run(path: &Path) -> Result<()> {
    let (config, platforms) = load(path)?;
    logging(config.log.level);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let served = runtime.block_on(serve(config, platforms));
    // Use shutdown_timeout instead of drop so hung blocking tasks cannot stall exit indefinitely.
    runtime.shutdown_timeout(SHUTDOWN);
    served
}

/// Deserialized per-platform configuration sections.
#[derive(Debug, Default)]
struct Platforms {
    qq: Option<max_qq::Config>,
    discord: Option<max_discord::Config>,
}

impl Platforms {
    fn platforms(&self) -> Vec<Platform> {
        let qq = self.qq.iter().map(|_| Platform::Qq);
        let discord = self.discord.iter().map(|_| Platform::Discord);
        qq.chain(discord).collect()
    }
}

/// Loads and validates the configuration file and its platform sections
/// without reading referenced secret files.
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

fn logging(level: config::Level) {
    let journal = std::env::var_os("JOURNAL_STREAM").is_some();
    let logs = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(std::io::stdout().is_terminal());
    // Omit timestamps under journald, which prepends its own.
    if journal {
        logs.without_time().init();
    } else {
        logs.init();
    }
}

async fn serve(config: Config, platforms: Platforms) -> Result<()> {
    let running = start(config, platforms).await?;
    info!(version = max::VERSION, "serving");
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = terminate.recv() => {}
        interrupted = tokio::signal::ctrl_c() => interrupted?,
        () = running.failed.cancelled() => {}
    }
    info!("stopping");
    running.stop().await
}

/// Live handles for a running server, owned so [`Running::stop`] can shut
/// them down in dependency order.
struct Running {
    db: Db,
    /// Shared conversation state; dropping it closes outbound channels so senders drain.
    shared: Arc<Shared>,
    intake: Scope,
    conversations: Scope,
    senders: Scope,
    workers: Scope,
    services: Scope,
    /// Cancelled if any platform adapter terminates permanently, triggering server exit with an error.
    failed: CancellationToken,
}

/// Opens the database, applying its migrations, and closes any turns left
/// unfinished by a prior crash.
async fn database(path: &Path) -> Result<Db> {
    let db = Db::open(path)
        .await
        .wrap_err_with(|| format!("failed to open the database {}", path.display()))?;
    info!("database open, migrations applied");
    table::close_unfinished(&db).await?;
    Ok(db)
}

/// Handles exposed by the derived-data background workers.
struct Derived {
    /// Broadcast channel for committed rows consumed by derived-data workers.
    rows: Rows,
    pictures: Option<Arc<Pictures>>,
}

/// Starts configured derived-data workers: media downloads when a media
/// directory is set, and image captioning when a caption model is configured.
async fn derived(
    config: &Config,
    db: &Db,
    models: &Models,
    workers: &mut Scope,
) -> Result<Derived> {
    let mut rows = Rows::default();
    let pictures = match &config.media {
        Some(media) => {
            let store = Arc::new(
                Store::open(&media.dir)
                    .await
                    .wrap_err("failed to open media store")?,
            );
            let pictures = Arc::new(Pictures {
                db: db.clone(),
                store: Arc::clone(&store),
            });
            let captions = match models.caption().transpose()? {
                Some(chosen) => {
                    let captioner = Captioner {
                        db: db.clone(),
                        chosen,
                        pictures: Arc::clone(&pictures),
                    };
                    let (tx, rx) = mpsc::unbounded_channel();
                    workers.spawn(move |stop| captioner.run(rx, stop));
                    Some(tx)
                }
                None => {
                    info!("no caption model: pictures aren't captioned");
                    None
                }
            };
            let download = Download {
                db: db.clone(),
                http: fetch::client()?,
                store,
                captions,
            };
            let rows = rows.subscribe();
            workers.spawn(move |stop| download.run(rows, stop));
            Some(pictures)
        }
        None => {
            info!("no media directory: media aren't downloaded, and models see no pictures");
            None
        }
    };
    Ok(Derived { rows, pictures })
}

/// Initializes all subsystems in dependency order and spawns background tasks.
async fn start(config: Config, on: Platforms) -> Result<Running> {
    let models = Arc::new(Models::new(&config.llm)?);
    let db = database(&config.database.path).await?;
    let owners = owners(&db, &config, &on.platforms()).await?;
    // Who may open a direct chat: the owners and the configuration's list.
    let direct: HashSet<(Platform, String)> = config
        .owners(&on.platforms())?
        .into_iter()
        .chain(config.direct(&on.platforms())?)
        .map(|listed| (listed.platform, listed.native_id))
        .collect();

    let mut workers = Scope::new();
    let Derived { rows, pictures } = derived(&config, &db, &models, &mut workers).await?;
    let search = match &config.search {
        Some(search) => {
            let free = search.free.then_some(search::EXA_FREE);
            Some(Arc::new(Search::new(
                free,
                search::EXA,
                search.api_keys()?,
            )?))
        }
        None => {
            info!("no search: web_search says so");
            None
        }
    };
    let mut services = Scope::new();
    let vm_dir = config.vm.as_ref().map(|vm| vm.dir.clone());
    let guests: HashSet<ConversationId> = config
        .vm
        .iter()
        .flat_map(|vm| vm.agents.iter().copied().map(ConversationId::new))
        .collect();
    if !guests.is_empty() {
        info!(conversations = ?guests, "the turns of these are their VM's agent's");
    }
    // Channel for VM-originated signals (tool calls, wakes, subscriptions) to conversations.
    let (signals, signals_rx) = mpsc::unbounded_channel();
    // Host-proxied external APIs and LLM upstreams exposed to guest VMs and background agents.
    let apis = Arc::new(service::api::Apis::load(&config.api)?);
    let agents = Arc::new(models.upstreams()?);
    if agents.job.is_none() {
        info!("no model for background agents: fx in a VM has none of max's");
    }
    // Outbound media attachments are read from the content store, where a
    // guest's tools put the files they send.
    let store = pictures
        .as_ref()
        .map(|pictures| Arc::clone(&pictures.store));
    let turns = service::Turns::default();
    let reached = Reached {
        db: db.clone(),
        agents,
        apis,
        store: store.clone(),
        turns: turns.clone(),
    };
    let vms = match config.vm {
        Some(vm) => Some(Vms::start(vm, &mut services, signals, reached)?),
        None => {
            info!("no VMs: the tools can't run");
            None
        }
    };
    let mut platforms = Adapters::new();
    if let Some(qq) = &on.qq {
        let qq = Qq::connect(qq, db.clone(), store.clone());
        let qq = qq.await.wrap_err("failed to verify QQ credentials")?;
        platforms.insert(qq.platform(), Arc::new(qq));
    }
    if let Some(discord) = &on.discord {
        let discord = Discord::connect(
            discord,
            db.clone(),
            store.clone(),
            models.references(),
            models.default_model().to_string(),
            config.utc_offset,
        );
        let discord = discord.await.wrap_err("failed to verify Discord token")?;
        platforms.insert(discord.platform(), Arc::new(discord));
    }
    let tools = Arc::new(service::Services {
        db: db.clone(),
        offset: config.utc_offset,
        search,
        store,
        turns,
        platforms: platforms.clone(),
    });
    let mut outbound = HashMap::new();
    let mut outbound_rx = HashMap::new();
    for &platform in platforms.keys() {
        let (tx, rx) = mpsc::unbounded_channel();
        outbound.insert(platform, tx);
        outbound_rx.insert(platform, rx);
    }
    let shared = Arc::new(Shared {
        services: tools,
        models,
        outbound,
        stop_grace: STOP_GRACE,
        owners,
        direct,
        binds: Arc::default(),
        links: Arc::default(),
        rows,
        vms,
        guests,
        vm_dir,
        pictures,
        started: tokio::time::Instant::now(),
        limits: config.limits,
    });
    let (intake_tx, intake_rx) = mpsc::unbounded_channel();
    let mut me = HashMap::new();
    let mut intake = Scope::new();
    let mut senders = Scope::new();
    let failed = CancellationToken::new();
    for (platform, adapter) in platforms {
        let bot = adapter.me();
        let mut conn = db.write().await?;
        let account = platform::account(&mut conn, platform, &bot.id, &bot.name).await?;
        drop(conn);
        info!(%platform, bot = %bot.name, "on a platform");
        let name = bot.name.clone();
        me.insert(platform, Me { account, name });
        let unconfirmed = adapter::recover(&db, platform).await?;
        if unconfirmed > 0 {
            info!(%platform, unconfirmed, "messages the last run never heard back about");
        }
        if let Some(outbound_rx) = outbound_rx.remove(&platform) {
            senders.spawn(|_| adapter.send(outbound_rx, DRAIN));
        }
        let (intake_tx, failed) = (intake_tx.clone(), failed.clone());
        intake.spawn(move |stop| async move {
            if let Err(error) = adapter.listen(intake_tx, stop).await {
                error!(%platform, %error, "stopped listening to a platform");
                failed.cancel();
            }
        });
    }
    drop(intake_tx);
    let mut conversations = Scope::new();
    let table = Table::new(Arc::clone(&shared), me);
    conversations.spawn(move |_| table.run(intake_rx, signals_rx, CONVERSATIONS_GRACE));
    Ok(Running {
        db,
        shared,
        intake,
        conversations,
        senders,
        workers,
        services,
        failed,
    })
}

impl Running {
    /// Shuts down all subsystems in order (see `docs/architecture.md`).
    /// Returns an error if any platform adapter disconnected permanently.
    async fn stop(self) -> Result<()> {
        // Stop accepting new VM requests first; subsequent guest calls block on the socket until restart.
        if let Some(vms) = &self.shared.vms {
            vms.stop_listening();
        }
        self.intake.close(INTAKE_GRACE).await;
        // Closing intake causes the conversation table to stop all active conversations.
        self.conversations
            .close(CONVERSATIONS_GRACE + Duration::from_secs(5))
            .await;
        // Drop shared state to close outbound channel senders so platform senders can drain.
        drop(self.shared);
        self.senders.close(DRAIN + Duration::from_secs(5)).await;
        // Abort derived-data workers; unfinished work is retried or dropped on next startup.
        self.workers.close(Duration::ZERO).await;
        // Leave guest VMs and their jobs running so the next Max process reattaches to them.
        self.services.close(Duration::ZERO).await;
        self.db.close().await;
        if self.failed.is_cancelled() {
            bail!("platform connection closed permanently");
        }
        Ok(())
    }
}

/// Resolves configured owner accounts to principal IDs with full command privileges.
async fn owners(db: &Db, config: &Config, on: &[Platform]) -> Result<BTreeSet<PrincipalId>> {
    let mut conn = db.write().await?;
    let mut owners = BTreeSet::new();
    for config::Listed {
        platform,
        native_id,
    } in config.owners(on)?
    {
        // Placeholder display name until the owner first sends a message.
        let account = platform::account(&mut conn, platform, &native_id, "主人").await?;
        owners.insert(account.principal);
    }
    info!(owners = owners.len(), "owners");
    Ok(owners)
}
