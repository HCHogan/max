//! The host's commands, `/host ...`: what only the host can do for a
//! chat, which is to bind and unbind it, link its VM to another's, and
//! stop, start, restart and look after its VM. Everything else written with a `/` is the
//! guest's. A command and its answer are recorded as any message is.

use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::Utc;
use max_db::sandboxes::{self, Source};
use max_db::{Conn, links, usage};
use max_wire::{Platform, Role, SandboxId};
use tracing::warn;

use crate::config::Price;
use crate::hub::Hub;
use crate::post;
use crate::source::{Inbound, Said};

/// How long a code is good for.
const VALID: Duration = Duration::from_secs(600);

const HELP: &str = "/host bind [code] · /host unbind · /host link [code] · /host unlink c#N · \
/host stop · /host start · /host restart · /host status · /host usage · /host fallback";

/// The one-time codes out: binding a chat to a sandbox (`None` for a new
/// one), and letting one sandbox's VM enter another's.
#[derive(Default)]
pub struct Codes {
    binds: Mutex<HashMap<String, (Option<SandboxId>, Instant)>>,
    links: Mutex<HashMap<String, (SandboxId, Instant)>>,
}

impl fmt::Debug for Codes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Codes").finish_non_exhaustive()
    }
}

/// A random 10-digit code for `what`: a guess a second for its ten minutes
/// is right with a chance of 6e-8.
fn issue<T>(codes: &Mutex<HashMap<String, (T, Instant)>>, what: T) -> String {
    let mut codes = codes.lock().unwrap_or_else(|poison| poison.into_inner());
    codes.retain(|_, (_, at)| at.elapsed() < VALID);
    loop {
        let code = format!("{:010}", rand::random_range(0..10_000_000_000_u64));
        if !codes.contains_key(&code) {
            codes.insert(code.clone(), (what, Instant::now()));
            return code;
        }
    }
}

fn redeem<T>(codes: &Mutex<HashMap<String, (T, Instant)>>, code: &str) -> Option<T> {
    let mut codes = codes.lock().unwrap_or_else(|poison| poison.into_inner());
    let (what, at) = codes.remove(code.trim())?;
    (at.elapsed() < VALID).then_some(what)
}

/// The command `inbound` gives, if it is one: its words after `/host`,
/// past any mention of the bot that leads it.
fn command(inbound: &Inbound, me: &str) -> Option<Vec<String>> {
    let mut text = String::new();
    for piece in &inbound.said {
        match piece {
            Said::Text(said) => text.push_str(said),
            Said::Mention { native_id, .. } if native_id == me && text.trim().is_empty() => {}
            Said::Mention { .. } | Said::All => text.push('@'),
        }
    }
    let mut words = text.split_whitespace();
    (words.next()? == "/host").then(|| words.map(str::to_owned).collect())
}

/// The sandbox an unbound chat's `/host bind <code>` binds it to, made for
/// it when the code is for a new one.
///
/// # Errors
///
/// Returns an error if the ledger can't be written.
pub async fn redeemed(
    hub: &Hub,
    conn: &mut Conn,
    platform: Platform,
    inbound: &Inbound,
) -> sqlx::Result<Option<SandboxId>> {
    let Some(adapter) = hub.adapter(platform) else {
        return Ok(None);
    };
    let words = command(inbound, &adapter.me().id).unwrap_or_default();
    let [bind, code] = words.as_slice() else {
        return Ok(None);
    };
    if bind != "bind" {
        return Ok(None);
    }
    match redeem(&hub.codes.binds, code) {
        Some(Some(sandbox)) => Ok(Some(sandbox)),
        Some(None) => sandboxes::create(conn).await.map(Some),
        None => Ok(None),
    }
}

