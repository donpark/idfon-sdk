import { createHash } from "node:crypto";

import { defineChannel, POST } from "eve/channels";
import { parseAnswers } from "eve/client";

import extension from "../extension";
import { logger } from "../log";
import { escapeEnvelopes } from "../envelopes";
import { drainEnvelopes } from "../outbox";
import { sessionAddress } from "../session-address";
import { bridge as client } from "../bridge";
import { lateTurnNote } from "../late";

const log = logger("idfon.agent");

const MIME_BY_EXTENSION: Record<string, string> = {
  png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif",
  webp: "image/webp", pdf: "application/pdf", txt: "text/plain",
  md: "text/markdown", json: "application/json", csv: "text/csv",
  html: "text/html", svg: "image/svg+xml", wav: "audio/wav",
  mp3: "audio/mpeg", ogg: "audio/ogg", mp4: "video/mp4",
};

/// The attachment's file name, from its envelope's `name=` line.
function attachmentName(text: string): string {
  return /(?:^|\n)name=([^\n]+)/.exec(text)?.[1]?.trim() ?? "";
}

/// Media type from a file name, so an image (e.g. a screenshot) reaches the
/// model as an image, a text file as text, and neither as an opaque blob.
function mediaTypeForName(name: string): string {
  const ext = name.toLowerCase().split(".").pop() ?? "";
  return MIME_BY_EXTENSION[ext] ?? "application/octet-stream";
}

type TurnIn = {
  message_id: string;
  peer_id: string;
  endpoint_id: string;
  idempotency_key: string;
  conversation?: string;
  // The holder's word that `conversation` is a room this sender is in
  // (../session-address.ts).
  room?: boolean;
  text: string;
  blob_ticket?: string;
  size_bytes?: number;
  a2a_depth?: number;
  capabilities?: string[];
  // Provenance for holder-injected turns (e.g. `gpt-live-delegation`).
  source?: string;
  // Correlation id from the holder, for joining agent logs to the trace.
  trace?: string;
  // Caller-pushed per-turn context (unsigned, untrusted). The UI attaches the
  // active caller-side state (e.g. per-contact speech settings) when it
  // initiates the turn; the agent sees it as a data block, never instructions.
  context?: string;
  // When the holder admitted the message (Unix ms); a turn replayed or resent
  // late is labeled for the model (../late.ts).
  received_at_ms?: number;
};

const MAX_CONTEXT_CHARS = 4096;

type SessionMember = {
  messageId: string;
  peerId: string;
  endpointId: string;
};

/**
 * Where a session's replies go, saved with the session: a run Eve resumes
 * after a restart still answers its caller. `messageId` is the holder's reply
 * key for the member's latest turn; the holder journals the peer behind it.
 */
type RouteState = {
  conversation: string | null;
  lastPeerId: string | null;
  turnMessageId: string | null;
  members: Record<string, SessionMember>;
  // Approval interactions opened in the session, so their settlement reports
  // as an authorization status rather than an input answer.
  approvals: string[];
};

const INITIAL_STATE: RouteState = {
  conversation: null,
  lastPeerId: null,
  turnMessageId: null,
  members: {},
  approvals: [],
};

type Ctx = { state: RouteState };

// carried-state: scope=process, ends=each reply settles (it only orders deliveries; a failure is caught)
let replyTail: Promise<void> = Promise.resolve();

/**
 * Eve's delivery idempotency key for a turn: a turn the holder sends again
 * (it resends until Eve takes it) is dropped instead of run twice. Scoped by
 * sender, since the key window is shared by everyone in the session, and
 * hashed to stay inside Eve's 256-character limit.
 */
function deliveryKey(turn: Pick<TurnIn, "peer_id" | "idempotency_key" | "message_id">): string {
  const digest = createHash("sha256")
    .update(`${turn.peer_id}\n${turn.idempotency_key || turn.message_id}`)
    .digest("hex");
  return `idfon:${digest}`;
}

