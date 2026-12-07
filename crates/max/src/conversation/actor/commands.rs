//! Slash-command execution for a conversation actor.
//!
//! Replies are posted in the same conversation outside any turn (QQ provides no
//! way to DM a group member by ID), without quoting the triggering command, and
//! formatted as terse English log blocks via `command::answer`. Both the command
//! and its reply remain visible in subsequent turns as host messages.

use std::fmt::Write;
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use color_eyre::eyre::Result;
use max_core::message::{Draft, DraftNode, Role};
use max_db::platform::{self, ConversationKind};
use max_db::usage;
use tokio::time::{Instant, timeout};
use tracing::warn;

use super::{Conversation, End};
use crate::bind::Pending;
use crate::command::{self, Choice, Command, Persona, Rank};
use crate::conversation::ingest::{By, Committed};
use crate::llm::Chosen;
use crate::vm;

mod spent;

use self::spent::Spent;

/// Timeout for `/status` when querying the guest VM and measuring `/work`;
/// the actor blocks on this call until it completes or times out.
const VM_WAIT: Duration = Duration::from_secs(2);
/// Maximum number of VM units listed individually in `/status` before summarizing.
const UNITS_SHOWN: usize = 12;

/// Result of querying the conversation's VM for `/status`.
enum Guest {
    Up(vm::About),
    /// VM is not running (and is not started just to answer `/status`).
    Off,
    /// VM is running or booting, but did not respond before [`VM_WAIT`].
    Silent,
}

impl Conversation {
    pub(super) async fn command(&mut self, committed: &Committed, command: Command) -> Result<()> {
        let rank = if self.shared.owners.contains(&committed.sender.principal) {
            Rank::Owner
        } else if self.place.kind == ConversationKind::Direct {
            Rank::ChatOwner
        } else {
            match committed.message.sender.role {
                Some(Role::Owner) => Rank::GroupOwner,
                Some(Role::Admin) => Rank::Admin,
                _ => Rank::Anyone,
            }
        };
        let needs = command.rank();
        if rank < needs {
            let who = match needs {
                Rank::Admin => "group admins",
                Rank::GroupOwner => "group owner",
                Rank::Anyone | Rank::ChatOwner | Rank::Owner => "bot owner",
            };
            return self.answer(&format!("permission denied: {who} only")).await;
        }
        let answer = match command {
            Command::Status => {
                let status = self.status().await?;
                return self.answer_raw(&status).await;
            }
            // No text reply: stopping the active turn is the visible confirmation.
            Command::Kill => return self.kill(committed, "kill").await,
            Command::Stop => self.stop_replying(committed).await?,
            Command::Start => self.start_replying().await?,
            Command::Model(argument) => self.model(argument).await?,
            Command::Effort(argument) => self.effort(argument).await?,
            Command::Proactive(on) => self.proactive(on).await?,
            Command::Persona(persona) => self.persona(persona).await?,
            Command::Clear => {
                self.settings.cleared_upto = Some(committed.message.id);
                self.save_settings().await?;
                let how = command::how(self.place.kind, &self.place.my_name, "/unclear");
                let when = self.takes_effect();
                format!("context cleared ({when})\nrun {how} to undo")
            }
            Command::Unclear => self.unclear().await?,
            Command::Config(config) => {
                let by = &committed.message.sender.name;
                self.config(config, by).await?
            }
            Command::Bind(argument) => self.bind(committed, argument.as_deref()).await?,
            Command::Link(code) => self.link(code.as_deref()).await?,
            Command::Unlink(handle) => self.unlink(handle.as_deref()).await?,
        };
        self.answer(&answer).await
    }

    /// Quietly terminates the active core for `/kill` or `/stop` (named by `name`)
    /// and instructs the guest VM to stop any running background jobs/agents.
    async fn kill(&mut self, committed: &Committed, name: &str) -> Result<()> {
        // Advance `seen` so pending or held wakes do not re-trigger on seen rows.
        self.seen = self.head;
        if self.core.is_some() {
            let reason = format!("{} ran /{name}", committed.message.sender.name);
            self.end(End::Kill(reason)).await?;
        }
        self.stop_commands();
        Ok(())
    }

