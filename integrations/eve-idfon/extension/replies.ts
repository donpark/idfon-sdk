import { bridge } from "./bridge";
import { escapeEnvelopes } from "./envelopes";
import { logger } from "./log";
import { drainEnvelopes } from "./outbox";

const log = logger("idfon.agent");

export type SessionMember = {
  messageId: string;
  peerId: string;
  endpointId: string;
};

/**
 * Where a session's replies go, saved with the session: a run Eve resumes
 * after a restart still answers its caller. `messageId` is the holder's reply
 * key for the member's latest turn; the holder journals the peer behind it.
 */
export type RouteState = {
  conversation: string | null;
  lastPeerId: string | null;
  turnMessageId: string | null;
  members: Record<string, SessionMember>;
  // Approval interactions opened in the session, so their settlement reports
  // as an authorization status rather than an input answer.
  approvals: string[];
};

// The newest delivery of each session, which its next one waits for: replies
// arrive in order. One queue for all sessions made everyone wait for whichever
// phone was slowest to give up on.
// carried-state: scope=session, ends=the session's last delivery settles
const newest = new Map<string, Promise<void>>();

// Send one reply to the session's caller(s): the model's text plus every
// envelope tools emitted this turn (the outbox), in tool-call order. Tools
// deliver; the model never writes envelope syntax (docs/reply-blocks.md).
export async function deliverReply(sessionId: string, target: RouteState, message: string) {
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
  const earlier = newest.get(sessionId) ?? Promise.resolve();
  const delivery = earlier.then(async () => {
    // A room's members at once: one out of reach keeps nobody waiting.
    await Promise.all(members.map((member) =>
      bridge.retry("/reply", {
        // The holder uses this as the IPC correlation key. Add the recipient
        // so fan-out replies from one Eve turn cannot collide.
        // It sends another member's copy only to a current room member.
        in_reply_to: `${member.messageId}|${target.turnMessageId ?? member.messageId}|${member.peerId}`,
        peer_id: member.peerId,
        endpoint_id: member.endpointId,
        conversation: target.conversation ?? undefined,
        text,
      })));
  });
  const settled = delivery.catch(() => {}).then(() => {
    if (newest.get(sessionId) === settled) newest.delete(sessionId);
  });
  newest.set(sessionId, settled);
  await delivery;
}
