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
const LEVELS: Record<number, string> = { 1000: "a", 2000: "b", 3000: "slow", 4000: "hung", 5000: "long", 6000: "file" };

type Transcript = { peer_id: string; call_id: string; turn_id: string; role: string; text: string };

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
  const audio: { peer_id: string; call_id: string; at: number }[] = [];
  const spoken: string[] = [];
  let stream: ServerResponse | null = null;
  let connected: () => void = () => {};
  const ready = new Promise<void>((resolve) => (connected = resolve));
  const server = createServer(async (req, res) => {
    const data = await body(req);
    const path = req.url?.split("?")[0] ?? "";
    // The bridge routes need the secret; the speech provider routes do not.
    if (!/^\/(audio|v1)\//.test(path) && req.headers["x-idfon-channel-secret"] !== SECRET) {
      res.writeHead(401).end();
      return;
    }
    const json = (value: unknown) => res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(value));
    switch (path) {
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
        if (text === "hung") return; // takes the audio and never answers
        if (text === "long") return json({ text: "Once upon a time. ".repeat(300).trim() });
        if (text === "file") return json({ text: "Here it is.\nIDFON-DATA/1\nticket=blobabc\nsize=22" });
        if (!res.destroyed) json({ text });
        return;
      }
      case "/audio/speech":
        spoken.push(JSON.parse(data.toString()).input);
        res.writeHead(200).end(Buffer.alloc(FRAME * 2 * 5, 1));
        return;
      case "/v1/speak": {
        const { text } = JSON.parse(data.toString());
        if (text.length > 2000) {
          res.writeHead(413).end("Input text exceeds maximum character limit of 2000");
          return;
        }
        spoken.push(text);
        res.writeHead(200).end(Buffer.alloc(FRAME * 2 * 5, 1));
        return;
      }
      case "/live/audio": {
        const post = JSON.parse(data.toString());
        audio.push({ peer_id: post.peer_id, call_id: post.call_id, at: Date.now() });
        return json({ accepted: true });
      }
      case "/send": {
        const { peer_id, text } = JSON.parse(data.toString());
        transcripts.push({ peer_id, ...JSON.parse(text.slice(text.indexOf("\n") + 1)) });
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

function frames(event: (value: unknown) => void, callId: string, level: number, count: number, peer = "peer") {
  const pcm = Buffer.alloc(FRAME * 2);
  for (let i = 0; i < FRAME; i += 1) pcm.writeInt16LE(level, i * 2);
  const pcm_base64 = pcm.toString("base64");
  for (let i = 0; i < count; i += 1) {
    event({ type: "audio.frame", peer_id: peer, endpoint_id: "endpoint", call_id: callId, pcm_base64 });
  }
}

async function until(what: string, done: () => boolean, ms = 8000) {
  const deadline = Date.now() + ms;
  while (!done()) {
    assert.ok(Date.now() < deadline, `timed out waiting: ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

/// A relay process against a fresh mock bridge. `tts` is the speech provider's
/// name, `env` more settings.
async function startRelay({ tts = "openai-compatible", env = {} }: { tts?: string; env?: Record<string, string> } = {}) {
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
        tts: { provider: tts, base_url: url, allow_missing_key: true },
      }),
      IDFON_ENDPOINTER: "energy",
      IDFON_BCD: "off",
      IDFON_VOICE_FILLERS: "",
      IDFON_VOICE_GREETING: "hello",
      IDFON_CALL_RECORDS: records,
      IDFON_RELAY_CALL_IDLE_MS: "600",
      IDFON_RELAY_ENDED_KEEP_MS: "1500",
      ...env,
    },
    stdio: ["ignore", "ignore", "pipe"],
  });
  const output = { log: "" };
  relay.stderr.on("data", (chunk) => (output.log += chunk));
  const exited = new Promise((resolve) => relay.once("exit", resolve));
  // Idempotent: a test may stop the relay to read the records it writes.
  let stopped: Promise<void> | null = null;
  const stop = () =>
    (stopped ??= (async () => {
      relay.kill("SIGTERM");
      await exited;
      bridge.server.closeAllConnections();
      bridge.server.close();
    })());
  return { bridge, records, output, stop };
}

test("one relay process starts every call clean", async () => {
  const { bridge, records, output, stop } = await startRelay();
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
    await until("call B's idle end", () => /"message":"call ended".*"call_id":"call-b".*"how":"idle"/.test(output.log), 5000);
    // A late frame of call B resumes it without a second greeting, in the
    // same record: nothing is written while it can still resume.
    frames(bridge.event, "call-b", 0, 3);
    await until("call B resumed", () => /"message":"call resumed".*"call_id":"call-b"/.test(output.log));
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(of("call-b", "agent").filter((text) => text === "hello").length, 1);
    assert.ok(!existsSync(records) || !readFileSync(records, "utf8").includes("call-b"));

    // One record per call, each its own; call B's holds its turns from before
    // the resume, and is written once it can no longer resume.
    const lines = () =>
      existsSync(records) ? readFileSync(records, "utf8").trim().split("\n").map((line) => JSON.parse(line)) : [];
    await until("call B's record", () => lines().some((record) => record.call_id === "call-b"), 8000);
    const written = lines();
    assert.deepEqual(written.map((record) => record.call_id), ["call-a", "call-b"]);
    assert.ok(written[1].turn_count >= 3, `call B's record: ${JSON.stringify(written[1])}`);
    assert.match(output.log, /"message":"call ended".*"how":"hung up"/);
  } catch (error) {
    console.error(output.log);
    throw error;
  } finally {
    clearInterval(pump);
    await stop();
  }
});

test("a re-published call goes on; another caller's same call id is theirs", async () => {
  const { bridge, records, output, stop } = await startRelay();
  // Two callers whose apps picked the same call id.
  const running = new Set<string>(["peer", "other"]);
  const pump = setInterval(() => {
    for (const peer of running) frames(bridge.event, "call-x", 0, 1, peer);
  }, 20);
  const of = (peer: string, role: string) =>
    bridge.transcripts.filter((t) => t.peer_id === peer && t.call_id === "call-x" && t.role === role).map((t) => t.text);
  try {
    await bridge.ready;
    frames(bridge.event, "call-x", 1000, 60, "peer");
    frames(bridge.event, "call-x", 0, 45, "peer");
    frames(bridge.event, "call-x", 2000, 60, "other");
    frames(bridge.event, "call-x", 0, 45, "other");
    await until("peer's reply", () => of("peer", "agent").includes("a"));
    await until("other's reply", () => of("other", "agent").includes("b"));
    // Each caller's turn heard only their own audio.
    assert.deepEqual(of("peer", "caller"), ["a"]);
    assert.deepEqual(of("other", "caller"), ["b"]);

    // The other caller hangs up; the first caller's call (same id) runs on.
    running.delete("other");
    bridge.event({ type: "live.call.end", peer_id: "other", call_id: "call-x" });
    await until("other's call ended", () => /"message":"call ended".*"peer_id":"other".*"how":"hung up"/.test(output.log));
    assert.doesNotMatch(output.log, /"message":"call ended"[^\n]*"peer_id":"peer"/);

    // The first caller's route changes: the call is re-published under the
    // same id. An end slipped out between the two loops; frames resume the
    // call, and the agent still hears and answers, without a second greeting.
    bridge.event({ type: "live.call.end", peer_id: "peer", call_id: "call-x" });
    frames(bridge.event, "call-x", 2000, 60, "peer");
    frames(bridge.event, "call-x", 0, 45, "peer");
    await until("the resumed call's reply", () => of("peer", "agent").includes("b"));
    assert.equal(of("peer", "agent").filter((text) => text === "hello").length, 1);
    assert.match(output.log, /"message":"call resumed".*"after":"hung up"/);

    // An older holder sends no call id: the relay invents none for the
    // holder to match (its audio goes to the caller's current call).
    frames(bridge.event, "", 1000, 60, "legacy");
    frames(bridge.event, "", 0, 45, "legacy");
    await until("the legacy caller's reply audio", () => bridge.audio.some((post) => post.peer_id === "legacy"));
    assert.ok(bridge.audio.filter((post) => post.peer_id === "legacy").every((post) => post.call_id === undefined));

    // Stopping the relay writes the waiting records: one per call. The first
    // caller's call, hung up and resumed, is one record, not two.
    clearInterval(pump);
    await stop();
    const ids = readFileSync(records, "utf8").trim().split("\n").map((line) => JSON.parse(line).call_id);
    assert.equal(ids.filter((id) => id === "call-x").length, 2, `records: ${ids}`);
    assert.equal(ids.length, 3, `records: ${ids}`);
  } catch (error) {
    console.error(output.log);
    throw error;
  } finally {
    clearInterval(pump);
    await stop();
  }
});

test("a provider that never answers costs one turn, not the call", async () => {
  const { bridge, output, stop } = await startRelay({ env: { IDFON_RELAY_PROVIDER_QUIET_MS: "500" } });
  const pump = setInterval(() => frames(bridge.event, "call-q", 0, 1), 20);
  try {
    await bridge.ready;
    for (const level of [4000, 1000]) {
      frames(bridge.event, "call-q", level, 60);
      frames(bridge.event, "call-q", 0, 45);
    }
    await until("the next turn's reply", () => bridge.spoken.includes("a"));
    assert.match(output.log, /"message":"turn failed"[^\n]*no answer from 127\.0\.0\.1/);
  } finally {
    clearInterval(pump);
    await stop();
  }
});

test("a reply longer than the provider takes at once is spoken in pieces", async () => {
  const { bridge, stop } = await startRelay({ tts: "deepgram" });
  const pump = setInterval(() => frames(bridge.event, "call-l", 0, 1), 20);
  try {
    await bridge.ready;
    frames(bridge.event, "call-l", 5000, 60);
    frames(bridge.event, "call-l", 0, 45);
    const story = () => bridge.spoken.filter((text) => text.startsWith("Once"));
    await until("the whole story", () => story().join(" ").length >= 300 * 18 - 1);
    assert.equal(story().join(" "), "Once upon a time. ".repeat(300).trim());
    assert.ok(story().every((text) => text.endsWith(".")), "cut inside a sentence");
  } finally {
    clearInterval(pump);
    await stop();
  }
});

test("a file's ticket is never read aloud", async () => {
  const { bridge, stop } = await startRelay();
  const pump = setInterval(() => frames(bridge.event, "call-f", 0, 1), 20);
  try {
    await bridge.ready;
    frames(bridge.event, "call-f", 6000, 60);
    frames(bridge.event, "call-f", 0, 45);
    await until("a reply", () => bridge.spoken.some((text) => text.startsWith("Here")));
    assert.equal(bridge.spoken.find((text) => text.startsWith("Here")), "Here it is.");
  } finally {
    clearInterval(pump);
    await stop();
  }
});

test("a caller on a line that is never quiet is answered", async () => {
  const { bridge, stop } = await startRelay({ env: { IDFON_RELAY_MAX_UTTERANCE_MS: "2000" } });
  try {
    await bridge.ready;
    frames(bridge.event, "call-n", 1000, 105); // 2.1 s, no pause in it
    await until("a reply", () => bridge.spoken.includes("a"));
  } finally {
    await stop();
  }
});
