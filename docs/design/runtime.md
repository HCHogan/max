# Runtime: Core, Actor, Intent, and Lifetimes

This document covers how a conversation runs: waking Max on inbound messages (`Intent`), driving an active turn (`Conversation` actor + sans-I/O `Run` state machine), and enforcing structured concurrency, cancellation safety, and timeouts.

## Turn State Machine (`max-core::run::Run`)

`Run` (`crates/max-core/src/run.rs`) is a pure, synchronous state machine. It performs no I/O, never spawns tasks, and never reads the clock. Invalid state transitions (e.g., `ModelOutput` when not calling, unknown `CallId`, or any input after a terminal phase) return `Err(Rejected)` without mutating state.

```mermaid
stateDiagram-v2
    [*] --> ModelDue
    ModelDue --> Calling: next_step() -> CallModel
    Calling --> ModelDue: retract() (before first Said)
    Calling --> ToolsDue: model_output (with tool calls)
    Calling --> Waiting: model_output (no tool calls)
    ToolsDue --> Running: next_step() -> RunTools
    Running --> ModelDue: all tool_result() received
    Waiting --> ModelDue: Input::Wake arrives
    Waiting --> [*]: idle window / near_limit -> Answered or Silent
    Calling --> Failed: model error
    ModelDue --> Failed: ContextExhausted
    ModelDue --> Interrupted: interrupt()
    Calling --> Interrupted: interrupt()
    Running --> Interrupted: interrupt() (cancels pending calls)
```

### Fixed Inputs and Request Construction

- A turn starts with a fixed `RunSpec` (`model`, context `window` $C$, optional `max_output` defaulting to $C/8$), an immutable `base` context (system prompt, fixed tools, turn-aligned raw tail, volatile block), and an append-only `transcript`.
- Every `Step::CallModel(Request)` sends `base + transcript` with the two fixed tools (`run_code`, `shell`). Requests are never trimmed mid-turn: a message keeps the pictures the turn's first call that showed it was sent with (one that was still downloading or unreadable then stays out for the rest of the turn), so earlier messages stay byte-identical for the prompt cache and for thinking blocks bound to the conversation. Only tool-result videos past the per-request duration budget are dropped, oldest first.
- Malformed tool calls receive an immediate error result inside `Run` and never reach the actor.
- Inputs arriving during `Calling` queue in `pending` and render as one `[新消息]` block on the next model call; inputs arriving during `Running` take effect once the current tool batch finishes. Plain messages never trigger a model call — only `Wake` inputs do.

### Token Accounting and Context Limits

`max-core` does not estimate tokens. `max` attaches `tiktoken-rs` estimates to base items, follow-up inputs, and tool results, while `ModelOutput` carries the provider's reported usage. Request size is computed from the last non-zero provider input count plus subsequent incremental estimates, confining estimation drift to the latest delta.

- `available = C - output_reserve - C / 20` (reserving $5\%$ as estimation margin).
- `core_limit = min(available - base_tokens, C / 2)` (clamped to `0`).
- **Warning (`near_limit`)**: Once `transcript + pending > 0.9 * core_limit`, the next model call appends a one-time warning (`warned = true`) instructing Max to report findings/progress to the chat, hand remaining work to a background agent, and stop calling other tools. An idle turn past 90% ends immediately instead of waiting for the idle window.
- **Exhaustion (`at_limit`)**: True when `core_limit == 0` or (`transcript + pending > core_limit && warned`). The agent ends the turn (`End::Idle` if idle, otherwise `End::Failed(ContextExhausted)`). The next trigger projects a fresh context from the ledger.

### Handled Wakes, Retraction, and Interruption

- **Handled semantics**: Seen wakes become handled when a model call finishes with no tool calls (whether Max spoke or answered `[silence]`). A warned model that emits text *and* calls a tool (e.g., handing off to a background agent) also marks seen wakes handled so hitting the context limit does not emit a spurious error.
- **Retraction (`retract`)**: If a model call is in flight and has not emitted any spoken segment yet, `retract()` resets `Calling` to `ModelDue` so newly arrived follow-up messages can be merged into the request.
- **Interruption (`interrupt`)**: Synthesizes `cancelled` tool results for every in-flight `CallId` (required by OpenAI Responses, which expects an output for every `function_call`).

## Conversation Actor and Agent (`crates/max/src/conversation/`)

Each active conversation runs two tasks. The **actor** (`actor.rs`) owns the conversation's timeline: it is the single writer of its ledger and keeps the one turn that may be open. The **agent** (`agent.rs`) runs Max's turns: it owns the `Run`, the model stream and the tool calls of the open turn. To the actor the agent is one more program of the conversation. It learns of the chat by following the ledger and writes by asking the actor, so the two share no state and the agent can move out of the process.

