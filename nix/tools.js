// Unified guest tool client used by `runner.js` (`tools.<name>`), `maxx`, and
// standalone Node scripts. Dispatches host tools via `client.js` and guest-local
// tools (`show`, `video`, `webread`, `units apply`) from `local.json`. A host
// tool that sends a file takes its bytes by an upload first, and `file` brings
// its bytes by a download: the host doesn't read or write /work. See
// docs/design/tools.md.
"use strict";

const { execFile, spawn } = require("node:child_process");
const { randomUUID } = require("node:crypto");
const { createReadStream, createWriteStream } = require("node:fs");
const { mkdir, rename, stat, unlink } = require("node:fs/promises");
const { dirname } = require("node:path");
const { Readable } = require("node:stream");
const { pipeline } = require("node:stream/promises");
const { MAX, ToolError, connect, events } = require("./client.js");
const { failed, image, local: at } = require("./shown.js");
const { watch } = require("./video.js");
// The guest's own, as the command line and the system prompt read them
// too: {name, words, run, turn, description, guide, inputSchema,
// outputSchema}, and stream for one that isn't a call.
const LOCAL = require("./local.json");

const local = new Map(LOCAL.map(tool => [tool.name, tool]));

// What Node does itself, each with its outcome as a call's.
const OWN = {
  // A picture's bytes take the place of the arguments, in a program.
  show: (work, args) => {
    const src = args instanceof Uint8Array ? args : args.path;
    if (typeof src !== "string" && !(src instanceof Uint8Array)) {
      return failed("bad_arguments", "show takes {path}, a picture under /work, or a picture's bytes");
    }
    return image(work, src);
  },
  video: (work, { path, start, end }) => {
    if (typeof path !== "string") return failed("bad_arguments", "video takes {path}, such as /work/chat/a.mp4, with start and end");
    return watch(work, path, { start, end });
  },
  // The guest's webread, which says a page as JSON when asked to
  // (webread.py): from the PATH, as ffmpeg is.
  webread: (_work, { url, offset, max }) => {
    const count = value => value === undefined || (Number.isInteger(value) && value >= 0);
    if (typeof url !== "string" || !count(offset) || !count(max)) {
      return failed("bad_arguments", "webread takes {url}, with offset and max, which are whole numbers of characters");
    }
    const options = [["--offset", offset], ["--max", max]].flatMap(([flag, value]) => (value === undefined ? [] : [flag, String(value)]));
    return new Promise(resolve => {
      execFile(process.env.MAXX_WEBREAD ?? "webread", ["--json", ...options, "--", url], { maxBuffer: 64 << 20 }, (error, stdout, stderr) => {
        if (error) {
          // Its own word for it, after its name; 2 is a wrong address.
          const why = stderr.trim().replace(/^webread[：:]\s*/, "") || error.message;
          return resolve(failed(error.code === 2 ? "bad_arguments" : typeof error.code === "number" ? "failed" : "unreachable", why));
        }
        try {
          resolve({ ok: true, value: JSON.parse(stdout) });
        } catch {
          resolve(failed("failed", `webread didn't say what it read: ${stdout.slice(0, 300)}`));
        }
      });
    });
  },
};

// The host's tools that send files of the guest's: the paths among a
// call's arguments, the most bytes one may have, and whether the call names
// one file or a list. The file's bytes go to the host before the call (POST
// /media), which then knows them by their hash.
const SENDS = {
  send_image: { paths: args => [args.path], most: 10 << 20, one: true },
  send_file: { paths: args => [args.path], most: 200 << 20, one: true },
  send_voice: { paths: args => [args.path], most: 16 << 20, one: true },
  send_components: { paths: args => args.files ?? [], most: 200 << 20, one: false },
};

// What max answered a /media request with, as a call's outcome.
async function answered(response) {
  const text = await response.text();
  try {
    const outcome = JSON.parse(text);
    if (outcome?.ok === true) return { ok: true, value: outcome.value };
    if (outcome?.ok === false && outcome.error) return { ok: false, error: outcome.error };
  } catch {}
  return failed("refused", `max answered ${response.status}: ${text.slice(0, 200)}`);
}

// Gives max the bytes of the file at path, at most `most` of them: its
// outcome's value is their hash.
async function upload(url, work, path, most) {
  const file = at(work, path);
  let about;
  try {
    about = await stat(file);
  } catch (error) {
    return error.code === "ENOENT" ? failed("not_found", `${path} doesn't exist`) : failed("unreadable", `can't read ${path}: ${error.message}`);
  }
  if (!about.isFile()) return failed("bad_path", `${path} isn't a regular file`);
  if (about.size > most) return failed("too_big", `${path} is over ${most >> 20} MiB`);
  if (about.size === 0) return failed("empty", `${path} is empty`);
  try {
    const response = await fetch(new URL("/media", url), {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: Readable.toWeb(createReadStream(file)),
      duplex: "half",
    });
    const outcome = await answered(response);
    return outcome.ok ? { ok: true, value: outcome.value.sha256 } : outcome;
  } catch (error) {
    return failed("unreachable", `${path} didn't reach max (${error.cause?.message ?? error.message})`);
  }
}

