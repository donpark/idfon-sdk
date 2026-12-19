// TygerEngine's reuse, with stub sessions: the hop's rows are the rows of the
// whole window (mel rows carried over between hops, the agent ear's rows
// cached while it is silent), and a silent agent ear is encoded once per
// window length. Parity with the real models: the PR's old-vs-new run.
import { test } from "node:test";
import assert from "node:assert/strict";
import { TygerEngine } from "../src/tyger/engine.ts";
import { process } from "../src/models/mel.ts";
import { HOP_N } from "../src/tyger/rules.ts";

/// Encoder stub: row i is the sum of mel frames 8i..8i+7 (any change to the
/// input shows), in all 1024 columns.
function rowsOf(mel: ArrayLike<number>, T: number): Float32Array {
  const rows = Math.ceil(T / 8);
  const out = new Float32Array(rows * 1024);
  for (let r = 0; r < rows; r++) {
    let sum = 0;
    for (let t = r * 8; t < Math.min(T, r * 8 + 8); t++) for (let m = 0; m < 128; m++) sum += mel[t * 128 + m];
    out.fill(sum, r * 1024, (r + 1) * 1024);
  }
  return out;
}

function stubs() {
  const calls = { encoder: 0 };
  const encoder = {
    async run(feeds: Record<string, { data: Float32Array; dims: number[] }>) {
      calls.encoder++;
      const T = feeds.mel.dims[1];
      return { hidden: { data: rowsOf(feeds.mel.data, T), dims: [1, Math.ceil(T / 8), 1024] } };
    },
  };
  const step = {
    async run(feeds: Record<string, { data: Float32Array }>) {
      return {
        out: { data: Float32Array.from([feeds.hu.data[0], feeds.ha.data[0], 0, 0, 0, 0, 0, 0]) },
        state_out: { data: feeds.state.data },
      };
    },
  };
  return { calls, engine: new TygerEngine(encoder as never, step as never, [2, 1, 256]) };
}

/// The last rows of the whole window, as the hop pairs them.
function lastRows(window: number[], n: number): number[] {
  const { features } = process(window);
  const mel = new Float32Array(features.length * 128);
  features.forEach((row, t) => mel.set(row, t * 128));
  const rows = rowsOf(mel, features.length);
  const count = rows.length / 1024;
  return Array.from({ length: n }, (_, i) => rows[(count - n + i) * 1024]);
}

test("a hop pairs the whole window's rows, and a silent agent ear is encoded once per length", async () => {
  const { calls, engine } = stubs();
  let seed = 5;
  const voice = () => Array.from({ length: HOP_N }, () => ((seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648) - 0.5);
  const silence = () => new Array(HOP_N).fill(0);
  const check = (out: number[][]) => {
    assert.deepEqual(out.map((o) => o[0]), lastRows(engine.winU, out.length), "user rows");
    assert.deepEqual(out.map((o) => o[1]), lastRows(engine.winA, out.length), "agent rows");
  };

  // 30 hops: the window fills at 25; the agent ear is silent throughout
  for (let h = 0; h < 30; h++) check(await engine.hop(voice(), silence(), 0));
  assert.equal(calls.encoder, 30 + 25, "user every hop; agent once per window length");

  // the agent speaks: encoded every hop while any of it is in the window
  const before = calls.encoder;
  check(await engine.hop(voice(), voice(), 0));
  check(await engine.hop(voice(), silence(), 0));
  assert.equal(calls.encoder, before + 4);

  // after a reset the cache still holds the silent ear's rows
  engine.reset();
  const afterReset = calls.encoder;
  for (let h = 0; h < 3; h++) check(await engine.hop(voice(), silence(), 0));
  assert.equal(calls.encoder, afterReset + 3);
});