    /// Instructs the running guest VM, if any, to stop all background jobs
    /// without notifying the chat. Runs in a background task so the actor loop
    /// does not block on guest I/O.
    fn stop_commands(&mut self) {
        let Some(vms) = self.shared.vms.clone() else {
            return;
        };
        let conversation = self.place.conversation;
        self.side.spawn(move |_| async move {
            let Some(vm) = vms.running(conversation).await else {
                return;
            };
            if let Err(error) = vm.stop_jobs().await {
                warn!(%conversation, error = format!("{error:#}"), "couldn't stop the guest's jobs");
            }
        });
    }

    /// Handles `/stop`: kills any active work and persists the stopped flag so
    /// no new turns start until `/start`, while continuing to record messages.
    async fn stop_replying(&mut self, committed: &Committed) -> Result<String> {
        if self.settings.stopped {
            return Ok("already stopped".to_owned());
        }
        self.settings.stopped = true;
        self.save_settings().await?;
        // Discard queued chatter and any in-flight classifier batch.
        self.intent.forget();
        self.kill(committed, "stop").await?;
        let how = command::how(self.place.kind, &self.place.my_name, "/start");
        Ok(format!("stopped; run {how} to resume"))
    }

    /// Handles `/start`: resumes replying. Messages sent while stopped are not
    /// retroactively answered, but remain in context for future turns.
    async fn start_replying(&mut self) -> Result<String> {
        if !self.settings.stopped {
            return Ok("already running".to_owned());
        }
        self.settings.stopped = false;
        self.save_settings().await?;
        Ok("resumed".to_owned())
    }

    /// Handles `/unclear`: removes the `/clear` watermark so earlier messages
    /// within the context window are visible again.
    async fn unclear(&mut self) -> Result<String> {
        if self.settings.cleared_upto.take().is_none() {
            return Ok("nothing to restore".to_owned());
        }
        self.save_settings().await?;
        let when = self.takes_effect();
        Ok(format!("context restored ({when})"))
    }

    async fn answer(&mut self, body: &str) -> Result<()> {
        self.answer_raw(&command::answer(body)).await
    }

    async fn answer_raw(&mut self, text: &str) -> Result<()> {
        let draft = Draft {
            reply_to: None,
            nodes: vec![DraftNode::Text {
                text: text.to_owned(),
            }],
        };
        self.say(draft, None, By::Host, None).await?;
        Ok(())
    }

    pub(super) async fn save_settings(&mut self) -> Result<()> {
        let mut conn = self.shared.services.pool.acquire().await?;
        platform::save_settings(
            &mut conn,
            self.place.conversation,
            &self.settings,
            Utc::now(),
        )
        .await?;
        Ok(())
    }