/// Answers `inbound`, just recorded in `source`, if it is a command, or
/// if it addresses the bot while the sandbox's VM is left off for failing
/// to boot: nothing else would answer it.
pub async fn heard(hub: &Hub, source: &Source, inbound: &Inbound) {
    let Some(adapter) = hub.adapter(source.platform) else {
        return;
    };
    // The bot's own messages come back from a gateway that echoes them:
    // what it says is never a command.
    if inbound.sender.native_id == adapter.me().id {
        return;
    }
    let Some(words) = command(inbound, &adapter.me().id) else {
        if inbound.addressed
            && let Some(vms) = &hub.vms
            && vms.broken(source.sandbox).await
        {
            let sandbox = source.sandbox;
            let line =
                format!("c#{sandbox}'s VM failed to boot and is off; /host start boots it again");
            answer(hub, source, &line).await;
        }
        return;
    };
    let account = (source.platform, inbound.sender.native_id.clone());
    let may =
        source.direct || inbound.sender.role == Some(Role::Owner) || hub.owners.contains(&account);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let answer = match words.as_slice() {
        ["bind", _] => format!("this chat is in c#{}", source.sandbox),
        _ if !may => "only the group's owner, the bot's owners or a direct chat may do that".into(),
        _ => match run(hub, source, &words).await {
            Ok(answer) => answer,
            Err(error) => {
                warn!(%error, "a host command failed on the ledger");
                "the ledger couldn't be read or written".into()
            }
        },
    };
    self::answer(hub, source, &answer).await;
}

async fn answer(hub: &Hub, source: &Source, answer: &str) {
    // Fenced, as the agent's answers to its own commands are.
    let answer = format!("```text\n{answer}\n```");
    if let Err(failure) = post::say(hub, source, &answer).await {
        warn!(source = source.id, %failure, "couldn't answer as the host");
    }
}

