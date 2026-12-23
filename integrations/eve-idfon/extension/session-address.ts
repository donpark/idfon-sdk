/**
 * The Eve session a turn or an answer belongs to. Every route uses this, so an
 * input answer reaches the same session as the turn that asked.
 *
 * `conversation` is whatever the sender wrote, so it never names a session by
 * itself: a sender who put another peer's id (or thread) there would read that
 * peer's history and take over its replies. A session is shared only for a
 * `room`, which the holder sets when the sender is in that group with it
 * (`RoomRegistry::is_member`); everything else is under the sender's own peer
 * id, which the holder verified. The prefixes keep the three kinds apart: a
 * peer id is hex.
 */
export function sessionAddress(source: {
  conversation?: string | null;
  room?: boolean;
  peer_id: string;
}): string {
  const { conversation, room, peer_id } = source;
  if (!conversation) return peer_id;
  return room === true ? `room:${conversation}` : `thread:${peer_id}:${conversation}`;
}
