//! End-to-end VM smoke check (`max vm-check`).
//!
//! Boots a guest VM and exercises shell commands, a program's call of a
//! tool, persistent Chromium tabs and extensions, `maxx` CLI calls, user
//! systemd units in `/work/.max/systemd`, `maxx wake`, media attachment
//! output, background commands, and background `fx` agents. Each call is
//! run in the guest by `max-call`, the agent's own code for a turn's call,
//! so what is checked is what a turn has. What wakes Max is the guest's
//! own to keep: the check has no ledger for the guest's agent to follow,
//! so it puts a listener in the agent's place, and reads what that heard.
//! Prints each step's tool output and exits with an error if any step
//! fails.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use color_eyre::eyre::{Result, bail};
use max_core::ids::{ConversationId, EndpointId, IdentityId, PrincipalId};
use max_core::item::{Part, ToolOutput};
use max_core::message::Platform;
use max_db::Db;
use max_db::platform::{Account, ConversationKind};
use tokio::sync::mpsc;

use max::config::{self, Config};
use max::conversation::{About, Place, Signal};
use max::llm::{Models, Upstreams};
use max::media::store::Store;
use max::scope::Scope;
use max::service;
use max::vm::{Reached, Vms};

use super::{SHUTDOWN, logging};

/// Configures LLM upstreams for `vm-check`, overriding the background-agent
/// model with a local mock provider at `base_url`.
fn with_provider(mut llm: config::Llm, base_url: &str) -> Result<Upstreams> {
    let provider = toml::toml! {
        base_url = base_url
        protocol = "chat"
        [models.vm-check]
        context_window = 100_000
    };
    llm.providers
        .insert("vm-check".into(), provider.try_into()?);
    llm.job = Some(config::Selection {
        model: "vm-check/vm-check".parse()?,
        effort: None,
    });
    Models::new(&llm)?.upstreams()
}

/// Runs the VM smoke check on the last configured VM slot, printing each
/// step's tool output and failing if any step reports an error.
pub(crate) fn vm_check(path: &Path, command: String) -> Result<()> {
    let (config, vm) = configured(path)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let outs = runtime.block_on(checked(config, vm, command))?;
    runtime.shutdown_timeout(SHUTDOWN);
    let mut stdout = std::io::stdout();
    for out in &outs {
        for part in &out.parts {
            match part {
                Part::Text { text } => writeln!(stdout, "{text}")?,
                // Summarize host-ingested media outputs produced by guest calls.
                Part::Video { seconds, .. } => writeln!(stdout, "给模型看的视频：{seconds} 秒")?,
                Part::Media { .. } => writeln!(stdout, "给模型看的图片")?,
            }
        }
        if out.error {
            bail!("vm-check failed");
        }
    }
    Ok(())
}

/// Loads the config and isolates the VM settings for `vm-check` using the
/// last slot, a dedicated state directory, and a distinct systemd unit prefix.
fn configured(path: &Path) -> Result<(Config, config::Vm)> {
    let mut config = Config::load(path)?;
    logging(config.log.level);
    let Some(mut vm) = config.vm.take() else {
        bail!("missing [vm] section in config");
    };
    vm.slots.drain(..vm.slots.len() - 1);
    // Use an isolated directory so the VM service does not re-boot active
    // production VMs and steal their sockets.
    vm.dir = vm.dir.join("check");
    // Use a separate systemd instance prefix so production Max and vm-check
    // do not interfere with each other's VM units.
    vm.instances = "check-".to_owned();
    Ok((config, vm))
}

