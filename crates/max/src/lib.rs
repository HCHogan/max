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
pub mod quote;
pub mod routes;
pub mod scope;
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
    scope: &mut Scope,
) -> Router {
    let stop = scope.token();
    let mut app = routes::router(Arc::clone(hub), stop)
        .merge(llm::router(models, hub.db.clone(), scope))
        .merge(api::router(apis));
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
    std::fs::create_dir_all(&vm.dir)?;
    let path = vm.dir.join("check.db");
    let _ = std::fs::remove_file(&path);
    let db = Db::open(&path).await?;
    let sandbox = sandboxes::create(&mut *db.write().await?).await?;
    config.media.dir = vm.dir.join("media");
    let mut scope = Scope::new();
    let vm = Arc::new(vm);
    let (hub, models, apis) = make_hub(&config, db, None, &[]).await?;
    let listener = vm::listen(&vm.dir)?;
    let app = app(&hub, models, apis, &mut scope);
    let listener = http::Waited::new(listener, vm::whose(Arc::clone(&vm)));
    scope.spawn(move |stop| http::serve(listener, app, stop));
    let ran = vm::check(&vm, sandbox, command).await;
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
    let vms = match vm {
        Some(vm) => Some(Vms::start(vm, on, scope)?),
        None => None,
    };
    let (hub, models, apis) = make_hub(config, db, vms, adapters).await?;
    if let Some(vms) = hub.vms.clone() {
        let listener = vm::listen(vms.dir())?;
        let app = app(&hub, models, apis, scope);
        let listener = http::Waited::new(listener, vms.whose());
        scope.spawn(move |stop| http::serve(listener, app, stop));
    }
    Ok(hub)
}

async fn make_hub(
    config: &Config,
    db: Db,
    vms: Option<Vms>,
    adapters: &[Arc<dyn Adapter>],
) -> Result<(Arc<Hub>, Arc<llm::Upstreams>, Arc<api::Apis>)> {
    let store = Store::open(&config.media.dir).await?;
    let models = Arc::new(llm::Upstreams::new(&config.llm)?);
    let apis = Arc::new(api::Apis::load(&config.api)?);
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
        job: config.llm.job.as_ref().map(|job| max_wire::JobModel {
            model: job.model.clone(),
            effort: job.effort.clone(),
        }),
        apis: apis.listed().to_vec(),
        prices,
        vms,
        codes: host::Codes::default(),
        head: watch::Sender::new(0),
        typed: Mutex::new(HashMap::new()),
        mine: Mutex::default(),
    });
    Ok((hub, models, apis))
}
