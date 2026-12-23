import { defineAgent } from "eve";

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
  // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
  experimental: { workflow: { retention: 0 } },
});
