# The LLM client is our own crate, avouch

Max talks to model providers through
[avouch](https://github.com/HCHogan/avouch), a client of our own in a
repository of its own, published on crates.io, on reqwest and
sse-stream. `max-llm` is what
lies between it and the core.

## Context

Max speaks three protocols, Responses, Chat Completions and Anthropic's
Messages, to several providers, and passes reasoning back unchanged: an
encrypted Responses item, a signed thinking block or a Chat message's
own reasoning fields go back byte for byte, to the model that wrote
them. Anthropic caches a prefix only where a request marks it, and
NInfer only where told as well.

## Decision

avouch lowers a request of its own neutral items and reads a stream one
event at a time, without I/O; a client of its streams the call. Small
structs cover only the dozen or so fields that are read; everything else
stays raw JSON in an item's `opaque` and is passed back. What is common
to the protocols, such as where the stable prefix ends or how hard the
model thinks, is said once; a protocol's own settings are typed values
only its codec reads.

What is Max's stays in `max-llm`: which pictures a request carries and
where, beside the rows they came in; where its cache marks go, from the
shape of its base context; Max's wording for what is left out; and how
the output's tokens are shared among its items.

## Why

A library for the protocol, async-openai in its "bring your own types"
mode, was the other way:

- In that mode the request and response types are written by hand
  anyway, which leaves the library doing nothing but sending requests and
  parsing SSE.
- Each of its streams starts a task with `tokio::spawn` that Max doesn't
  control, against the rule that every task belongs to a `Scope`
  ([Runtime structure](../architecture.md#runtime-structure)).
- When a connection drops midway, its stream simply ends without an
  error, so a cut-off answer looks complete.
- It releases a breaking minor version roughly once a month.

For Messages, Anthropic publishes no Rust SDK, and the community crates
have the same choice to make: typed requests that drop what they don't
model, where a thinking block must go back exactly as it came, and
streams of their own.

The client was first written inside `max-llm`, on the core's own types.
It moved out because nothing of it is Max's: a crate that knows nothing
of the core keeps protocol changes out of Max's history, can be tested
and, later, proved alone, and is of use to others. As with `qqbot`, the
protocol layer mustn't grow into Max's shape.

## Cost

Every protocol change is ours to follow, now in two repositories: a fix
in avouch reaches Max with its release, which the nightly pins take only
after seven days ([Pins move nightly](pins-move-nightly.md)); one that
can't wait is taken by hand.
Each call copies the request's text into avouch's items; the pictures
are shared, not copied. The client is tested against real responses
recorded from five providers, in avouch, and `max-llm` replays them
through its own side.
