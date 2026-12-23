#!/usr/bin/env node
// Standalone voice relay for idfon live calls: caller audio -> STT -> wrapped
// agent -> TTS -> caller. It is a plain Node process, not an Eve agent, so it
// can hold a long-lived call session.
//
//   IDFON_VOICE_ENGINE='{"stt":{...},"tts":{...},"wrap":{...}}' \
//     node live-relay.mjs
//
// Engine blocks are OpenAI-compatible here (see eve-idfon-voice providers for
// the full seam). `wrap` names the agent to relay to; without it the relay
// echoes the transcript (a connectivity check).
//
// One relay process outlives many calls: the holder keeps the audio stream
// open between them. Everything a call carries (its audio buffer, endpointer
// state, greeting, turns and speech in flight, transcript ids, record) lives
// in a Call made when its first frame arrives and dropped when it ends, so
// every call starts clean however the last one ended. A call ends on the
// holder's `live.call.end`, when a newer call from the same caller starts, or
// when its frames stop for IDLE_END_MS (the holder paces caller audio, silence
// included, for the whole call, so a gap means the call is gone). Calls are
// keyed by the caller's peer id and call id together. Frames that come back
// for an ended call (a re-publish keeps the call id) resume it, clean and
// without a second greeting, and continue its record: a call's record is
// written once, when it can no longer resume (ENDED_KEEP_MS after its last
// end) or when the relay stops.

import { CallRecorder } from "./src/observe/collector.ts";
import { appendCallRecord, callRecordPath } from "./src/observe/emitter.ts";
import { forwardToWrap } from "./wrap-forward.mjs";

const bridge = process.env.IDFON_BRIDGE_URL || "http://127.0.0.1:18766";
const secret = process.env.IDFON_BRIDGE_SECRET;
if (!secret) {
  // Per instance, from the serve script; a known default would let any local
  // process drive the bridge.
  console.error("IDFON_BRIDGE_SECRET is not set");
  process.exit(2);
}
const engine = process.env.IDFON_VOICE_ENGINE ? JSON.parse(process.env.IDFON_VOICE_ENGINE) : {};
const RATE = 24_000;

// Inline structured logger: this script is standalone (its own package) and must
// not reach into eve-idfon internals. Single-line JSON on stderr, tagged
// `idfon.live-relay`, mirroring log.mjs.
const log = ((service) => {
  const emit = (level, message, fields) => {
    const record = { ts: new Date().toISOString(), level, service, target: "idfon.live-relay", message };
    if (fields) for (const [k, v] of Object.entries(fields)) if (v != null && v !== "") record[k] = v;
    process.stderr.write(JSON.stringify(record) + "\n");
  };
  return { info: (m, f) => emit("info", m, f), warn: (m, f) => emit("warn", m, f), error: (m, f) => emit("error", m, f) };
})(process.env.IDFON_SERVICE_NAME ?? "eve-idfon-voice");

function apiKey(cfg) {
  const name = cfg?.api_key_env || "AI_GATEWAY_API_KEY";
  const key = process.env[name] || "";
  if (!key && !cfg?.allow_missing_key) throw new Error(`${name} is not set`);
  return key;
}

function wavWrap(pcm) {
  const header = Buffer.alloc(44);
  header.write("RIFF", 0); header.writeUInt32LE(36 + pcm.length, 4); header.write("WAVE", 8);
  header.write("fmt ", 12); header.writeUInt32LE(16, 16); header.writeUInt16LE(1, 20);
  header.writeUInt16LE(1, 22); header.writeUInt32LE(RATE, 24); header.writeUInt32LE(RATE * 2, 28);
  header.writeUInt16LE(2, 32); header.writeUInt16LE(16, 34); header.write("data", 36);
  header.writeUInt32LE(pcm.length, 40);
  return Buffer.concat([header, pcm]);
}

/// The longest wait for a provider's answer, and then for more of it. One that
/// takes a request and goes quiet would otherwise hold up every later turn of
/// the call (fetch alone waits five minutes).
const PROVIDER_QUIET_MS = Number(process.env.IDFON_RELAY_PROVIDER_QUIET_MS) || 20_000;

async function providerFetch(url, { signal, ...init }) {
  const quiet = new AbortController();
  let timer;
  const heard = () => {
    clearTimeout(timer);
    const error = new Error(`no answer from ${new URL(url).host} in ${PROVIDER_QUIET_MS} ms`);
    timer = setTimeout(() => quiet.abort(error), PROVIDER_QUIET_MS);
  };
  heard();
  try {
    const response = await fetch(url, { ...init, signal: signal ? AbortSignal.any([signal, quiet.signal]) : quiet.signal });
    const body = response.body?.pipeThrough(new TransformStream({
      transform(chunk, out) { heard(); out.enqueue(chunk); },
      flush() { clearTimeout(timer); },
    }));
    if (!body) clearTimeout(timer);
    return new Response(body ?? null, { status: response.status, headers: response.headers });
  } catch (error) {
    clearTimeout(timer);
    throw error;
  }
}

async function transcribe(pcm, signal) {
  const cfg = engine.stt || {};
  const base = (cfg.base_url || "https://ai-gateway.vercel.sh/v1").replace(/\/$/, "");
  // the language knob (IDFON_VOICE_LANG, BCP-47); unset = provider auto-detect
  const lang = process.env.IDFON_VOICE_LANG;

  if ((cfg.provider || "openai-compatible") === "deepgram") {
    // Deepgram's listen API (the cascade preset's provider).
    const host = (cfg.base_url || "https://api.deepgram.com").replace(/\/$/, "");
    const params = new URLSearchParams({ model: cfg.stt_model || "nova-3", smart_format: "true" });
    if (lang) params.set("language", lang.split("-")[0]);
    const response = await providerFetch(`${host}/v1/listen?${params}`, {
      method: "POST",
      headers: {
        authorization: `Token ${apiKey({ ...cfg, api_key_env: cfg.api_key_env || "DEEPGRAM_API_KEY" })}`,
        "content-type": "audio/wav",
      },
      body: wavWrap(pcm),
      signal,
    });
    if (!response.ok) throw new Error(`stt HTTP ${response.status}: ${await response.text()}`);
    return (await response.json()).results?.channels?.[0]?.alternatives?.[0]?.transcript ?? "";
  }

  const form = new FormData();
  form.append("file", new Blob([wavWrap(pcm)], { type: "audio/wav" }), "audio.wav");
  form.append("model", cfg.stt_model || "openai/whisper-1");
  if (lang) form.append("language", lang.split("-")[0]);
  const key = apiKey(cfg);
  const response = await providerFetch(`${base}/audio/transcriptions`, {
    method: "POST", headers: key ? { authorization: `Bearer ${key}` } : {}, body: form, signal,
  });
  if (!response.ok) throw new Error(`stt HTTP ${response.status}: ${await response.text()}`);
  return (await response.json()).text ?? "";
}

