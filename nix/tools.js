// Max's tools for a program in JS, which a script imports or requires:
//
//   import { tools } from "/run/max/tools.js";
//   console.log(await tools.history({ who: "小明", limit: 5 }));
//   for await (const row of tools.events({ after: 123 })) …
//
// A call gives the tool's output, or throws a ToolError with the
// failure's code.
// A tool is `maxx`'s, the guest's program (crates/max-agent): a call runs
// `maxx --outcome <name> -` with its arguments as JSON on standard input,
// and reads the one line it prints, {ok: true, value} or {ok: false,
// error: {code, message}}. Nothing of a tool is known here but that
// `events` is no call, and that `show` takes a picture's bytes too. See
// docs/design/tools.md.
"use strict";

const { spawn } = require("node:child_process");
const { randomUUID } = require("node:crypto");
const { mkdir, writeFile } = require("node:fs/promises");
const { basename } = require("node:path");
const { createInterface } = require("node:readline");

const failed = (code, message) => ({ ok: false, error: { code, message } });
// On the PATH in a VM; tests name their own.
const maxx = () => process.env.MAXX_COMMAND ?? "maxx";

class ToolError extends Error {
  constructor(tool, error) {
    super(`${tool}: ${error.message} (${error.code})`);
    this.name = "ToolError";
    this.code = error.code;
  }
}

// A picture's bytes as a file of this call's own under /work, where the
// agent reads it: what `show` is given in their place. The next calls
// clear them away. Outside a call of Max's own there is nobody to see it,
// which maxx says of a path too.
async function pictured(bytes) {
  const call = process.env.MAX_CALL;
  if (!call) return { path: "" };
  const dir = `.max/shown/${basename(call)}`;
  const work = process.env.MAX_WORK ?? "/work";
  await mkdir(`${work}/${dir}`, { recursive: true });
  const name = randomUUID();
  await writeFile(`${work}/${dir}/${name}`, bytes);
  return { path: `/work/${dir}/${name}` };
}

// One call of the tool a program names `name`: its outcome, {ok: true,
// value} or {ok: false, error: {code, message}}.
async function request(name, args = {}) {
  if (name === "events") {
    return failed("bad_arguments", "events isn't a call: it gives the rows as they come, for await (const row of tools.events(args))");
  }
  if (name === "show" && args instanceof Uint8Array) args = await pictured(args);
  return new Promise(resolve => {
    const child = spawn(maxx(), ["--outcome", name, "-"], { stdio: ["pipe", "pipe", "inherit"] });
    const out = [];
    child.stdout.on("data", chunk => out.push(chunk));
    child.on("error", error => resolve(failed("unreachable", `maxx didn't start: ${error.message}`)));
    child.on("close", status => {
      const said = Buffer.concat(out).toString("utf8");
      try {
        const outcome = JSON.parse(said);
        if (outcome?.ok === true) return resolve({ ok: true, value: outcome.value });
        if (outcome?.ok === false && outcome.error) return resolve({ ok: false, error: outcome.error });
      } catch {}
      resolve(failed("failed", `maxx didn't say how the call went (status ${status}): ${said.slice(0, 300)}`));
    });
    // One that ended before it read them says why itself.
    child.stdin.on("error", () => {});
    child.stdin.end(JSON.stringify(args));
  });
}

// The chat's rows as they come, from after `after` or from now: what
// `maxx events` prints, a row a line. It goes on until the program stops
// reading, and maxx comes to max again by itself.
async function* follow({ after, full } = {}) {
  const args = JSON.stringify({ ...(after === undefined ? {} : { after }), ...(full ? { full: true } : {}) });
  const child = spawn(maxx(), ["events", args], { stdio: ["ignore", "pipe", "inherit"] });
  const ended = new Promise(resolve => {
    child.on("error", error => resolve(`maxx didn't start: ${error.message}`));
    child.on("close", status => resolve(`maxx events ended with status ${status}`));
  });
  try {
    for await (const line of createInterface({ input: child.stdout })) {
      if (line !== "") yield JSON.parse(line);
    }
    throw new ToolError("events", { code: "failed", message: await ended });
  } finally {
    child.kill();
  }
}

// tools.<name>(args) is the call's value, or a ToolError thrown;
// tools.events(args) the rows as they come.
const tools = new Proxy(Object.create(null), {
  get(_, name) {
    // No promise itself, whatever awaits it.
    if (typeof name !== "string" || name === "then") return undefined;
    if (name === "events") return follow;
    return async (args = {}) => {
      const outcome = await request(name, args);
      if (outcome.ok) return outcome.value;
      throw new ToolError(name, outcome.error);
    };
  },
});

module.exports = { ToolError, follow, request, tools };
