import { defineAgent } from "eve";
import { mockModel } from "eve/evals";
import { turnLimit } from "eve-idfon/turn-limit";

import { respond } from "./lib/respond";

// feedback: the built-in contact that collects feedback from inside the app.
// Deterministic on purpose: no model, no API key, the same answer every time.
// Any message gets the form (a UI SDK page sent as an html artifact,
// tools/feedback-form.ts); a submission from that form is saved and thanked
// (tools/feedback-save.ts). See README.md.
export default defineAgent({
  // No bash, file or web tools: whoever writes to the agent steers them, and
  // bash reaches this machine's loopback and LAN (AGENTS.md, "Security
  // invariants"). Add one back as a file in tools/.
  defaultTools: false,
  model: mockModel(respond),
  modelContextWindowTokens: 32_768,
  experimental: {
    // Fails a turn that keeps calling tools; Eve has no limit of its own.
    harness: turnLimit,
    // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
    workflow: { retention: 0 },
  },
});
