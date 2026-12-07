//! QQ WebSocket gateway intake loop.
//!
//! Forwards parsed messages to the conversation table and persists the gateway
//! session on shutdown so the next startup can resume and replay missed events.
//! See `docs/design/platforms.md`.

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::message::Platform;
use max_db::PgPool;
use max_db::platform::{self, GatewaySession};
use qqbot::gateway::{GROUP_AND_C2C, Session};
use qqbot::{Dispatch, Event};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::inbound::inbound;
use max::inbound::Inbound;

/// Runs the QQ gateway loop until `stop` is cancelled or QQ terminates the
/// connection permanently.
///
/// # Errors
///
/// Returns an error if QQ closes the gateway permanently or if loading/saving
/// the gateway session in Postgres fails.
pub async fn listen(
    client: &qqbot::Client,
    pool: &PgPool,
    table: &UnboundedSender<Inbound>,
    stop: CancellationToken,
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let saved = platform::gateway_session(&mut conn, Platform::Qq).await?;
    drop(conn);
    let mut session = match saved {
        Some(saved) => {
            info!(
                seq = saved.seq,
                "resuming the QQ gateway session saved at the last stop"
            );
            Session::resuming(GROUP_AND_C2C, saved.session_id, saved.seq)
        }
        None => Session::new(GROUP_AND_C2C),
    };
    let (events, mut received) = mpsc::unbounded_channel();
    let ended = {
        let gateway = qqbot::run(client, &mut session, events);
        tokio::pin!(gateway);
        loop {
            tokio::select! {
                ended = &mut gateway => break Some(ended),
                Some(mut dispatch) = received.recv() => forward(&mut dispatch, table),
                () = stop.cancelled() => break None,
            }
        }
    };
    // Drain any events already buffered in the channel before the gateway stopped.
    while let Ok(mut dispatch) = received.try_recv() {
        forward(&mut dispatch, table);
    }
    if let Some((session_id, seq)) = session.resumable() {
        let saved = GatewaySession {
            session_id: session_id.to_owned(),
            seq,
            resume_url: None,
        };
        let mut conn = pool.acquire().await?;
        platform::save_gateway_session(&mut conn, Platform::Qq, &saved, Utc::now()).await?;
        info!(seq, "saved the QQ gateway session to resume");
    }
    match ended {
        Some(Err(fatal)) => Err(fatal.into()),
        Some(Ok(())) | None => Ok(()),
    }
}

fn forward(dispatch: &mut Dispatch, table: &UnboundedSender<Inbound>) {
    if let Some(inbound) = inbound(dispatch, Utc::now()) {
        let _ = table.send(inbound);
        return;
    }
    match &dispatch.event {
        Event::Malformed(error) => {
            warn!(kind = dispatch.kind, %error, "a QQ message that doesn't parse");
        }
        _ => info!(kind = dispatch.kind, data = %dispatch.data, "a QQ event Max doesn't act on"),
    }
}
