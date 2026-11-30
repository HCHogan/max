# What is seldom done is read from a manual when it is

The system prompt says when to do what takes more than one tool; how to
do it, where that is seldom done, is a manual Max reads with `help`
(`maxx help units`, `agent`, `browser`). What is in them is under
[Manuals](../design/tools.md#pure-codemode).

## Context

Every turn carries the whole system prompt, and most turns are chat: in
three weeks of the production records, nearly a fifth of the turns were
the classifier's guesses, most answered with `[silence]`, and more than a
third used no tool at all. With everything in it, the prompt's rules come
to some 9,500 characters, more than half of them on tools, and the longest
paragraphs are on what few turns do:

| What | Turns that did it | Characters |
|---|---|---|
| Resident programs: units, `maxx wake`, `say`, `events` | 2–3% | 1,630 |
| A background agent | about 1% | 726 |
| The browser's launch flags, opencli | under 0.5% | about 300 |
| Entering a linked conversation's VM | none | 369 |

What turns use most, `web_search`, `webread`, `history`, `Promise.all`,
`show`, a chat's files, is in from 6% to 38% of them.

The prompt is the same for every conversation and cached, so what it
carries costs little in money. What it costs is attention: a turn that
only has to judge whether to speak reads a page on systemd timers first.

## Decision

- What is seldom done keeps a sentence in the prompt that says when, and
  names the manual; the manual says how. It is read with `help`, a host
  tool, from `shell` as `maxx help <topic>` and from a program as
  `tools.help({topic})`, so the tools array stays as it is.
- What a turn reads every time stays: how the records read (marks such as
  `sent by maxx say`, `max-wake`), the rules, and a tool's own guide, which
  is in its declaration.
- What only a few conversations have rides with them: the legend of
  `[能进的会话]` and `[能进来的会话]` is in the block, which is there only
  where a link is.
- The manuals are written with the prompt, in `max_core::prompt`, and
  served by the host, so changing one changes no guest image.

## Why

- A model has to think of a thing to read its manual, and that was where
  hiding failed before: `web_search` in a skill went unused, and prices and
  plots were answered from memory. So what Max must decide to do of its own
  accord is never hidden; only the how of what the prompt has already
  named is.
- What is moved is slow anyway: a unit, an agent, a browser with
  extensions take minutes, and a round to read a manual first is nothing
  beside them. What is fast and common stays, since each round is a wait
  in the chat.

## Cost

- One more round before a unit, an agent or a browser flag. When Max skips
  the manual, it guesses, and learns from the failure or from `fx --help`.
- A turn that hears of a finished agent hasn't read the agent manual, so
  the prompt keeps what such a turn needs: the report is the last part of
  the output.
- Two places to keep true where there was one: the sentence in the prompt
  and its manual.

## Alternatives

- **Everything in the prompt**, as it was: simplest, but every turn reads
  what a few percent use.
- **Manuals as files in the guest image** (`/run/max/docs/units.md`): a
  `cat` reads them and they sit with the guest's scripts they describe,
  but changing a word would change the image, and a new image restarts
  every VM.
- **Skills that change the tool set**, or Responses' `tool_search`: the
  tools here are two, `shell` and `run_code`, and what is missing is text,
  not tools.
- **A prompt per kind of turn** (the classifier's guesses without the tool
  pages): one cached prefix would become several, and a guess that turns
  into work would find its tools undescribed.