- **Mailbox and I/O discipline**: The actor reads from an unbounded `mpsc` mailbox (preventing one slow chat from blocking platform intake or deadlocking cross-actor calls). It awaits only the database — never model streams, tools, the agent, or network — with one bounded exception: `/status` waits up to **2s** (`VM_WAIT`) for VM info and `/work` disk usage.
- **Unbound chats**: The conversation table drops all messages from unbound groups except `@maxx /bind <code>`. A DM becomes a conversation at the first message of an account that may open one: a bot owner, or an account listed in `direct_file`. Another account's DM is dropped, since every conversation has a VM that is always on. A DM conversation that exists goes on whoever its peer is.
- **The open turn (`actor/turning.rs`)**: The agent asks three things of the actor.
  - *Start*: the agent names the wakes and what the base is projected with (system prompt, context window, memory file). The actor refuses when the conversation is stopped, max is stopping, a turn is open, or every row the wakes are for is at or before the last `/kill` or `/stop`; otherwise it projects the base up to the ledger's head, writes the `turns` row, and answers with the turn, its `from` and the context.
  - *Say*: commits and sends a segment in the turn. It is refused once the turn is closed.
  - *Show*: renders a row committed since the turn began as the turn's model reads it, which takes the database: its mark, the roster lines of whoever the turn hasn't met, the pictures of what it quotes. The agent feeds its run what comes back; the actor keeps the roster and the last row's time with the open turn.
  - *Finish*: writes the turn's record and outcome; the turn is no longer open.

  The actor closes a turn under the agent for `/kill`, `/stop`, and a shutdown's grace running out: from that moment nothing is said in it, the model calls made in it through `/llm` are cut and later ones refused (see [Background Coding Agents](vm-and-jobs.md#background-coding-agents-fx)), and the agent is told, stops its tasks and finishes the turn with what its run came to. An agent that was told and doesn't finish within the shutdown's grace (20s) has the turn ended for it, as interrupted and without a record. So the fence is the actor's and holds whatever the agent does.
- **The agent's loop**: Selects between its own mailbox (what the turn's tasks report), the ledger's next rows, the actor closing the turn, the stop signal, and a single `sleep_until` deadline (the idle turn's `idle_window_secs`). After every event it reads the ledger up to its head, then `advance()` checks stopping/limits and calls `run.next_step()`, spawning model and tool tasks into `active.io`.
- **The agent reads the ledger (`agent/reading.rs`)**: Nothing that commits a row tells the agent about it. It keeps a place in the ledger, as anyone who follows it does, and reads the rows after it in commit order: a row is shown to a running core as later turns will read it (a group message marked by how it addresses Max), a row with a `wake` wakes Max, and a message that continues a recent request may restart the call in flight. Rows of the running turn itself are skipped, since they are in its transcript, and so are rows up to the turn's `from`, which its base has; a wake among those still counts. What a command ordered (`kill`, `stop`, `start`) is not shown, but tells the agent whether the conversation is stopped. A model call is issued only once the agent has read up to the head, so every row committed before a call is in it.
- **What the agent goes by**: The model, effort and persona are the agent's own settings, which it reads when a turn starts and changes on `/model`, `/effort` and `/persona` (`agent/commands.rs`). The conversation's own idle window is read then too, and again after the host answers a command, after a tool call, and when the window runs out, so a change applies to the turn that is open.
- **Stale tasks and guaranteed receipts**: Each I/O task gets a monotonically increasing `TaskId`; events from tasks no longer in `active.live` are dropped. A RAII `Report` guard ensures every model or tool task emits exactly one completion event (`ModelDone` / `ToolDone`) even on abort or panic, ordered after any `Said` segments.

### Streaming Replies and Retries

The model call task (`conversation/model.rs`) streams deltas through `max-core`'s Lean-verified `Segmenter`. Each completed segment is reported immediately as `Did::Said`, said in the turn through the actor (committed to the database), and handed to the platform sender while the stream continues.

- Retryable model errors retry with exponential backoff (**1s, 2s, 4s, 8s**, up to provider `retries`) **only while no `Said` segment has been emitted**. Once anything has been spoken, errors fail immediately and the agent saves spoken text via `partial_output` to avoid duplicate messages.
- An empty reply (neither visible text nor a tool call) is retried the same way and fails the turn once retries run out (`the model's reply was empty`): a deliberate silence is the text `[silence]`, so an empty reply is never read as one. A call that stopped early (output limit, refusal, filter) is not retried and fails the turn. The usage of billed attempts that did not become the call's output is still written to `llm_usage`.
- Seeing a `run_code` or `shell` tool call in the stream triggers eager VM boot in the background.

