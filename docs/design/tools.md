# Tools, Codemode, Browser, and Host Proxy

The LLM always sees exactly two wire tools: `shell` and `run_code`. All host and guest capabilities are exposed inside the chat's microVM as JavaScript functions (`tools.*`) and the `maxx` CLI.

## Fixed Two-Tool Interface and Codemode

- **`run_code({ code, timeout_ms? })`**: Executes `code` as the body of an async JavaScript function inside `node /run/max/runner.js` (fresh process per call, `require` resolves from `/work`). Returning a value produces the tool result; uncaught exceptions exit `1` with program line numbers.
- **`shell({ command, workdir?, timeout_ms?, background? })`**: Runs `bash -lc` in `/work` (or `workdir`, resolved under `/work`). Returns exit status and combined output (truncated to `SHOWN_BYTES = 16 KiB` — first 8 KiB + last 8 KiB — with full output saved in `/work/.max/out/<unit>.txt`).
- **JS environment (`runner.js`, `/run/max/tools.js`)**:
  - `tools.<name>(args)` returns a `Promise` (enabling `Promise.all` batching) and throws `ToolError` on failure. Accessing properties on an unawaited Promise throws immediately with a hint.
  - `max.raw(name, args)` returns `{ ok: true, value }` or `{ ok: false, error: { code, message } }`.
  - `max.browser()`, `max.page()`, and `max.snapshot(page, opts)` expose Playwright helpers.
- **Single-source schemas**: Host tools (`crates/max/src/service/tool.rs`) derive `serde` + `schemars::JsonSchema` (inlined sub-schemas, validated ranges and string lengths before execution). Guest tools are declared in `nix/local.json`. TypeScript declarations are generated directly from both sources into the system prompt and locked by an `insta` snapshot. Calling a sub-tool directly at the wire level returns an error instructing the model to use `run_code` or `shell`.

### On-Demand Manuals (`help`)

Detailed operational guides (`units`, `agent`, `browser`, and Discord-only `components`) are stored in `max_core::prompt` and served by the host via `tools.help({ topic })` / `maxx help <topic>` (editing manuals never rebuilds the guest image). The system prompt states *when* to consult each manual so decision triggers are always visible without paying ~9.5k chars of instructions on tool-less turns.

### The `maxx` CLI (`nix/maxx.nix`)

`maxx` exposes the same tool catalog to shell commands, `fx` agents, and resident systemd units:

- **Declared guest tools**: `webread`, `show`, `video`, `units apply` (`tools.units_apply`).
- **Undeclared program tools**: guest `events`; host `say`, `wake`, `rows`.
- **Internal host entrypoint**: `maxx jobs` (`run`, `start`, `ended`, `notify`, `idle` → `nix/max-jobs.sh`, unlisted).
- **Fast paths & exit codes**: `maxx units apply` and `maxx jobs` bypass Node entirely; other commands run `maxx.js` (~65ms Node startup, ~95ms host call). Exit `0` prints JSON to stdout; exit `1` prints `tool: reason (code)` to stderr; exit `2` indicates CLI argument error (`bad_arguments`).

## Multimodal Tool Results (`show` and `video`)

During a turn call, `tools.show`, `tools.video`, `maxx show`, and `maxx video` append guest file paths to `$MAX_CALL/shown` (`/run/max/jobs/<unit>/shown`), which `maxx jobs run` emits on its result JSON line (up to 32 entries on the line; the agent takes the first 16). Both tools fail outside a turn call.

- **Images (`show`)**: Accepts a `/work` path or raw bytes (saved to `/work/.max/shown/<unit>/`, cleaned after 1h). The agent reads the file (≤ **10 MiB**) and gives it to `max` (`POST /media/shown`), which normalizes it into the content store; the call's output has it as `Part::Media` (~1,200 estimated tokens). Capped at **4 unique images per call** (`PICTURES_PER_RUN`); images remain attached for the rest of the turn to preserve prompt caching. Chat Completions lowers tool images via `[图 n，见下]` plus a follow-up user message; Responses attaches `input_image` directly.
- **Video (`video`)**: Available on models with `video = true` (e.g., Gemini; other models return `unavailable`). Transcoding runs inside the VM via `ffmpeg` (`nix/video.js`: MP4, 1 fps, max edge 640px, mono 32k audio, `+faststart`; `ffprobe` validates duration first — the host never runs `ffmpeg`). The host enforces `VIDEO_BYTES = 32 MiB` on what the agent gives it and parses only `ftyp` and `moov/mvhd` (`media/mp4.rs`) for duration (~100 estimated tokens/s); the agent caps video to **600s (10 min) per call** and **10 min rolling total per request** (older clips downgrade to a placeholder).

## Web Search and `webread`