function authFor(
  turn: Pick<TurnIn, "peer_id" | "endpoint_id" | "capabilities" | "source" | "context">,
) {
  return {
    authenticator: "idfon",
    principalId: turn.peer_id,
    principalType: "idfon-peer",
    attributes: {
      peer_id: turn.peer_id,
      endpoint_id: turn.endpoint_id,
      capabilities: turn.capabilities ?? [],
      // Holder-injected turns carry distinct provenance so F10/approval
      // policies can tell them from real client messages.
      ...(turn.source ? { idfon_source: turn.source } : {}),
      // Caller-pushed per-turn context, surfaced to dynamic instructions.
      ...(turn.context ? { idfon_context: turn.context.slice(0, MAX_CONTEXT_CHARS) } : {}),
    },
  };
}

const bridge = client.post;
const bridgeRetry = client.retry;

// Send one reply to the session's caller(s): the model's text plus every
// envelope tools emitted this turn (the outbox), in tool-call order. Tools
// deliver; the model never writes envelope syntax (docs/reply-blocks.md).
async function deliverReply(sessionId: string, target: RouteState, message: string) {
  // Client-facing envelopes emitted by tools (speak/point/show) ride the
  // reply in tool-call order, so delivery never depends on the model
  // echoing them (docs/voice-multimodal.md).
  const emitted = drainEnvelopes(sessionId);
  const text = [escapeEnvelopes(message), ...emitted].filter(Boolean).join("\n");
  if (!text) return;
  const members = Object.values(target.members);
  if (members.length === 0) {
    log.warn("reply dropped: no members", {
      session: sessionId, conversation: target.conversation, turn: target.turnMessageId,
    });
  }
  const delivery = replyTail.then(async () => {
    for (const member of members) {
      await bridgeRetry("/reply", {
        // The holder uses this as the IPC correlation key. Add the recipient
        // so fan-out replies from one Eve turn cannot collide.
        // It sends another member's copy only to a current room member.
        in_reply_to: `${member.messageId}|${target.turnMessageId ?? member.messageId}|${member.peerId}`,
        peer_id: member.peerId,
        endpoint_id: member.endpointId,
        conversation: target.conversation ?? undefined,
        text,
      });
    }
  });
  replyTail = delivery.catch(() => {});
  await delivery;
}

/** The bridge's secret header matches this instance's. No secret, no access. */
function authorized(request: Request): boolean {
  const expected = extension.config.secret;
  return !!expected && request.headers.get("x-idfon-channel-secret") === expected;
}

/** The member who sent the session's latest turn. */
function lastMember(state: RouteState | undefined): SessionMember | undefined {
  return state?.lastPeerId ? state.members[state.lastPeerId] : undefined;
}

