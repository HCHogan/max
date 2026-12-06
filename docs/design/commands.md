# Commands

Commands are run by the conversation actor itself, not by the core (see
[The conversation actor](actor.md#state-and-events)); their messages and
replies are entered in the ledger like any other, and a running core is
shown both, as it is shown other rows. The parser is
`crates/max/src/command.rs`, the commands are in
`conversation/actor/commands.rs`. `command::SPECS` lists every command
with a line on what it does and its arguments: the parser takes no name
outside it, a test checks that each name, choice and flag in it parses,
and Discord's slash commands are made from it with `Command::rank`.

## Syntax

- A command is `/` or a full-width `／` followed by its name; things like
  `/nix/store` aren't commands, and `!` isn't a prefix. In a group a
  command must also @ Max, since other bots there read `/` commands too;
  without the @ it is an ordinary message. A reply to Max doesn't count as
  an @. In a private chat no @ is needed. Help text in groups is written as
  `@maxx /…`.
- On Discord the commands are also slash commands, with options and
  suggestions; one used is entered as the typed command would be (see
  [Slash commands](discord.md#slash-commands)).
- QQ's command panel (`/v2/panels`, or "高级设置" in the management console)
  only fills a command into the input box; the user presses send and Max
  gets an ordinary message, so the panel and typing take the same path. The
  panel is the command list, so there is no `/help`. It can't show
  parameter hints and is visible to the whole group. It is registered for
  groups (`scope: group`, `target_type: all`) and changed with
  `PUT /v2/panels/{panel_id}`, not in code: `status` for everyone, `kill`
  for administrators only. Names are without the `/`, which QQ adds; a name
  is at most 7 Chinese characters, a description 15; a panel has at most 20
  items, a bot 20 panels.

## Replies

- A reply looks like a log, so that it is plainly not something Max said in
  a turn: a `text` code block whose first line is the result, with further
  lines below it. It doesn't repeat the command, which is right above it.
  The tone is brief and mechanical, in English: `switched to …`,
  `error: …`, `refused: Max's owners only`. A fence inside the content (a
  persona, say) lengthens the block's fence. `/status` alone is Markdown of
  its own, in short groups of lines (below).
- Replies are marked `sent by the system` like the host's error lines (see
  [What the group sees](actor.md#what-the-group-sees)), so the next core
  doesn't take their tone for its own.
- A change that a running turn doesn't see says when it takes effect: with
  no turn running, `takes effect from the next reply`; with one,
  `takes effect when the running turn ends, after 5 minutes idle`, the
  minutes being that turn's idle window. The model and persona are fixed
  when a turn starts (the context is projected for the model's window, and
  the persona is in the system prompt), so `/model`, `/effort` and
  `/persona` take effect from the next turn. So do `/clear` and
  `/unclear`: a turn's base context is projected once, when it starts, and
  a running turn keeps the rows it began with, each trigger within its
  idle window prolonging it
  (`cleared: earlier messages are out of the context; takes effect when the running turn ends, after 5 minutes idle; @maxx /unclear brings them back`).
  `/config` says when its change takes effect, which differs by setting.

## Who may run what

| Rank needed | Commands |
| --- | --- |
| Anyone | `/status`; `/model`, `/effort`, `/proactive` and `/persona` without arguments; `/model list`; `/config` without a value |
| The group owner and administrators | `/kill`, `/stop`, `/start`, changing `/persona`, `/clear`, `/unclear`, setting with `/config` |
| The group owner, or the other party of a private chat | `/link`, `/unlink` |
| Max's owners, or the other party of a private chat | changing `/model`, `/effort`, `/proactive` |
| Max's owners | `/bind` |

Each rank includes those above it. A private chat belongs to the other
party, so they may change its model, effort and proactivity, which affect
only that chat, and link it to other conversations. A link exposes the
whole conversation to another one, so in a group it is the owner's to
make, not the administrators'. `/bind` brings a new group to Max and stays
the owners'. Without the rank the reply is `refused: Max's owners only`,
`refused: the group owner only` or `refused: the group owner and admins
only`. The ranks themselves are in [Permissions](identity.md#permissions).

## The commands

- **`/status`**: native Markdown in short groups of lines, a blank line
  between them (no outer code block, so narrow mobile bubbles wrap cleanly
  without clipping or stray syntax highlighting). A colon follows each
  bold key (`**core**: idle`), as QQ swallows a space right after bold and
  the key would run into its value. The groups:
  1. Max's version (`**maxx**: \`20261123.4999d8f\``; `MAX_VERSION` in the
     flake, `dev` outside it), the short model name (after the last `/`)
     and effort for the next reply on its own line (`**model**: \`…\``;
     where the conversation's `/model` names a model the configuration no
     longer has, the default that replies instead and the one that is
     gone, `` **model**: `gpt-5.6-luna · xhigh` · default, `old` no longer configured ``), a
     state line (`**core**`, `**state**: stopped` after `/stop`,
     `**context**: >#N` after `/clear`, and hourly wakes), and a line for
     `**proactive**`, VM `**links**` (`→c#N` / `←c#N`) and any `/config`
     overrides.
  2. Model call usage for this conversation (not background agents') over
     24 hours and 7 days, one line each
     (`**24h**: \`$5.31\` · 34.2M / 360k · 79.8% cache`, or `none`).
  3. The VM (below): OS and arch on its own line, memory and `/work`
     together, and units.
  4. Uptime of maxx, the VM when running, and the host
     (`**uptime**: maxx 2m 42s · vm 3d 4h · host 4d 2h`).
  The persona isn't shown; see `/persona`.
- **The VM in `/status`**:

  ```markdown
  **vm**: NixOS 26.05.20261108.ac588ef · x86_64
  **memory**: 1.21G / 7.76G · **/work**: 264M
  **units**: 1 running · 1 failed · 1 timer
  - ✗ `scrape` · failed (exit-code) 5m 12s
  - `web` · 3d 4h · 182M · 2 restarts
  ```

  - A running guest is asked (`Vm::about`, `vm/about.rs`): one line over SSH
    reads `/run/current-system/nixos-version`, `/proc/uptime` and
    `/proc/meminfo`, and runs `systemctl show` for the units the files in
    `/work/.max/systemd` name (the names read on the host's side). Memory is
    `MemTotal` less `MemAvailable`, of `MemTotal`. Timers that are waiting
    or running, and their services between runs (`dead`), are counted
    (`N timers`); failed or unloaded units (`not installed`, `bad-setting`,
    `error`) are listed first with `✗`, then running services (with
    duration, memory and restarts), then the rest, a timer in any other
    state among them, at most 12 lines then `and N more`.
  - A VM that isn't running isn't started for it: `**vm**: off`, no
    `memory`, and the non-timer service names plus timer count. One that
    runs and hasn't answered in 2 seconds is `**vm**: no answer`.
  - `/work` is counted on the host's side (`vm::taken`), whether or not the
    VM runs, as `du` counts: the blocks under it, a file with several names
    once, no link followed. After 2 seconds it stops at `>12.3G`.
  - The actor waits for both together, at most those 2 seconds. It waits on
    nothing else of a guest's.
- **`/kill`** ends the running turn quietly (see
  [Cancellation](actor.md#cancellation)) and has the guest stop every
  background command, agents among them (`systemctl stop 'max-job-*.service'`, in a task
  of its own); resident units Max keeps run on. No reply: someone stopped it on
  purpose.
- **`/stop`** and **`/start`** leave Max in the chat without replying, and
  bring it back; see [Commands](context.md#commands) in the context's
  design, where what they change is described.
- **`/model`** picks a `provider/model`, `/model list` lists them, and
  `/model default` goes back to the configuration's default; **`/effort`**
  sets only the reasoning effort, and `default` unsets it; see
  [Models](config.md#models).
- **`/proactive on|off`** switches classification of chatter; see
  [Intent](intent.md).
- **`/persona`** shows the persona; with text it sets it; `clear`, `reset`
  and `default` return to the default. The default persona and the rules
  say what to do rather than what not to (a list of don'ts puts each thing
  in front of the model). The one list of don'ts is QQ's red lines, in
  QQ's notes (see [QQ](qq.md#maxs-tools-for-the-group)), so they hold
  whatever the persona, and only on QQ.
- **`/clear`** and **`/unclear`** move and remove the context's
  watermark; **`/config`** shows and sets the
  conversation's limits. See [Commands](context.md#commands) and
  [Settings a conversation sets](config.md#settings-a-conversation-sets).
- **`/bind`** joins a group to a conversation, new or one of the old
  platform's that the adapter names; on QQ, see
  [The official QQ bot](qq.md#groups-and-private-chats).
- **`/link`** and **`/unlink`** let one conversation's Max enter another's
  VM; see [Entering another conversation's VM](vm.md#entering-another-conversations-vm).
