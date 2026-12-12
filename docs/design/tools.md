# Tools, the Browser, and the Host Proxies

The default agent gives the model one tool, `shell`. Everything Max can do beyond running a command is a command in the VM (`maxx`), a function for programs (`tools.js`, `browser.js`), or an HTTP route of the host that those call. The host's side of each is in [protocol.md](../protocol.md).

## One Tool (`shell`)

`shell {command, workdir?, timeout_ms?, background?}` runs `bash -lc <command>` in the VM as root, in `/work` by default, with no input. The result is the exit status and the combined output, up to 16 KiB as head and tail, plus the file in `/work/.max/out/` that holds all of it.

- **Foreground**: 120 s by default, at most 600 s. The call is a `max-call-*` unit, and it stops when the turn lets go of it.
- **Background**: 6 h by default, at most 24 h. The call is a `max-job-*` unit whose name comes back at once. Its end comes back as a wake, `[max-job-… 完成]`.
- **Pictures and video**: `maxx show <path>` attaches up to 4 files from `/work` to the call's result, so the model sees them and the chat doesn't. A video is shown only to a model with `video`.
- **Malformed calls**: a call to an unknown tool, bad arguments, or an empty command is answered as the call's result with the reason, and the turn goes on.

Calls in one output run concurrently. A login shell reads `/work/.profile`, so what Max puts there applies to every call.

## `maxx`

`maxx` is the agent crate's CLI (`crates/max-agent/src/bin/maxx.rs`), wrapped by `nix/maxx.nix`, which also runs `maxx jobs` (`max-jobs.sh`), `maxx units apply` (`max-units.sh`) and `maxx connect` (`connect.js`). Every command prints JSON. A failure goes to stderr with a non-zero exit.

| Command | Does |
| --- | --- |
| `history [words…] [--who] [--after] [--before] [--limit]`, `history --id N [--raw]` | Searches or reads the agent's copy of the events (see [storage-and-context.md](storage-and-context.md#memory-and-history)). |
| `send [--to source] [--reply-to N] [--media prefix]… [--silent] text` | Posts a message, written as Max writes replies. Defaults to the sandbox's first source. |
| `react N emoji`, `edit N text`, `delete N` | Acts on a message, in the source it belongs to. |
| `native [--to source] METHOD path [JSON]` | Calls the platform's own API inside the chat. Prints `{event, body}`, where `event` is the `X-Max-Event-Id`. |
| `events [--after N]` | Follows the event stream and prints one line per event, from the head or after `N`. When the stream ends it follows again after 2 s. |
| `media get prefix [path]`, `media put path` | Downloads a file of the sandbox (to `/work/chat/` by default), or uploads one and prints its sha256. |
| `show path` | Attaches a picture or video to the current call's result. Works only inside a call. |
| `web-search words [--limit N]` | `POST /web/search`. |
| `wake [--source name] text` | Writes a wake for the agent and pokes its socket. The source defaults to the calling unit, else `program`. |
| `units apply` | Installs `/work/.max/systemd/` (see [vm-and-jobs.md](vm-and-jobs.md#resident-programs-workmaxsystemd)). |

`maxx --outcome NAME -` reads one command's arguments as JSON on stdin and prints `{ok, value}` or `{ok: false, error: {code, message}}`. This is how programs call tools.

## Programs (`tools.js`)

A Node program imports `tools` from `/run/max/tools.js`. `await tools.<name>(args)` runs `maxx --outcome <name> -` and resolves to its value, or throws a `ToolError` with the code and message. `follow()` wraps `maxx events`. Programs batch, loop and run concurrently in a way that single tool calls can't, and a program run as a resident unit can follow the chat and act on it. Python and anything else call `maxx` or the host's HTTP routes directly.

## Resident Headless Chromium

`max-browser.service` is one headless Chromium with its profile in `/work/.max/chromium`, reachable over CDP at `127.0.0.1:9222`. The first program that wants it starts it, and it keeps its tabs until the VM stops. `/run/max/browser.js` connects Playwright (`playwright-core`, bundled in the image) to it and exports three functions: `browser()`, `page()`, and `snapshot(page)`, which returns the page's accessibility tree with refs to act on. An action waits 10 s for its element and a navigation 30 s, unless the call gives a timeout. The unit has a 2 GiB memory cap, and tabs, cookies and logins survive across turns.

## `webread`

`webread <url>` prints a page's readable text. It allows 5 redirects, 20 s in total with a 10 s connect, and at most 10 MiB.

## Web Search (`POST /web/search`)

The host searches with Exa: first through the keyless MCP endpoint (when `search.free` is on, one at a time), then through the keys in `search.api_key_file`, in order. At most 4 searches run at once across all sandboxes. A key that answers 401, 402 or 403 rests for an hour. A 429 rests for its `Retry-After` (at most 24 h), or 60 s for the keyless endpoint and 1 s for a key when the header is missing. Results are at most 10, with titles cut to 200 characters and snippets to 400. The host does the search, not the guest, because the keys and their rate limits are shared among all sandboxes.

## Host-Keyed API Proxy (`/api/{name}/{path}`)

Each `[api.<name>]` gives a sandbox a third-party API without giving it the key.

- **Configuration**: `base_url`, `secret_file`, `headers` and `query` (where `{secret}` stands for the key; at least one must contain it), `allow` (rules like `POST /emails`, with `*` for one path segment and `**` for the rest; all calls when unset), `per_hour` (a global hourly cap counted in memory), and `about` (shown to the model through `/info`).
- **Path confinement**: the path is normalised and must stay under `base_url`. `..` and encoded tricks can't leave it. `TRACE` and `CONNECT` are refused.
- **Headers**: the caller's `Authorization`, hop-by-hop headers, `Accept-Encoding`, `Expect` and method-override headers are dropped before the configured ones are added. Redirects aren't followed, so the key never goes to another origin. A response header that contains the key isn't passed back.
- **Limits**: 10 s to connect, 60 s for the response headers and between chunks, no total timeout, and 64 MiB of request body.

## Design Rationale

- **One fixed tool**: the tool list is the head of every request, so keeping it constant keeps the prompt cache. A command line composes and batches where separate tools would each cost a round trip, and new capabilities are new commands, not schema changes.
- **Tools in the VM, not in the agent**: `maxx` is the same for the model, for a program, for a resident unit and for an operator in `maxx-ssh`. The agent doesn't need to know any of them.
- **Keys on the host**: a guest is root and runs arbitrary code, so any key it holds is the chat's. Proxies with path confinement, allow rules and hourly caps give a sandbox exactly the calls configured.
- **A resident browser instead of per-call browsers**: logins, tabs and cookies survive across turns, and a script drives the same browser Max looks at.