    /// Formats the Markdown `/status` report into short grouped lines for mobile
    /// readability. A colon follows each bold key because QQ strips spaces
    /// immediately after bold text; blank lines separate sections.
    async fn status(&self) -> Result<String> {
        let [may_enter, open_to] = self.linked().await?;
        let settings = &self.settings;
        let mut sections = Vec::new();

        // Section 1: version, model (own line), and compact chat state.
        let mut head = Vec::new();
        head.push(format!("**maxx**: `{}`", crate::VERSION));
        // Resolve the model for the next turn (an active core keeps its initial
        // model). If the saved override was removed from config, note the fallback.
        let (next, gone) = self
            .shared
            .models
            .turn_or_default(settings.model.as_deref(), settings.effort.as_deref())
            .map_or((None, None), |(chosen, gone)| (Some(model(&chosen)), gone));
        let mut shown_model = match &next {
            Some(next) => format!("`{next}`"),
            None => "`default` (not configured)".to_owned(),
        };
        if let Some(gone) = gone {
            let gone = short_model(gone);
            let _ = write!(shown_model, " · default (fallback from `{gone}`)");
        }
        head.push(format!("**model**: {shown_model}"));

        let mut state_line = Vec::new();
        let core = match &self.core {
            Some(active) => {
                let mut core = format!(
                    "t#{} · {} · round {}",
                    active.ordinal,
                    span(active.started.elapsed()),
                    active.run.round()
                );
                let running = model(&active.chosen);
                if next.as_ref() != Some(&running) {
                    let _ = write!(core, " · {running}");
                }
                core
            }
            None => "idle".to_owned(),
        };
        state_line.push(format!("**core**: {core}"));
        if settings.stopped {
            state_line.push("**state**: stopped".to_owned());
        }
        if let Some(mark) = settings.cleared_upto {
            state_line.push(format!("**context**: `>#{mark}`"));
        }
        if let Some(woken) = self.woken.summary(Instant::now()) {
            state_line.push(format!("**wakes**: {woken}"));
        }
        head.push(state_line.join(" · "));

        let mut flags_line = Vec::new();
        let proactive = if settings.proactive { "on" } else { "off" };
        flags_line.push(format!("**proactive**: {proactive}"));
        let mut link_parts = Vec::new();
        if let Some(peers) = may_enter {
            link_parts.push(format!("→{peers}"));
        }
        if let Some(peers) = open_to {
            link_parts.push(format!("←{peers}"));
        }
        if !link_parts.is_empty() {
            flags_line.push(format!("**links**: {}", link_parts.join(" ")));
        }
        if let Some(set) = self.config_status() {
            flags_line.push(format!("**config**: {set}"));
        }
        head.push(flags_line.join(" · "));
        sections.push(head.join("\n"));

        // Section 2: 24h and 7d usage.
        let usage: Vec<String> = self
            .spent()
            .await?
            .into_iter()
            .map(|(key, spent)| format!("**{key}**: {spent}"))
            .collect();
        if !usage.is_empty() {
            sections.push(usage.join("\n"));
        }

        // Section 3: VM, memory + /work, and units.
        let (machine, vm_up) = self.machine().await;
        if !machine.is_empty() {
            sections.push(machine.join("\n"));
        }

        // Section 4: uptime.
        let mut up = format!("maxx {}", span(self.shared.started.elapsed()));
        if let Some(vm) = vm_up {
            let _ = write!(up, " · vm {}", span(vm));
        }
        if let Some(host) = host_uptime() {
            let _ = write!(up, " · host {}", span(host));
        }
        sections.push(format!("**uptime**: {up}"));

        Ok(sections.join("\n\n"))
    }

    /// Builds the VM status lines (guest NixOS version, memory + `/work` usage,
    /// and systemd unit summary) and returns the guest uptime if reachable.
    async fn machine(&self) -> (Vec<String>, Option<Duration>) {
        let conversation = self.place.conversation;
        let work = self.shared.vm_dir.as_deref();
        let work = work.map(|dir| vm::work(dir, conversation));
        let names = work.as_deref().map(vm::units).unwrap_or_default();
        let guest = async {
            let vms = self.shared.vms.as_ref()?;
            let asked = async {
                let Some(vm) = vms.running(conversation).await else {
                    return Guest::Off;
                };
                match vm.about(&names).await {
                    Ok(about) => Guest::Up(about),
                    Err(error) => {
                        warn!(%conversation, error = format!("{error:#}"), "the guest didn't say how it is");
                        Guest::Silent
                    }
                }
            };
            Some(timeout(VM_WAIT, asked).await.unwrap_or(Guest::Silent))
        };
        let taken = async {
            let work = work.clone()?;
            let until = std::time::Instant::now() + VM_WAIT;
            let counted = tokio::task::spawn_blocking(move || vm::taken(&work, until));
            counted.await.ok().flatten()
        };
        let (guest, taken) = tokio::join!(guest, taken);

        let mut lines = Vec::new();
        let mut units = Vec::new();
        let mut memory = None;
        let mut up = None;
        match guest {
            Some(Guest::Up(about)) => {
                up = Some(about.up);
                let arch = std::env::consts::ARCH;
                lines.push(format!("**vm**: NixOS {} · {arch}", about.version));
                memory = Some(format!("{} / {}", size(about.used), size(about.memory)));
                units = about.units;
            }
            Some(Guest::Off) => lines.push("**vm**: off".to_owned()),
            Some(Guest::Silent) => lines.push("**vm**: unreachable".to_owned()),
            None => {}
        }
        let mut resources = Vec::new();
        if let Some(memory) = memory {
            resources.push(format!("**memory**: {memory}"));
        }
        if let Some((bytes, exact)) = taken {
            let shown = if exact {
                size(bytes)
            } else {
                format!(">{}", size(bytes))
            };
            resources.push(format!("**/work**: {shown}"));
        }
        if !resources.is_empty() {
            lines.push(resources.join(" · "));
        }
        lines.extend(unit_lines(&names, &units));
        (lines, up)
    }

