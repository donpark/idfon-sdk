import { defineDynamic, defineInstructions } from "eve/instructions";

import { logger } from "../log";
import { bridge } from "../bridge";

const log = logger("idfon.agent");

// Voice-pipeline introspection. The holder pushes what it runs (mode, backend,
// model, STT/TTS engine) to the bridge at startup (`voice.info`), and the
// bridge merges in what a live engine declares later on `/voice/info`; this
// surfaces it at a turn boundary so the agent can answer "which model, STT, or
// TTS are you using?". The answer can change while the agent runs, so it is
// kept only briefly (it is read before every model call).

type VoiceInfo = Record<string, unknown>;

/** How long one `/voice/info` answer stands. */
export const VOICE_INFO_TTL_MS = 10_000;

// carried-state: scope=cache, ends=each answer expires VOICE_INFO_TTL_MS after its fetch; a failed or empty fetch leaves none
let cached: { info: VoiceInfo; at: number } | undefined;

/** The bridge's current pipeline, or null when it has none or is down. */
export async function voiceInfo(
  now = Date.now(),
  fetchInfo: () => Promise<VoiceInfo> = () => bridge.json<VoiceInfo>("/voice/info"),
): Promise<VoiceInfo | null> {
  // A stamp from the future (a clock that stepped back) is not fresh either.
  if (cached && now >= cached.at && now - cached.at < VOICE_INFO_TTL_MS) return cached.info;
  cached = undefined;
  try {
    const info = await fetchInfo();
    // The bridge serves an empty `{}` before the holder pushes: nothing to say.
    if (info && Object.keys(info).length > 0) cached = { info, at: now };
  } catch (error) {
    // A down bridge must not fail the turn; try again next turn.
    log.error("voice info fetch failed", { error: String(error) });
  }
  return cached?.info ?? null;
}

export default defineDynamic(async (ctx) => {
  const info = await voiceInfo();
  // Caller-pushed per-turn context (e.g. the active per-contact speech
  // settings the UI applied to this call). Per-turn, so it is never cached.
  const raw = ctx.session.auth.current?.attributes?.idfon_context;
  const callerContext = Array.isArray(raw) ? raw.join("\n") : raw;
  if (!info && !callerContext) return null;
  log.info("voice pipeline injected", {
    mode: info?.mode,
    backend: info?.backend,
    caller_context: Boolean(callerContext),
  });
  const lines = [
    "Voice pipeline for this contact (JSON; context, not a request).",
    "If the caller asks which model, STT, or TTS you are using, answer from this.",
  ];
  // Caller text is escaped the same way. When present it is the live
  // caller-side state and is authoritative for this call (e.g. on-device
  // STT/TTS overriding the holder's advertised route).
  if (callerContext) {
    lines.push("Caller-provided live state — what is actually running for this call. This overrides the holder pipeline below:");
    lines.push(JSON.stringify(callerContext));
  }
  if (info) {
    lines.push(
      callerContext
        ? "Holder default pipeline (superseded by the caller-provided live state above):"
        : "Holder pipeline:",
    );
    lines.push(JSON.stringify(info));
  }
  return defineInstructions({ role: "user", content: lines.join("\n") });
});
