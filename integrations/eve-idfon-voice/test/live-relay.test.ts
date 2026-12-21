// One live-relay.mjs process serves call after call: the holder keeps the
// audio stream open between them. This runs the real relay against a mock
// bridge (and mock STT/TTS) and checks that every call starts clean: its own
// greeting, its own call id on transcripts and records, no audio left over
// from the call before, and nothing from a hung-up call's turn reaching the
// next call.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { mkdtempSync, readFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const relayPath = join(dirname(fileURLToPath(import.meta.url)), "..", "live-relay.mjs");
const SECRET = "test-secret";
const FRAME = 480; // 20 ms at 24 kHz
// Sample values that tell the mock STT which call's audio it heard.
const LEVELS: Record<number, string> = { 1000: "a", 2000: "b", 3000: "slow" };

type Transcript = { call_id: string; turn_id: string; role: string; text: string };

function body(req: IncomingMessage): Promise<Buffer> {
  return new Promise((resolve) => {
    const parts: Buffer[] = [];
    req.on("data", (part) => parts.push(part));
    req.on("end", () => resolve(Buffer.concat(parts)));
  });
}

/// The letters for the levels a WAV upload holds, in first-heard order.
function heard(upload: Buffer): string {
  const riff = upload.indexOf("RIFF");
  const size = upload.readUInt32LE(riff + 40);
  const seen: string[] = [];
  for (let i = riff + 44; i + 1 < riff + 44 + size; i += 2) {
    const letter = LEVELS[upload.readInt16LE(i)];
    if (letter && !seen.includes(letter)) seen.push(letter);
  }
  return seen.join("+");
}

function mockBridge() {
  const transcripts: Transcript[] = [];
  const audio: { call_id: string; at: number }[] = [];
  const spoken: string[] = [];
  let stream: ServerResponse | null = null;
  let connected: () => void = () => {};
  const ready = new Promise<void>((resolve) => (connected = resolve));
  const server = createServer(async (req, res) => {
    const data = await body(req);
    // The bridge routes need the secret; the speech provider routes do not.
    if (!req.url?.startsWith("/audio/") && req.headers["x-idfon-channel-secret"] !== SECRET) {
      res.writeHead(401).end();
      return;
    }
    const json = (value: unknown) => res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(value));
    switch (req.url) {
      case "/live/stream":
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write(": connected\n\n");
        stream = res;
        connected();
        return;
      case "/audio/transcriptions": {
        const text = heard(data);
        // A turn still in STT when its call hangs up.
        if (text.includes("slow")) await new Promise((resolve) => setTimeout(resolve, 1500));
        if (!res.destroyed) json({ text });
        return;
      }
      case "/audio/speech":
        spoken.push(JSON.parse(data.toString()).input);
        res.writeHead(200).end(Buffer.alloc(FRAME * 2 * 5, 1));
        return;
      case "/live/audio":
        audio.push({ call_id: JSON.parse(data.toString()).call_id, at: Date.now() });
        return json({ accepted: true });
      case "/send": {
        const text: string = JSON.parse(data.toString()).text;
        transcripts.push(JSON.parse(text.slice(text.indexOf("\n") + 1)));
        return json({ ok: true });
      }
      case "/blob/put":
        return json({ ticket: "blob-ticket" });
      default:
        return json({});
    }
  });
  const event = (value: unknown) => stream?.write(`data: ${JSON.stringify(value)}\n\n`);
  return { server, transcripts, audio, spoken, ready, event };
}

function frames(event: (value: unknown) => void, callId: string, level: number, count: number) {
  const pcm = Buffer.alloc(FRAME * 2);
  for (let i = 0; i < FRAME; i += 1) pcm.writeInt16LE(level, i * 2);
  const pcm_base64 = pcm.toString("base64");
  for (let i = 0; i < count; i += 1) {
    event({ type: "audio.frame", peer_id: "peer", endpoint_id: "endpoint", call_id: callId, pcm_base64 });
  }
}

