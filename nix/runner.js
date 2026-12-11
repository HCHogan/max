// `run_code` execution harness (`node /run/max/runner.js`). See
// docs/design/tools.md.
//
// stdin is one JSON object: {code}. code is an async function body;
// tools.<name>(args) calls one of Max's tools, as maxx does on the command
// line (tools.js): tools.show() and tools.video() leave the model
// something to see after the result, and tools.events() is the chat's
// rows as they come. max.browser() and max.page() reach the VM's browser
// (browser.js). stdout gets the program's result and nothing else: its
// console and its own writes go to stderr. The exit status is 0 when the
// program returned, 1 when it threw.
"use strict";

const { createRequire } = require("node:module");
const { format, inspect } = require("node:util");
const { browser, page, snapshot } = require("./browser.js");
const { ToolError, follow, request } = require("./tools.js");

const result = process.stdout.write.bind(process.stdout);
const log = text => process.stderr.write(text);
process.stdout.write = process.stderr.write.bind(process.stderr);
for (const level of ["log", "info", "warn", "error", "debug"]) {
  console[level] = (...values) => log(format(...values) + "\n");
}

async function main() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  const input = JSON.parse(Buffer.concat(chunks).toString("utf8"));
  // Tests have their own /work.
  const work = process.env.MAX_WORK ?? "/work";

  // A call's promise. Using one without await reads a field of a
  // Promise; say so instead of quietly giving undefined.
  const tracked = promise => new Proxy(promise, {
    get(target, key) {
      if (key === "then" || key === "catch" || key === "finally") return target[key].bind(target);
      if (typeof key === "symbol") return target[key];
      throw new TypeError("a tool call returns a Promise: await it first, as in const r = await tools.name(args)");
    },
  });
  const raw = (tool, args = {}) => {
    if (!args || typeof args !== "object" || Array.isArray(args)) throw new TypeError("a tool's arguments must be an object");
    return tracked(request(tool, args));
  };
  const call = (tool, args) => tracked(raw(tool, args).then(outcome => {
    if (outcome.ok) return outcome.value;
    throw new ToolError(tool, outcome.error);
  }));

  // Any name is a tool's, and maxx says which there are. The one that
  // isn't a call gives what it follows, to read with for await.
  const tools = new Proxy(Object.create(null), {
    get(_, name) {
      if (typeof name !== "string" || name === "then") return undefined;
      return name === "events" ? follow : args => call(name, args);
    },
  });
  const max = Object.freeze({ raw, browser, page, snapshot });
  const AsyncFunction = (async () => {}).constructor;
  // Node's require, as a file in /work would have it: a function made
  // from a string has none of its own, and programs reach for fs.
  const program = new AsyncFunction("tools", "max", "require", input.code);
  return program(tools, max, createRequire(`${work}/`));
}

function shown(value) {
  if (value === undefined) return "";
  if (typeof value === "string") return value;
  try {
    const json = JSON.stringify(value);
    if (json !== undefined) return json;
  } catch {}
  return inspect(value, { depth: 6 });
}

// The error's whole message and the program's own frames, by its own
// line numbers: the function's header takes two lines. Playwright says
// why in the lines after the first: what a click waited for and what was
// in its way, which elements a selector matched.
function failure(error) {
  if (!(error instanceof Error)) return `threw ${shown(error)}`;
  const lines = String(error.stack ?? error).trimEnd().split("\n");
  const first = lines.findIndex(line => /^ {4}at /.test(line));
  const message = first < 0 ? lines : lines.slice(0, first);
  const own = lines.slice(message.length).flatMap(line => {
    const at = /<anonymous>:(\d+):(\d+)\)$/.exec(line);
    return at ? [`    at the program's line ${at[1] - 2}, column ${at[2]}`] : [];
  });
  return [message.join("\n").trimEnd(), ...own].join("\n");
}

function exit(text, code) {
  result(text, () => process.stderr.write("", () => process.exit(code)));
}

main().then(value => exit(shown(value), 0), error => exit(failure(error), 1));
