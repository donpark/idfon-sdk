import { defineAgent } from "eve";
import { turnLimit } from "eve-idfon/turn-limit";

// Generic voice agent. It does not implement audio: the holder's live config
// selects a voice backend (see live.json / providers/*.json) that carries
// STT/TTS or a full-duplex model, and this agent answers the resulting text
// turn — or relays it to a wrapped agent. Reached by endpoint id + ticket.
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
