// npm test (runs against dist)
import assert from "node:assert/strict";
import { test } from "node:test";

import { LATE_TURN_MS, lateTurnNote } from "../dist/extension/late.mjs";

test("a turn is labeled late only past the limit", () => {
  const now = 1_700_000_000_000;
  assert.equal(lateTurnNote(undefined, now), null);
  assert.equal(lateTurnNote(now - LATE_TURN_MS + 1, now), null);
  // The same words the holder's chat backend uses (crates/eve-idfon late_turn_note).
  assert.equal(
    lateTurnNote(now - 60 * 60 * 1000, now),
    "[Delivered late: this message arrived 60 minutes ago. Answer with that in mind.]",
  );
  assert.equal(lateTurnNote(now + 5000, now), null);
});
