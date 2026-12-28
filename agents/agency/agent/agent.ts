import { defineAgent } from "eve";
import { turnLimit } from "eve-idfon/turn-limit";

// Bootstrap agent: the caller reaches this one contact to discover and get
// invited to the other agents. It does not serve a model of its own; its job
// is to resolve a request ("I want to talk to GPT-6-Luna") into a contact
// invite via the `request-invite` tool.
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
