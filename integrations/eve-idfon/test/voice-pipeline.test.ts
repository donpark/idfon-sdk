// npm test (runs against dist)
import assert from "node:assert/strict";
import { test } from "node:test";

import { VOICE_INFO_TTL_MS, voiceInfo } from "../dist/extension/instructions/voice-pipeline.mjs";

test("the voice pipeline answer is kept briefly, then fetched again", async () => {
  const answers: Array<Record<string, unknown> | Error> = [
    {},
    { backend: "relay" },
    { backend: "relay", engine: { stt: "deepgram" } },
    new Error("bridge down"),
  ];
  let fetches = 0;
  const fetchInfo = async () => {
    const next = answers[fetches++];
    if (next instanceof Error) throw next;
    return next;
  };
  const start = 1_700_000_000_000;
  // Before the holder's push: nothing, and nothing kept.
  assert.equal(await voiceInfo(start, fetchInfo), null);
  assert.deepEqual(await voiceInfo(start, fetchInfo), { backend: "relay" });
  // Within the window: no new fetch.
  assert.deepEqual(await voiceInfo(start + VOICE_INFO_TTL_MS - 1, fetchInfo), { backend: "relay" });
  assert.equal(fetches, 2);
  // After it: a live engine's later declaration is seen.
  const later = start + VOICE_INFO_TTL_MS;
  assert.deepEqual(await voiceInfo(later, fetchInfo), { backend: "relay", engine: { stt: "deepgram" } });
  // A clock that stepped back does not keep the answer, and a failed fetch
  // leaves no stale one behind.
  assert.equal(await voiceInfo(later - 1, fetchInfo), null);
  assert.equal(fetches, 4);
});
