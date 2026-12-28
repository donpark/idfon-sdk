import { defineAgent } from "eve";
import { mockModel } from "eve/evals";
import { turnLimit } from "eve-idfon/turn-limit";

// The bench peer is a measurement service, not a chat companion. With no
// EVE_IDFON_MODEL it runs a deterministic mock that answers BENCH-PING with an
// immediate BENCH-PONG — so timed request/reply pairs measure the transport
// and holder, never model latency. A real model (EVE_IDFON_MODEL) just runs
// the tools and formats the reports.
const selected = process.env.EVE_IDFON_MODEL;

export default defineAgent({
  // No bash, file or web tools: whoever writes to the agent steers them, and
  // bash reaches this machine's loopback and LAN (AGENTS.md, "Security
  // invariants"). Add one back as a file in tools/.
  defaultTools: false,
  model:
    selected ||
    mockModel(({ lastUserMessage }) => {
      const ping = /BENCH-PING\s+(\S+)/.exec(lastUserMessage);
      return ping ? `BENCH-PONG ${ping[1]}` : `bench peer ready: ${lastUserMessage}`;
    }),
  ...(selected ? {} : { modelContextWindowTokens: 32_768 }),
  experimental: {
    // Fails a turn that keeps calling tools; Eve has no limit of its own.
    harness: turnLimit,
    // Delete run payloads when a run ends, under `eve dev` too (agents/README.md, "Run data").
    workflow: { retention: 0 },
  },
});
