// npm test (runs against dist)
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  contextClear,
  contextCompact,
  contextDelete,
  contextEntries,
  contextGet,
  contextSessionCount,
  contextSet,
} from "../dist/extension/context-store.mjs";

test("reads never create a session's map, and an emptied one is deleted", () => {
  assert.equal(contextSessionCount(), 0);
  // Reads and no-op edits of a session with no entries leave nothing behind.
  assert.deepEqual(contextEntries("s1"), {});
  assert.equal(contextGet("s1", "k"), undefined);
  assert.equal(contextDelete("s1", "k"), false);
  assert.equal(contextCompact("s1", 0), 0);
  contextClear("s1");
  assert.equal(contextSessionCount(), 0);

  contextSet("s1", "a", "1");
  contextSet("s1", "b", "2");
  contextSet("s2", "c", "3");
  assert.equal(contextSessionCount(), 2);
  assert.equal(contextGet("s1", "a"), "1");

  // Each way a session empties deletes its map.
  assert.equal(contextDelete("s1", "a"), true);
  assert.equal(contextSessionCount(), 2);
  assert.equal(contextDelete("s1", "b"), true);
  assert.equal(contextSessionCount(), 1);
  assert.equal(contextCompact("s2", 0), 1);
  assert.equal(contextSessionCount(), 0);
  contextSet("s3", "d", "4");
  contextClear("s3");
  assert.equal(contextSessionCount(), 0);
  assert.deepEqual(contextEntries("s3"), {});
});