### Follow-Up Call Restart (`follow_up.rs`)

Direct triggers are never held back with a debounce timer. Instead, if a user who addressed Max within the last **60s** (`FOLLOW_UP`) sends another message not directed at someone else (no other `@` or quote), the agent aborts and restarts the in-flight model call **provided**:

1. The current call has emitted no spoken text yet;
2. The turn has not spoken since that user addressed Max; and
3. The call has been restarted fewer than **3 times** (`MOST_RESTARTS`) since the last completed model call.

Classifier and program wakes never restart an in-flight call.

### User-Visible Status, Errors, and Restarts

- **Typing indicator** (Discord only): Refreshed every **5s** while calling the model or running tools for an unhandled direct trigger (or after Max speaks on a classifier/program wake), and stopped while idle.
- **Error notifications**: When a turn fails or is interrupted by shutdown, if an unhandled direct trigger exists, the newest one is replied to with a fenced `text` code block (whitespace collapsed, truncated at 2,000 chars):
  - `error: model request failed: <cause>`
  - `error: context limit reached (<tokens>/<limit> tokens)`
  - `error: interrupted: server is restarting`
  - `error: internal error: <cause>`
  If no unhandled direct trigger exists (classifier or program wake), nothing is posted to the chat; an internal row (`said_by: "failed"`) is committed so future turns see what failed.
- **Host attribution**: Error notices and command replies are stored with `raw.said_by = "host"` and rendered to future turns as `sent by the system` so the model does not mimic their log tone.
- **Restarts and crashes**:
  - *Graceful restart (`SIGTERM`)*: Active turns get a **20s** grace period; unfinished turns end as `Interrupted` with partial output preserved. VM jobs and resident units continue running.
  - *Crash*: On startup, any turn in `turns` lacking a `turn_outcomes` row is closed as `Lost`.
  - *Actor or agent error (e.g., DB outage)*: An agent that ends by itself ends the actor too. The actor closes unfinished turns as `Lost`, replies to the newest direct trigger of an open turn that said nothing, if possible, and exits; the conversation table spawns a fresh actor and agent on the next message.

## Waking and Intent Classification

What wakes Max is a property of a row: its `wake` names the source, and a row without one is context.

- **Direct triggers (`wake = "direct"`)**: `@` mentions, replies to Max, and all DM messages. Ingest decides it in the transaction that commits the row, and the actor wakes on it at once; these are never rate-limited or classified.
- **Commands**: Committed as command rows and answered by whoever owns what they are about; never wake `Run`.
- **Program wakes**: A program's `maxx wake`, the classifier's verdict and VM notices are rows only Max reads, each with its source as `wake`. A wake may say which rows it is for: once a model has seen them all, the row is committed and wakes nobody.
- **The classifier (`conversation/intent.rs`, `max-core/src/intent.rs`)**: It is no part of the actor. It follows the conversation's ledger as any program of the conversation does, asks `[llm.intent]` (a fast ~4B model) about the chat's messages that neither address Max nor are his, and wakes him through the same request a guest's `maxx wake` makes, as the source `intent`. It owns `/proactive`: it reads the command row in the ledger, checks the sender's rank, keeps the setting and answers. `/stop` and `/start` reach it as the rows they order: on `stop` it forgets what waits and what is in flight. Its state (`Intent`, a synchronous state machine) is in memory and resets on restart. At most one classification runs per conversation at a time; messages arriving meanwhile batch up to **30** rows.
  - *Prompt*: Shows the latest **15** messages plus the candidate batch, with a 1-line capability summary and **no persona** (including persona caused the small model to chime in on jokes). Uses positive and negative examples covering only two wake cases: calling Max without an `@` (including hand-typed `@maxx`), or an unanswered whole-chat factual/how-to question.
  - *Output and cap*: Requests one-line JSON with `reason` first (≤ 40 chars) followed by `trigger: bool` (`MAX_OUTPUT = 1000` tokens). A positive verdict becomes an internal row `[判定：...]` whose `raw.for` lists the batch's rows; the turn it starts shows those rows and the verdict last. Positive verdicts are capped at **20 judged wakes/hour** per conversation (`JUDGED_WAKES_PER_HOUR`), and one for rows that are all already `<= seen` wakes nobody.
- **Reply restraint in groups**: The group system prompt specifies a casual, concise register (three selectable lengths — brief, ordinary, detailed — with no hard character cap) and frames `[判定：...]` as an error-prone small-model guess so Max answers `[silence]` to most false wakes.