    /// Aggregates token usage and estimated cost over the last 24h and 7d.
    async fn spent(&self) -> Result<Vec<(&'static str, Spent)>> {
        let mut conn = self.shared.services.pool.acquire().await?;
        let models = &self.shared.models;
        let mut spent = Vec::new();
        for (key, days) in [("24h", 1), ("7d", 7)] {
            let since = Utc::now() - TimeDelta::days(days);
            let used = usage::used(&mut conn, self.place.conversation, since).await?;
            let price = |provider: &str, model: &str| models.price(provider, model);
            spent.push((key, Spent::sum(&used, price)));
        }
        Ok(spent)
    }

    async fn model(&mut self, argument: Option<Choice>) -> Result<String> {
        let models = &self.shared.models;
        let list = models.references().join(", ");
        let current = self.settings.model.clone();
        let Some(choice) = argument else {
            let current = match models.turn(current.as_deref(), None) {
                Ok(chosen) => chosen.reference(),
                Err(_) => current.unwrap_or_default(),
            };
            return Ok(format!("current: {current}\navailable: {list}"));
        };
        let answer = match choice {
            // Clear the per-conversation override to follow the configured default.
            Choice::Default => {
                self.settings.model = None;
                format!("model: {} (default)", models.default_model())
            }
            Choice::To(reference) => {
                if let Err(error) = models.choose(&reference, None) {
                    return Ok(format!("error: {error}\navailable: {list}"));
                }
                let answer = format!("model: {reference}");
                self.settings.model = Some(reference);
                answer
            }
        };
        self.save_settings().await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    async fn effort(&mut self, argument: Option<Choice>) -> Result<String> {
        let Some(choice) = argument else {
            let effort = self.settings.effort.as_deref().unwrap_or("default");
            return Ok(format!("effort: {effort}"));
        };
        let level = match &choice {
            Choice::Default => "default",
            Choice::To(level) => level,
        };
        let answer = format!("effort: {level}; {}", self.takes_effect());
        self.settings.effort = match choice {
            Choice::Default => None,
            Choice::To(level) => Some(level),
        };
        self.save_settings().await?;
        Ok(answer)
    }

    async fn proactive(&mut self, on: Option<bool>) -> Result<String> {
        let Some(on) = on else {
            let state = if self.settings.proactive { "on" } else { "off" };
            return Ok(format!("proactive: {state}"));
        };
        self.settings.proactive = on;
        self.intent.set_proactive(on);
        self.save_settings().await?;
        let state = if on { "on" } else { "off" };
        Ok(format!("proactive: {state}"))
    }

    async fn persona(&mut self, persona: Persona) -> Result<String> {
        let answer = match persona {
            Persona::Show => {
                return Ok(match &self.settings.persona {
                    Some(persona) => format!("persona:\n{persona}"),
                    None => "persona: default".to_owned(),
                });
            }
            Persona::Reset => {
                self.settings.persona = None;
                "persona: default"
            }
            Persona::Set(text) => {
                self.settings.persona = Some(text);
                "persona updated"
            }
        };
        self.save_settings().await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    /// Describes when a setting change (model, effort, persona, or `/clear`)
    /// takes effect: immediately for the next turn, or after the active core ends.
    fn takes_effect(&self) -> String {
        let Some(active) = &self.core else {
            return "applies to next turn".to_owned();
        };
        let idle = self.idle_window(active).as_secs();
        let idle = match (idle / 60, idle % 60) {
            (minutes, 0) => format!("{minutes}m"),
            _ => format!("{idle}s"),
        };
        format!("applies after current turn ends (idle timeout: {idle})")
    }

    /// Confirms a `/bind <code>` action that was already executed by the
    /// conversation table before routing the event here.
    pub(super) async fn bound(&mut self, continued: bool) -> Result<()> {
        let text = if continued {
            "bound (migrated history from previous group)"
        } else {
            "bound"
        };
        self.answer(text).await
    }

    /// Issues a single-use bind code in a direct chat (groups are already bound).
    /// With `argument`, attaches a legacy group's conversation history for migration.
    async fn bind(&mut self, committed: &Committed, argument: Option<&str>) -> Result<String> {
        if self.place.kind != ConversationKind::Direct {
            return Ok("error: group is already bound".to_owned());
        }
        let conversation = match argument {
            None => None,
            Some(group) => {
                let platforms = &self.shared.services.platforms;
                let old = platforms.get(&self.place.platform);
                let Some((was, native_id)) = old.and_then(|adapter| adapter.old_chat(group)) else {
                    return Ok(
                        "error: legacy group migration is not supported on this platform"
                            .to_owned(),
                    );
                };
                let mut conn = self.shared.services.pool.acquire().await?;
                let found = platform::conversation_of(&mut conn, was, &native_id).await?;
                let Some(conversation) = found else {
                    return Ok(format!("error: legacy group {group} not found"));
                };
                let bound =
                    platform::endpoint_on(&mut conn, conversation, self.place.platform).await?;
                if bound.is_some() {
                    return Ok(format!(
                        "error: legacy group {group} is already bound to another group"
                    ));
                }
                Some(conversation)
            }
        };
        let pending = Pending {
            conversation,
            owner: committed.sender.principal,
        };
        let code = self.shared.binds.issue(pending, std::time::Instant::now());
        let how = command::how(ConversationKind::Group, &self.place.my_name, "/bind");
        let mut reply =
            format!("bind code: {code} (valid 10m, single-use)\nrun in target group: {how} {code}");
        if let Some(group) = argument {
            let _ = write!(reply, "\nhistory: migrate from {group}");
        }
        Ok(reply)
    }
}

/// Formats a model choice for `/status` using its short name (after the last `/`)
/// and optional reasoning effort.
fn model(chosen: &Chosen) -> String {
    let reference = chosen.reference();
    let short = short_model(&reference);
    match &chosen.options.effort {
        Some(effort) => format!("{short} · {effort}"),
        None => short.to_owned(),
    }
}

fn short_model(reference: &str) -> &str {
    reference.rsplit('/').next().unwrap_or(reference)
}

/// Formats `duration` using the two largest units (e.g., `3d 4h`, `2h 13m`, `5m 12s`, `12s`).
fn span(duration: Duration) -> String {
    let s = duration.as_secs();
    let (d, h, m, s) = (s / 86400, s / 3600 % 24, s / 60 % 60, s % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// Formats guest systemd unit status lines for `/status`.
///
/// Active/waiting timers and their idle (`dead`) services are summarized by count;
/// failed or unloaded units are listed first, followed by running services and
/// remaining units (such as stopped timers).
fn unit_lines(names: &[String], units: &[vm::Unit]) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    let has_timer = |service: &str| {
        service
            .strip_suffix(".service")
            .is_some_and(|stem| names.iter().any(|n| n == &format!("{stem}.timer")))
    };
    if units.is_empty() {
        // VM is off or unreachable: fall back to unit file names found in `/work`.
        let timers = names.iter().filter(|n| n.ends_with(".timer")).count();
        let services: Vec<&str> = names
            .iter()
            .filter(|n| !n.ends_with(".timer") && !has_timer(n))
            .map(|n| n.strip_suffix(".service").unwrap_or(n))
            .collect();
        let mut counts = Vec::new();
        if !services.is_empty() {
            let word = if services.len() == 1 {
                "service"
            } else {
                "services"
            };
            counts.push(format!("{} {word}", services.len()));
        }
        if timers > 0 {
            let word = if timers == 1 { "timer" } else { "timers" };
            counts.push(format!("{timers} {word}"));
        }
        let mut out = vec![format!("**units**: {}", counts.join(" · "))];
        for name in services.iter().take(UNITS_SHOWN) {
            out.push(format!("- `{name}`"));
        }
        if let Some(more) = services.len().checked_sub(UNITS_SHOWN).filter(|&n| n > 0) {
            out.push(format!("- and {more} more"));
        }
        return out;
    }

    // Timer scheduled to fire again.
    let ticking = |unit: &vm::Unit| matches!(unit.state.as_str(), "waiting" | "running");
    let mut failed = Vec::new();
    let mut running = Vec::new();
    let mut other = Vec::new();
    let mut timers = 0usize;

    for name in names {
        let Some(info) = units.iter().find(|u| u.name == *name) else {
            other.push(format!("- `{}`", short_unit(name)));
            continue;
        };
        let broken = info.load != "loaded" || info.state == "failed";
        if broken {
            failed.push(format!("- ✗ {}", unit(info, true)));
        } else if name.ends_with(".timer") && ticking(info) {
            timers += 1;
        } else if info.state == "dead"
            && name.strip_suffix(".service").is_some_and(|stem| {
                let timer = format!("{stem}.timer");
                units.iter().any(|unit| unit.name == timer && ticking(unit))
            })
        {
            // Skip idle service paired with an active timer.
        } else if info.state == "running" {
            running.push(format!("- {}", unit(info, false)));
        } else {
            other.push(format!("- {}", unit(info, true)));
        }
    }

    let mut counts = Vec::new();
    if !running.is_empty() {
        counts.push(format!("{} running", running.len()));
    }
    if !failed.is_empty() {
        counts.push(format!("{} failed", failed.len()));
    }
    if timers > 0 {
        let word = if timers == 1 { "timer" } else { "timers" };
        counts.push(format!("{timers} {word}"));
    }
    if counts.is_empty() {
        let word = if other.len() == 1 { "unit" } else { "units" };
        counts.push(format!("{} {word}", other.len()));
    }
    let mut out = vec![format!("**units**: {}", counts.join(" · "))];
    let listed: Vec<String> = failed.into_iter().chain(running).chain(other).collect();
    for line in listed.iter().take(UNITS_SHOWN) {
        out.push(line.clone());
    }
    if let Some(more) = listed.len().checked_sub(UNITS_SHOWN).filter(|&n| n > 0) {
        out.push(format!("- and {more} more"));
    }
    out
}

fn short_unit(name: &str) -> &str {
    name.strip_suffix(".service").unwrap_or(name)
}

/// Formats a single systemd unit summary (e.g., `` `web` · 3d 4h · 182M · 2 restarts ``,
/// `` `scrape` · failed (exit-code) 5m 12s ``, or `` `new` · not installed ``).
fn unit(unit: &vm::Unit, show_state: bool) -> String {
    let mut shown = format!("`{}`", short_unit(&unit.name));
    match unit.load.as_str() {
        "loaded" => {}
        "not-found" => return shown + " · not installed",
        // Unloadable systemd unit state (e.g., `bad-setting`, `error`).
        load => return format!("{shown} · {load}"),
    }
    if show_state {
        let _ = write!(shown, " · {}", unit.state);
        if let Some(failure) = &unit.failure {
            let _ = write!(shown, " ({failure})");
        }
        if let Some(since) = unit.since {
            let _ = write!(shown, " {}", span(since));
        }
    } else if let Some(since) = unit.since {
        let _ = write!(shown, " · {}", span(since));
    }
    if let Some(memory) = unit.memory {
        let _ = write!(shown, " · {}", size(memory));
    }
    match unit.restarts {
        0 => {}
        1 => shown.push_str(" · 1 restart"),
        restarts => {
            let _ = write!(shown, " · {restarts} restarts");
        }
    }
    shown
}

/// Formats a byte count to three significant figures using base-1024 units
/// (e.g., `812B`, `264M`, `1.21G`).
fn size(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes}B");
    }
    figures(bytes, 1024.0, &["K", "M", "G", "T"])
}

/// Formats `count` to three significant figures using `units` scaled by `base`
/// per step (e.g., `950`, `1.23k`, `12.3k`, `437M`).
fn figures(count: u64, base: f64, units: &[&str]) -> String {
    let (mut value, mut unit) = (count as f64, "");
    for next in units {
        if value < 999.5 {
            break;
        }
        (value, unit) = (value / base, next);
    }
    if unit.is_empty() {
        return count.to_string();
    }
    let decimals = match value {
        _ if value < 9.995 => 2,
        _ if value < 99.95 => 1,
        _ => 0,
    };
    format!("{value:.decimals$}{unit}")
}

/// Reads host uptime from `/proc/uptime` on Linux.
fn host_uptime() -> Option<Duration> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    Some(Duration::from_secs_f64(seconds))
}