- **`web_search({ query, limit? })`** (`crates/max/src/search.rs`): Host tool backed by Exa (`type: auto` + highlights), `limit` 1–10 (default 5), titles ≤ 200 chars, summaries ≤ 400 chars, globally capped at 4 concurrent searches.
  - *Free-first fallback chain*: Tries Exa's keyless MCP endpoint (`https://mcp.exa.ai/mcp`, serialized 1 at a time locally to stay under ~2 req/s; disable with `search.free = false`), then falls through each API key in `search.api_key_file` in order. Cooldowns are tracked in memory (`Retry-After` for rate limits, 1h for `401`/`402`/`403`; cooldowns ≥ 1m log a warning without leaking keys).
- **`webread`** (`nix/webread.py`): Guest-only CLI and `tools.webread({ url, offset?, max? })` using Python `trafilatura` (Markdown + legacy encodings like GBK) and `pdftotext` for PDFs. Running inside the VM prevents host SSRF into the host network or tailnet. Enforces 5 redirects, 20s timeout, 10 MB body limit, and 12,000 chars returned per call by default (`--max`) (full text saved under `/work/.max/web/` for paged `--offset` reads).

## Resident Headless Chromium (`max-browser.service`)

Each VM ships nixpkgs Chromium (`--headless=new`, `1280×900`, `2 GiB` RAM, Chinese locale/`Asia/Shanghai`, Noto Sans CJK) listening on CDP `127.0.0.1:9222` with a persistent profile at `/work/.max/chromium`.

- **Lazy start & flags**: Started on first browser call (`max-browser.service`), and auto-restarted on crash. Extra flags (such as `--load-extension=<dir>` for MV3 extensions) are loaded from `/work/.max/chromium-flags`.
- **Playwright SDK (`playwright-core`, `/run/max/browser.js`)**: `max.browser()` connects to the single `BrowserContext`, `max.page()` returns the most recently active tab via `/json/list`, and disconnecting leaves tabs open (10s action timeout, 30s navigation timeout).
- **Cross-process snapshot refs**: Because each `run_code` runs in a fresh Node process, `max.snapshot(page, { selector?, depth? })` captures Playwright's AI ARIA snapshot (`[ref=e5]`, `f1e2` in iframes) and stores the tree on `window`. On the next program call, tabs with saved snapshots are re-snapshotted and diffed line-by-line (ignoring ref IDs and transient `[active]`/`[checked]` flags) up to the first structural change; wrapped `page.locator("aria-ref=...")` translates old refs to current ones or fails immediately if stale.

## Host-Keyed API Proxy (`/api/<name>/<path>`)

External API credentials stay on the host (`crates/max/src/service/forward/api.rs`). Guests call `http://127.0.0.1:7777/api/<name>/<path>`, and `max` forwards the request to `base_url` with `{secret}` substituted into configured headers or query parameters.

- **Security enforcement**:
  - Normalizes paths and verifies the resolved URL stays under `base_url`'s origin and path prefix; rejects encoded traversal sequences (`%2f`, `%5c`, `%2e`) so `allow` rules (`METHOD /path/*`, trailing `**`) cannot be bypassed.
  - Strips incoming `Authorization`, connection headers, `Accept-Encoding`, and `Expect`; configured headers take precedence.
  - Does not follow redirects (returns `3xx` as-is); strips response headers containing the secret; scrubs URLs from connection errors; logs conversation, API name, method, path, and status (never bodies).
  - Enforces 10s connect timeout, 60s header/chunk timeout, 64 MiB max request body, and optional global `per_hour` rate limits (in memory).
- **GitHub integration**: Configured as two host-keyed APIs using a classic token scoped to `public_repo`: `github` (`https://api.github.com`, Bearer token) and `github-git` (`https://github.com`, Basic auth for git push/fetch ≤ 64 MiB). Optional `[github]` (`login`, `user_id`) passes `max.git` on the kernel command line to populate `/etc/gitconfig` with GitHub's noreply commit author.

## Design Rationale

- **Host-keyed reverse proxy over MITM egress proxy**: Injecting secrets at `/api/<name>/...` avoids installing a trusted MITM CA inside guests and leaves browser/`webread` traffic direct, at the cost of per-API configuration and no host-level enforcement beyond `allow`/`per_hour`.
- **Free-first Exa search**: Uses ~50/day of free Exa MCP searches before consuming paid keys while serializing free calls locally instead of sleeping on rate limits.
- **Resident Chromium with validated ARIA refs over `camoufox` or a browser daemon**: `camoufox` closes tabs on disconnect and lacks CDP; validating stored ARIA snapshots on each `run_code` entry prevents silent clicks on wrong elements without running a custom Playwright server daemon.
- **Host-served manuals over prompt-embedded docs or guest files**: Keeps tool-less turns small (~9.5k chars saved) and lets prompt/manual edits ship without rebuilding the guest image or restarting VMs.