/// Boots the check VM, executes all verification steps, shuts down the VM,
/// and returns every step's [`ToolOutput`].
async fn checked(config: Config, vm: config::Vm, command: String) -> Result<Vec<ToolOutput>> {
    let mut services = Scope::new();
    let (signals, heard) = mpsc::unbounded_channel();
    let (base_url, asked) = provider(&mut services).await?;
    let agents = Arc::new(with_provider(config.llm.clone(), &base_url)?);
    let db = Db::open(&config.database.path).await?;
    // Temporary content store for media outputs returned by guest calls.
    let stored = std::env::temp_dir().join(format!("maxx-vm-check-{}", std::process::id()));
    let store = Arc::new(Store::open(&stored).await?);
    let reached = Reached {
        db: db.clone(),
        agents,
        apis: Arc::default(),
        store: Some(Arc::clone(&store)),
        turns: service::Turns::default(),
    };
    let vms = Vms::start(vm, &mut services, signals, reached)?;
    let called = called(&config, &store, db);
    hearing(&mut services, heard, called);
    let mut check = Check { vms, asked };
    let outs = check.steps(command).await;
    // Explicitly shut down the check VM (normally VMs outlive Max) so each
    // vm-check run starts from a clean boot.
    check.vms.shut().await;
    drop(check);
    services.close(Duration::from_secs(5)).await;
    let _ = std::fs::remove_dir_all(&stored);
    Ok(outs)
}

/// Starts a local mock OpenAI-compatible SSE server for background agents.
/// Returns its base URL and a request counter.
async fn provider(services: &mut Scope) -> Result<(String, Arc<AtomicUsize>)> {
    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}/v1", provider.local_addr()?);
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    services.spawn(move |stop| async move {
        let says = move || {
            counted.fetch_add(1, Ordering::Relaxed);
            async { ([("content-type", "text/event-stream")], AGENT_SAYS) }
        };
        let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(says));
        let served = axum::serve(provider, app);
        let _ = served.with_graceful_shutdown(stop.cancelled_owned()).await;
    });
    Ok((base_url, asked))
}

/// Builds a synthetic [`service::Context`] for conversation ID 0 (which has
/// no database rows) so guest service calls can execute without a live chat.
fn called(config: &Config, store: &Arc<Store>, db: Db) -> service::Context {
    service::Context {
        services: Arc::new(service::Services {
            db,
            offset: config.utc_offset,
            search: None,
            store: Some(Arc::clone(store)),
            turns: service::Turns::default(),
            platforms: max::adapter::Adapters::new(),
        }),
        place: Arc::new(Place {
            conversation: ConversationId::new(0),
            kind: ConversationKind::Group,
            endpoint: EndpointId::new(0),
            platform: Platform::Qq,
            native_id: "vm-check".into(),
            me: Account {
                identity: IdentityId::new(0),
                principal: PrincipalId::new(0),
            },
            my_name: "maxx".into(),
        }),
        call_time: Duration::from_secs(config.limits.call_time_secs),
        poster: None,
    }
}

/// Dispatches incoming VM [`Signal`]s: does the bus's acts against
/// `called`, and says what the guest's programs ask of the conversation.
fn hearing(
    services: &mut Scope,
    mut heard: mpsc::UnboundedReceiver<Signal>,
    called: service::Context,
) {
    services.spawn(move |_| async move {
        while let Some(signal) = heard.recv().await {
            match signal {
                Signal::Call {
                    act, args, reply, ..
                } => {
                    let _ = reply.send(service::call(&act, &called, args).await);
                }
                // What the guest's agent asks as it starts.
                Signal::About { reply, .. } => {
                    let _ = reply.send(About {
                        place: Arc::clone(&called.place),
                        stopped: false,
                        read: None,
                        offset: called.services.offset,
                        enterable: Vec::new(),
                        enterers: Vec::new(),
                        notes: String::new(),
                        apis: String::new(),
                    });
                }
                // vm-check has no ledger to follow, and no turns: the
                // guest's agent and classifier find none, and a program
                // that reads the records is told they can't be.
                Signal::Follow { .. }
                | Signal::Turn { .. }
                | Signal::Post { .. }
                | Signal::Request { .. }
                | Signal::Typing { .. } => {}
            }
        }
    });
}

