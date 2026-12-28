import { defineAgent } from "eve";
import { turnLimit } from "eve-idfon/turn-limit";

// EVE_IDFON_MODEL overrides the model (same env var the other agents use).
// gpt-live-1 is not addressed here directly — the voice_reply tool owns the
// Live session; this model orchestrates turns and handles text.
//
// Demo voice agent for the GPT-Live-1 full-duplex model — one backend among
// several a voice agent can run (docs/voice-agent.md). The generic
// server-cascade capability is `agents/voice`.
const model = process.env.EVE_IDFON_MODEL || "openai/gpt-6-luna";

export default defineAgent({
  // No bash, file or web tools: whoever writes to the agent steers them, and
  // bash reaches this machine's loopback and LAN (AGENTS.md, "Security
  // invariants"). Add one back as a file in tools/.
  defaultTools: false,
  model,
  experimental: {
    // Fails a turn that keeps calling tools; Eve has no limit of its own.
    harness: turnLimit,
    // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
    workflow: { retention: 0 },
  },
});
