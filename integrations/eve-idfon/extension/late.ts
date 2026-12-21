/**
 * A turn the holder replays or resends after the agent was down reaches the
 * model with a note saying how late it is, so an hour-old "call me in 5
 * minutes" is not answered as if it just arrived. The holder stamps each
 * turn (`received_at_ms`) and drops it once it is too old to answer at all
 * (`crates/eve-idfon/src/journal.rs`); the holder's chat backend writes the
 * same note (`late_turn_note`, `LATE_TURN_MS` in `crates/eve-idfon/src/lib.rs`).
 */
export const LATE_TURN_MS = 2 * 60 * 1000;

/** The note for a turn admitted at `receivedAtMs`, or null when it is on time
 * or unstamped. */
export function lateTurnNote(receivedAtMs: number | undefined, nowMs: number = Date.now()): string | null {
  if (typeof receivedAtMs !== "number" || !Number.isFinite(receivedAtMs)) return null;
  const late = nowMs - receivedAtMs;
  if (late < LATE_TURN_MS) return null;
  const minutes = Math.floor(late / 60_000);
  return `[Delivered late: this message arrived ${minutes} minute${minutes === 1 ? "" : "s"} ago. Answer with that in mind.]`;
}
