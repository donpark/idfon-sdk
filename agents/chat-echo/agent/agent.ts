import { defineAgent } from "eve";
import { mockModel } from "eve/evals";
import { turnLimit } from "eve-idfon/turn-limit";

// EVE_IDFON_MODEL selects a real AI Gateway model (e.g.
// "anthropic/claude-haiku-4.5") so the app is an actual agent to chat with.
// Unset keeps the deterministic mock the acceptance scripts assert on.
const selected = process.env.EVE_IDFON_MODEL;

export default defineAgent({
  // No bash, file or web tools: whoever writes to the agent steers them, and
  // bash reaches this machine's loopback and LAN (AGENTS.md, "Security
  // invariants"). Add one back as a file in tools/.
  defaultTools: false,
  model: selected || mockModel(({ lastUserMessage }) => `reply from eve: ${lastUserMessage}`),
  ...(selected ? {} : { modelContextWindowTokens: 32_768 }),
  experimental: {
    // Fails a turn that keeps calling tools; Eve has no limit of its own.
    harness: turnLimit,
    // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
    workflow: { retention: 0 },
  },
});