## Lifetimes, Cancellation Safety, and Timeouts

### Resource Termination Rules

Max does not use async drop. All resource lifecycles follow three patterns:

1. **Synchronous `Drop` only**: `Drop` may only initiate cleanup synchronously (never block or spawn).
2. **Bind external lifetimes to connections/OS primitives**: Model streams end when their HTTP request drops; VM tool calls end when the SSH channel sends EOF (triggering the guest to stop the unit); browser processes live inside their systemd unit cgroups; microVMs live as host systemd units.
3. **Explicit `close(self).await`**: Used only where draining, flushing, or exit status matters (`Scope::close`, shutdown order). `close` must remain drop-safe.

### Cancellation Safety Rules

- `select!` loops may only use cancel-safe branches: `mpsc::Receiver::recv`, `CancellationToken::cancelled`, `JoinSet::join_next`, `FramedRead::next` (with `LinesCodec` max length), and `sleep_until(deadline)` / pinned reused `Sleep`.
- Forbidden inside `select!` loops: `read_line`, `read_exact`, `write_all`, and allocating a fresh `sleep(duration)` per iteration.
- Never hold a lock across `.await`. Blocking work uses `spawn_blocking` with a cancellation flag (except strictly bounded work like hashing ≤ 64 MiB or bounded image decoding).

### Timeout and Sleep Inventory

`timeout(` and `sleep(` are permitted only at these documented boundaries:

| Location | Bound |
| --- | --- |
| Agent and actor main loops | One `sleep_until` each: the agent's `idle_window_secs` (default 300s), the actor's `stop_grace` (20s) for an open turn; no turn wall-clock limit |
| VM tool calls | Guest `RuntimeMaxSec` (120s default / 600s max; background 6h / 24h) + 30s host margin (`GUEST_MARGIN`) |
| Host tool calls from VM | Per-chat `call_time_secs` (default 60s, range 10–600s); HTTP service outer cap 600s |
| VM boot / attach / SSH | Boot 60s, attach 10s (100ms poll); SSH keepalive 30s × 3 missed; sweep every 1m for VMs to attach to or boot again |
| `/status` VM query | `VM_WAIT = 2s` combined for the guest's systemd + host `/work` disk walk |
| Event stream (`GET /events`) and the bus's `io.maxx.Ledger` | 10s wait for the conversation's actor to give a place in its ledger; 30s heartbeat (`maxx events` reconnects after 90s idle, 1–30s backoff) |
| `max-agent` | Its own `sleep_until` for the idle window, the model retry backoff and the tool calls' 30s margin, as the agent inside `max` has them; 1–30s backoff before it comes again to a `max` that went away; 15s for a turn at work to end once the agent is told to stop; a model's next chunk is waited for 30s longer than `/llm` waits, so that `max` is the one to give up; its classifier's model call 60s, as the one inside `max` |
| The bus's `io.maxx.Turn` | 10s between the replies of an open turn's stream that say only that `max` is there, which is when a stream whose agent is gone is found out |
| Model & worker calls | Stream idle timeout per provider; turn retry backoff 1/2/4/8s; intent 60s; caption 2m; download 10s connect / 60s total; keyed API 10s connect / 60s chunk |
| Platform & shutdown | Typing 5s; QQ proactive pacing (1m window); shutdown graces: intake 5s, stop 20s, table 25s, sender drain 15s, runtime 10s |

## Design Rationale

- **In-house sans-I/O loop over agent frameworks (`rig`, `yoagent`, etc.)**: External frameworks bundle provider clients and session stores that conflict with `max-llm` and the SQLite ledger, while adding tens of thousands of lines for a loop that fits cleanly in `max-core`.
- **Restart-on-follow-up over input debouncing**: Holding direct triggers for a quiet window adds latency to ~93% of messages where no follow-up arrives and risks losing held messages on restart. Restarting a silent in-flight call costs zero latency on single messages while still merging split thoughts.
- **Example-driven 4B classifier without pre-gates**: Replays showed example-based prompting raised hand-typed `@maxx` recall from 52% to 95% while cutting false wakes and `[silence]` replies; removing "follow-up to Max" stopped cascading wake loops.
- **Register-based brevity over hard character caps**: Numeric character caps in prompts or host truncation caused dense semicolon-packed replies and broke requested code/explanations; specifying a register and letting the model choose among three lengths preserved tone while curbing walls of text.
- **No turn checkpointing or mid-turn handover**: Resuming turns across deploys or handing off exhausted cores requires multi-snapshot schemas, side-effect deduplication, and permission re-checks for events that occur rarely and are trivially resolved by re-asking.
