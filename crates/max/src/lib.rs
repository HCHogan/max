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
pub async fn run(config: Config, adapters: Vec<Arc<dyn Adapter>>) -> Result<()> {
    let db = Db::open(&config.database.path)
        .await
        .wrap_err_with(|| format!("opening {}", config.database.path.display()))?;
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
    let owners = config.owners()?.into_iter().collect();
    let direct = config.direct()?.into_iter().collect();
    let mut scope = Scope::new();
    let on: Vec<i64> = {
        let mut conn = db.read().await?;
        let all = sandboxes::all(&mut conn).await?;
        all.into_iter()
            .filter(|sandbox| sandbox.enabled)
            .map(|sandbox| sandbox.id)
            .collect()
    };
    let vms = match config.vm {
        Some(vm) => Some(Vms::start(vm, on, &mut scope)?),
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
        adapters: adapters
            .iter()
            .map(|adapter| (adapter.platform(), Arc::clone(adapter)))
            .collect(),
        owners,
        direct,
        offset: config.utc_offset,
        models: models
            .all
            .values()
            .map(|upstream| upstream.listed.clone())
            .collect(),
        apis: apis.listed().to_vec(),
        prices,
        vms,
        codes: host::Codes::default(),
        head: watch::Sender::new(0),
        typed: Mutex::new(HashMap::new()),
    });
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
    if let Some(vms) = hub.vms.clone() {
        let listener = vm::listen(vms.dir())?;
        let app = app(&hub, models, apis, search, &mut scope);
        let listener = http::Waited::new(listener, vms.whose());
        scope.spawn(move |stop| http::serve(listener, app, stop));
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
