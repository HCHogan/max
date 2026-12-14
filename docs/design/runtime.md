# Runtime: Host Tasks, the Agent, and Lifetimes

The host is a set of long-lived tasks in one `Scope` that move events from the gateways to the ledger and serve VMs. The default agent in each VM is one loop that turns those events into turns. This document covers both runtimes and the lifetime rules they share.

## Host Tasks

### Ingest (`crates/max/src/ingest.rs`)

Each adapter's gateway sends `Inbound` messages to an inbox. For each message, ingest:

1. **Binds** it to a sandbox (`bound`). A known source goes to its sandbox. In an unbound chat, a DM from a bot owner or an account in `direct_file` creates a new sandbox, `/host bind <code>` redeems a code, and everything else is dropped. Binding has the VM owner keep the sandbox's VM on.
2. **Fetches** its files concurrently, each within its budget (see [platforms.md](platforms.md#file-fetching-and-ssrf-protection)). A file that fails is recorded as `sha256: null` with an `error`. The message is kept.
3. **Queues** it on its sandbox's queue, which writes events strictly in arrival order once their files are in. A slow file delays only its own sandbox.
4. **Records** it in the ledger (idempotent on the platform id) and moves the hub's `head` watch. If the event is new and starts with `/host`, `host::heard` answers it (see [operations.md](operations.md#host-commands)).

The resume sequence a gateway saves is the lesser of the newest one received and the one before the oldest event still fetching. So a crash or shutdown re-delivers exactly what wasn't written, and the ledger's idempotency absorbs the overlap.

### The Hub and Following

The hub holds the database, the store, the adapters, the VM owner, and a `watch` of the ledger's newest event id. `GET /events` reads the sandbox's events after the cursor in batches of 200, and when there are none it waits on the watch. Every event has to be read from the ledger, so a slow reader costs nothing and can never miss one.

### Acting (`crates/max/src/post.rs`)

A send, edit, recall, reaction, or native call goes to the adapter first. The result is recorded as an event only once the platform has accepted it, with the platform's id, so the gateway's echo of the same message is deduplicated. Typing is throttled to once every 3 s per source and is never recorded.

## The Default Agent (`crates/max-agent`)

`max-agent.service` runs one agent per VM. It holds no fact the host doesn't have: its database (`/work/.max/agent.db`) is a copy of the events plus its own wakes, turns and settings, and it can be rebuilt from `after=0`.

### The Loop

At start the agent opens its database, reads `/info`, binds `/run/max/agent.sock`, and follows `/events` after the last event it kept. Then it loops over a `select!`:

- **An event**: store it, and handle it further only if it is past the *wake cursor*. With no cursor, the first boot takes `info.head`, so an agent never wakes on history.
- **A connection on the agent socket**: re-read the wakes that programs wrote into the database (`maxx wake`, background-command notices).
- **A finished task**: a model call's output or a `shell` call's result, fed to the turn's state machine.
- **The idle deadline**: end the waiting turn.
- **The watchdog's beat**: tell systemd the loop came round. The units have `WatchdogSec=300`, so an agent or classifier stuck on something that never comes is killed and started again. An agent at `/work/.max/agent` is watched too, and sends `WATCHDOG=1` to `$NOTIFY_SOCKET`.
- **SIGTERM**: interrupt the turn, record it, and exit.

When the event stream ends, the agent waits 2 s, reads `/info` again, and follows from its last event. The open turn goes on through the outage. Until it has kept the head `/info` gave at its start, it begins no turn: a database rebuilt from `after=0` would otherwise give a program's wake a tail cut in old history.

### What Wakes Max

An event is *live* when its id is past `info.resumed_after`. Events from before the sandbox was last started are read but wake nothing.

- A live event from someone else that **addresses** Max wakes a turn, as does a follow-up message from someone who addressed Max in the open turn. When that follow-up comes within a minute of their address while the model is called, the call has sent nothing, and Max has said nothing since the address, the call is **taken back** and made again with the follow-up; at most three in a row.
- Any other live message, when `/proactive` is on (the default), goes to the **classifier**, `max-intent.service`. The classifier batches up to 30 messages and asks the image's intent model whether the chat wants Max. A yes becomes a wake row `[判定：<reason>]`, written as `maxx wake` writes one, with the reason cut to 40 characters, at most 20 an hour. See [The Classifier](#the-classifier-max-intent).
- **Programs** wake Max with `maxx wake`, which writes a wake row with its source (`--source`, else the calling unit, else `program`) and pokes the socket. Background commands report their end this way.
- A **failed turn** with no event to reply to leaves a wake row saying so, which the next turn reads.

The saved cursor stays before the first direct wake no turn has answered, so a wake survives an agent restart.

### Commands

`/model`, `/effort`, `/persona`, `/idle <60–7200>`, `/proactive`, `/clear`, `/unclear`, `/kill` and `/status`, first in a message or after mentions of Max, are the agent's; `/host …` is the host's and wakes nothing. Anyone in the chat may ask what is set (`/status`, and the settings without an argument) and `/kill` a turn that runs away. Changing a setting, `/clear` and `/unclear` are for the chat's owner and admins, the bot's owners, and the person in a direct chat; others are told so. This is a guard against slips in a busy group, not a wall: the VM is the whole chat's, so anyone can have Max change the agent's database. They change the chat's settings in the agent's database, over the image's defaults in `/etc/max/agent.json`. The answer is a fenced reply, sent only for a live command. `/kill` interrupts the turn and stops every `max-job-*` and `max-call-*` unit.

### The Classifier (`max-intent`)

`max-intent.service` is the image's second program, a unit beside the agent whichever agent runs. It follows `/events` from the head at its start, keeps the last 64 events in memory, and reads `/proactive` and the lines before a batch from the agent's database without writing to it: the agent resumes its stream after the newest event it kept, so the events there must be only the ones it took in. It passes over Max's own messages, commands (`/kill` drops the batch it has), messages that address Max, and the messages of someone who addressed Max while the newest turn in the database runs: the agent wakes that turn for them itself. Its batches and hourly cap are in memory, so a restart drops the batch being judged and judges nothing from before.

#### Design Rationale

The classifier is a program of the sandbox that wakes Max, like a background command's notice, not a branch of the agent's loop. A replaced agent (`/work/.max/agent`) gets the classifier's wakes without carrying a classifier, a classifier that fails restarts without touching a turn, and the agent's loop has only the turn and its own inputs. The price is a second follower of `/events` and a copy of the agent's follow-up rule, read from the turn rows rather than shared in memory.

### Turns (`run.rs`)

A turn is a state machine without IO, `Run`. It is given a base (the projected context and the wakes) and answers `next_step()` with one of three steps:

- `CallModel(items)`.
- `RunTools(calls)`, all due calls at once.
- `Idle`.

The agent feeds it model outputs, tool results, new chat lines (shown at the next model call as a `[新消息]` block), and new wakes. An output with no tool calls ends a round and answers the wakes it was shown. The turn then waits.

- **Idle end**: a waiting turn ends after the chat's `/idle` seconds, or the model's `idle_window_secs` (default 300). Its record (model, cut points, outcome, usage, transcript) is kept in `turns`, and the next turn starts from a fresh base.
- **Context limit**: a turn may add what the window leaves after the base, the output (`max_output`, else an eighth of the window) and a 5% margin, and at most half the window. At 90% of that, the model gets one wrap-up note. A turn past its limit after that note, or whose base leaves no room, ends.
- **Outcomes**: `answered`, `silent`, `interrupted`, or `failed: <why>`.

### Speaking (`speak.rs`, `split.rs`)

A model call streams through a splitter:

- A blank line outside code ends a message.
- `<reply:N>` makes the message a reply to event `N`. It is posted to `N`'s source; untagged messages go to the source of the event that last addressed Max.
- `<react:N:emoji>` reacts to `N`.
- `<media:prefix>` attaches a file of the sandbox.
- `<silence>` says nothing.
- `<@N>` stays in the text, and the host turns it into a mention.

Each message is posted as soon as it is complete. Where the source shows typing, the sign is renewed every 5 s while the turn works on a wake from the chat, or after it has said something since it last waited; a program's or the classifier's wake shows none until Max speaks, as it often comes to nothing. A call that fails before streaming any text is retried up to the model's `retries`. Once anything has been said, it isn't retried. A send the host refuses is fed back to the model as `（这条没发出去：…）`.

### Failure and Fallback

A failed turn replies `error: <why>` to the newest direct wake, or leaves a wake row when there is none. If the agent process itself keeps failing (3 starts within 120 s), systemd starts `max-agent-fallback.service`. The fallback posts the last 40 journal lines of the failed agent to the first source and then idles. See [vm-and-jobs.md](vm-and-jobs.md#the-agent-unit-and-its-fallback).

## Lifetimes, Cancellation Safety, and Timeouts

### Resource Termination Rules

- **Host tasks belong to a `Scope`.** `Scope::close(grace)` cancels every task's token, waits up to the grace, then aborts the rest and waits for them. Dropping a `Scope` aborts at once. No async drop: a resource that needs cleanup is cleaned by the task that owns it, when its token fires.
- **Database transactions roll back when dropped.** An aborted task never leaves a partial write.
- **An HTTP response stream ends with its connection.** A model stream that the guest drops is dropped upstream, and its bytes go to the meter as far as they came.
- **VMs are not max's resources.** They are host systemd units. max starts and stops them, and neither its exit nor its crash touches them. A link tunnel (`/connect`) is a task of the VM owner's scope and ends with max.
- **Guest work is guest systemd units.** A `shell` call's unit stops when the agent closes its stdin, so a turn interrupted by `/kill`, an idle end, or the agent's exit stops its calls. A background command runs until it ends, is stopped, or reaches its `RuntimeMaxSec`.

### Cancellation Safety Rules

- A `select!` loop holds only cancel-safe branches: channel and `watch` receives, `JoinSet::join_next`, accepts, signals, sleeps, and reads that keep a partial line buffered. Work that must not be lost half-done (a send, a database write) runs in a task the loop joins, never as a `select!` branch.
- The agent's loop takes each branch's result before deciding anything, and persists the wake cursor after every event, so being cancelled between branches loses nothing that a restart doesn't re-read.
- The HTTP server drops a connection whose caller has already hung up before reading it, so a call that waited in the socket's backlog through a max restart isn't begun for nobody. A route that has begun runs as the connection's task, and dropping it drops its transaction.

### Timeout and Sleep Inventory

Every `timeout(`, `timeout_at(`, `sleep(`, `sleep_until(` and `interval(` in the Rust code, and the client and database timeouts that stand in for them:

| Where | What | Duration |
| --- | --- | --- |
| `max/src/llm.rs` | `timeout` on the upstream's response headers and on each chunk | the provider's `stream_idle_timeout_secs` (default 120 s) |
| `max/src/llm.rs` | client connect timeout | 10 s |
| `max/src/api.rs` | `timeout` on the response headers (`IDLE`) and each chunk | 60 s; connect 10 s |
| `max/src/search.rs` | client connect / whole request (`ANSWER`) | 10 s / 30 s |
| `max/src/fetch.rs` | `timeout_at` over a file's budget, both tries | pictures 10 s, other files 20 s; connect 5 s |
| `max/src/fetch.rs` | `sleep` before the one retry (`AGAIN`) | 500 ms |
| `max/src/scope.rs` | `timeout(grace)` in `Scope::close` | caller's grace |
| `max/src/lib.rs` | `GRACE` for closing the root scope | 10 s |
| `max-cli/src/main.rs` | `runtime.shutdown_timeout` (`SHUTDOWN`) | 10 s |
| `max/src/vm/owner.rs` | `interval` between sweeps (`SWEEP`) | 60 s |
| `max/src/vm/owner.rs` | `timeout` around one boot | 70 s (`BOOT` + 10 s) |
| `max/src/vm/machine.rs` | `timeout_at` for a guest's first answer, `sleep` between asks (`RETRY`) | boot 60 s, attach 10 s; 100 ms |
| `max/src/vm/machine.rs` | `timeout` on a sweep's question to a running guest | 50 s (`ANSWER`) |
| `max/src/vm/systemd.rs` | `sleep` between asks after a `vm-check` unit (`ENDED`) | 100 ms |
| `max-db/src/db.rs` | SQLite busy timeout / pool acquire timeout | 5 s / 30 s (10 s in tests) |
| `max-agent/src/agent.rs` | `sleep_until` the waiting turn's idle deadline | `/idle` or the model's `idle_window_secs` |
| `max-agent/src/agent.rs`, `max-agent/src/intent/serve.rs` | `sleep` before following the events again | 2 s |
| `max-agent/src/agent/follow.rs` | `interval` renewing the typing sign (`TYPING`) | 5 s |
| `max-agent/src/watchdog.rs` | `interval` of the watchdog's beats | a third of `WatchdogSec`, 100 s |
| `max-agent/src/agent.rs` | LLM client idle timeout per chunk | 120 s |
| `max-agent/src/bin/maxx.rs` | `sleep` before `maxx events` follows again | 2 s |
| `max-agent/src/db.rs` | SQLite busy timeout | 10 s |
| `max-agent/src/web.rs` | client timeout on a search source's whole answer (`ANSWER`) | 30 s; connect 10 s |
| `max-agent/src/tools.rs` | a `shell` call's `RuntimeMaxSec`, passed to `maxx jobs` | 120 s default, 600 s max; background 6 h, 24 h max |
| `max/src/scope.rs` tests | paused-time `sleep` | 1 s, 3600 s |
| `max/src/tests.rs` | `timeout` on a `head` change that must not come | 200 ms |
| `max/src/tests.rs`, `max/src/http.rs` tests | `Scope::close` grace | 5 s |
| `max-agent/src/agent/tests.rs` | `sleep` to let the agent read a line | 20 ms |

Rate windows that wait for nothing but refuse instead: QQ sends 60 a minute overall and 20 per chat, `/host` codes valid 10 minutes, and typing once every 3 s.

## Design Rationale

- **One queue per sandbox, not one global writer queue**: per-sandbox order is what a reader needs, and a large file in one chat shouldn't hold up every other chat.
- **The resume point trails unwritten events**: re-delivery plus idempotent recording is simpler and safer than persisting in-flight downloads.
- **A turn as a state machine without IO**: the agent's IO (streams, units, the host) is all in the loop, so `Run` is tested step by step without a runtime, and the loop's one-pass tests run against a fake host.
- **Commands open to everyone**: a sandbox's access is the whole chat's by design, so ranking who may `/model` or `/kill` would protect nothing a member couldn't do through Max anyway.
- **The cursor kept behind unanswered wakes**: an agent restart, a deploy or a crash then re-reads the wake instead of losing it, and the agent needs no other durable queue.
- **Retries only before text**: a stream that broke after some messages were posted can't be retried without repeating them, and the chat already has a partial answer.