/// A `shell` call as a model makes it: its arguments.
type Call = serde_json::Value;

/// Builds a `shell` invocation that runs a program in JS as a turn does:
/// a script given to Node, with Max's tools and the browser imported.
/// `code` is the body of a function, and what it returns is printed.
fn program(code: &str) -> Call {
    command(&format!(
        "node <<'PROGRAM'\n\
         import {{ request }} from '/run/max/tools.js';\n\
         import * as max from '/run/max/browser.js';\n\
         import {{ readFileSync }} from 'node:fs';\n\
         const returned = await (async () => {{\n{code}\n}})();\n\
         console.log(JSON.stringify(returned));\n\
         process.exit();\n\
         PROGRAM"
    ))
}

/// Builds a foreground `shell` tool invocation.
fn command(command: &str) -> Call {
    serde_json::json!({ "command": command })
}

/// Builds a background `shell` tool invocation with `secs` to run.
fn background(command: &str, secs: u64) -> Call {
    serde_json::json!({
        "command": command,
        "timeout_ms": secs * 1000,
        "background": true,
    })
}

/// State for an in-progress `vm-check` run.
struct Check {
    vms: Vms,
    /// Number of LLM requests received by the mock agent provider.
    asked: Arc<AtomicUsize>,
}

impl Check {
    /// Runs the call in the check's VM as the guest's agent runs a
    /// turn's, by the guest's `max-call`, which takes videos here so that
    /// the check covers them.
    async fn run(&self, arguments: Call) -> ToolOutput {
        let failed = |why: String| ToolOutput::text(why, true, 0);
        let vm = match self.vms.get(ConversationId::new(0)).await {
            Ok(vm) => vm,
            Err(error) => return failed(error.to_string()),
        };
        let arguments = arguments.to_string();
        let command = ["env", "MAX_VIDEO=1", "max-call", "shell", &arguments];
        match vm.run(&command).await {
            Ok(output) => serde_json::from_str(&output)
                .unwrap_or_else(|error| failed(format!("max-call said {output:?}: {error}"))),
            Err(error) => failed(format!("max-call failed: {error:#}")),
        }
    }

    /// Runs all verification steps in order and returns their outputs.
    async fn steps(&mut self, asked: String) -> Vec<ToolOutput> {
        let history = "const read = await request('history', {around: 1});\n\
                       return {node: process.version, history: read.ok ? 'ok' : read.error.code}";
        let calls = [
            command(HEARS),
            command(BASHRC),
            command(&asked),
            program(history),
            program(BROWSE),
            program(BROWSE_AGAIN),
            command(EXTENSION),
            program(EXTENSION_PAGE),
            command(VIDEO),
            command(MAXX),
            command(UNITS),
        ];
        let mut outs = Vec::new();
        for tool in calls {
            outs.push(self.run(tool).await);
        }
        outs.push(about(&self.vms).await);
        outs.extend(self.background().await);
        outs.extend(self.agent().await);
        let woken = self.run(command(&format!("jq -r . {WAKES}"))).await;
        let woken = said(&woken).unwrap_or_default();
        outs.push(ToolOutput::text(
            format!("叫醒：{woken}"),
            woken.is_empty(),
            0,
        ));
        outs
    }

    /// Waits up to `secs` seconds in the guest for the `nth` wake that
    /// begins with `[max-job-`, a background command's end as the guest
    /// tells Max of it, and returns its text.
    async fn told_of(&self, nth: usize, secs: u64) -> Option<String> {
        // No file yet is no wake yet.
        let waits = format!(
            "timeout {secs} sh -c 'until n=$(grep -c \"^.\\[max-job-\" {WAKES} 2> /dev/null); \
             [ \"${{n:-0}}\" -ge {nth} ]; do sleep 0.5; done' \
             && grep '^.\\[max-job-' {WAKES} | sed -n {nth}p | jq -r ."
        );
        let call = serde_json::json!({ "command": waits, "timeout_ms": (secs + 10) * 1000 });
        said(&self.run(call).await)
    }