async fn run(hub: &Hub, source: &Source, words: &[&str]) -> sqlx::Result<String> {
    let sandbox = source.sandbox;
    let vms = hub.vms.as_ref();
    let mut conn = hub.db.write().await?;
    Ok(match words {
        ["bind"] => {
            let (target, joins) = if source.direct {
                (None, "a new sandbox".to_owned())
            } else {
                (Some(sandbox), format!("c#{sandbox}"))
            };
            let code = issue(&hub.codes.binds, target);
            format!(
                "bind code {code}, good for 10 minutes: /host bind {code} in a chat joins it to {joins}"
            )
        }
        ["unbind"] => {
            sandboxes::unbind(&mut conn, &source.id).await?;
            if sandboxes::sources(&mut conn, sandbox).await?.is_empty() {
                // No chat is left to start it again, or to stop it.
                sandboxes::set_enabled(&mut conn, sandbox, false).await?;
                drop(conn);
                if let Some(vms) = vms {
                    vms.stop(sandbox);
                }
                format!(
                    "this chat has left c#{sandbox}, which has no chat left and is stopped; /host bind <code> here binds it again"
                )
            } else {
                format!(
                    "this chat has left c#{sandbox}, where what was said here stays; /host bind <code> here binds it again"
                )
            }
        }
        ["link"] => {
            let code = issue(&hub.codes.links, sandbox);
            format!(
                "link code {code}, good for 10 minutes: /host link {code} in another chat lets its VM ssh into c#{sandbox}"
            )
        }
        ["link", code] => match redeem(&hub.codes.links, code) {
            Some(to) if to == sandbox => "that is this sandbox's own code".into(),
            Some(to) => {
                links::link(&mut conn, sandbox, to).await?;
                format!("c#{sandbox} may now enter c#{to}: ssh c{to}.max in its VM")
            }
            None => "no such code, or it is too old".into(),
        },
        ["unlink", other] => {
            let Some(other) = other.strip_prefix("c#").and_then(|id| id.parse().ok()) else {
                return Ok("which sandbox: /host unlink c#9".into());
            };
            let gone = links::unlink(&mut conn, sandbox, other).await?
                | links::unlink(&mut conn, other, sandbox).await?;
            if gone {
                format!("c#{sandbox} and c#{other} are no longer linked")
            } else {
                "they weren't linked".into()
            }
        }
        ["stop"] => {
            sandboxes::set_enabled(&mut conn, sandbox, false).await?;
            drop(conn);
            match vms {
                Some(vms) => {
                    vms.stop(sandbox);
                    format!(
                        "c#{sandbox}'s VM is stopped; what is said is still recorded. /host start starts it"
                    )
                }
                None => "this host has no VMs".into(),
            }
        }
        ["start"] => {
            let started = sandboxes::set_enabled(&mut conn, sandbox, true).await?;
            drop(conn);
            match vms {
                Some(vms) => {
                    let broken = vms.broken(sandbox).await;
                    vms.keep(sandbox);
                    if started {
                        format!(
                            "c#{sandbox}'s VM is starting; what was said while it was stopped is there to read, and not answered"
                        )
                    } else if broken {
                        format!("c#{sandbox}'s VM is booting again")
                    } else {
                        "it is on".into()
                    }
                }
                None => "this host has no VMs".into(),
            }
        }
        ["restart"] => match vms {
            Some(vms) => {
                drop(conn);
                vms.restart(sandbox);
                format!("c#{sandbox}'s VM is booting again")
            }
            None => "this host has no VMs".into(),
        },
        ["fallback"] => {
            match vms {
                Some(vms) => {
                    drop(conn);
                    match vms.fallback(sandbox).await {
                    Ok(()) => "the image's own agent takes over until max-agent.service is started again".into(),
                    Err(error) => format!("couldn't: {error:#}"),
                }
                }
                None => "this host has no VMs".into(),
            }
        }
        ["status"] => {
            let state = sandboxes::get(&mut conn, sandbox).await?;
            let sources = sandboxes::sources(&mut conn, sandbox).await?;
            let linked = links::of(&mut conn, sandbox).await?;
            drop(conn);
            let mut status = format!("c#{sandbox}");
            if state.is_some_and(|state| !state.enabled) {
                status.push_str(" · stopped");
            }
            if let Some(vms) = vms {
                let _ = write!(status, "\nVM: {}", vms.status(sandbox).await);
            }
            let names: Vec<&str> = sources.iter().map(|source| source.id.as_str()).collect();
            let _ = write!(status, "\nsources: {}", names.join(", "));
            let ids = |linked: &[max_wire::Linked]| {
                linked
                    .iter()
                    .map(|link| format!("c#{}", link.sandbox))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            if !linked.enterable.is_empty() {
                let _ = write!(status, "\nmay enter: {}", ids(&linked.enterable));
            }
            if !linked.enterers.is_empty() {
                let _ = write!(status, "\nentered by: {}", ids(&linked.enterers));
            }
            status
        }
        ["usage"] => {
            let mut answer = String::new();
            for (days, label) in [(1, "24h"), (30, "30d")] {
                let since = Utc::now() - chrono::Duration::days(days);
                let totals = usage::totals(&mut conn, sandbox, since).await?;
                let _ = writeln!(answer, "{label}: {}", spent(hub, &totals));
                if days == 30 {
                    for total in &totals {
                        let _ = writeln!(
                            answer,
                            "  {}: {} calls, {}",
                            total.model,
                            total.calls,
                            spent(hub, std::slice::from_ref(total))
                        );
                    }
                }
            }
            answer.trim_end().to_owned()
        }
        _ => HELP.into(),
    })
}

/// What `totals` cost and how many tokens they were.
fn spent(hub: &Hub, totals: &[usage::Total]) -> String {
    let (mut input, mut cached, mut output, mut cost, mut unpriced) = (0, 0, 0, 0.0, false);
    for total in totals {
        input += total.input;
        cached += total.cached;
        output += total.output;
        match hub.prices.get(&total.model) {
            Some(price) => cost += reckoned(total, *price),
            None => unpriced = true,
        }
    }
    if input == 0 && output == 0 {
        return "none".into();
    }
    let floor = if unpriced { "≥" } else { "" };
    #[expect(clippy::cast_precision_loss, reason = "a share for show")]
    let cache = cached as f64 * 100.0 / input.max(1) as f64;
    format!(
        "{floor}${cost:.2} · {} in / {} out · {cache:.0}% cached",
        tokens(input),
        tokens(output)
    )
}

#[expect(clippy::cast_precision_loss, reason = "a price for show")]
fn reckoned(total: &usage::Total, price: Price) -> f64 {
    let fresh = (total.input - total.cached - total.written).max(0) as f64;
    let cached = total.cached as f64 * price.cached.unwrap_or(price.input);
    let written = total.written as f64 * price.written.unwrap_or(price.input);
    (fresh * price.input + cached + written + total.output as f64 * price.output) / 1e6
}

#[expect(clippy::cast_precision_loss, reason = "a count for show")]
fn tokens(count: i64) -> String {
    let count = count as f64;
    match count {
        _ if count >= 1e9 => format!("{:.1}B", count / 1e9),
        _ if count >= 1e6 => format!("{:.1}M", count / 1e6),
        _ if count >= 1e3 => format!("{:.1}k", count / 1e3),
        _ => format!("{count}"),
    }
}