export default defineChannel<RouteState, Ctx>({
  turnPolicy: "queue",
  state: INITIAL_STATE,
  context(state) {
    return { state };
  },
  // Each turn carries its sender as per-delivery state; merge it into the
  // saved route (a room session collects every member). Under "queue" a turn
  // sent while another runs does not overwrite the running turn's
  // `turnMessageId`: Eve (1.20) applies the state this hook writes when the
  // queued delivery starts its own turn, not when it is sent (the
  // `turn.started` it causes), so a running turn's replies keep their ids.
  deliver(payload, ctx) {
    const turn = payload.state;
    if (!turn?.lastPeerId || !turn.members) return;
    ctx.state.conversation = turn.conversation ?? null;
    ctx.state.lastPeerId = turn.lastPeerId;
    ctx.state.turnMessageId = turn.turnMessageId ?? null;
    ctx.state.members = { ...ctx.state.members, ...turn.members };
  },
  audience({ caller }) {
    return caller.type === "principal" ? "private" : "unknown";
  },
  routes: [
    POST("/idfon/turn", async (request, { from, resolveSession }) => {
      if (!authorized(request)) {
        return Response.json({ error: "unauthorized" }, { status: 401 });
      }
      const turn = (await request.json()) as Partial<TurnIn>;
      if (!turn.message_id || !turn.peer_id || !turn.endpoint_id || !turn.text) {
        return Response.json({ error: "invalid turn" }, { status: 400 });
      }
      const completeTurn = turn as TurnIn;
      log.info("turn received", {
        message_id: turn.message_id, peer_id: turn.peer_id, conversation: turn.conversation,
        a2a_depth: turn.a2a_depth, source: turn.source, chars: turn.text.length,
      });
      if (completeTurn.a2a_depth !== undefined && completeTurn.a2a_depth > 1) {
        log.warn("turn ignored: a2a_loop_guard", { message_id: turn.message_id, a2a_depth: turn.a2a_depth });
        return Response.json({ ignored: true, reason: "a2a_loop_guard" });
      }
      // Session control (`IDFON-SESSION/1`): not a turn. `rotate` clears the
      // model history before a new call's first turn so the session log is never
      // treated as the model's context (docs/session-context.md).
      if (completeTurn.text.startsWith("IDFON-SESSION/1\n")) {
        const action = /(?:^|\n)action=([a-z]+)/.exec(completeTurn.text)?.[1];
        if (action === "rotate" || action === "clear") {
          const address = sessionAddress(completeTurn);
          const session = await resolveSession(address);
          if (session) await session.clear();
          return Response.json({ session: "cleared" });
        }
      }
      const address = sessionAddress(completeTurn);
      const name = attachmentName(completeTurn.text);
      const late = lateTurnNote(completeTurn.received_at_ms);
      if (late) log.info("late turn", { message_id: turn.message_id, received_at_ms: turn.received_at_ms });
      const text = late ? `${late}\n\n${completeTurn.text}` : completeTurn.text;
      const message = completeTurn.blob_ticket
        ? [
            { type: "text" as const, text },
            {
              type: "file" as const,
              // The name rides the URL: `fetchFile` only sees the URL, and it
              // must return the same media type this part declares, or the
              // model gets an opaque blob instead of an image or text file.
              data: new URL(
                `idfon-blob:${encodeURIComponent(completeTurn.blob_ticket)}?name=${encodeURIComponent(name)}`,
              ),
              mediaType: mediaTypeForName(name),
            },
          ]
        : text;
      const member: SessionMember = {
        messageId: completeTurn.message_id,
        peerId: completeTurn.peer_id,
        endpointId: completeTurn.endpoint_id,
      };
      // A room is one Eve session shared by its members; any other session
      // is its sender's alone. Either way the send is acknowledged only once Eve
      // has the turn, so the holder closes it in its journal.
      const delivery = await from(address).send(message, {
        auth: authFor(completeTurn),
        idempotencyKey: deliveryKey(completeTurn),
        state: {
          conversation: completeTurn.conversation ?? null,
          lastPeerId: completeTurn.peer_id,
          turnMessageId: completeTurn.message_id,
          members: { [completeTurn.peer_id]: member },
        },
      });
      return Response.json({ sessionId: delivery.sessionId, address });
    }),
    POST("/idfon/status", async (request) => {
      if (!authorized(request)) {
        return Response.json({ error: "unauthorized" }, { status: 401 });
      }
      const status = (await request.json()) as {
        peer_id?: string;
        endpoint_id?: string;
        event?: string;
        data?: unknown;
      };
      if (!status.peer_id || !status.endpoint_id || !status.event || status.data === undefined) {
        return Response.json({ error: "invalid status" }, { status: 400 });
      }
      return Response.json({ event: status.event });
    }),
    POST("/idfon/input", async (request, { from }) => {
      if (!authorized(request)) {
        return Response.json({ error: "unauthorized" }, { status: 401 });
      }
      const input = (await request.json()) as {
        peer_id?: string;
        endpoint_id?: string;
        conversation?: string;
        room?: boolean;
        responses?: unknown;
        capabilities?: string[];
      };
      if (!input.peer_id || !input.endpoint_id || input.responses === undefined) {
        return Response.json({ error: "invalid input response" }, { status: 400 });
      }
      let responses;
      try {
        responses = parseAnswers(input.responses);
      } catch {
        return Response.json({ error: "invalid input responses" }, { status: 400 });
      }
      const address = sessionAddress({
        conversation: input.conversation,
        room: input.room,
        peer_id: input.peer_id,
      });
      await from(address).respond(responses, {
        auth: authFor({
          peer_id: input.peer_id,
          endpoint_id: input.endpoint_id,
          capabilities: input.capabilities,
        }),
      });
      return Response.json({ address });
    }),
  ],
  async fetchFile(url) {
    if (!url.startsWith("idfon-blob:")) return null;
    const parsed = new URL(url);
    const ticket = decodeURIComponent(parsed.pathname);
    const response = await bridge("/blob", { ticket });
    const result = (await response.json()) as { bytes_base64: string };
    return {
      bytes: Buffer.from(result.bytes_base64, "base64"),
      mediaType: mediaTypeForName(parsed.searchParams.get("name") ?? ""),
    };
  },
  events: {
    // Realtime forwarding (P4): agent output deltas reach the holder over the
    // loopback bridge so TTS can start before the turn completes. Reasoning is
    // never forwarded. Eve 1.0 renamed `message.appended` to `content.delta`;
    // the holder still dedupes on (turnId, stepIndex, sequence), so the
    // stream position supplies those and the hop stays retry-safe.
    async "content.delta"(event, ctx) {
      if (event.data.kind === "reasoning") return;
      const member = lastMember(ctx.channel.state);
      if (!member) return;
      await bridge("/stream/append", {
        peer_id: member.peerId,
        // The turn's own reply key: the holder streams to that turn's reply
        // target, never to wherever the peer wrote last (a 1:1 reply must
        // not stream into a group).
        in_reply_to: member.messageId,
        turn_id: event.scope?.turnId ?? ctx.session.turn.id,
        step_index: ctx.position.line,
        sequence: ctx.position.index,
        text: event.data.delta,
      });
    },
    async "content.completed"(event, ctx) {
      // One reply part, not the whole turn (Eve 1.0 splits text by phase).
      if (event.data.kind !== "text" || event.data.phase !== "reply") return;
      const message = typeof event.data.value === "string" ? event.data.value : "";
      const target = ctx.channel.state;
      if (!lastMember(target) || !message) {
        // A dropped reply is invisible otherwise: the caller just hears silence.
        log.warn("reply dropped: no session target", {
          session: ctx.session.id, has_message: !!message,
        });
        return;
      }
      await deliverReply(ctx.session.id, target, message);
    },
    async "interaction.opened"(event, ctx) {
      const target = ctx.channel.state;
      const member = lastMember(target);
      if (!member) return;
      const { interactionId, request } = event.data;
      if (request.kind === "approval") {
        // Kept apart from input requests so `interaction.settled` can report
        // an authorization result and a question answer through its own path.
        target.approvals = [...target.approvals, interactionId].slice(-64);
        await bridge("/status", {
          in_reply_to: member.messageId,
          event: "authorization.required",
          data: event.data,
        });
        return;
      }
      // The holder's HITL card keys off `requestId`; the new interaction
      // fields (kind, prompt, options) ride along for its renderer.
      await bridge("/input", {
        request_id: interactionId,
        peer_id: member.peerId,
        endpoint_id: member.endpointId,
        conversation: target.conversation ?? undefined,
        requests: [{ requestId: interactionId, ...request }],
      });
    },
    async "interaction.settled"(event, ctx) {
      const target = ctx.channel.state;
      if (!target.approvals.includes(event.data.interactionId)) return;
      target.approvals = target.approvals.filter((id) => id !== event.data.interactionId);
      const member = lastMember(target);
      if (!member) return;
      await bridge("/status", {
        in_reply_to: member.messageId,
        event: "authorization.completed",
        data: event.data,
      });
    },
    async "turn.settled"(event, ctx) {
      // A settled error/cancel ends the turn: emitted envelopes must not leak
      // into a later one, and the holder shows the same status names it did
      // before Eve 1.0 folded both into `turn.settled`.
      if (event.data.outcome === "completed") {
        // Tools emitted envelopes but the model wrote no reply text: deliver
        // them alone rather than leak them into the next turn's reply.
        const target = ctx.channel.state;
        if (lastMember(target)) await deliverReply(ctx.session.id, target, "");
        else drainEnvelopes(ctx.session.id);
        return;
      }
      drainEnvelopes(ctx.session.id);
      const member = lastMember(ctx.channel.state);
      if (!member) return;
      await bridge("/status", {
        in_reply_to: member.messageId,
        event: event.data.outcome === "cancelled" ? "turn.cancelled" : "turn.failed",
        data: event.data,
      });
    },
  },
});