    /// Verifies background shell jobs: immediate return, live output logging
    /// under `/work/.max/out/`, `maxx wake` access, and automatic completion
    /// wake notification from the guest.
    async fn background(&mut self) -> [ToolOutput; 2] {
        let command = "echo 后台起了; sleep 1; \
                       grep -c 后台起了 \"$(ls -t /work/.max/out/max-job-*.txt | head -1)\"; \
                       maxx wake 'vm-check 叫醒了自己' | jq -r .said";
        let started = self.run(background(command, 60)).await;
        let ended = match self.told_of(1, 60).await {
            Some(text) => {
                let whole = text.contains("完成] $ echo 后台起了")
                    && text.contains("exit status 0")
                    && text.contains("后台起了\n1\n");
                ToolOutput::text(format!("后台命令结束的通知：{text}"), !whole, 0)
            }
            None => ToolOutput::text("后台命令结束了没人说".to_owned(), true, 0),
        };
        [started, ended]
    }

    /// Verifies background `fx` agents: model calls proxy through Max to the
    /// mock provider, and the guest wakes Max with the final report.
    async fn agent(&mut self) -> [ToolOutput; 3] {
        let started = self.run(background("fx ask <<< '说一句话就行'", 180)).await;
        let report = match self.told_of(2, 180).await {
            Some(text) => {
                let whole = text.contains("完成] $ fx ask <<<")
                    && text.contains("exit status 0")
                    && text.contains("vm-check 的 agent 说完了");
                ToolOutput::text(format!("后台 agent 的报告：{text}"), !whole, 0)
            }
            None => ToolOutput::text("后台 agent 结束了没人说".to_owned(), true, 0),
        };
        let calls = self.asked.load(Ordering::Relaxed);
        let called = ToolOutput::text(format!("后台 agent 的模型调用：{calls} 次"), calls == 0, 0);
        [started, report, called]
    }
}

/// Queries guest metadata (`/status` path): NixOS version, memory usage, and
/// the state of user systemd units installed in the previous step.
async fn about(vms: &Vms) -> ToolOutput {
    let Some(vm) = vms.running(ConversationId::new(0)).await else {
        return ToolOutput::text("客户机没在跑".to_owned(), true, 0);
    };
    match vm.about(&max::vm::units(vm.work())).await {
        Ok(about) => {
            let shown =
                |unit: &max::vm::Unit| format!("{} {} {}", unit.name, unit.load, unit.state);
            let units: Vec<String> = about.units.iter().map(shown).collect();
            let text = format!(
                "客户机：NixOS {}，内存 {} MiB 里用了 {} MiB\nunit：{}",
                about.version,
                about.memory >> 20,
                about.used >> 20,
                units.join("、")
            );
            // Verify unit activation timestamp and bounded memory usage as well.
            let whole = units == ["boot-note.service loaded exited"]
                && about.units[0].since.is_some()
                && (1..about.memory).contains(&about.used);
            ToolOutput::text(text, !whole, 0)
        }
        Err(error) => ToolOutput::text(format!("客户机没说自己怎样：{error:#}"), true, 0),
    }
}

/// What a call that ended well printed, without its first line, which
/// says how it ended; nothing of one that didn't.
fn said(output: &ToolOutput) -> Option<String> {
    if output.error {
        return None;
    }
    let text = output.parts.iter().find_map(|part| match part {
        Part::Text { text } => Some(text.as_str()),
        _ => None,
    })?;
    let (ended, printed) = text.split_once('\n')?;
    (ended == "exit status 0").then(|| printed.trim_end().to_owned())
}

/// Where the check's listener keeps what woke Max, a line of JSON each.
const WAKES: &str = "/run/check-wakes";

