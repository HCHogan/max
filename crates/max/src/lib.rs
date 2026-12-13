//! Max's host: a chat hypervisor. It keeps the ledger of what the chats
//! say, runs the platforms' gateways, runs each sandbox's VM, and serves
//! the guests on `max.sock`: their events, what they do in their chats,
//! their files, and the models and APIs called with the host's keys. It
//! knows nothing of what runs in a VM. See `docs/architecture.md`.

pub mod api;
pub mod config;
pub mod failure;
pub mod fetch;
pub mod host;
pub mod http;
pub mod hub;
pub mod ingest;
pub mod llm;
pub mod post;
pub mod routes;
pub mod scope;
pub mod search;
pub mod source;
pub mod store;
pub mod vm;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use color_eyre::eyre::{Result, WrapErr};
use max_db::{Db, sandboxes};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::Config;
use crate::hub::Hub;
use crate::scope::Scope;
use crate::source::Adapter;
use crate::store::Store;
use crate::vm::Vms;

/// How long what runs has to finish when max stops.
const GRACE: Duration = Duration::from_secs(10);

/// Every route on `max.sock`.
pub fn app(
    hub: &Arc<Hub>,
    models: Arc<llm::Upstreams>,
    apis: Arc<api::Apis>,
    search: Option<Arc<search::Search>>,
    scope: &mut Scope,
) -> Router {
    let stop = scope.token();
    let mut app = routes::router(Arc::clone(hub), stop)
        .merge(llm::router(models, hub.db.clone(), scope))
        .merge(api::router(apis))
        .merge(search::router(search));
    if let Some(vms) = &hub.vms {
        app = app.merge(vm::router(hub.db.clone(), vms.clone(), scope));
    }
    app
}

/// Runs the host with `adapters` until SIGTERM or SIGINT.
///
/// # Errors
///
/// Returns an error if anything it needs can't be read, opened or bound.
pub async fn run(mut config: Config, adapters: Vec<Arc<dyn Adapter>>) -> Result<()> {
    let db = Db::open(&config.database.path)
        .await
        .wrap_err_with(|| format!("opening {}", config.database.path.display()))?;
    let on = {
        let mut conn = db.read().await?;
        let all = sandboxes::all(&mut conn).await?;
        all.into_iter()
            .filter(|sandbox| sandbox.enabled)
            .map(|sandbox| sandbox.id)
            .collect()
    };
    let mut scope = Scope::new();
    let vm = config.vm.take();
    let hub = serve(&config, db, vm, on, &adapters, &mut scope).await?;
    let platforms: Vec<_> = adapters.iter().map(|adapter| adapter.platform()).collect();
    let mut inboxes = ingest::start(&hub, &platforms, &mut scope);
    for adapter in adapters {
        let Some(inbox) = inboxes.remove(&adapter.platform()) else {
            continue;
        };
        scope.spawn(move |stop| async move {
            let platform = adapter.platform();
            if let Err(error) = adapter.listen(inbox, stop).await {
                warn!(
                    ?platform,
                    error = format!("{error:#}"),
                    "a platform's gateway stopped"
                );
            }
        });
    }
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    info!("max is up");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    info!("max is stopping");
    scope.close(GRACE).await;
    hub.db.close().await;
    Ok(())
}

/// Boots a VM of its own, for a sandbox of a database of its own, serves
/// it what max serves and runs `command` in it as root; then shuts it
/// down. Returns what the command printed.
///
/// # Errors
///
/// Returns an error if the VM doesn't boot or the command fails.
pub async fn vm_check(mut config: Config, command: &str) -> Result<String> {
    let Some(mut vm) = config.vm.take() else {
        color_eyre::eyre::bail!("there is no [vm] in the configuration");
    };
    // A slot, a directory and units of its own, apart from the VMs that run.
    vm.slots.drain(..vm.slots.len().saturating_sub(1));
    vm.dir = vm.dir.join("check");
    vm.instances = "check-".to_owned();
    let dir = vm.dir.clone();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("check.db");
    let _ = std::fs::remove_file(&path);
    let db = Db::open(&path).await?;
    let sandbox = sandboxes::create(&mut *db.write().await?).await?;
    config.media.dir = dir.join("media");
    let mut scope = Scope::new();
    let hub = serve(&config, db, Some(vm), vec![sandbox], &[], &mut scope).await?;
    let vms = hub
        .vms
        .clone()
        .unwrap_or_else(|| unreachable!("it was given a [vm]"));
    let ran = async {
        let vm = vms
            .get(sandbox, true)
            .await
            .map_err(|why| color_eyre::eyre::eyre!("{why}"))?;
        vm.run(&["bash", "-c", command]).await
    }
    .await;
    // VMs outlive max; this one doesn't, so the next check boots afresh.
    vms.shut().await;
    scope.close(GRACE).await;
    hub.db.close().await;
    ran
}

/// Puts the hub together, and serves it on `max.sock` when there are VMs.
async fn serve(
    config: &Config,
    db: Db,
    vm: Option<config::Vm>,
    on: Vec<i64>,
    adapters: &[Arc<dyn Adapter>],
    scope: &mut Scope,
) -> Result<Arc<Hub>> {
    let store = Store::open(&config.media.dir).await?;
    let models = Arc::new(llm::Upstreams::new(&config.llm)?);
    let apis = Arc::new(api::Apis::load(&config.api)?);
    let search = match &config.search {
        Some(search) => {
            let keys = match &search.api_key_file {
                Some(file) => config::lines(file)?,
                None => Vec::new(),
            };
            let free = search.free.then_some(search::EXA_FREE);
            Some(Arc::new(search::Search::new(free, search::EXA, keys)?))
        }
        None => None,
    };
    let vms = match vm {
        Some(vm) => Some(Vms::start(vm, on, scope)?),
        None => None,
    };
    let prices = (config.llm.providers.iter())
        .flat_map(|(provider, settings)| {
            (settings.models.iter()).filter_map(move |(model, settings)| {
                Some((format!("{provider}/{model}"), settings.price?))
            })
        })
        .collect();
    let hub = Arc::new(Hub {
        db,
        store,
        fetch: fetch::client(),
        adapters: (adapters.iter())
            .map(|adapter| (adapter.platform(), Arc::clone(adapter)))
            .collect(),
        owners: config.owners()?.into_iter().collect(),
        direct: config.direct()?.into_iter().collect(),
        offset: config.utc_offset,
        models: (models.all.values())
            .map(|upstream| upstream.listed.clone())
            .collect(),
        apis: apis.listed().to_vec(),
        prices,
        vms,
        codes: host::Codes::default(),
        head: watch::Sender::new(0),
        typed: Mutex::new(HashMap::new()),
        mine: Mutex::default(),
    });
    if let Some(vms) = hub.vms.clone() {
        let listener = vm::listen(vms.dir())?;
        let app = app(&hub, models, apis, search, scope);
        let listener = http::Waited::new(listener, vms.whose());
        scope.spawn(move |stop| http::serve(listener, app, stop));
    }
    Ok(hub)
}
