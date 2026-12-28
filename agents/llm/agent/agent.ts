import { defineAgent, defineDynamic } from "eve";
import { calls } from "eve/events";
import { turnLimit } from "eve-idfon/turn-limit";
import { SWITCH_TOOL, currentModel } from "../lib/models";

// Text-only agent for the A1 voice cascade (#17). The client app owns all
// audio (on-device STT/TTS); this agent only handles plain text turns, so it
// carries no GPT-Live session and no voice tools.
//
// The model is chosen per conversation: it starts on the instance's
// EVE_IDFON_MODEL (read at runtime, so every instance shares one build) and
// follows the caller's switch-model calls (lib/models.ts lists the models).
//
// Text-only by default. A holder routes a live call to a voice backend only
// when its ticket advertises native-duplex/server-cascade, so a text agent with
// no live.json is driven by the caller's on-device cascade rather than any
// full-duplex model. To give it a voice, point it at a voice agent
// (docs/voice-agent.md).
export default defineAgent({
  // No bash, file or web tools: whoever writes to the agent steers them, and
  // bash reaches this machine's loopback and LAN (AGENTS.md, "Security
  // invariants"). Add one back as a file in tools/.
  defaultTools: false,
  model: defineDynamic((ctx) => currentModel(calls(ctx.view, { name: SWITCH_TOOL }))),
  experimental: {
    // Fails a turn that keeps calling tools; Eve has no limit of its own.
    harness: turnLimit,
    // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
    workflow: { retention: 0 },
  },
});