/// Asks the guest's agent once at its own socket, which systemd gave it:
/// a wake without a text, which it refuses without max. Then puts a
/// listener in its place, since it has no ledger to follow here: one that
/// keeps the text of each wake it is asked for (`io.maxx.Agent.Wake`), as
/// the agent would keep the wake.
const HEARS: &str = r#"asked=$(varlinkctl call /run/max/agent.sock io.maxx.Agent.Wake '{"text":"","source":"vm-check","rows":[]}' 2>&1 || true)
case "$asked" in
  *io.maxx.Agent.Invalid*) echo "agent 在自己的 socket 上答了" ;;
  *) echo "agent 没答：$asked" ;;
esac
systemctl stop max-agent.socket max-agent.service max-intent.service
rm -f /run/max/agent.sock /run/check-wakes
cat > /run/check-agent.js <<'EOF'
const net = require("node:net");
const fs = require("node:fs");
net.createServer(socket => {
  let read = Buffer.alloc(0);
  socket.on("error", () => {});
  socket.on("data", chunk => {
    read = Buffer.concat([read, chunk]);
    let end;
    while ((end = read.indexOf(0)) >= 0) {
      const call = JSON.parse(read.subarray(0, end).toString("utf8"));
      read = read.subarray(end + 1);
      let reply = { error: "org.varlink.service.MethodNotFound", parameters: { method: call.method } };
      if (call.method === "io.maxx.Agent.Wake") {
        fs.appendFileSync("/run/check-wakes", JSON.stringify(call.parameters.text) + "\n");
        reply = {};
      }
      socket.write(JSON.stringify(reply) + "\0");
    }
  });
}).listen("/run/max/agent.sock");
EOF
systemd-run --quiet --collect --unit=check-agent node /run/check-agent.js
timeout 10 sh -c 'until [ -S /run/max/agent.sock ]; do sleep 0.1; done' && echo 在听唤醒了"#;

/// Canned SSE response returned by the mock provider for background agent calls.
const AGENT_SAYS: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"vm-check 的 agent 说完了\"}}]}\n\n\
     data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":7}}\n\n\
     data: [DONE]\n\n";

/// Writes a failing `/work/.bashrc` to verify that neither what max runs
/// in the guest, a unit's command, nor a call's command reads the
/// conversation's dotfiles.
const BASHRC: &str = "echo 'echo 这一行不该出现; exit 7' > /work/.bashrc";

/// Exercises `maxx` from a shell command: verifies error propagation on a
/// `history` call, which max refuses the check, where there is no chat, and
/// checks the tool listing output.
const MAXX: &str = r#"maxx history --around 1; echo "maxx 退出码 $?"
maxx | grep -c '^  history  '"#;

/// Installs and applies a persistent user systemd unit in `/work/.max/systemd`
/// that records each boot ID and verifies `HOME` and `PATH` configuration.
/// In the nested VM test, `vm-check` runs twice so the second boot starts the
/// unit automatically via `max-units.service`.
const UNITS: &str = r#"before=$(systemctl is-active boot-note.service || true)
mkdir -p /work/.max/systemd
cat > /work/.max/systemd/boot-note.service <<'EOF'
[Service]
Type=oneshot
RemainAfterExit=true
ExecStart=/bin/sh -c 'cat /proc/sys/kernel/random/boot_id >> /work/.max/boot-notes; echo "$$HOME" > /work/.max/unit-home'
[Install]
WantedBy=multi-user.target
EOF
maxx units apply | jq -r '.units[] | "\(.name)：\(.state)"'
echo "开机时：$before"
echo "开机时装的：$(journalctl -b -u max-units.service -t maxx -o cat --no-pager | tail -n 1)"
echo "记下了 $(sort -u /work/.max/boot-notes | wc -l) 次开机"
echo "家：$HOME，unit 的家：$(cat /work/.max/unit-home)"
case ":$PATH:" in *:/work/.nix-profile/bin:*) echo "PATH 里有家里的 profile" ;; esac"#;

