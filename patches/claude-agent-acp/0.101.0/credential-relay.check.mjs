// Post-install check for the credential relay of 0004-credential-relay.patch, run by the
// installers against the patched package directory (argv[2]). Against a stand-in API on
// loopback, it fails unless the relay: forwards a chat's request unchanged (method, path
// and query, credential headers, body) and streams the answer back unchanged; refuses a
// request without the secret or for an unknown chat, sending nothing on; passes a refused
// answer through and logs it with its rate limit headers and readable body; refuses a
// malformed address without ending the process; gives up the request upstream when
// Claude Code gives it up; and gives each address of the API more than Node's default
// 250 ms to connect. It also fails unless the Claude Code
// the agent runs still knows the switch that makes it treat the relay as the Anthropic API.
// It imports package internals, so it belongs to this exact version's folder.
import { existsSync, mkdtempSync, readFileSync, realpathSync, rmSync } from "node:fs";
import * as http from "node:http";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { gzipSync } from "node:zlib";

const pkg = path.resolve(process.argv[2] ?? "");
const tmp = mkdtempSync(path.join(os.tmpdir(), "credential-relay-check-"));
const logFile = path.join(tmp, "rotation.log");
process.env.CLAUDE_ACP_ROTATION_LOG = logFile;
const { CredentialRelay } = await import(pathToFileURL(path.join(pkg, "dist", "credential-relay.js")).href);

const problems = [];
const expect = (name, got, want) => {
  if (JSON.stringify(got) !== JSON.stringify(want)) problems.push(`${name}: ${JSON.stringify(got)}, expected ${JSON.stringify(want)}`);
};

// The stand-in API: records each request; /v1/messages streams, /limited refuses, /hang never answers.
const seen = [];
let hangClosed;
// What the relay asks of each connection it opens upstream.
const connects = [];
const createConnection = http.globalAgent.createConnection;
http.globalAgent.createConnection = function (options, ...rest) {
  connects.push(options);
  return createConnection.call(this, options, ...rest);
};
const api = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    seen.push({ method: req.method, url: req.url, key: req.headers["x-api-key"], auth: req.headers.authorization, body: Buffer.concat(chunks).toString() });
    if (req.url.startsWith("/v1/messages")) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write("event: a\ndata: 1\n\n");
      setTimeout(() => res.end("event: b\ndata: 2\n\n"), 50);
    } else if (req.url === "/limited") {
      res.writeHead(429, { "content-type": "application/json", "content-encoding": "gzip", "anthropic-ratelimit-unified-status": "rejected", "anthropic-ratelimit-unified-reset": "1796408400" });
      res.end(gzipSync(JSON.stringify({ type: "error", error: { type: "rate_limit_error", message: "limit" } })));
    } else if (req.url === "/hang") {
      hangClosed = new Promise((resolve) => res.on("close", resolve));
    }
  });
});
await new Promise((resolve) => api.listen(0, "127.0.0.1", resolve));
const upstream = `http://127.0.0.1:${api.address().port}`;

/** Sends one request through `base` and returns its status, headers and body. */
function send(base, rest, { method = "POST", headers = {}, body = "" } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request(`${base}${rest}`, { method, headers }, (res) => {
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks) }));
    });
    req.on("error", reject);
    req.end(body);
  });
}

const relay = new CredentialRelay();
try {
  await relay.start();
  const base = relay.urlFor("chat 1", upstream);

  const body = JSON.stringify({ model: "m", stream: true });
  const answer = await send(base, "/v1/messages?beta=true", { headers: { authorization: "Bearer plan-token", "content-type": "application/json" }, body });
  expect("forwarded", seen.at(-1), { method: "POST", url: "/v1/messages?beta=true", auth: "Bearer plan-token", body });
  expect("streamed back", { status: answer.status, body: answer.body.toString() }, { status: 200, body: "event: a\ndata: 1\n\nevent: b\ndata: 2\n\n" });
  const upstreamConnects = connects.filter((o) => Number(o.port) === api.address().port);
  expect("more than 250 ms per address", upstreamConnects.length > 0 && upstreamConnects.every((o) => o.autoSelectFamilyAttemptTimeout >= 1000), true);

  const before = seen.length;
  const wrongSecret = await send(base.replace(relay.secret, "0".repeat(32)), "/v1/messages", { body });
  const unknownChat = await send(base.replace("chat%201", "chat-2"), "/v1/messages", { body });
  expect("refused without the secret or for an unknown chat", [wrongSecret.status, unknownChat.status, seen.length - before], [403, 403, 0]);
  // A malformed address is refused, and the agent process lives on.
  const malformed = [await send(base.replace(/\/[^/]+$/, "/%"), "/v1/messages"), await send(base.replace(/\/[^/]+\/[^/]+$/, "/%"), "/x")];
  expect("malformed addresses refused", malformed.map((r) => r.status), [403, 403]);

  const limited = await send(base, "/limited", { headers: { "x-api-key": "sk-ant-check-0001" } });
  expect("refusal passed through", [limited.status, limited.headers["anthropic-ratelimit-unified-status"], limited.body.length > 0], [429, "rejected", true]);
  const logged = readFileSync(logFile, "utf8").trim().split("\n").map((line) => JSON.parse(line)).find((r) => r.event === "relay_refused");
  expect("refusal logged", logged && [logged.sessionId, logged.status, logged.headers["anthropic-ratelimit-unified-reset"], logged.body.includes("rate_limit_error")],
    ["chat 1", 429, "1796408400", true]);

  const abandoned = http.request(`${base}/hang`, { method: "POST" });
  abandoned.on("error", () => {});
  abandoned.end("{}");
  await new Promise((resolve) => setTimeout(resolve, 200));
  abandoned.destroy();
  const gaveUp = await Promise.race([hangClosed ?? new Promise(() => {}), new Promise((resolve) => setTimeout(() => resolve("still open"), 2000))]);
  expect("given up upstream", gaveUp === "still open" ? "still open" : "closed", "closed");

  // The switch lives in Claude Code, not here: check the binary the agent runs still has it.
  const names = process.platform === "win32" ? ["claude.exe", "claude.cmd", "claude"] : ["claude"];
  const claude = process.env.CLAUDE_CODE_EXECUTABLE || (process.env.PATH ?? "").split(path.delimiter)
    .flatMap((dir) => names.map((name) => path.join(dir, name))).find((file) => existsSync(file));
  // A first install runs this before it installs Claude Code: nothing to check yet.
  if (!claude) console.log("credential-relay check: no claude on the PATH yet; its first-party switch is not checked");
  else expect(`${claude} knows _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL`, readFileSync(realpathSync(claude)).includes("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL"), true);
} catch (error) {
  problems.push(String(error?.stack ?? error));
} finally {
  relay.server?.close();
  api.close();
  rmSync(tmp, { recursive: true, force: true });
}
if (problems.length) {
  console.error(`credential-relay check failed:\n- ${problems.join("\n- ")}`);
  process.exit(1);
}
console.log("credential-relay check passed");
process.exit(0);
