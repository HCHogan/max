// `maxx connect c9.max`: SSH ProxyCommand for cross-chat VM links
// (`Host *.max` in guest.nix). Upgrades `GET /connect/<id>` to a raw SSH
// byte stream proxied by max to the target VM's vsock:22. See
// docs/design/vm-and-jobs.md.
"use strict";

const http = require("node:http");

// Where max is, for everything in the guest (guest.nix's max-host).
const MAX = process.env.MAX_HOST ?? "http://127.0.0.1:7777";

function main([host, ...rest]) {
  const to = /^c#?(\d+)(\.max)?$/i.exec(host ?? "")?.[1];
  if (!to || rest.length) exit("maxx connect takes another conversation as ssh names it: c9.max", 2);
  const request = http.request(new URL(`/connect/${to}`, MAX), {
    headers: { Connection: "upgrade", Upgrade: "ssh" },
  });
  request.on("upgrade", (_, socket, head) => {
    if (head.length) process.stdout.write(head);
    process.stdin.pipe(socket);
    socket.pipe(process.stdout);
    socket.on("close", () => process.exit(0));
  });
  request.on("response", response => {
    let text = "";
    response.setEncoding("utf8");
    response.on("data", chunk => (text += chunk));
    response.on("end", () => exit(`c#${to}: ${text.trim() || response.statusCode}`, 1));
  });
  request.on("error", error => exit(`maxx connect: ${error.message}`, 1));
  request.end();
}

function exit(text, code) {
  process.stderr.write(`${text}\n`);
  process.exit(code);
}

main(process.argv.slice(2));
