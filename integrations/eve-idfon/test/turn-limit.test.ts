// The limit on a turn's model calls (extension/turn-limit.ts), on a built
// server as `pnpm agent` runs it: Eve has had no limit of its own since 1.26,
// and the harness that sets ours is experimental.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { MAX_TURN_STEPS } from "../dist/extension/turn-limit.mjs";

const agents = fileURLToPath(new URL("../../../agents", import.meta.url));

/** chat-echo as it is, with a model that calls a tool for as long as it may. */
function loopingAgent(): string {
  const source = join(agents, "chat-echo");
  const app = mkdtempSync(join(tmpdir(), "idfon-turn-limit-"));
  cpSync(join(source, "agent"), join(app, "agent"), { recursive: true });
  cpSync(join(source, "package.json"), join(app, "package.json"));
  symlinkSync(join(source, "node_modules"), join(app, "node_modules"));
  const agent = join(app, "agent", "agent.ts");
  const before = readFileSync(agent, "utf8");
  const after = before.replace(/^  model: .*$/m, "  model: mockModel(respond),");
  assert.notEqual(after, before);
  writeFileSync(agent, `import { respond } from "./lib/respond";\n${after}`);
  cpSync(join(import.meta.dirname, "fixtures", "looping-agent"), join(app, "agent"), { recursive: true });
  return app;
}

async function until<T>(what: string, value: () => T | undefined | false): Promise<T> {
  for (let i = 0; i < 600; i += 1) {
    const found = value();
    if (found) return found;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`timed out waiting for ${what}`);
}

test("a turn that keeps calling a tool stops at the limit, and the next message is answered", { timeout: 120_000 }, async () => {
  const app = loopingAgent();
  const calls = join(app, "calls.log");
  const heard: { path: string; body: any }[] = [];
  const bridge = createServer((req, res) => {
    let data = "";
    req.on("data", (chunk) => (data += chunk));
    req.on("end", () => {
      heard.push({ path: req.url!, body: JSON.parse(data || "{}") });
      res.setHeader("content-type", "application/json").end("{}");
    });
  });
  await new Promise<void>((resolve) => bridge.listen(0, "127.0.0.1", resolve));
  // A port nothing holds now: Nitro reads PORT=0 as unset.
  const probe = createServer();
  await new Promise<void>((resolve) => probe.listen(0, "127.0.0.1", resolve));
  const port = (probe.address() as AddressInfo).port;
  await new Promise((resolve) => probe.close(resolve));

  execFileSync(join(app, "node_modules", ".bin", "eve"), ["build"], { cwd: app, stdio: "pipe" });
  const { EVE_IDFON_MODEL: _, TEST: __, CI: ___, ...env } = process.env;
  const server = spawn(process.execPath, [join(app, ".output", "server", "index.mjs")], {
    cwd: app,
    env: {
      ...env,
      HOST: "127.0.0.1", NITRO_HOST: "127.0.0.1", PORT: String(port), NITRO_PORT: String(port),
      IDFON_BRIDGE_URL: `http://127.0.0.1:${(bridge.address() as AddressInfo).port}`,
      IDFON_BRIDGE_SECRET: "s", LOOP_CALLS: calls,
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let log = "";
  server.stdout.on("data", (chunk) => (log += chunk));
  server.stderr.on("data", (chunk) => (log += chunk));
  const turn = (id: string, text: string) =>
    fetch(`http://127.0.0.1:${port}/idfon/turn`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-idfon-channel-secret": "s" },
      body: JSON.stringify({ message_id: id, peer_id: "a".repeat(64), endpoint_id: "b".repeat(64), idempotency_key: id, text }),
    });
  try {
    let up = false;
    await until("the server", () => {
      void fetch(`http://127.0.0.1:${port}/idfon/turn`).then(() => (up = true), () => {});
      return up;
    });
    assert.equal((await turn("m1", "loop")).status, 200);
    const failed = await until("turn.failed", () => heard.find(({ body }) => body.event === "turn.failed"));
    assert.equal(failed.path, "/status");
    assert.equal(failed.body.in_reply_to, "m1");
    assert.match(JSON.stringify(failed.body.data), /TURN_STEP_LIMIT/);
    const made = readFileSync(calls, "utf8").trim().split("\n");
    assert.equal(made.filter((line) => line === "model").length, MAX_TURN_STEPS);
    assert.equal(made.filter((line) => line === "tool").length, MAX_TURN_STEPS);

    // Only the turn failed. The same session answers the next message.
    assert.equal((await turn("m2", "hello")).status, 200);
    const reply = await until("a reply", () => heard.find(({ path }) => path === "/reply"));
    assert.equal(reply.body.text, "still here");
    assert.match(reply.body.in_reply_to, /^m2\|/);
  } catch (error) {
    console.error(log.slice(-4000));
    throw error;
  } finally {
    server.kill("SIGKILL");
    bridge.close();
    bridge.closeAllConnections();
    rmSync(app, { recursive: true, force: true });
  }
});

test("every agent mounts the limit", () => {
  assert.equal(MAX_TURN_STEPS, 50);
  const names = readdirSync(agents).filter((name) => existsSync(join(agents, name, "agent", "agent.ts")));
  assert.ok(names.length >= 9);
  for (const name of names) {
    const source = readFileSync(join(agents, name, "agent", "agent.ts"), "utf8");
    assert.match(source, /^import \{ turnLimit \} from "eve-idfon\/turn-limit";$/m, name);
    assert.match(source, /^    harness: turnLimit,$/m, name);
  }
});
