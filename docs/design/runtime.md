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
- Every `Step::CallModel(Request)` sends `base + transcript` with the one fixed tool (`shell`). Requests are never trimmed mid-turn: a message keeps the pictures the turn's first call that showed it was sent with (one that was still downloading or unreadable then stays out for the rest of the turn), so earlier messages stay byte-identical for the prompt cache and for thinking blocks bound to the conversation. Only tool-result videos past the per-request duration budget are dropped, oldest first.
- Malformed tool calls receive an immediate error result inside `Run` and never reach the actor.
- Inputs arriving during `Calling` queue in `pending` and render as one `[新消息]` block on the next model call; inputs arriving during `Running` take effect once the current tool batch finishes. Plain messages never trigger a model call — only `Wake` inputs do.

### Token Accounting and Context Limits

`max-core` does not estimate tokens. `max-agent` attaches `tiktoken-rs` estimates to base items, follow-up inputs, and tool results, while `ModelOutput` carries the provider's reported usage. Request size is computed from the last non-zero provider input count plus subsequent incremental estimates, confining estimation drift to the latest delta.

- `available = C - output_reserve - C / 20` (reserving $5\%$ as estimation margin).
- `core_limit = min(available - base_tokens, C / 2)` (clamped to `0`).
- **Warning (`near_limit`)**: Once `transcript + pending > 0.9 * core_limit`, the next model call appends a one-time warning (`warned = true`) instructing Max to report findings/progress to the chat, hand remaining work to a background agent, and stop calling other tools. An idle turn past 90% ends immediately instead of waiting for the idle window.
- **Exhaustion (`at_limit`)**: True when `core_limit == 0` or (`transcript + pending > core_limit && warned`). The agent ends the turn (`End::Idle` if idle, otherwise `End::Failed(ContextExhausted)`). The next trigger projects a fresh context from the ledger.

### Handled Wakes, Retraction, and Interruption

- **Handled semantics**: Seen wakes become handled when a model call finishes with no tool calls (whether Max spoke or answered `[silence]`). A warned model that emits text *and* calls a tool (e.g., handing off to a background agent) also marks seen wakes handled so hitting the context limit does not emit a spurious error.
- **Retraction (`retract`)**: If a model call is in flight and has not emitted any spoken segment yet, `retract()` resets `Calling` to `ModelDue` so newly arrived follow-up messages can be merged into the request.
- **Interruption (`interrupt`)**: Synthesizes `cancelled` tool results for every in-flight `CallId` (required by OpenAI Responses, which expects an output for every `function_call`).

## Conversation Actor and Agent