// Brings the stored file handle names to the path under /work that max
// said it goes to, in place of what was there.
async function download(url, work, handle, path) {
  const file = at(work, path);
  const partial = `${file}.${randomUUID()}.part`;
  try {
    const response = await fetch(new URL(`/media/${encodeURIComponent(handle)}`, url));
    if (!response.ok) return answered(response);
    await mkdir(dirname(file), { recursive: true });
    await pipeline(Readable.fromWeb(response.body), createWriteStream(partial));
    await rename(partial, file);
    return { ok: true };
  } catch (error) {
    await unlink(partial).catch(() => {});
    return failed("unreachable", `${handle} didn't come from max (${error.cause?.message ?? error.message})`);
  }
}

// One of the guest's commands: maxx with its words and its arguments as
// JSON, which bin/maxx gives the tool's script. Its outcome is the JSON
// it printed, or why it failed.
function command(tool, args) {
  return new Promise(resolve => {
    let child;
    try {
      child = spawn(process.env.MAXX_COMMAND ?? "maxx", [...tool.words, JSON.stringify(args)], { stdio: ["ignore", "pipe", "pipe"] });
    } catch (error) {
      return resolve(failed("unreachable", `maxx didn't start: ${error.message}`));
    }
    const out = [];
    const err = [];
    child.stdout.on("data", chunk => out.push(chunk));
    child.stderr.on("data", chunk => err.push(chunk));
    child.on("error", error => resolve(failed("unreachable", `maxx didn't start: ${error.message}`)));
    child.on("close", status => {
      const said = Buffer.concat(out).toString("utf8");
      const why = Buffer.concat(err).toString("utf8").trim();
      if (status !== 0) {
        // 2 is a command line's own: what it was given is wrong.
        return resolve(failed(status === 2 ? "bad_arguments" : "failed", why || `it ended with status ${status}`));
      }
      try {
        resolve({ ok: true, value: JSON.parse(said) });
      } catch {
        resolve(failed("failed", `it didn't say how it went: ${said.slice(0, 300)}`));
      }
    });
  });
}

// Max's tools at url, with /work at work: request(name, args)
// calls one, the guest's own or the host's, and its outcome is {ok:
// true, value} or {ok: false, error: {code, message}}; list() is all of
// them with their schemas, the host's first; follow(args) is the chat's
// rows as they come.
function open({ url = MAX, work = "/work" } = {}) {
  const client = connect({ url });

  // One of the host's tools. A file it sends is uploaded first, and one
  // `file` fetches is downloaded after; arguments the host will refuse go
  // to it as they are, for its word on them.
  async function host(name, args) {
    const sends = SENDS[name];
    if (sends && args !== null && typeof args === "object") {
      const paths = sends.paths(args);
      if (Array.isArray(paths) && paths.every(path => typeof path === "string" && path !== "")) {
        const uploaded = [];
        for (const path of paths) {
          const sent = await upload(url, work, path, sends.most);
          if (!sent.ok) return sent;
          uploaded.push(sent.value);
        }
        args = { ...args, uploaded: sends.one ? uploaded[0] : uploaded };
      }
    }
    const outcome = await client.request(name, args);
    if (name === "file" && outcome.ok) {
      const fetched = await download(url, work, args.handle, outcome.value.path);
      if (!fetched.ok) return fetched;
    }
    return outcome;
  }

  async function request(name, args) {
    const tool = local.get(name);
    if (!tool) return host(name, args);
    if (tool.stream) return failed("bad_arguments", `${name} isn't a call: it gives the rows as they come, for await (const row of tools.${name}(args))`);
    if (tool.run === "node") return OWN[name](work, args);
    return command(tool, args);
  }

  async function list() {
    const outcome = await client.list();
    return outcome.ok ? { ok: true, value: [...outcome.value, ...LOCAL] } : outcome;
  }

  const follow = ({ after, full, told } = {}) => events({ url: new URL("/events", url).href, after, full, told });

  return { request, list, follow };
}

// For a program of Max's own in JS that isn't run_code's, as a unit's
// is: const { tools } = require("/run/max/tools.js"). tools.<name>(args)
// is what it is in run_code, the call's value or a ToolError thrown, and
// tools.events(args) the rows as they come.
let ready;
function program() {
  if (ready) return ready;
  const { request, follow } = open({ url: process.env.MAXX_URL, work: process.env.MAXX_WORK });
  ready = new Proxy(Object.create(null), {
    get(_, name) {
      // No promise itself, whatever awaits it.
      if (typeof name !== "string" || name === "then") return undefined;
      if (local.get(name)?.stream) return (args = {}) => follow({ after: args?.after, full: args?.full });
      return async (args = {}) => {
        const outcome = await request(name, args);
        if (outcome.ok) return outcome.value;
        throw new ToolError(name, outcome.error);
      };
    },
  });
  return ready;
}

module.exports = {
  LOCAL,
  ToolError,
  local,
  open,
  get tools() {
    return program();
  },
};
