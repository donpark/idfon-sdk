import { defineTool } from "eve/tools";
import { z } from "zod";

import { bridge } from "../bridge";
import { envelopes } from "../envelopes";
import { emitEnvelope } from "../outbox";

// The holder signs its own card; this tool is how the agent asks it to. Each
// call mints a fresh, subject-bound capability ticket plus the holder's
// endpoint address, so the intro flow never reuses a card. A card admits its
// subject to this agent, so only a turn from a holder of `agent.receive` (the
// agency) may ask for one, and it grants `message.receive` alone, for a
// limited time (`card_spec` in crates/eve-idfon).
export default defineTool({
  description:
    "Issue a fresh contact card (endpoint address + capability ticket) for a peer id and attach " +
    "it to your reply. Use the requester's peer id so the ticket is bound to them; pass replyTo " +
    "when answering an IDFON-CARD-REQUEST/1. Delivery is automatic: do not write the card or any " +
    "IDFON-* text in your reply.",
  inputSchema: z.object({
    subject: z
      .string()
      .regex(/^[0-9a-f]{64}$/)
      .describe("Peer id the card is bound to (the requester): 64 hex digits."),
    replyTo: z
      .string()
      .optional()
      .describe("The reply_to id from an IDFON-CARD-REQUEST/1, when answering one."),
  }),
  async execute(input, ctx) {
    const capabilities = ctx.session.auth.current?.attributes?.capabilities;
    if (!Array.isArray(capabilities) || !capabilities.includes("agent.receive")) {
      throw new Error("only an introduction from the agency can ask for a card");
    }
    const result = await bridge.issueCard(input.subject);
    emitEnvelope(
      ctx.session.id,
      envelopes.card(input.subject, result.endpoint_addr, result.ticket, input.replyTo),
    );
    return { endpoint_addr: result.endpoint_addr, ticket: result.ticket, delivered: "attached to your reply" };
  },
});