async function synthesize(text, signal) {
  const cfg = engine.tts || {};
  const base = (cfg.base_url || "https://ai-gateway.vercel.sh/v1").replace(/\/$/, "");
  const key = apiKey(cfg);
  const response = await providerFetch(`${base}/audio/speech`, {
    method: "POST",
    headers: { "content-type": "application/json", ...(key ? { authorization: `Bearer ${key}` } : {}) },
    body: JSON.stringify({
      model: cfg.tts_model || "openai/tts-1", input: text,
      voice: cfg.voice || "alloy", response_format: "pcm",
    }),
    signal,
  });
  if (!response.ok) throw new Error(`tts HTTP ${response.status}: ${await response.text()}`);
  return Buffer.from(await response.arrayBuffer());
}

async function forward(text, signal) {
  if (!engine.wrap) return text; // no wrapped agent: echo the transcript back (check)
  return forwardToWrap({ bridge, secret, wrap: engine.wrap }, text, signal);
}

/// Post one chunk to the call's return leg. The holder drops a chunk whose
/// call is no longer the caller's current one, and an ended call posts none.
async function play(call, pcm) {
  if (call.ended) return;
  // #202 P1: the turn's exact replay audio is the chunks as posted (a barge
  // keeps the played prefix). Only a reply turn collects (`doSpeak`).
  if (call.captureSink) call.captureSink.push(Buffer.from(pcm));
  const response = await fetch(`${bridge}/live/audio`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-idfon-channel-secret": secret },
    // The holder's call id, as it registered the call; none from an older
    // holder (it then plays to the caller's current call).
    body: JSON.stringify({
      peer_id: call.peerId, ...(call.holderCallId ? { call_id: call.holderCallId } : {}),
      pcm_base64: pcm.toString("base64"),
    }),
    signal: call.abort.signal,
  });
  if (!response.ok) throw new Error(`live audio HTTP ${response.status}`);
}

/// A hard start or end of any generated utterance clicks. Fade the edge in
/// place (10 ms); the whole-cue path fades both, the streamed path fades the
/// first and last chunks.
function fadeInEdge(pcm, ms = 10) {
  const samples = Math.min(Math.floor(pcm.length / 2), Math.round((ms / 1000) * RATE));
  for (let i = 0; i < samples; i += 1) {
    pcm.writeInt16LE(Math.round(pcm.readInt16LE(i * 2) * (i / samples)), i * 2);
  }
}

function fadeOutEdge(pcm, ms = 10) {
  const samples = Math.min(Math.floor(pcm.length / 2), Math.round((ms / 1000) * RATE));
  for (let i = 0; i < samples; i += 1) {
    const tail = pcm.length - 2 * (i + 1);
    pcm.writeInt16LE(Math.round(pcm.readInt16LE(tail) * (i / samples)), tail);
  }
}

function fadeEdges(pcm, ms = 10) {
  fadeInEdge(pcm, ms);
  fadeOutEdge(pcm, ms);
}

const TARGET_RMS = 0.12; // ~-18.4 dBFS; same target for cues and replies
const PREFIX_MS = 200;    // reply level estimate window

function gainFor(pcm) {
  const n = Math.floor(pcm.length / 2);
  if (!n) return 1;
  let sum = 0;
  let peak = 0;
  for (let i = 0; i < n; i += 1) {
    const sample = pcm.readInt16LE(i * 2) / 32768;
    sum += sample * sample;
    const magnitude = Math.abs(sample);
    if (magnitude > peak) peak = magnitude;
  }
  const rms = Math.sqrt(sum / n);
  if (!rms) return 1;
  let gain = TARGET_RMS / rms;
  if (peak * gain > 0.95) gain = 0.95 / peak;
  return Math.min(Math.max(gain, 0.25), 3);
}

function applyGain(pcm, gain) {
  if (!gain || gain === 1) return;
  for (let i = 0; i < pcm.length; i += 2) {
    const scaled = Math.round(pcm.readInt16LE(i) * gain);
    pcm.writeInt16LE(Math.max(-32768, Math.min(32767, scaled)), i);
  }
}

function normalizePcm(pcm) {
  applyGain(pcm, gainFor(pcm));
}

async function elevenLabsStream(cfg, text, signal) {
  const base = (cfg.base_url || "https://api.elevenlabs.io/v1").replace(/\/$/, "");
  const url = `${base}/text-to-speech/${cfg.voice}?output_format=pcm_${RATE}`;
  const response = await providerFetch(url, {
    method: "POST",
    headers: { "xi-api-key": apiKey(cfg), "content-type": "application/json" },
    body: JSON.stringify({
      text,
      model_id: cfg.model || "eleven_turbo_v2_5",
      voice_settings: cfg.voice_settings ?? {
        stability: 0.5,
        similarity_boost: 0.75,
        style: 0,
        use_speaker_boost: true,
      },
    }),
    signal,
  });
  if (!response.ok || !response.body) throw new Error(`tts HTTP ${response.status}: ${await response.text()}`);
  return response.body.getReader();
}

/// Deepgram Aura TTS: raw linear16 at RATE, streamed as it synthesizes. Aura
/// refuses more than 2000 characters, so a longer reply goes piece by piece.
const DEEPGRAM_MAX_CHARS = 1_900;

