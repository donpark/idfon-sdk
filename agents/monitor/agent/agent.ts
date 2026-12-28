import { defineAgent } from "eve";
import { mockModel } from "eve/evals";
import { turnLimit } from "eve-idfon/turn-limit";

// A plain monitor (issue #63): no model, no tools. IDFON-DIAG/1 reports are
// filed by the file-diag hook and get no reply — the app sender is
// fire-and-forget. Any other message gets one line pointing at the files.
export default defineAgent({
  // No bash, file or web tools: whoever writes to the agent steers them, and
  // bash reaches this machine's loopback and LAN (AGENTS.md, "Security
  // invariants"). Add one back as a file in tools/.
  defaultTools: false,
  model: mockModel(({ lastUserMessage }) =>
    lastUserMessage.startsWith("IDFON-DIAG/1\n")
      ? "<eve-empty-delivery/>"
      : "diag monitor: device reports are filed under ~/.idfon/monitor/diag/<device>.jsonl",
  ),
  // The mock has no gateway metadata; compaction needs a window size.
  modelContextWindowTokens: 32_768,
  experimental: {
    // Fails a turn that keeps calling tools; Eve has no limit of its own.
    harness: turnLimit,
    // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
    workflow: { retention: 0 },
  },
});
