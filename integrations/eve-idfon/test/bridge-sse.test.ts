// The bridge's caller-audio SSE stream (`GET /live/stream`) must not go
// silent between calls: Node's fetch drops a body idle for 300 s, and the
// voice relay died on it every 5 minutes. Runs bridge.mjs against a fake
// holder socket with a short heartbeat.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { createServer as createNetServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

const bridgePath = new URL("../bridge.mjs", import.meta.url).pathname;

async function freePort(): Promise<number> {
  const server = createHttpServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as { port: number };
  await new Promise((resolve) => server.close(resolve));
  return port;
}

test("the live stream sends a keepalive while no call audio flows", async () => {
  const dir = mkdtempSync(join(tmpdir(), "bridge-sse-"));
  const socket = join(dir, "holder.sock");
  const holder = createNetServer(() => {});
  await new Promise<void>((resolve) => holder.listen(socket, resolve));
  const port = await freePort();
  const bridge = spawn(process.execPath, [
    bridgePath, "--socket", socket, "--target", "http://127.0.0.1:9", "--port", String(port),
  ], {
    env: { ...process.env, IDFON_BRIDGE_SECRET: "s", IDFON_BRIDGE_SSE_HEARTBEAT_MS: "200" },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let stderr = "";
  const listening = new Promise<void>((resolve, reject) => {
    bridge.stderr.on("data", (chunk) => {
      stderr += String(chunk);
      if (stderr.includes("bridge listening")) resolve();
    });
    bridge.on("exit", (code) => reject(new Error(`bridge exited (${code}): ${stderr}`)));
  });
  try {
    await listening;
    // A silent stream would block the read forever: give up after 3 s.
    const response = await fetch(`http://127.0.0.1:${port}/live/stream`, {
      headers: { accept: "text/event-stream", "x-idfon-channel-secret": "s" },
      signal: AbortSignal.timeout(3000),
    });
    assert.equal(response.status, 200);
    const reader = response.body!.getReader();
    const decoder = new TextDecoder();
    let text = "";
    try {
      while (!text.includes(": keepalive\n\n")) {
        const { value, done } = await reader.read();
        if (done) break;
        text += decoder.decode(value, { stream: true });
      }
      await reader.cancel();
    } catch {
      // timed out: the assertions below report what arrived
    }
    assert.match(text, /^: connected\n\n/);
    assert.match(text, /: keepalive\n\n/);
    assert.ok(!/^data: /m.test(text), "a keepalive is a comment, never a data event");
  } finally {
    bridge.kill();
    holder.close();
    rmSync(dir, { recursive: true, force: true });
  }
});