async function deepgramStream(cfg, text, signal) {
  const host = (cfg.base_url || "https://api.deepgram.com").replace(/\/$/, "");
  const params = new URLSearchParams({
    model: cfg.voice || "aura-2-thalia-en",
    encoding: "linear16", sample_rate: String(RATE), container: "none",
  });
  const speak = async (piece) => {
    const response = await providerFetch(`${host}/v1/speak?${params}`, {
      method: "POST",
      headers: {
        authorization: `Token ${apiKey({ ...cfg, api_key_env: cfg.api_key_env || "DEEPGRAM_API_KEY" })}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({ text: piece }),
      signal,
    });
    if (!response.ok || !response.body) throw new Error(`tts HTTP ${response.status}: ${await response.text()}`);
    return response.body.getReader();
  };
  const pieces = speechPieces(text, DEEPGRAM_MAX_CHARS);
  let reader = await speak(pieces.shift());
  return {
    async read() {
      for (;;) {
        const part = await reader.read();
        if (!part.done || !pieces.length) return part;
        reader = await speak(pieces.shift());
      }
    },
  };
}

/// `text` in pieces of at most `max` characters, cut after a sentence, else
/// between words, else anywhere.
function speechPieces(text, max) {
  const pieces = [];
  let rest = text.trim();
  while (rest.length > max) {
    const head = rest.slice(0, max);
    const sentence = Math.max(...[". ", "! ", "? ", "\n"].map((end) => head.lastIndexOf(end)));
    const cut = (sentence > 0 ? sentence : head.lastIndexOf(" ")) + 1 || max;
    pieces.push(rest.slice(0, cut).trim());
    rest = rest.slice(cut).trim();
  }
  return [...pieces, rest];
}

/// The providers whose PCM streams (cached cues + paced streamed replies);
/// anything else synthesizes the whole reply through `synthesize`.
const STREAMING_TTS = { deepgram: deepgramStream, elevenlabs: elevenLabsStream };
function streamingTts(cfg) {
  return STREAMING_TTS[cfg.provider || "openai-compatible"] ?? null;
}

async function streamPcm(cfg, text, signal) {
  const reader = await streamingTts(cfg)(cfg, text, signal);
  const parts = [];
  let carry = Buffer.alloc(0);
  for (;;) {
    if (signal?.aborted) return null;
    const { value, done } = await reader.read();
    if (done) break;
    carry = Buffer.concat([carry, Buffer.from(value)]);
    const usable = carry.length - (carry.length % 2);
    if (usable > 0) {
      parts.push(Buffer.from(carry.subarray(0, usable)));
      carry = carry.subarray(usable);
    }
  }
  return parts.length ? Buffer.concat(parts) : null;
}

/// A short cue (greeting/filler/backchannel) is synthesized whole, normalized
/// and edge-faded once; the result is cached for this voice/model.
async function cuePcm(cfg, text, signal) {
  const pcm = await streamPcm(cfg, text, signal);
  if (!pcm) return null;
  normalizePcm(pcm);
  fadeEdges(pcm);
  return pcm;
}

/// The long reply streams: pace chunks for barge cancellability, estimate the
/// level from the first 200 ms and apply it to the whole utterance, fade the
/// first and last chunk.
async function speakStreamed(cfg, text, call, signal) {
  const reader = await streamingTts(cfg)(cfg, text, signal);
  let carry = Buffer.alloc(0);
  let clock = 0;
  let audioMs = 0;
  let pending = null;
  let first = true;
  let gain = null;
  const pre = [];
  let preMs = 0;
  const durationOf = (chunk) => (chunk.length / 2 / RATE) * 1000;
  const post = async (chunk, final = false) => {
    if (!chunk || signal.aborted) return;
    applyGain(chunk, gain ?? 1);
    if (first) { fadeInEdge(chunk); first = false; }
    if (final) fadeOutEdge(chunk);
    if (!clock) clock = Date.now();
    const due = clock + audioMs;
    audioMs += durationOf(chunk);
    const wait = due - Date.now();
    if (wait > 1) await new Promise((resolve) => setTimeout(resolve, wait));
    if (signal.aborted) return;
    await play(call, chunk);
  };
  const flushPre = async (final = false) => {
    if (gain === null) {
      const all = Buffer.concat(pre);
      gain = all.length ? gainFor(all) : 1;
    }
    if (final) {
      for (let i = 0; i < pre.length; i += 1) {
        await post(pre[i], i === pre.length - 1);
      }
      pre.length = 0;
      pending = null;
      return;
    }
    const last = pre.pop();
    for (const chunk of pre) await post(chunk);
    pending = last ?? null;
    pre.length = 0;
  };
  for (;;) {
    if (signal.aborted) return;
    const { value, done } = await reader.read();
    if (done) break;
    carry = Buffer.concat([carry, Buffer.from(value)]);
    const usable = carry.length - (carry.length % 2);
    if (usable > 0) {
      const chunk = Buffer.from(carry.subarray(0, usable));
      carry = carry.subarray(usable);
      if (gain === null) {
        pre.push(chunk);
        preMs += durationOf(chunk);
        if (preMs >= PREFIX_MS) await flushPre();
      } else {
        if (pending) await post(pending);
        pending = chunk;
      }
    }
  }
  if (gain === null) await flushPre(true);
  else if (pending) await post(pending, true);
}


/// The spoken form of a reply: `IDFON-SPEAK/1` carries it in its `text` field
/// (docs/voice-multimodal.md); every other IDFON-*/1 envelope block is markup
/// that must never be read aloud (hearing it read is the 'countdown' gibberish).
/// One is its header and a line of JSON, or `key=value` lines (a file's
/// ticket, an invite), which go to the end: tools' envelopes come last.
function spokenText(reply) {
  const speak = /IDFON-SPEAK\/1\s*\n(\{[^\n]*\})/.exec(reply);
  if (speak) {
    try {
      const t = JSON.parse(speak[1]).text;
      if (t) return String(t).trim();
    } catch { /* fall through to stripping */ }
  }
  // The name's length is bounded: "IDFON-IDFON-…" took time by its square.
  return reply
    .replace(/IDFON-[A-Z-]{1,32}\/\d+\s*\n\{[^\n]*\}/g, "")
    .replace(/(?:^|\n)IDFON-[A-Z-]{1,32}\/\d+[ \t\r]*(?:\n[\s\S]*)?$/, "")
    .trim();
}

// Energy endpointer (|s16| > 300, 800 ms quiet tail), mirroring idfon-voice.
const THRESHOLD = 300;
const QUIET_FRAMES = (RATE * 0.8);
/// A line that is never quiet (music, a street) ends its turn here: it would
/// otherwise never be answered, and its audio would pile up for the whole call.
const MAX_UTTERANCE_MS = Number(process.env.IDFON_RELAY_MAX_UTTERANCE_MS) || 120_000;
function isLoud(pcm) {
  for (let i = 0; i + 1 < pcm.length; i += 2) {
    const sample = pcm.readInt16LE(i);
    if (sample > THRESHOLD || sample < -THRESHOLD) return true;
  }
  return false;
}

// The tyger chain is the authoritative endpointer (src/tyger/endpointer.ts);
// the energy path stays as the fail-open fallback. IDFON_ENDPOINTER=energy opts out.
// carried-state: scope=call, ends=the owning call's endCall releases it; the next owner resets it
let tyger = null;
// Shadow backchannel detector (src/bcd/): model events land in the call
// record only, never in behavior. IDFON_BCD=off disables, =on requires the
// bundle; default 'auto' loads it when present (fail-open).
// carried-state: scope=call, ends=the owning call's endCall releases it; the next owner resets it
let bcd = null;
// The stateful models (tyger, bcd) serve one call at a time: the first call
// to start claims them and resets them, and they are released at its end. A
// call that overlaps it (another caller) uses the energy endpointer instead.
// carried-state: scope=call, ends=endCall clears it
let modelOwner = null;

const BC_POOL = ["Yeah.", "Right.", "Got it.", "I see."];
const GREETING_TEXT = process.env.IDFON_VOICE_GREETING || "Hello! I'm here whenever you're ready.";
const FILLER_TEXTS = (process.env.IDFON_VOICE_FILLERS ?? "One moment.|Still checking.")
  .split("|").map((s) => s.trim()).filter(Boolean);
// Synthesized cues for this process's one voice (the engine config is fixed
// per process).
// carried-state: scope=process, ends=process exit; keyed by cue text for the process's one voice
const cueCache = new Map();
function isCue(kind) {
  return kind === "greeting" || kind === "backchannel" || kind === "filler";
}
async function primeCues() {
  const cfg = engine.tts || {};
  if (!streamingTts(cfg)) return;
  const texts = [...new Set([GREETING_TEXT, ...FILLER_TEXTS, ...BC_POOL])];
  for (const text of texts) {
    if (cueCache.has(text)) continue;
    try {
      const pcm = await cuePcm(cfg, spokenText(text));
      if (pcm) cueCache.set(text, pcm);
    } catch (error) {
      log.warn("cue cache failed", { text, error: String(error) });
    }
  }
  log.info("cues cached", { count: cueCache.size });
}

/// A call whose frames stop this long is over (its end event was lost: a
/// lagging stream reader, a holder restart).
const IDLE_END_MS = Number(process.env.IDFON_RELAY_CALL_IDLE_MS) || 10_000;
/// How long an ended call is remembered: frames that come back for it (a
/// re-publish keeps the call id: a route change or a stereo/mono switch
/// sends a fresh start) resume it without a second greeting, in the same
/// record. Its record is written when this runs out.
const ENDED_KEEP_MS = Number(process.env.IDFON_RELAY_ENDED_KEEP_MS) || 10 * 60_000;

/// A call's key: the caller's peer id and the holder's call id. Call ids
/// come from callers, so one alone could name another caller's call; an
/// older holder sends none, and the peer id alone stands in (the idle limit
/// then ends the call).
function callKey(peerId, callId) {
  return `${peerId ?? "?"}\u0000${callId ?? ""}`;
}

// Live calls by callKey.
// carried-state: scope=call, ends=endCall removes the call (end event, newer call, or IDLE_END_MS without frames)
const calls = new Map();
// Ended call keys -> { at, how, call?, settled? }, kept ENDED_KEEP_MS; `call`
// is the ended Call, whose record waits here for a resume.
// carried-state: scope=call, ends=each entry expires after ENDED_KEEP_MS (sweep writes its record), a resume takes it over, endAll writes the rest at exit
const ended = new Map();

/** A call: `resumes`, an ended Call that frames came back for, hands over its
 * record (and the clock its record's times count from); all else starts clean. */
function newCall(key, frame, { greet = true, resumes = null } = {}) {
  const call = {
    key,
    // Transcripts and the record carry the caller's call id, so the app
    // groups each call's bubbles (and counts calls) correctly.
    callId: frame.call_id || `call-${Date.now().toString(36)}`,
    // The id the holder registered the call under (none from an older holder).
    holderCallId: frame.call_id || null,
    // Turn ids stay unique even if this process restarts mid-call.
    nonce: Math.random().toString(36).slice(2, 6),
    peerId: frame.peer_id ?? null,
    endpointId: frame.endpoint_id || null,
    startedAt: Date.now(),
    lastFrameAt: Date.now(),
    recorder: null,
    turnSeq: 0,
    frames: 0,
    greeted: !greet,
    speaking: false,
    bargePending: false, // a floor take must last BARGE_MIN_MS before it cancels a reply
    quiet: 0,
    utterance: Buffer.alloc(0),
    // Turn work runs off the frame loop, in order (see handleTurn).
    turnChain: Promise.resolve(),
    speechChain: Promise.resolve(),
    speechGeneration: 0,
    turnGeneration: 0,
    // bcd bot_state (src/bcd/engine.ts botStateRow): the bot's speech clock.
    // shortcut: each speak() is one utterance and the gap before it (the agent's
    // round trip) is always >= 200 ms, so the "last >=200 ms pause" clock restarts
    // at onset; pauses inside a streamed TTS run are invisible here.
    botSpeech: { speaking: false, kind: null, onsetMs: null, stopMs: null },
    botAbort: null,
    // #202 P1: the chunk collector for the speaking reply turn (null otherwise).
    captureSink: null,
    bcIndex: 0,
    lastBcAt: 0,
    // Aborted at the call's end: every fetch and wait the call started.
    abort: new AbortController(),
    ended: false,
    ownsModels: false,
    recordEmitted: false,
  };
  if (resumes) {
    call.callId = resumes.callId;
    call.startedAt = resumes.startedAt;
    call.recorder = resumes.recorder;
  } else {
    call.recorder = new CallRecorder(call.callId, new Date(call.startedAt));
  }
  if (!modelOwner && (tyger || bcd)) {
    modelOwner = call;
    call.ownsModels = true;
    tyger?.reset();
    bcd?.reset();
    if (bcd) call.recorder.markBcdActive();
  }
  calls.set(key, call);
  log.info("call started", {
    call_id: call.callId, peer_id: call.peerId, live_calls: calls.size,
    endpointer: call.ownsModels && tyger ? "tyger" : "energy",
  });
  return call;
}

/** Ends a call: aborts its turns and speech (nothing more is posted for it)
 * and releases the shared models. Its record waits in `ended`, so frames that
 * come back for it continue the same record (sweep and endAll write it). */
async function endCall(call, how) {
  if (call.ended) return;
  call.ended = true;
  call.endedAt = Date.now();
  call.speechGeneration += 1;
  call.turnGeneration += 1;
  call.abort.abort();
  call.botAbort?.abort();
  calls.delete(call.key);
  // In-flight turns settle quickly once aborted; their records still land.
  const settled = Promise.race([call.turnChain, new Promise((resolve) => setTimeout(resolve, 2000))]);
  ended.set(call.key, { at: call.endedAt, how, call, settled });
  const leftover = call.utterance.length;
  if (call.ownsModels) {
    modelOwner = null;
    call.ownsModels = false;
  }
  log.info("call ended", {
    call_id: call.callId, peer_id: call.peerId, how, frames: call.frames,
    leftover_ms: Math.round((leftover / 2 / RATE) * 1000),
  });
  await settled;
}

/** Writes an ended call's record, once its in-flight turns settled. */
async function emitEnded(entry) {
  if (!entry.call) return;
  await entry.settled;
  await emitCallRecord(entry.call);
}

/// Ends calls whose frames stopped, and forgets old ended keys (writing the
/// records of calls that can no longer resume).
function sweep() {
  const now = Date.now();
  for (const call of [...calls.values()]) {
    if (now - call.lastFrameAt >= IDLE_END_MS) void endCall(call, "idle");
  }
  for (const [key, entry] of ended) {
    if (now - entry.at >= ENDED_KEEP_MS) {
      ended.delete(key);
      void emitEnded(entry);
    }
  }
}

/** Speak text on the call, streaming when the TTS provider supports it.
 * Serialized and generation-stamped: a barge invalidates queued speech, and
 * the call's end invalidates all of it. */
function speak(call, text, kind = "reply") {
  const generation = call.speechGeneration;
  const run = call.speechChain.then(async () => {
    if (generation !== call.speechGeneration || call.ended) return [];
    return await doSpeak(call, text, kind);
  });
  call.speechChain = run.catch(() => {});
  return run;
}

async function doSpeak(call, text, kind) {
  const controller = new AbortController();
  const onEnd = () => controller.abort();
  call.abort.signal.addEventListener("abort", onEnd, { once: true });
  call.botAbort = controller;
  call.botSpeech.speaking = true;
  call.botSpeech.kind = kind;
  call.botSpeech.onsetMs = Date.now() - call.startedAt;
  call.bargePending = false;
  // #202 P1: collect the chunks as posted — the turn's exact replay audio.
  const capture = kind === "reply" ? [] : null;
  call.captureSink = capture;
  try {
    const cfg = engine.tts || {};
    const spoken = spokenText(text);
    if (streamingTts(cfg)) {
      if (isCue(kind)) {
        let pcm = cueCache.get(text);
        if (!pcm) {
          pcm = await cuePcm(cfg, spoken, controller.signal);
          if (pcm) cueCache.set(text, pcm);
        }
        if (pcm && !controller.signal.aborted) await play(call, pcm);
      } else {
        await speakStreamed(cfg, spoken, call, controller.signal);
      }
    } else if (!controller.signal.aborted) {
      const pcm = await synthesize(spoken, controller.signal);
      normalizePcm(pcm);
      fadeEdges(pcm);
      if (!controller.signal.aborted) await play(call, pcm);
    }
  } catch (error) {
    if (error?.name !== "AbortError") throw error;
  } finally {
    call.abort.signal.removeEventListener("abort", onEnd);
    call.captureSink = null;
    call.botSpeech.speaking = false;
    call.botSpeech.kind = null;
    call.botSpeech.stopMs = Date.now() - call.startedAt;
    if (call.botAbort === controller) call.botAbort = null;
  }
  return capture ?? [];
}

/** A floor take while the agent speaks: stop the TTS, drop the turn's reply
 * and any queued filler/backchannel. The already-posted tail (a few hundred
 * ms) plays out; no more PCM is posted. */
function stopSpeaking(call, reason) {
  // A barge during a filler/backchannel/greeting stops only that cue; only a
  // barge on the reply cancels the turn. (The filler is not the answer.)
  const cancelsTurn = call.botSpeech.speaking && call.botSpeech.kind === "reply";
  call.speechGeneration += 1;
  if (cancelsTurn) call.turnGeneration += 1;
  call.botAbort?.abort();
  if (call.botSpeech.speaking) log.info("barge", { reason, kind: call.botSpeech.kind, call_id: call.callId });
}

/// The caller's chat shows spoken turns as bubbles: each transcript rides a
/// plain message as an IDFON-CALL/1 envelope (Models.MessageKind.callTranscript).
/// `call_id`/`turn_id` are required by the app's decoder (it upserts streaming
/// snapshots per turn); `role` is "caller" | "agent". No capability ticket:
/// the holder attaches only grants whose issuer is the target — a ticketless
/// message rides the phone's signature + known-peer gate.
/// `turnId`/`audioTicket` (#202 P1): a replay re-send reuses the turn's id
/// and carries the ticket for that turn's exact TTS audio.
function nextTurnId(call) {
  return `${call.callId}-${call.nonce}-t${call.turnSeq++}`;
}

async function sendTranscript(call, role, text, isFinal, turnId = nextTurnId(call), audioTicket = null) {
  if (call.ended) return;
  const body = JSON.stringify({
    call_id: call.callId, turn_id: turnId, role, text, final: isFinal,
    ...(audioTicket ? { audio_ticket: audioTicket } : {}),
  });
  await fetch(`${bridge}/send`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-idfon-channel-secret": secret },
    body: JSON.stringify({
      peer_id: call.peerId, endpoint_id: call.endpointId ?? call.peerId, capability_ticket: null,
      text: `IDFON-CALL/1\n${body}`, await_reply: false,
    }),
    signal: call.abort.signal,
  });
}

/// #202 P1: publish the turn's played TTS PCM as a wav blob; returns the
/// ticket or null. Fail-open — a missing ticket only loses exact replay (the
/// app re-synthesizes).
async function publishTurnAudio(chunks) {
  try {
    if (!chunks || !chunks.length) return null;
    const wav = wavWrap(Buffer.concat(chunks));
    const response = await fetch(`${bridge}/blob/put`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-idfon-channel-secret": secret },
      body: JSON.stringify({ bytes_base64: wav.toString("base64") }),
    });
    if (!response.ok) {
      log.warn("turn audio put failed", { status: response.status });
      return null;
    }
    return (await response.json()).ticket ?? null;
  } catch (error) {
    log.warn("turn audio publish failed", { error: String(error) });
    return null;
  }
}

/** A short reaction while the caller still holds the floor (BCD decision). */
function speakBackchannel(call) {
  const now = Date.now();
  if (now - call.lastBcAt < 1500 || call.botSpeech.speaking || call.speaking || call.ended) return;
  call.lastBcAt = now;
  const text = BC_POOL[call.bcIndex++ % BC_POOL.length];
  log.info("backchannel", { text });
  speak(call, text, "backchannel").catch((error) => log.warn("backchannel failed", { error: String(error) }));
}

/// The call a frame belongs to, made when its first frame arrives.
function callFor(frame) {
  const key = callKey(frame.peer_id, frame.call_id);
  const live = calls.get(key);
  if (live) return live;
  const peer = frame.peer_id ?? null;
  const gone = ended.get(key);
  if (gone) {
    // A leftover frame of a call the caller has since replaced: no one's.
    if ([...calls.values()].some((other) => other.peerId === peer)) return null;
    // Frames came back for a call that ended: the holder sends frames only
    // while a call runs, so this is the same call going on (a re-publish
    // keeps the id; an idle end was a stall). It resumes, clean, without a
    // second greeting; an ignored frame would leave the agent deaf and
    // mute for the rest of the call.
    ended.delete(key);
    log.info("call resumed", { call_id: frame.call_id, peer_id: peer, after: gone.how });
    return newCall(key, frame, { greet: false, resumes: gone.call ?? null });
  }
  // A newer call from the same caller replaces any older one (the holder
  // does the same), so its leftovers cannot reach the new call.
  for (const other of [...calls.values()]) {
    if (other.peerId === peer) void endCall(other, "replaced");
  }
  return newCall(key, frame);
}

async function onFrame(frame) {
  const call = callFor(frame);
  if (!call) return;
  const pcm = Buffer.from(frame.pcm_base64, "base64");
  call.lastFrameAt = Date.now();
  if (frame.endpoint_id) call.endpointId = frame.endpoint_id;
  call.frames += 1;
  if (call.frames === 1 || call.frames % 500 === 0) log.info("frames", { count: call.frames, peer_id: call.peerId, call_id: call.callId });
  // Greet on connect: the live server-cascade plan has no greet turn — the
  // engine's greeting IS the "answer" the caller hears. Without it the call
  // is silent until the caller speaks (the "no sound at all" report).
  if (!call.greeted) {
    call.greeted = true;
    const greeting = GREETING_TEXT;
    log.info("greet", { text: greeting, call_id: call.callId });
    const greetStart = Date.now() - call.startedAt;
    speak(call, greeting, "greeting")
      .then(() => call.recorder.addTurn({ text: greeting, role: "agent", started_ms: greetStart, duration_ms: Date.now() - call.startedAt - greetStart }))
      .catch((error) => log.error("greet failed", { error: String(error) }));
    sendTranscript(call, "agent", greeting, true).catch((error) => log.warn("transcript send failed", { error: String(error) }));
  }
  call.utterance = Buffer.concat([call.utterance, pcm]);
  const decisions = call.ownsModels && tyger ? await tyger.push(pcm) : [];
  if (call.ended) return;
  const turnEnd = decisions.includes("endpoint")
    || (call.utterance.length / 2 / RATE) * 1000 >= MAX_UTTERANCE_MS;
  if (decisions.includes("backchannel") || decisions.includes("barge")) {
    log.info("tyger", { decisions: decisions.join(",") });
  }
  if (decisions.includes("barge")) {
    call.recorder.recordPlaybackTruncated(Date.now() - call.startedAt);
    stopSpeaking(call, "tyger barge");
  }
  if (call.ownsModels && bcd) bcd.push(pcm, call);
  if (isLoud(pcm)) {
    if (!call.speaking) { call.speaking = true; call.utterance = pcm; }
    call.quiet = 0;
    if (call.bargePending && (!call.botSpeech.speaking || call.botSpeech.kind !== "reply" || !call.speaking)) {
      call.bargePending = false; // the reply ended or the acknowledgement stopped
    } else if (call.bargePending && call.utterance.length / 2 / RATE >= 0.4) {
      call.bargePending = false;
      stopSpeaking(call, "bcd floor_take");
    }
    if (!turnEnd) return;
  }
  if (!call.speaking && !turnEnd) { call.utterance = Buffer.alloc(0); return; }
  call.quiet += pcm.length / 2;
  if (call.quiet < QUIET_FRAMES && !turnEnd) return;
  call.speaking = false;
  call.quiet = 0;
  const speech = call.utterance;
  call.utterance = Buffer.alloc(0);
  if (speech.length < RATE) return; // ignore blips
  // Turn processing must not block frame intake: while STT + the agent + TTS
  // run, caller audio keeps arriving and the endpointer must see it in real
  // time. (Awaiting here compounded seconds of lag per turn — 500 frames of
  // ~10 s audio took 14-20 s wall.) Turns stay in order on a chain.
  const trace = frame?.trace;
  const turnEndMs = Date.now() - call.startedAt;
  call.turnChain = call.turnChain.then(() => handleTurn(call, speech, trace, turnEndMs));
}

async function handleTurn(call, speech, trace, turnEndMs) {
  if (call.ended) return;
  const started = Date.now();
  const generation = call.turnGeneration;
  const signal = call.abort.signal;
  // A turn of an ended call stops wherever it is: nothing it produces may
  // reach the next call.
  const live = () => !call.ended && generation === call.turnGeneration;
  try {
    const transcript = (await transcribe(speech, signal)).trim();
    if (!transcript || call.ended) return;
    const sttMs = Date.now() - started;
    const captureMs = Math.round((speech.length / 2 / RATE) * 1000);
    log.info("heard", {
      transcript_chars: transcript.length,
      stt_ms: sttMs,
      capture_ms: captureMs,
      call_id: call.callId,
    });
    // Observation record: the user turn is the captured utterance, timed from
    // its audio ([endpoint - capture, endpoint], call-relative).
    call.recorder.addTurn({ text: transcript, role: "user", started_ms: turnEndMs - captureMs, duration_ms: captureMs });
    sendTranscript(call, "caller", transcript, true).catch((error) => log.warn("transcript send failed", { error: String(error) }));
    const replyStart = Date.now();
    // Cover a slow agent/tool turn without talking over the reply: a filler
    // after ~1.2 s and a second at ~6 s, chained so they never overlap, and
    // awaited before the real reply. Disable with IDFON_VOICE_FILLERS="".
    const fillers = FILLER_TEXTS;
    let replied = false;
    let fillerChain = Promise.resolve();
    const fillerTimers = [1200, 6000].map((ms, i) => setTimeout(() => {
      const text = fillers[i];
      if (replied || !text) return;
      fillerChain = fillerChain.then(async () => {
        if (replied || !live()) return;
        log.info("filler", { text, after_ms: ms });
        await speak(call, text, "filler");
      }).catch((error) => log.warn("filler failed", { error: String(error) }));
    }, ms));
    let reply;
    try {
      reply = (await forward(transcript, signal)).trim();
    } finally {
      replied = true;
      for (const timer of fillerTimers) clearTimeout(timer);
    }
    const replyMs = Date.now() - replyStart; // the agent turn, not the filler
    await fillerChain; // the reply must not start inside a filler
    if (!live()) {
      log.info(call.ended ? "turn dropped: call ended" : "turn dropped after barge", { call_id: call.callId });
      return;
    }
    if (!reply) return;
    const turnId = nextTurnId(call);
    log.info("reply", { reply_chars: reply.length, turn_id: turnId, peer_id: call.peerId, trace, reply_ms: replyMs });
    const spoken = spokenText(reply);
    sendTranscript(call, "agent", spoken, true, turnId).catch((error) => log.warn("transcript send failed", { error: String(error) }));
    const playStart = Date.now();
    const played = await speak(call, reply, "reply");
    // #202 P1: the turn's exact audio (what actually played, barge-trimmed):
    // publish it and re-send the final with the ticket so the bubble replays
    // it instead of re-synthesizing.
    if (!call.ended) {
      const ticket = await publishTurnAudio(played);
      if (ticket) {
        sendTranscript(call, "agent", spoken, true, turnId, ticket)
          .catch((error) => log.warn("transcript send failed", { error: String(error) }));
      }
    }
    // Observation record: the agent turn is the delivery window (TTS + posting),
    // approximating when the caller hears the agent.
    call.recorder.addTurn({ text: spoken, role: "agent", started_ms: playStart - call.startedAt, duration_ms: Date.now() - playStart });
    log.info("turn timing", { stt_ms: sttMs, reply_ms: replyMs, total_ms: Date.now() - started });
  } catch (error) {
    if (call.ended && error?.name === "AbortError") {
      log.info("turn dropped: call ended", { call_id: call.callId });
      return;
    }
    log.error("turn failed", { peer_id: call.peerId, trace, error: String(error) });
  }
}

// One observation record per call, written when the call can no longer
// resume (src/observe/). Passive: a sink failure is logged and dropped.
// shortcut: a process crash loses the records of calls live or ended within
// ENDED_KEEP_MS — move to incremental flushes if records go missing in practice.
async function emitCallRecord(call) {
  if (call.recordEmitted) return;
  call.recordEmitted = true;
  try {
    if (bcd && call.recorder) await bcd.flush();
    const path = callRecordPath();
    if (path) {
      // The call's own end, not now: the record waited ENDED_KEEP_MS for a resume.
      const record = call.recorder.build(new Date(call.endedAt ?? Date.now()));
      appendCallRecord(path, record);
      log.info("call record", { path, call_id: record.call_id, turn_count: record.turn_count });
    }
  } catch (error) {
    log.warn("call record failed", { error: String(error) });
  }
}

/// Ends every live call and writes every waiting record (the stream closed,
/// or the process stops: nothing resumes after this).
async function endAll(how) {
  await Promise.all([...calls.values()].map((call) => endCall(call, how)));
  const waiting = [...ended.values()];
  ended.clear();
  await Promise.all(waiting.map(emitEnded));
}

async function main() {
  if (process.env.IDFON_ENDPOINTER !== "energy") {
    try {
      const { createTygerEndpointer } = await import("./src/tyger/endpointer.ts");
      tyger = await createTygerEndpointer();
      log.info("endpointer", { kind: "tyger", model: tyger.kind });
    } catch (error) {
      log.warn("endpointer", { kind: "energy", reason: String(error) });
    }
  } else {
    log.info("endpointer", { kind: "energy" });
  }
  if (process.env.IDFON_BCD !== "off") {
    try {
      const { createRequire } = await import("node:module");
      const ort = createRequire(import.meta.url)("onnxruntime-node");
      const { loadBundle } = await import("./src/bcd/bundle.ts");
      const { BcdEngine, botStateRow, CHUNK_N } = await import("./src/bcd/engine.ts");
      const { BcdDecisions } = await import("./src/bcd/decisions.ts");
      const { makeResampler, pcm16ToFloat } = await import("./src/tyger/stream.ts");
      const bundle = loadBundle();
      const model = new BcdEngine(await ort.InferenceSession.create(bundle.modelPath));
      const decider = new BcdDecisions();
      let resample = makeResampler();
      let pending = [];
      let pump = Promise.resolve(); // serializes the stateful engine
      bcd = {
        // Fed by the owning call only; its events go to that call.
        push(pcm, call) {
          const samples = pcm16ToFloat(new Uint8Array(pcm));
          pump = pump.then(async () => {
            if (call.ended) return;
            pending.push(...resample(samples));
            while (pending.length >= CHUNK_N && !call.ended) {
              const chunk = pending.slice(0, CHUNK_N);
              pending = pending.slice(CHUNK_N);
              const botSpeech = call.botSpeech;
              const now = Date.now() - call.startedAt;
              const sinceOnset = botSpeech.onsetMs === null ? 5 : (now - botSpeech.onsetMs) / 1000;
              const sinceStop = botSpeech.stopMs === null ? 5 : (now - botSpeech.stopMs) / 1000;
              const row = botStateRow(
                botSpeech.speaking, sinceOnset, sinceOnset, sinceStop,
                botSpeech.kind === "filler");
              for (const f of await model.chunk(chunk, [...row, ...row])) {
                const d = decider.onFrame(f.intent, f.vad);
                if (d.kind !== "none" && !call.ended) {
                  call.recorder.recordBcdEvent(d.kind, now, d.p);
                  log.info("bcd", { kind: d.kind, p: d.p });
                  if (d.kind === "floor_take" && botSpeech.speaking) {
                    // A brief "yeah" is an acknowledgement, not a floor take;
                    // let the reply finish unless the caller keeps talking.
                    if (botSpeech.kind === "reply") call.bargePending = true;
                    else stopSpeaking(call, "bcd floor_take");
                  } else if (d.kind === "backchannel" && !botSpeech.speaking) {
                    speakBackchannel(call);
                  }
                }
              }
            }
          }).catch((error) => log.warn("bcd", { error: String(error) }));
        },
        // A new call: queued after the last call's work, before the new
        // call's first push, so no state crosses over.
        reset() {
          pump = pump.then(() => {
            model.reset();
            decider.reset();
            resample = makeResampler();
            pending = [];
          }).catch((error) => log.warn("bcd", { error: String(error) }));
        },
        flush() {
          return pump;
        },
      };
      log.info("bcd", { kind: "shadow", model: bundle.modelPath });
    } catch (error) {
      log[process.env.IDFON_BCD === "on" ? "warn" : "info"]("bcd off", { reason: String(error) });
    }
  }
  log.info("listening", { bridge, idle_end_ms: IDLE_END_MS });
  setInterval(sweep, 1000).unref();
  void primeCues();
  // Declare the real pipeline: the holder's startup info lists the client's
  // on-device options; the info screen should show what this engine uses.
  fetch(`${bridge}/voice/info`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-idfon-channel-secret": secret },
    body: JSON.stringify({
      engine: { stt: engine.stt?.provider ?? "?", tts: engine.tts?.provider ?? "?" },
      options: [
        { id: `server:${engine.stt?.provider ?? "?"}`, kind: "stt", label: `Deepgram ${engine.stt?.stt_model || "nova-3"}`, side: "server" },
        { id: `server:${engine.tts?.provider ?? "?"}`, kind: "tts", label: { deepgram: "Deepgram", elevenlabs: "ElevenLabs" }[engine.tts?.provider] ?? "TTS", side: "server" },
      ],
    }),
  }).catch((error) => log.warn("voice info post failed", { error: String(error) }));
  const response = await fetch(`${bridge}/live/stream`, { headers: { accept: "text/event-stream", "x-idfon-channel-secret": secret } });
  if (!response.ok || !response.body) throw new Error(`stream HTTP ${response.status}`);
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    let index;
    while ((index = buffer.indexOf("\n\n")) >= 0) {
      const event = buffer.slice(0, index);
      buffer = buffer.slice(index + 2);
      const line = event.split("\n").find((l) => l.startsWith("data: "));
      if (!line) continue;
      let frame;
      try { frame = JSON.parse(line.slice(6)); } catch { continue; }
      if (frame.type === "audio.frame") await onFrame(frame);
      else if (frame.type === "live.call.end") {
        // Not awaited: the call's state is dropped at once, and its record
        // waits in `ended` without holding up the next call. A call that
        // already ended (idle) keeps its entry, and with it its record.
        const key = callKey(frame.peer_id, frame.call_id);
        const call = calls.get(key);
        if (call) void endCall(call, "hung up");
        else if (!ended.has(key)) ended.set(key, { at: Date.now(), how: "hung up" });
      }
    }
  }
  // In-flight turns still land in their calls' records.
  await endAll("stream closed");
}

main().catch(async (error) => { log.error("fatal", { error: String(error) }); await endAll("fatal"); process.exit(1); });

// A supervised restart (or Ctrl-C) must not lose the calls' records: flush
// them before exiting. SIGKILL still loses them, by design.
for (const signal of ["SIGTERM", "SIGINT"]) {
  process.on(signal, () => {
    endAll("relay stopped").finally(() => process.exit(0));
  });
}
