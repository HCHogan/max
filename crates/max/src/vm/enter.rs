//! Cross-VM SSH tunneling on `/connect/{to}` of the guest-facing HTTP service.
//!
//! A guest's `maxx connect` `ProxyCommand` sends an HTTP `Upgrade: ssh`
//! request to `/connect/<id>`. Max checks for a link from the caller's
//! sandbox to the target's, and proxies bytes
//! bidirectionally between the upgraded HTTP connection and the target's
//! `sshd`. A tunnel lasts until either side closes or Max shuts down;
//! removing the link does not sever existing connections. See
//! `docs/design/vm-and-jobs.md`.

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use max_db::{Db, links};
use max_wire::SandboxId;
use tokio::net::UnixStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::Vms;
use crate::failure::Failure;
use crate::http::Calling;
use crate::scope::Scope;

#[derive(Clone)]
struct Enter {
    db: Db,
    vms: Vms,
    joins: UnboundedSender<Join>,
}

/// Builds the `/connect/{to}` router, sending upgraded tunnels to `joins`.
fn routes(db: Db, vms: Vms, joins: UnboundedSender<Join>) -> Router {
    Router::new()
        .route("/connect/{to}", get(connect))
        .with_state(Enter { db, vms, joins })
}

impl Enter {
    /// Returns whether `from` is linked to `to`.
    async fn linked(&self, from: SandboxId, to: SandboxId) -> sqlx::Result<bool> {
        let mut conn = self.db.read().await?;
        links::linked(&mut conn, from, to).await
    }
}

/// Validates the link, upgrades the calling VM's connection, and hands off a
/// tunnel to `to`'s `sshd`.
async fn connect(
    State(enter): State<Enter>,
    Calling(from): Calling,
    Path(to): Path<String>,
    mut request: Request,
) -> Response {
    let Ok(to) = to.parse::<SandboxId>() else {
        return Failure::bad("which sandbox: /connect/9").into_response();
    };
    if !upgrading(request.headers()) {
        let how = "it is an upgrade: Connection: upgrade, Upgrade: ssh";
        return Failure::bad(how).into_response();
    }
    match enter.linked(from, to).await {
        Ok(true) => {}
        Ok(false) => {
            return Failure::forbidden(format!("no link from c#{from} to c#{to}")).into_response();
        }
        Err(error) => return Failure::from(error).into_response(),
    }
    let vm = match enter.vms.get(to, false).await {
        Ok(vm) => vm,
        Err(why) => {
            let code = max_wire::ErrorCode::Unavailable;
            return Failure::new(code, why.to_string()).into_response();
        }
    };
    let sshd = match vm.sshd().await {
        Ok(sshd) => sshd,
        Err(error) => {
            warn!(%from, %to, %error, "a guest's sshd didn't answer for another VM");
            return Failure::upstream("its sshd didn't answer").into_response();
        }
    };
    let join = Join {
        upgrade: hyper::upgrade::on(&mut request),
        sshd,
    };
    if enter.joins.send(join).is_err() {
        let code = max_wire::ErrorCode::Unavailable;
        return Failure::new(code, "max is stopping").into_response();
    }
    info!(%from, %to, "a VM enters another's");
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "ssh")
        .body(Body::empty())
        .expect("a response with its headers")
}

/// Returns whether the request headers ask for an HTTP upgrade to `ssh`.
fn upgrading(headers: &HeaderMap) -> bool {
    let said = |name, word: &str| {
        headers.get_all(name).iter().any(|value| {
            value.to_str().is_ok_and(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(word))
            })
        })
    };
    said(header::CONNECTION, "upgrade") && said(header::UPGRADE, "ssh")
}

/// Pending upgraded connection to proxy to the target VM's `sshd`.
pub(super) struct Join {
    upgrade: OnUpgrade,
    sshd: UnixStream,
}

impl Join {
    async fn run(self) {
        let Self { upgrade, mut sshd } = self;
        if let Ok(upgraded) = upgrade.await {
            let mut guest = TokioIo::new(upgraded);
            let _ = tokio::io::copy_bidirectional(&mut guest, &mut sshd).await;
        }
    }
}

/// The `/connect/{to}` route, whose tunnels run in `scope`.
pub fn router(db: Db, vms: Vms, scope: &mut Scope) -> Router {
    let (joins, joining) = tokio::sync::mpsc::unbounded_channel();
    scope.spawn(move |stop| join(joining, stop));
    routes(db, vms, joins)
}

/// Runs the tunnels that come by `joins` until it closes or `stop`.
async fn join(mut joins: UnboundedReceiver<Join>, stop: CancellationToken) {
    let mut running = JoinSet::new();
    loop {
        tokio::select! {
            join = joins.recv() => match join {
                Some(join) => {
                    running.spawn(join.run());
                }
                None => break,
            },
            Some(_) = running.join_next() => {}
            () = stop.cancelled() => break,
        }
    }
}
