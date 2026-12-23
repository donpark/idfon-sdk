import { defineTool } from "eve/tools";
import { z } from "zod";
import { formatMatrix, runRtt, benchPeers } from "../../lib/matrix.ts";

// Timed message round trips through this host's daemon to one peer — the real
// send -> delivery-ack path a chat/voice turn rides on.

export default defineTool({
  description:
    "Measure message round-trip latency and blob-transfer throughput to one " +
    "peer through this host's daemon (send -> delivery ack, the per-turn " +
    "transport cost). The path taken (direct vs relay) follows this daemon's " +
    "and the peer's relay configuration. Use when asked how slow a specific " +
    "connection is.",
  inputSchema: z.object({
    peer: z.string().min(1).describe("One of the operator's bench peers (IDFON_BENCH_PEERS)"),
    count: z.number().int().positive().max(100).optional().describe("Timed messages (default 10)"),
  }),
  async execute({ peer, count }) {
    // It sends up to 101 messages and 1 MB as the operator, so only to peers
    // the operator named.
    const allowed = benchPeers(process.env.IDFON_BENCH_PEERS);
    if (!allowed.includes(peer)) {
      throw new Error(`not a bench peer; allowed: ${allowed.join(", ") || "none (set IDFON_BENCH_PEERS)"}`);
    }
    const rows = await runRtt({ peer, count: count ?? 10 });
    return { table: formatMatrix(rows), rows };
  },
});