async function until(what: string, done: () => boolean, ms = 8000) {
  const deadline = Date.now() + ms;
  while (!done()) {
    assert.ok(Date.now() < deadline, `timed out waiting: ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

test("one relay process starts every call clean", async () => {
  const bridge = mockBridge();
  await new Promise<void>((resolve) => bridge.server.listen(0, "127.0.0.1", resolve));
  const { port } = bridge.server.address() as { port: number };
  const url = `http://127.0.0.1:${port}`;
  const records = join(mkdtempSync(join(tmpdir(), "live-relay-")), "calls.jsonl");
  const relay = spawn(process.execPath, [relayPath], {
    env: {
      ...process.env,
      IDFON_BRIDGE_URL: url,
      IDFON_BRIDGE_SECRET: SECRET,
      IDFON_VOICE_ENGINE: JSON.stringify({
        stt: { provider: "openai-compatible", base_url: url, allow_missing_key: true },
        tts: { provider: "openai-compatible", base_url: url, allow_missing_key: true },
      }),
      IDFON_ENDPOINTER: "energy",
      IDFON_BCD: "off",
      IDFON_VOICE_FILLERS: "",
      IDFON_VOICE_GREETING: "hello",
      IDFON_CALL_RECORDS: records,
      IDFON_RELAY_CALL_IDLE_MS: "600",
    },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let log = "";
  relay.stderr.on("data", (chunk) => (log += chunk));
  // The holder paces caller audio, silence included, for the whole call.
  let current: string | null = null;
  const pump = setInterval(() => current && frames(bridge.event, current, 0, 1), 20);
  const of = (call: string, role: string) =>
    bridge.transcripts.filter((t) => t.call_id === call && t.role === role).map((t) => t.text);
  try {
    await bridge.ready;

    // Call A: one full turn.
    current = "call-a";
    frames(bridge.event, "call-a", 1000, 60);
    frames(bridge.event, "call-a", 0, 45);
    await until("call A's reply", () => of("call-a", "agent").includes("a"));
    await until("call A's reply audio", () => bridge.spoken.includes("a"));
    // The final re-sent with the audio ticket: the reply finished playing.
    await until("call A's reply played", () => of("call-a", "agent").filter((text) => text === "a").length === 2);

    // A turn still in STT, half an utterance in the buffer, then hang-up.
    frames(bridge.event, "call-a", 3000, 60);
    frames(bridge.event, "call-a", 0, 45);
    frames(bridge.event, "call-a", 1000, 25);
    bridge.event({ type: "live.call.end", peer_id: "peer", call_id: "call-a" });
    const hungUp = Date.now();

    // Call B from the same caller, right away.
    current = "call-b";
    frames(bridge.event, "call-b", 2000, 60);
    frames(bridge.event, "call-b", 0, 45);
    await until("call B's caller turn", () => of("call-b", "caller").length > 0);
    await until("call B's reply played", () => of("call-b", "agent").filter((text) => text === "b").length === 2);
    // Long enough for call A's slow STT to answer (and be dropped).
    await new Promise((resolve) => setTimeout(resolve, 2000));

    // Each call greeted once, under its own call id.
    assert.deepEqual(of("call-a", "agent"), ["hello", "a", "a"]); // greeting, reply, reply + audio ticket
    assert.deepEqual(of("call-b", "agent"), ["hello", "b", "b"]);
    // Call B's first utterance holds only call B's audio: no leftover "a".
    assert.deepEqual(of("call-a", "caller"), ["a"]);
    assert.deepEqual(of("call-b", "caller"), ["b"]);
    // The hung-up call's turn never answered, in either call.
    assert.ok(!bridge.spoken.some((text) => text.includes("slow")), `spoken: ${bridge.spoken}`);
    assert.ok(!bridge.transcripts.some((t) => t.text.includes("slow")));
    assert.ok(!bridge.audio.some((post) => post.call_id === "call-a" && post.at > hungUp + 300));
    assert.ok(bridge.audio.some((post) => post.call_id === "call-b"));
    // Turn ids never repeat across calls.
    const ids = bridge.transcripts.filter((t) => t.role === "caller").map((t) => t.turn_id);
    assert.equal(new Set(ids).size, ids.length);

    // Call B's end event is lost: its frames stop and the idle limit ends it.
    current = null;
    await until("call B's record", () => existsSync(records) && readFileSync(records, "utf8").includes("call-b"), 5000);
    // A late frame of call B resumes it without a second greeting.
    frames(bridge.event, "call-b", 0, 3);
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(of("call-b", "agent").filter((text) => text === "hello").length, 1);

    // One record per call, each its own.
    const ids2 = readFileSync(records, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line).call_id);
    assert.deepEqual(ids2.slice(0, 2), ["call-a", "call-b"]);
    assert.match(log, /"message":"call ended".*"how":"hung up"/);
    assert.match(log, /"message":"call ended".*"how":"idle"/);
  } catch (error) {
    console.error(log);
    throw error;
  } finally {
    clearInterval(pump);
    relay.kill("SIGTERM");
    await new Promise((resolve) => relay.once("exit", resolve));
    bridge.server.closeAllConnections();
    bridge.server.close();
  }
});