/// Installs a minimal Manifest V3 browser extension, registers it in
/// `/work/.max/chromium-flags`, and restarts `max-browser.service`.
const EXTENSION: &str = r#"mkdir -p /work/.max/ext/hello
cat > /work/.max/ext/hello/manifest.json <<'EOF'
{"manifest_version": 3, "name": "hello", "version": "1",
 "content_scripts": [{"matches": ["<all_urls>"], "js": ["hello.js"]}]}
EOF
echo 'document.documentElement.dataset.hello = "扩展在";' > /work/.max/ext/hello/hello.js
echo '--load-extension=/work/.max/ext/hello' > /work/.max/chromium-flags
systemctl restart max-browser.service && echo "浏览器重启了""#;

/// Verifies via Playwright route interception that the installed browser
/// extension injects its content script into loaded pages.
const EXTENSION_PAGE: &str = r#"const page = await (await max.browser()).newPage();
await page.route("http://hello.test/", route => route.fulfill({ contentType: "text/html", body: "<title>扩展</title><p>你好</p>" }));
await page.goto("http://hello.test/");
await page.waitForFunction(() => document.documentElement.dataset.hello, null, { timeout: 10000 });
const hello = await page.evaluate(() => document.documentElement.dataset.hello);
await page.close();
return { hello };"#;

/// Generates a synthetic video and PNG via `ffmpeg`, passes them through
/// `maxx video` and `maxx show`, and confirms `maxx show` rejects non-images.
const VIDEO: &str = r#"ffmpeg -v error -y -f lavfi -i testsrc2=s=1280x720:r=30:d=3 -f lavfi -i sine=d=3 -shortest /work/.max/check.mkv
ffmpeg -v error -y -f lavfi -i testsrc2=s=64x64 -frames:v 1 /work/.max/check.png
maxx video /work/.max/check.mkv | jq -c .
maxx show /work/.max/check.png | jq -c .
echo 不是图 > /work/.max/check.txt
maxx show /work/.max/check.txt > /dev/null"#;

/// Opens a persistent browser tab, fills an input by ARIA ref, takes a
/// screenshot, and returns the resulting accessibility snapshot and timing
/// metrics for the follow-up [`BROWSE_AGAIN`] step.
const BROWSE: &str = r#"const started = Date.now();
const page = await (await max.browser()).newPage();
const connected = Date.now();
await page.goto("data:text/html;charset=utf-8," + encodeURIComponent(
  "<html lang=zh-CN><title>检查</title><h1>你好，浏览器</h1><input name=q placeholder=搜索><button id=go onclick=\"this.dataset.hit = 1\">搜索</button>"));
const loaded = Date.now();
const ref = /textbox "搜索" \[ref=(e\d+)\]/.exec(await max.snapshot(page))[1];
await page.locator(`aria-ref=${ref}`).fill("还在");
const tree = await max.snapshot(page);
await page.screenshot({ path: "/work/.max/browser-check.png" });
const seen = await page.evaluate(() => [navigator.userAgent, navigator.webdriver, navigator.language]);
return { tree, connect_ms: connected - started, page_ms: loaded - connected, seen };"#;

/// Reconnects to the tab left open by [`BROWSE`], verifies state persistence,
/// clicks the button via its ARIA ref, and reports peak browser cgroup memory
/// usage in MiB.
const BROWSE_AGAIN: &str = r#"const page = await max.page();
const kept = await page.inputValue("input");
await page.locator("aria-ref=e4").click();
const clicked = await page.evaluate(() => document.getElementById("go").dataset.hit ?? null);
await page.close();
const peak = Number(readFileSync("/sys/fs/cgroup/system.slice/max-browser.service/memory.peak", "utf8"));
return { kept, clicked, peak_mib: Math.round(peak / 2 ** 20) };"#;