Each active conversation has an **actor** in `max` (`crates/max/src/conversation/actor.rs`) and an **agent** in its VM (`max-agent`, `crates/max-agent/`). The actor owns the conversation's timeline: it is the single writer of its ledger, and knows nothing of turns. The agent runs Max's turns and keeps them: it owns the `Run`, the model stream and the tool calls of the open turn, and the record of every turn (see [The Agent's Database](storage-and-context.md#the-agents-database)). To the actor the agent is one more program of the conversation. It learns of the chat by following the ledger and writes by asking the actor, both over the bus (see [Program Tools, Event Stream, and `/stop` Rules](vm-and-jobs.md#program-tools-event-stream-and-stop-rules)), so the two share no state. `max` itself runs no turn and calls no model for one: its only model calls are the caption worker's.

- **Mailbox and I/O discipline**: The actor reads from an unbounded `mpsc` mailbox (preventing one slow chat from blocking platform intake or deadlocking cross-actor calls). It awaits only the database — never model streams, tools, the agent, or network — with one bounded exception: `/status` waits up to **2s** (`VM_WAIT`) for VM info and `/work` disk usage.
- **Unbound chats**: The conversation table drops all messages from unbound groups except `@maxx /bind <code>`. A DM becomes a conversation at the first message of an account that may open one: a bot owner, or an account listed in `direct_file`. Another account's DM is dropped, since every conversation has a VM that is always on. A DM conversation that exists goes on whoever its peer is.
- **Turns are the agent's (`max-agent/src/agent/running.rs`)**: A conversation has at most one turn open, and it is open only in its agent. `max` is asked for nothing to begin or end one.
  - *Begin*: the agent numbers the turn itself (`t#N`, one more than its last) and asks where the ledger ends: that row is the turn's `from`, which its base ends at. No turn begins in a conversation that is stopped, in an agent that is stopping, or in a chat without a row. What the turn's model reads the agent makes of the ledger's rows (see [Context Projection](storage-and-context.md#context-projection-and-prompt-cache-stability)).
  - *Say*: a segment is sent with `Chat.Say` as Max's own words, and names the last row the agent had read (`seen`).
  - *End*: the agent keeps what the turn came to and its run's record in its own database, and then tells whoever the turn left unanswered.

  `/kill` and `/stop` reach the agent as rows of the ledger, in their place among the others: reading one ends the open turn quietly, as interrupted, with its model calls and tasks let go of. The fence is the actor's and holds whatever the agent does: it sends nothing whose `seen` is before the last `/kill` or `/stop`, so a turn that hasn't read the order yet says nothing after it. A turn that wakes on rows from before the order begins and is ended at the order's row before it calls a model, since a model call is made only once the ledger is read to its head.
- **The agent's loop**: Selects between its own mailbox (what the turn's tasks report), the ledger's next rows, what it is asked at its own socket, the stop signal, and a single `sleep_until` deadline (the idle turn's `idle_window_secs`). After every event it reads the ledger up to its head, then `advance()` checks stopping/limits and calls `run.next_step()`, spawning model and tool tasks into `active.io`.
- **The agent reads the ledger (`max-agent/src/agent/reading.rs`)**: Nothing that commits a row tells the agent about it. It keeps a place in the ledger, as anyone who follows it does, and reads the rows after it in commit order: a row is shown to a running core as later turns will read it (a group message marked by how it addresses Max), a row the host marked as addressing Max (`addressed`) wakes him, and a message that continues a recent request may restart the call in flight. Rows the running turn said itself are skipped, since they are in its transcript, and so are rows up to the turn's `from`, which its base has; a wake among those still counts. What a command ordered (`kill`, `stop`, `start`) is not shown: it tells the agent whether the conversation is stopped, and a `kill` or a `stop` ends the running turn. The place is kept in the agent's database at every row, so an agent that comes anew reads on from it. A model call is issued only once the agent has read up to the head, so every row committed before a call is in it. Beside the ledger the agent is asked for wakes at a socket of its own (see [Waking and Intent Classification](#waking-and-intent-classification)); what is asked there and the ledger's rows come to the same loop, one at a time.
- **What the agent goes by**: The model, effort and persona are the agent's own settings, a file of the conversation's directory (`/work/.max/agent.json`), which it reads when a turn starts and changes on `/model`, `/effort` and `/persona` (`agent/commands.rs`); `max` keeps none of them. The conversation's own idle window is in the same file: it is read when a turn starts, and again after a tool call and when the window runs out, so a change applies to the turn that is open.
- **Stale tasks and guaranteed receipts**: Each I/O task gets a monotonically increasing `TaskId`; events from tasks no longer in `active.live` are dropped. A RAII `Report` guard ensures every model or tool task emits exactly one completion event (`ModelDone` / `ToolDone`) even on abort or panic, ordered after any `Said` segments.

### Streaming Replies and Retries

The model call task (`max-agent/src/model.rs`) streams deltas through `max-core`'s Lean-verified `Segmenter`. Each completed segment is reported immediately as `Did::Said`, said in the turn through the actor (committed to the database), and handed to the platform sender while the stream continues.

- Retryable model errors retry with exponential backoff (**1s, 2s, 4s, 8s**, up to provider `retries`) **only while no `Said` segment has been emitted**. Once anything has been spoken, errors fail immediately and the agent saves spoken text via `partial_output` to avoid duplicate messages.
- An empty reply (neither visible text nor a tool call) is retried the same way and fails the turn once retries run out (`the model's reply was empty`): a deliberate silence is the text `[silence]`, so an empty reply is never read as one. A call that stopped early (output limit, refusal, filter) is not retried and fails the turn. The usage of billed attempts that did not become the call's output is still written to `llm_usage`.

### Follow-Up Call Restart (`agent/follow_up.rs`)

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
  - `error: interrupted: Max restarted`
  - `error: internal error: <cause>`
  If no unhandled direct trigger exists (classifier or program wake), nothing is posted to the chat; the agent keeps the failure in its own database, as a wake that wakes nobody (source `failed`), so future turns see what failed.
- **Host attribution**: Error notices and command replies, the agent's as `max`'s own (`Chat.Tell`), are stored with `raw.said_by = "host"` and rendered to future turns as `sent by the system` so the model does not mimic their log tone.
- **Restarts and crashes**:
  - *`max` goes away (a restart, a crash)*: The actor has nothing of a turn to wind up. The agent finds its calls and streams broken. An idle turn has answered what it was asked and ends there, as an idle one does. A turn at work has no end: its model calls went through `max`. The agent comes again to the next `max` (1–30s backoff), ends that turn as `Lost`, and tells whoever it left unanswered if nothing had been said in it. A row whose reading broke off with `max`, before a turn began on it or a command was answered, is read again by the agent that comes next, once: if its reading breaks off a second time, the agent reads on after it. VM jobs, resident units and the agent itself continue running.
  - *The agent is stopped (its VM shuts down, its unit is restarted)*: No turn begins and an idle one ends at once. A turn at work gets **15s**, after which the agent ends it as `Interrupted` with partial output preserved and tells whoever it left unanswered.
  - *The agent dies (killed by its watchdog, a VM that crashed)*: The turn it had open has a beginning in its database and no end. The agent that starts next ends it as `Lost`, as above. It reads the ledger on from the last row the one before it kept, so what woke the lost turn doesn't wake Max again, and what came since does. Where the one before died before it kept the row that woke the turn, that row is read again and begins a turn anew, and nobody is told of the lost one.
  - *The agent fails at its own work (its database can't be written, the image's default model isn't one `max` has)*: Coming to `max` again mends nothing of that. A turn at work ends as `Failed` and whoever it left unanswered is told, as when a model call fails; otherwise whoever sent the row in hand, one that woke Max or a command, is told in one line. The agent begins again after the row.
  - *Actor error (e.g., DB outage)*: The actor exits; the conversation table spawns a fresh actor on the next message.

## Waking and Intent Classification

Two things wake Max: a row of the chat that addresses him, which the host marks, and a wake a program asks his agent for. Every other row is context.

- **Direct triggers (`addressed`)**: `@` mentions, replies to Max, and all DM messages. Ingest decides it in the transaction that commits the row, and the agent begins a turn when it reads the row; these are never rate-limited or classified.
- **Commands**: Committed as command rows and answered by whoever owns what they are about; never wake `Run`.
- **Program wakes**: A program's `maxx wake`, the classifier's verdict and the guest's own notices ask the conversation's agent (`io.maxx.Agent.Wake(text, source, rows)` at `/run/max/agent.sock`) and are no rows of the ledger: `max` knows nothing of them. The agent keeps each in its database, at the place in the conversation it came at (see [The Agent's Database](storage-and-context.md#the-agents-database)), and starts a turn on it or gives it to the open one, which is shown its line as `[新消息]`. A wake may say which rows it is for: once a model has seen them all, the wake is kept and wakes nobody. In a stopped conversation, and while the agent stops, a wake is refused (`Unavailable`); while `max` is away the call waits for the agent to be with `max` again, since a wake is kept only once its place among the rows is known.
- **The classifier (`max-intent`, `crates/max-agent/src/intent.rs`; its state machine is `max-core/src/intent.rs`)**: It is no part of the actor, nor of `max`: it is a program of the conversation's VM beside the agent. It follows the conversation's ledger over the bus as any program of the conversation does, asks `[llm.intent]` (a fast ~4B model, which `GET /llm` names under `intent`) through `/llm` about the chat's messages that neither address Max nor are his, and wakes him by asking the agent (`Agent.Wake`), as `maxx wake` does, as the source `intent`. It owns `/proactive`: it reads the command row in the ledger, checks the sender's rank, keeps the setting (`/work/.max/intent.json`) and answers. `/stop` and `/start` reach it as the rows they order: on `stop` it forgets what waits and what is in flight. Its state (`Intent`, a synchronous state machine) is in memory and resets when the classifier restarts; when only `max` went away, it keeps its count of wakes and forgets what it was asking about. At most one classification runs per conversation at a time; messages arriving meanwhile batch up to **30** rows.
  - *Prompt*: Shows the latest **15** messages plus the candidate batch, with a 1-line capability summary and **no persona** (including persona caused the small model to chime in on jokes). Uses positive and negative examples covering only two wake cases: calling Max without an `@` (including hand-typed `@maxx`), or an unanswered whole-chat factual/how-to question.
  - *Output and cap*: Requests one-line JSON with `reason` first (≤ 40 chars) followed by `trigger: bool` (`MAX_OUTPUT = 1000` tokens). A positive verdict is a wake `[判定：...]` for the batch's rows; the turn it starts shows those rows and the verdict last. Positive verdicts are capped at **20 judged wakes/hour** per conversation (`JUDGED_WAKES_PER_HOUR`), and one for rows that are all already `<= seen` wakes nobody.
- **Reply restraint in groups**: The group system prompt specifies a casual, concise register (three selectable lengths — brief, ordinary, detailed — with no hard character cap) and frames `[判定：...]` as an error-prone small-model guess so Max answers `[silence]` to most false wakes.

## Lifetimes, Cancellation Safety, and Timeouts

### Resource Termination Rules

Max does not use async drop. All resource lifecycles follow three patterns:

1. **Synchronous `Drop` only**: `Drop` may only initiate cleanup synchronously (never block or spawn).
2. **Bind external lifetimes to connections/OS primitives**: Model streams end when their HTTP request drops; VM tool calls end when the agent closes the call's stdin (triggering the guest to stop the unit); browser processes live inside their systemd unit cgroups; microVMs live as host systemd units.
3. **Explicit `close(self).await`**: Used only where draining, flushing, or exit status matters (`Scope::close`, shutdown order). `close` must remain drop-safe.

### Cancellation Safety Rules

- `select!` loops may only use cancel-safe branches: `mpsc::Receiver::recv`, `CancellationToken::cancelled`, `JoinSet::join_next`, `FramedRead::next` (with `LinesCodec` max length), and `sleep_until(deadline)` / pinned reused `Sleep`.
- Forbidden inside `select!` loops: `read_line`, `read_exact`, `write_all`, and allocating a fresh `sleep(duration)` per iteration.
- Never hold a lock across `.await`. Blocking work uses `spawn_blocking` with a cancellation flag (except strictly bounded work like hashing ≤ 64 MiB or bounded image decoding).

### Timeout and Sleep Inventory

`timeout(` and `sleep(` are permitted only at these documented boundaries:

| Location | Bound |
| --- | --- |
| VM tool calls | Guest `RuntimeMaxSec` (120s default / 600s max; background 6h / 24h) + 30s margin of the agent's (`GUEST_MARGIN`) |
| The bus's acts in the chat (`Chat.Send`, `Say`, `Tell`, `Edit`, `Recall`, `React`, `Members.Mute`) | Per-chat `call_time_secs` (default 60s, range 10–600s) |
| VM boot / attach / sweep | Boot 60s, attach 10s (100ms poll, each question to the guest's systemd capped by the same deadline); sweep every 1m for VMs to boot again, in which a running VM's guest has 50s to answer before it is attached to again |
| `max vm-check`'s commands | Each command's unit is asked after every 100ms until it has ended; no limit of its own, since what a call runs has the guest's `RuntimeMaxSec` |
| `/status` VM query | `VM_WAIT = 2s` combined for the guest's systemd + host `/work` disk walk |
| The bus's `io.maxx.Ledger` | 10s wait for the conversation's actor to give a place in its ledger |
| `maxx events` | 1–30s backoff before it follows the ledger again once its stream has ended |
| `max-agent` | One `sleep_until` in its main loop for the idle turn's `idle_window_secs` (default 300s); 30s for the rows up to the ledger's head to come by its stream before a run goes on, after which it comes to `max` again; model retry backoff 1/2/4/8s; the tool calls' 30s margin over the guest's `RuntimeMaxSec`; 1–30s backoff before it comes again to a `max` that went away; an interval's tick in its main loop every third of the unit's `WatchdogSec` (5m), at which it tells systemd that it is there; 15s for a turn at work to end once the agent is told to stop; a model's next chunk is waited for 30s longer than `/llm` waits, so that `max` is the one to give up; the classifier's model call 60s |
| Model & worker calls | Stream idle timeout per provider, at `/llm`; caption 2m, tried again after 60s; download 10s connect / 60s total, tried again after 1s, 4s, 60s and 300s; a picture asked for with `?variant=model` waited for 10s past its row's receipt (250ms poll); keyed API 10s connect / 60s chunk; web search 10s connect / 30s for each source's whole answer |
| Platform & shutdown | Typing 5s; QQ proactive pacing (1m window); shutdown graces: intake 5s, table 25s, sender drain 15s, runtime 10s |

## Design Rationale

- **In-house sans-I/O loop over agent frameworks (`rig`, `yoagent`, etc.)**: External frameworks bundle provider clients and session stores that conflict with `max-llm` and the SQLite ledger, while adding tens of thousands of lines for a loop that fits cleanly in `max-core`.
- **Restart-on-follow-up over input debouncing**: Holding direct triggers for a quiet window adds latency to ~93% of messages where no follow-up arrives and risks losing held messages on restart. Restarting a silent in-flight call costs zero latency on single messages while still merging split thoughts.
- **Example-driven 4B classifier without pre-gates**: Replays showed example-based prompting raised hand-typed `@maxx` recall from 52% to 95% while cutting false wakes and `[silence]` replies; removing "follow-up to Max" stopped cascading wake loops.
- **Register-based brevity over hard character caps**: Numeric character caps in prompts or host truncation caused dense semicolon-packed replies and broke requested code/explanations; specifying a register and letting the model choose among three lengths preserved tone while curbing walls of text.
- **No turn checkpointing or mid-turn handover**: Resuming turns across deploys or handing off exhausted cores requires multi-snapshot schemas, side-effect deduplication, and permission re-checks for events that occur rarely and are trivially resolved by re-asking.
