# Tools, Browser, and Host Proxy

The LLM sees exactly one wire tool, `shell`. Everything else Max can do is a tool of `maxx`, a program of the chat's microVM: a command in the shell, or a JavaScript function (`tools.*`) in a script the model runs with Node. The host has no tools: what a tool needs of the host it asks over the bus (see [Program Tools, Event Stream, and `/stop` Rules](vm-and-jobs.md#program-tools-event-stream-and-stop-rules)).

## One Tool, and Programs

- **`shell({ command, workdir?, timeout_ms?, background? })`**: Runs `bash -lc` in `/work` (or `workdir`, resolved under `/work`). Returns exit status and combined output (truncated to `SHOWN_BYTES = 16 KiB` — first 8 KiB + last 8 KiB — with full output saved in `/work/.max/out/<unit>.txt`). What the model sees of a call is what the command printed, and nothing else: there is no return value beside it.
- **A tool is a command**: `maxx <tool>` with flags or a JSON object (see [The `maxx` CLI](#the-maxx-cli-nixmaxxnix)), its output JSON on standard output.
- **A program is a script**: for loops, concurrency, data and the browser the model runs `node <<'EOF' … EOF` (or Python), and prints what it wants to see. Two files are there to import, or to `require` from a `.js` file:
  - `/run/max/tools.js`: `tools.<name>(args)` returns a `Promise` of the tool's output (enabling `Promise.all` batching) and throws `ToolError`, with the failure's `code`, on failure; `request(name, args)` gives `{ ok: true, value }` or `{ ok: false, error: { code, message } }` instead. It knows no tool: a call runs `maxx --outcome <name> -` with the arguments as JSON on standard input and reads the one line of JSON it prints, the outcome whatever it came to; `tools.events()` reads the lines of `maxx events`. `tools.show` takes a picture's bytes too, which it writes under `/work/.max/shown/` first.
  - `/run/max/browser.js`: `browser()`, `page()`, and `snapshot(page, opts)`, the Playwright helpers below. A script that connected to the browser doesn't end by itself: it calls `process.exit()`.
- **Single-source schemas**: A tool (`crates/max-agent/src/maxx/`) is a type whose arguments and output derive `serde` + `schemars::JsonSchema` (inlined sub-schemas; ranges, string lengths and array lengths validated before it runs). The tools that are the guest's own programs (`webread`, `show`, `video`, `units apply`, `events`) are declared in `nix/local.json`. The command line's flags and the list of commands in the system prompt (each `maxx <name>` with the shapes of its arguments and its output as TypeScript types) are generated from both, and the list is locked by an `insta` snapshot. Calling a tool directly at the wire level returns an error instructing the model to run it as a command.
- **What a tool asks the host**: `history` and `rows` read the ledger (`io.maxx.Ledger`) and render it in the guest, and `history` reads past turns' tool calls from the agent's own database, asking the host nothing for them; `say`, `send_image`, `send_file`, `send_voice`, `send_components`, `edit_message` and `recall_message` are `io.maxx.Chat`'s `Send`, `Edit` and `Recall`, after the tool has parsed the text and uploaded the file, and a reaction `say` was given is `React`; `mute_member`, `find_stickers` and `web_search` are a call each of `Members`, `Media` and `Web`. What the model says in a turn is `Say`, and a command's answer `Tell`: neither is a tool's. `wake` asks the conversation's agent in the same VM (`io.maxx.Agent`), not the host. `file` reads the row for the file's name (`Ledger.Picked`) and downloads its bytes (`GET /media/<handle>`). `help`, `webread`, `show`, `video` and `units apply` ask the host nothing.

### On-Demand Manuals (`help`)

Detailed operational guides (`units`, `agent`, `browser`, and Discord-only `components`) are stored in `max_core::prompt` and given by `tools.help({ topic })` / `maxx help <topic>`. The system prompt states *when* to consult each manual so decision triggers are always visible without paying ~9.5k chars of instructions on tool-less turns.

### The `maxx` CLI (`nix/maxx.nix`)

`maxx` exposes the same tool catalog to shell commands, `fx` agents, and resident systemd units:

- **Undeclared program tools**: `events`, `say`, `wake` and `rows`, which are for a unit or a background agent, and `send_components` and `edit_message`, which the `components` manual describes, are left out of a turn's declarations.
- **Its own scripts**: `maxx units apply` (`tools.units_apply`, `nix/max-units.sh`) and `maxx jobs` (`run`, `start`, `ended`, `notify`, `idle` → `nix/max-jobs.sh`, unlisted and no tool) are the guest's systemd's work, which `bin/maxx` runs itself; `maxx connect` is ssh's way into another conversation's VM.
- **Arguments & exit codes**: A tool's arguments are flags made of its schema, or a JSON object (`-` reads it from standard input). A word without a flag is a required argument, in the schema's order, or the first argument of a tool that requires none (`maxx webread <url>`, `maxx history <query>`); a word more than those is an error of the command line that names the flags left, so that a text given unquoted never becomes another argument's value. A boolean is its flag alone, `--no-` before its name for false, or the flag with `true` or `false` after it, as the help writes one. Exit `0` prints JSON to stdout; exit `1` prints `tool: reason (code)` to stderr; exit `2` is an error of the command line itself, before a tool ran (a tool's own `bad_arguments` exits `1`). With `--outcome` before the tool's name, as `tools.js` calls it, the outcome is one line of JSON and the exit status `0`.
- **Where max is**: the bus at `/run/max/bus.sock` and the host's HTTP at `127.0.0.1:7777`, the same in every VM (`MAX_BUS`, `MAX_HOST` and `MAX_WORK` name others, for a run outside one).

## Multimodal Tool Results (`show` and `video`)

During a turn call, `tools.show`, `tools.video`, `maxx show`, and `maxx video` append guest file paths to `$MAX_CALL/shown` (`/run/max/jobs/<unit>/shown`), which `maxx jobs run` emits on its result JSON line (up to 32 entries on the line; the agent takes the first 16). Both tools fail outside a turn call.

- **Images (`show`)**: Accepts a `/work` path or raw bytes (saved to `/work/.max/shown/<unit>/`, cleaned after 1h). The agent reads the file (≤ **10 MiB**) and gives it to `max` (`POST /media/shown`), which normalizes it into the content store; the call's output has it as `Part::Media` (~1,200 estimated tokens). Capped at **4 unique images per call** (`PICTURES_PER_RUN`); images remain attached for the rest of the turn to preserve prompt caching. Chat Completions lowers tool images via `[图 n，见下]` plus a follow-up user message; Responses attaches `input_image` directly.
- **Video (`video`)**: Available on models with `video = true` (e.g., Gemini; other models return `unavailable`). Transcoding runs inside the VM via `ffmpeg` (`maxx video`: MP4, 1 fps, max edge 640px, mono 32k audio, `+faststart`; `ffprobe` validates duration first — the host never runs `ffmpeg`). The host enforces `VIDEO_BYTES = 32 MiB` on what the agent gives it and parses only `ftyp` and `moov/mvhd` (`media/mp4.rs`) for duration (~100 estimated tokens/s); the agent caps video to **600s (10 min) per call** and **10 min rolling total per request** (older clips downgrade to a placeholder).

## Web Search and `webread`

- **`web_search({ query, limit? })`**: The tool asks the host (`io.maxx.Web.Search`, `crates/max/src/search.rs`), which holds the keys; backed by Exa (`type: auto` + highlights), `limit` 1–10 (default 5), titles ≤ 200 chars, summaries ≤ 400 chars, globally capped at 4 concurrent searches.
  - *Free-first fallback chain*: Tries Exa's keyless MCP endpoint (`https://mcp.exa.ai/mcp`, serialized 1 at a time locally to stay under ~2 req/s; disable with `search.free = false`), then falls through each API key in `search.api_key_file` in order. Cooldowns are tracked in memory (`Retry-After` for rate limits, 1h for `401`/`402`/`403`; cooldowns ≥ 1m log a warning without leaking keys).
- **`webread`** (`nix/webread.py`): Guest-only CLI and `tools.webread({ url, offset?, max? })` using Python `trafilatura` (Markdown + legacy encodings like GBK) and `pdftotext` for PDFs. Running inside the VM prevents host SSRF into the host network or tailnet. Enforces 5 redirects, 20s timeout, 10 MB body limit, and 12,000 chars returned per call by default (`--max`) (full text saved under `/work/.max/web/` for paged `--offset` reads).

## Resident Headless Chromium (`max-browser.service`)

Each VM ships nixpkgs Chromium (`--headless=new`, `1280×900`, `2 GiB` RAM, Chinese locale/`Asia/Shanghai`, Noto Sans CJK) listening on CDP `127.0.0.1:9222` with a persistent profile at `/work/.max/chromium`.

- **Lazy start & flags**: Started on first browser call (`max-browser.service`), and auto-restarted on crash. Extra flags (such as `--load-extension=<dir>` for MV3 extensions) are loaded from `/work/.max/chromium-flags`.
- **Playwright SDK (`playwright-core`, `/run/max/browser.js`)**: `browser()` connects to the single `BrowserContext`, `page()` returns the most recently active tab via `/json/list`, and disconnecting leaves tabs open (10s action timeout, 30s navigation timeout).
- **Cross-process snapshot refs**: Because each script is a fresh Node process, `snapshot(page, { selector?, depth? })` captures Playwright's AI ARIA snapshot (`[ref=e5]`, `f1e2` in iframes) and stores the tree on `window`. On the next program call, tabs with saved snapshots are re-snapshotted and diffed line-by-line (ignoring ref IDs and transient `[active]`/`[checked]` flags) up to the first structural change; wrapped `page.locator("aria-ref=...")` translates old refs to current ones or fails immediately if stale.

## Host-Keyed API Proxy (`/api/<name>/<path>`)

External API credentials stay on the host (`crates/max/src/service/forward/api.rs`). Guests call `http://127.0.0.1:7777/api/<name>/<path>`, and `max` forwards the request to `base_url` with `{secret}` substituted into configured headers or query parameters.

- **Security enforcement**:
  - Normalizes paths and verifies the resolved URL stays under `base_url`'s origin and path prefix; rejects encoded traversal sequences (`%2f`, `%5c`, `%2e`) so `allow` rules (`METHOD /path/*`, trailing `**`) cannot be bypassed.
  - Strips incoming `Authorization`, connection headers, `Accept-Encoding`, and `Expect`; configured headers take precedence. Refuses `TRACE`, which a server answers with the request it got, the key too, and `CONNECT`; strips the headers by which a server takes another method than the request's (`X-HTTP-Method-Override` and its kin), so a method rule holds.
  - Does not follow redirects (returns `3xx` as-is); strips response headers containing the secret; scrubs URLs from connection errors; logs conversation, API name, method, path, and status (never bodies).
  - Enforces 10s connect timeout, 60s header/chunk timeout, 64 MiB max request body, and optional global `per_hour` rate limits (in memory).
- **GitHub integration**: Configured as two host-keyed APIs using a classic token scoped to `public_repo`: `github` (`https://api.github.com`, Bearer token) and `github-git` (`https://github.com`, Basic auth for git push/fetch ≤ 64 MiB). Optional `[github]` (`login`, `user_id`) passes `max.git` on the kernel command line to populate `/etc/gitconfig` with GitHub's noreply commit author.

## Design Rationale

- **Host-keyed reverse proxy over MITM egress proxy**: Injecting secrets at `/api/<name>/...` avoids installing a trusted MITM CA inside guests and leaves browser/`webread` traffic direct, at the cost of per-API configuration and no host-level enforcement beyond `allow`/`per_hour`.
- **Free-first Exa search**: Uses ~50/day of free Exa MCP searches before consuming paid keys while serializing free calls locally instead of sleeping on rate limits.
- **Resident Chromium with validated ARIA refs over `camoufox` or a browser daemon**: `camoufox` closes tabs on disconnect and lacks CDP; validating stored ARIA snapshots when a script connects prevents silent clicks on wrong elements without running a custom Playwright server daemon.
- **Manuals on demand over prompt-embedded docs**: Keeps tool-less turns small (~9.5k chars saved); a manual is read when the system prompt says the work at hand needs it.
- **Tools in the guest over tools served by the host**: A tool is the guest's program, and the host serves only what it alone has: the ledger, the chat's people, the platform, the keys. The host then knows nothing of tools, schemas or prompts, so a tool changes without a change to `max`, and a call from a shell command costs a process and a Varlink call instead of a Node start and an HTTP round trip. The price is that a tool's change is a change of the guest's image, which a deploy boots every VM anew for.
- **One tool over a code tool beside the shell**: A `run_code` tool ran a function body in a harness that gave it `tools`, turned its return value into the result and kept its console apart. The shell does the same with a heredoc, and what the model sees is then exactly what its command printed, with no second set of rules for results, errors and output. The harness's conveniences go with it: a call that isn't awaited is the script's own bug to find, and a script that holds the browser has to exit.
