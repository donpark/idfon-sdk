// Seeded, repeatable stress input for the parsers that take text from another
// device or from the model (the Rust twin: idfon-core crates/idfon-stress).
// A failure names its seed and case; IDFON_STRESS_SEED=n runs that seed again.
import assert from "node:assert/strict";
import { test } from "node:test";

import { attachmentName, mediaTypeForName } from "../dist/extension/attachment.mjs";
import { contextClear, contextEntries, contextGet, contextSet } from "../dist/extension/context-store.mjs";
import { envelopeField, escapeEnvelopes, kvEnvelope } from "../dist/extension/envelopes.mjs";
import { lateTurnNote } from "../dist/extension/late.mjs";
import { sessionAddress } from "../dist/extension/session-address.mjs";

const SEED = Number(process.env.IDFON_STRESS_SEED) || 1;
const CASES = 2_000;
/** A megabyte takes a few milliseconds; time by its square takes minutes. */
const SLOW_MS = 2_000;
const LARGEST = 1024 * 1024;

/** Text these parsers are likely to get wrong. */
const PIECES = [
  "IDFON-", "IDFON-FILE/1", "IDFON-DATA/2\n", "IDFON_", "/1", "/", "-", "A", "9", "\n", "\r", "\r\n", "\u2028",
  "name=", "ticket=", "size=", "=", ".", "..", " ", "\t", "\0", "\u001b[2J", "\u212a", "\u0130", "é", "😀", "\ud800",
  "png", ".PNG", ".constructor", ".__proto__", ".toString", "__proto__", "constructor", "hasOwnProperty", "null",
  "{", "}", "[", "]", "\"", "\\", "%", "%zz", "?name=", "&", "#", ":",
];

/** mulberry32 */
function random(seed: number): (below: number) => number {
  let state = seed >>> 0;
  return (below) => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) % below;
  };
}

function hostile(below: (n: number) => number): string {
  let text = "";
  for (let i = below(24); i > 0; i -= 1) text += PIECES[below(PIECES.length)].repeat(below(8) === 0 ? below(40) : 1);
  return text;
}

function stress(name: string, check: (text: string, other: string) => void) {
  test(name, () => {
    for (let run = 0; run < CASES; run += 1) {
      const below = random(SEED * 1_000_003 + run);
      const [text, other] = [hostile(below), hostile(below)];
      try {
        check(text, other);
      } catch (error) {
        throw new Error(`seed ${SEED}, case ${run}: ${JSON.stringify([text, other])}`, { cause: error });
      }
    }
    // One piece, or two, for a megabyte.
    const below = random(SEED);
    for (const piece of [...PIECES, ...PIECES.map((first) => first + PIECES[below(PIECES.length)])]) {
      const text = piece.repeat(Math.floor(LARGEST / piece.length));
      const started = performance.now();
      check(text, piece);
      const took = performance.now() - started;
      assert.ok(took < SLOW_MS, `${Math.round(took)} ms for ${JSON.stringify(piece)} repeated`);
    }
  });
}

stress("model text never carries an envelope", (text) => {
  const escaped = escapeEnvelopes(text);
  assert.ok(!/IDFON-[A-Z0-9-]{0,64}\//.test(escaped));
  // Only a header changes.
  assert.equal(escaped.replaceAll("_", "-"), text.replaceAll("\u212a", "K").replaceAll("_", "-"));
});

stress("a value stays in its field", (value, other) => {
  const envelope = kvEnvelope("DATA", { ticket: value, name: other, size: 1 });
  const lines = envelope.split(/[\r\n]/);
  assert.equal(lines.length, 4);
  assert.equal(envelopeField(envelope, "ticket"), value.replace(/[\r\n]+/g, " "));
  assert.equal(envelopeField(envelope, "size"), "1");
});

stress("an attachment always has a media type", (text) => {
  const name = attachmentName(text);
  assert.equal(typeof name, "string");
  assert.ok(!name.includes("\n"));
  for (const type of [mediaTypeForName(name), mediaTypeForName(text)]) {
    assert.equal(typeof type, "string");
    assert.match(type, /^[a-z]+\/[a-z0-9.+-]+$/);
  }
});

stress("a session belongs to its sender, or to a room", (conversation, other) => {
  const address = sessionAddress({ peer_id: "aa", conversation });
  assert.ok(address === "aa" || address.startsWith("thread:aa:"));
  assert.notEqual(address, sessionAddress({ peer_id: "bb", conversation }));
  if (conversation) assert.notEqual(address, sessionAddress({ peer_id: "aa", conversation, room: true }));
  // Whatever stands where the holder's stamp belongs.
  assert.equal(lateTurnNote(other as unknown as number), null);
});

test("the context keeps what it was given, whatever the key", () => {
  for (const key of PIECES) {
    contextSet("stress", key, "kept");
    assert.equal(contextGet("stress", key), "kept");
    assert.equal(Object.getOwnPropertyDescriptor(contextEntries("stress"), key)?.value, "kept");
  }
  contextSet("stress", "big", "x".repeat(LARGEST));
  assert.ok(JSON.stringify(contextEntries("stress")).length < 20_000);
  assert.equal(({} as Record<string, unknown>).kept, undefined);
  contextClear("stress");
});
