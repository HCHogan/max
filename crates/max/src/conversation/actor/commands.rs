//! Running commands. The answer is said in the same conversation, as a row
//! of Max's outside any turn: QQ gives no way from a group member's id to a
//! private chat with them. It doesn't quote the command, which is right
//! above it, and reads like a log: terse, in English, the result alone,
//! in a code block (see `command::answer`). Like the command, it is in the
//! next core's context, as the host's words.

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

/// How long `/status` waits for the guest to say how it is, and for
/// /work to be counted: the actor does nothing else meanwhile.
const VM_WAIT: Duration = Duration::from_secs(2);
/// The units `/status` gives a line each; of more, it says how many.
const UNITS_SHOWN: usize = 12;

/// What the conversation's VM said when `/status` asked how it is.
enum Guest {
    Up(vm::About),
    /// It isn't running, and wasn't started for the asking.
    Off,
    /// It runs, or is booting, and didn't say in time.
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
                Rank::Admin => "the group owner and admins",
                Rank::GroupOwner => "the group owner",
                Rank::Anyone | Rank::ChatOwner | Rank::Owner => "Max's owners",
            };
            return self.answer(&format!("refused: {who} only")).await;
        }
        let answer = match command {
            Command::Status => {
                let status = self.status().await?;
                return self.answer_raw(&status).await;
            }
            // Not answered: whoever ran it sees Max stop.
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
                format!(
                    "cleared: earlier messages are out of the context; {when}; {how} brings them back"
                )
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

    /// Ends the running core quietly, for `/kill` and `/stop`, the command
    /// `name`. The background commands and agents are the guest's units,
    /// and it is told to stop them: a person's way to stop what runs
    /// without asking Max.
    async fn kill(&mut self, committed: &Committed, name: &str) -> Result<()> {
        // Nothing the model has seen wakes it again, held or not.
        self.seen = self.head;
        if self.core.is_some() {
            let reason = format!("{} ran /{name}", committed.message.sender.name);
            self.end(End::Kill(reason)).await?;
        }
        self.stop_commands();
        Ok(())
    }

    /// Has the guest stop every background command, if the VM runs: one
    /// stopped on request tells nobody. In a task of its own: the actor
    /// waits on a guest only for `/status`, and not for long.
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

    /// `/stop`: `/kill`, and then nothing starts a turn until `/start`,
    /// though every message is still recorded. Saved, so it outlasts a
    /// restart.
    async fn stop_replying(&mut self, committed: &Committed) -> Result<String> {
        if self.settings.stopped {
            return Ok("skipped: already stopped".to_owned());
        }
        self.settings.stopped = true;
        self.save_settings().await?;
        // An @ held for the rest of its sentence, and chatter waiting for
        // the classifier, wake nobody now.
        self.intent.forget();
        self.kill(committed, "stop").await?;
        let how = command::how(self.place.kind, &self.place.my_name, "/start");
        Ok(format!(
            "stopped: messages are still recorded, but Max won't reply until {how}"
        ))
    }

    /// `/start`: what was said while stopped isn't answered, but it is in
    /// the next turn's context.
    async fn start_replying(&mut self) -> Result<String> {
        if !self.settings.stopped {
            return Ok("skipped: not stopped".to_owned());
        }
        self.settings.stopped = false;
        self.save_settings().await?;
        Ok("started: Max replies again".to_owned())
    }

    /// Takes `/clear` back: what came before its mark is in the
    /// context again, as far back as the tail goes.
    async fn unclear(&mut self) -> Result<String> {
        if self.settings.cleared_upto.take().is_none() {
            return Ok("skipped: never cleared".to_owned());
        }
        self.save_settings().await?;
        let when = self.takes_effect();
        Ok(format!(
            "uncleared: the messages before the clear are back in the context; {when}"
        ))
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
        self.say(draft, None, None, By::Host, None).await?;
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

    /// Native Markdown status report, split into short grouped lines so
    /// mobile bubbles don't wrap or clip. `/model` and `/persona` show those.
    /// A colon follows each bold key, as QQ swallows a space right after
    /// bold; a blank line parts the groups.
    async fn status(&self) -> Result<String> {
        let [may_enter, open_to] = self.linked().await?;
        let settings = &self.settings;
        let mut sections = Vec::new();

        // Section 1: version, model (own line), and compact chat state.
        let mut head = Vec::new();
        head.push(format!("**maxx**: `{}`", crate::VERSION));
        // What the next reply uses; a running core keeps the one it began
        // with. A choice the configuration no longer has gives way to the
        // default, and the line names it.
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
            let _ = write!(shown_model, " · default, `{gone}` no longer configured");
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
            state_line.push(format!("**woken**: {woken}"));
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

    /// The lines of `/status` about the conversation's VM: the NixOS its
    /// guest runs (own line), memory + `/work` together, and its units
    /// (problems and running services listed; healthy timers summarised by
    /// count). With them, how long a guest that answered has been up.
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
            Some(Guest::Silent) => lines.push("**vm**: no answer".to_owned()),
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

    /// What this conversation's model calls used in the last day and
    /// week.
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
            // The conversation's own choice goes: it has whatever the
            // configuration's default is from then on.
            Choice::Default => {
                self.settings.model = None;
                format!("switched to the default, {}", models.default_model())
            }
            Choice::To(reference) => {
                if let Err(error) = models.choose(&reference, None) {
                    return Ok(format!("error: no such model ({error})\navailable: {list}"));
                }
                let answer = format!("switched to {reference}");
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
        let answer = format!("effort set to {level}; {}", self.takes_effect());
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
        Ok(if on {
            "proactive on: Max may join in unasked"
        } else {
            "proactive off: Max replies only when @-ed or replied to"
        }
        .to_owned())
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
                "persona reset to the default"
            }
            Persona::Set(text) => {
                self.settings.persona = Some(text);
                "persona updated"
            }
        };
        self.save_settings().await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    /// When a change of model, effort, persona or the context's mark
    /// shows: a running core keeps what it started with until it ends,
    /// which is mostly when it has been idle for its window.
    fn takes_effect(&self) -> String {
        let Some(active) = &self.core else {
            return "takes effect from the next reply".to_owned();
        };
        let idle = self.idle_window(active).as_secs();
        let idle = match (idle / 60, idle % 60) {
            (1, 0) => "a minute".to_owned(),
            (minutes, 0) => format!("{minutes} minutes"),
            _ => format!("{idle} seconds"),
        };
        format!("takes effect when the running turn ends, after {idle} idle")
    }

    /// The `/bind <码>` that bound this group, which the table hands over
    /// instead of running it.
    pub(super) async fn bound(&mut self, continued: bool) -> Result<()> {
        let text = if continued {
            "bound: the old group's history goes on here"
        } else {
            "bound: the history starts here"
        };
        self.answer(text).await
    }

    /// In a private chat, a code to bind a group with; in a group, the
    /// group is bound already, or it wouldn't have an actor. With an
    /// argument, the code goes on with an old group's history, which the
    /// platform's adapter names.
    async fn bind(&mut self, committed: &Committed, argument: Option<&str>) -> Result<String> {
        if self.place.kind != ConversationKind::Direct {
            return Ok("error: this group is bound already, and can't be bound again".to_owned());
        }
        let conversation = match argument {
            None => None,
            Some(group) => {
                let platforms = &self.shared.services.platforms;
                let old = platforms.get(&self.place.platform);
                let Some((was, native_id)) = old.and_then(|adapter| adapter.old_chat(group)) else {
                    return Ok("error: there are no old groups here".to_owned());
                };
                let mut conn = self.shared.services.pool.acquire().await?;
                let found = platform::conversation_of(&mut conn, was, &native_id).await?;
                let Some(conversation) = found else {
                    return Ok(format!("error: no history of old group {group}"));
                };
                let bound =
                    platform::endpoint_on(&mut conn, conversation, self.place.platform).await?;
                if bound.is_some() {
                    return Ok(format!(
                        "error: old group {group}'s history goes on in another group already"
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
        let target = match argument {
            Some(group) => format!("to go on with old group {group}'s history"),
            None => "to start a new history".to_owned(),
        };
        let how = command::how(ConversationKind::Group, &self.place.my_name, "/bind");
        Ok(format!(
            "code issued: send {how} {code} in the group to bind, {target}\nvalid for 10 minutes, once"
        ))
    }
}

/// A model as `/status` shows it: its short name (after the last `/`),
/// and the effort if set.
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

/// The two largest units: 3d 4h, 2h 13m, 5m 12s, 12s.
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

/// The VM's units for `/status`: timers that are waiting or running, and
/// their services between runs (`dead`), are counted rather than listed;
/// failed and unloaded units come first, then running services, then the
/// rest, a stopped timer among them.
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
        // VM is off or didn't answer: we only have file names in /work.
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

    // A timer that will fire again.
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
            // A ticking timer's service between runs.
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

/// A unit as the guest's systemd has it: `` `web` · 3d 4h · 182M · 2 restarts ``
/// when running, `` `scrape` · failed (exit-code) 5m 12s `` when failed, or
/// `` `new` · not installed `` when `maxx units apply` hasn't run.
fn unit(unit: &vm::Unit, show_state: bool) -> String {
    let mut shown = format!("`{}`", short_unit(&unit.name));
    match unit.load.as_str() {
        "loaded" => {}
        "not-found" => return shown + " · not installed",
        // A file systemd couldn't make a unit of: bad-setting, error.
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

/// A size in bytes, to three figures in units of 1024: 812B, 264M, 1.21G.
fn size(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes}B");
    }
    figures(bytes, 1024.0, &["K", "M", "G", "T"])
}

/// `count` to three figures, in the largest of `units` that leaves it
/// one or more, each `base` times the one before: 950, 1.23k, 12.3k,
/// 437M.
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

/// How long the host has been up, from /proc/uptime on Linux.
fn host_uptime() -> Option<Duration> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    Some(Duration::from_secs_f64(seconds))
}
