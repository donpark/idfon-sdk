// Mel parity: the TS port computes the Python extractor's features within the
// Swift port's accepted tolerance (≤2e-3) on the same scripted audio.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { process, SlidingMel } from "../src/models/mel.ts";

const fixtures = JSON.parse(readFileSync(
  new URL("../../../../idfon-core/swift/tyger-swift/Tests/TygerVoiceTests/fixtures.json", import.meta.url), "utf8"));

const TOL = 2e-3;

test("mel features match the python extractor", () => {
  for (const c of fixtures.cases) {
    const { features, validFrames } = process(c.audio);
    assert.equal(validFrames, c.valid, `${c.name} valid frames`);
    assert.equal(features.length, Math.floor(c.audio.length / 160) + 1, `${c.name} frame count`);
    for (let i = 0; i < c.sample_idx.length; i++) {
      const got = features[c.sample_idx[i]];
      const want = c.frames[i];
      for (let m = 0; m < want.length; m++) {
        assert.ok(
          Math.abs(got[m] - want[m]) <= TOL,
          `${c.name} frame ${c.sample_idx[i]} mel ${m}: got ${got[m]} want ${want[m]}`,
        );
      }
    }
  }
});

test("a sliding window's copied rows are the rows process computes", () => {
  let seed = 3;
  const noise = (n: number) => Array.from({ length: n }, () => ((seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648) - 0.5);
  const cap = 128000;
  const sliding = new SlidingMel();
  let win: number[] = [];
  // growing, full and sliding by a hop, drops of whole and partial frames, a reset
  const hops = [...Array(30).fill(5120), 1280, 2560, 3000, 4000, 160, 5120, 5120, "reset", 5120, 5120];
  for (const hop of hops) {
    if (hop === "reset") {
      sliding.reset();
      win = [];
      continue;
    }
    win.push(...noise(hop as number));
    const dropped = Math.max(0, win.length - cap);
    win.splice(0, dropped);
    assert.deepEqual(sliding.process(win, dropped), process(win), `hop of ${hop} at ${win.length}`);
  }
});
