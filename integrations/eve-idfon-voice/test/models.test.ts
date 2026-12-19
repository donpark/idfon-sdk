// The shared models layer with stub sessions: StreamModel carries each slot's
// state, fills constant inputs, survives an ORT that recycles its output
// buffers, and leaves a settled slot out of the call until its input changes;
// the streaming log-mel equals the whole-signal extractor bit for bit; Ears
// pads hops, waits for full windows and turns output layouts into rows.
import { test } from "node:test";
import assert from "node:assert/strict";

import { Ears } from "../src/models/ears.ts";
import { StreamingLogMel } from "../src/models/frontends.ts";
import { process } from "../src/models/mel.ts";
import type { Data, OrtTensor } from "../src/models/ort.ts";
import type { ModelSpec } from "../src/models/spec.ts";
import { StreamModel } from "../src/models/stream-model.ts";

/// y = x + s; s_out = s * x; `k` must be the constant 5. Outputs are written
/// into buffers the stub reuses on every call, as ORT may.
function stubSession(streams: number | string) {
  const calls: number[] = [];
  let yBuf = new Float32Array(0);
  let sBuf = new Float32Array(0);
  const session = {
    async run(feeds: Record<string, OrtTensor>) {
      const n = feeds.x.dims[0];
      calls.push(n);
      assert.deepEqual(Array.from(feeds.k.data as Int32Array), new Array(n).fill(5));
      const x = feeds.x.data as Float32Array;
      const s = feeds.s.data as Float32Array;
      if (yBuf.length !== x.length) {
        yBuf = new Float32Array(x.length);
        sBuf = new Float32Array(x.length);
      }
      for (let i = 0; i < x.length; i++) {
        yBuf[i] = x[i] + s[i];
        sBuf[i] = s[i] * x[i];
      }
      return { y: { data: yBuf, dims: [n, 2] }, s_out: { data: sBuf, dims: [n, 2] } };
    },
  };
  const spec: ModelSpec = {
    file: "stub",
    batch_axis: 0,
    inputs: {
      x: { dtype: "float32", shape: [streams, 2] },
      k: { dtype: "int32", shape: [streams], fill: 5 },
    },
    state: [{ input: "s", output: "s_out", dtype: "float32", shape: [streams, 2], init: 1 }],
    outputs: { y: { dtype: "float32", shape: [streams, 2] } },
  };
  return { calls, session, spec };
}

const f = (...v: number[]) => Float32Array.from(v);
const ys = (out: Record<string, Data>[]) => out.map((o) => Array.from(o.y as Float32Array));

test("a stream model carries each slot's state and copies what it keeps", async () => {
  const { calls, session, spec } = stubSession("streams");
  const model = new StreamModel(session, spec, 2);
  const first = await model.run([{ x: f(2, 2) }, { x: f(3, 3) }]);
  assert.deepEqual(ys(first), [[3, 3], [4, 4]]); // s starts at 1
  const second = await model.run([{ x: f(2, 2) }, { x: f(2, 2) }]);
  assert.deepEqual(ys(second), [[4, 4], [5, 5]]); // s = 2 and 3
  assert.deepEqual(ys(first), [[3, 3], [4, 4]], "kept outputs survive the stub reusing its buffers");
  model.reset(0);
  assert.deepEqual(ys(await model.run([{ x: f(2, 2) }, { x: f(2, 2) }])), [[3, 3], [8, 8]]); // slot 1 kept s = 6
  assert.deepEqual(calls, [2, 2, 2]);
});

test("a settled slot is left out of the call until its input changes", async () => {
  const { calls, session, spec } = stubSession("streams");
  const model = new StreamModel(session, spec, 2);
  // slot 1 is fed silence: s goes 1 -> 0, then stays 0 (settled on the 2nd call)
  await model.run([{ x: f(2, 2) }, { x: f(0, 0) }]); // s = 2, 0
  await model.run([{ x: f(3, 3) }, { x: f(0, 0) }]); // s = 6, 0
  assert.ok(model.isFrozen(1));
  assert.ok(!model.isFrozen(0));
  const out = await model.run([{ x: f(3, 3) }, { x: f(0, 0) }]);
  assert.deepEqual(ys(out), [[9, 9], [0, 0]], "slot 1's outputs are reused, not recomputed");
  assert.deepEqual(calls, [2, 2, 1], "the third call runs slot 0 alone");
  assert.equal(model.stats.skipped, 1);
  // new input wakes it, with the state it settled at
  assert.deepEqual(ys(await model.run([{ x: f(3, 3) }, { x: f(4, 4) }])), [[21, 21], [4, 4]]);
  assert.deepEqual(calls, [2, 2, 1, 2]);
});

test("a graph with a fixed stream count runs every slot, and skips the call when all settle", async () => {
  const { calls, session, spec } = stubSession(2);
  const model = new StreamModel(session, spec);
  assert.equal(model.slots, 2);
  await model.run([{ x: f(0, 0) }, { x: f(0, 0) }]);
  await model.run([{ x: f(0, 0) }, { x: f(0, 0) }]); // both settle
  await model.run([{ x: f(5, 5) }, { x: f(0, 0) }]); // slot 0 wakes: both run
  assert.deepEqual(ys(await model.run([{ x: f(0, 0) }, { x: f(0, 0) }])), [[0, 0], [0, 0]]);
  assert.deepEqual(calls, [2, 2, 2, 2]);
  assert.throws(() => new StreamModel(session, spec, 3), /takes 2 streams, not 3/);
});

test("the streaming log-mel equals the whole-signal extractor bit for bit, silence included", () => {
  let x = 11;
  const audio = Array.from({ length: 16000 }, (_, i) => {
    x = (x * 48271) % 2147483647;
    // samples 6000..8999 are digital silence: their frames take the zero-frame row
    return i >= 6000 && i < 9000 ? 0 : 0.3 * Math.sin(i / 7) + 0.1 * (x / 2147483647 - 0.5);
  });
  const whole = process(audio).features;
  const mel = new StreamingLogMel(41);
  const chunks = [1, 159, 160, 511, 3000, 5120, 7049];
  let fed = 0;
  for (const n of chunks) {
    mel.push(audio.slice(fed, fed + n));
    fed += n;
    // every complete row: g*160 + 256 <= fed
    assert.equal(mel.rowCount, Math.max(0, Math.floor((fed - 256) / 160) + 1));
    const window = mel.window();
    if (mel.rowCount < 41) {
      assert.equal(window, null);
      continue;
    }
    for (let t = 0; t < 41; t++) {
      const row = whole[mel.rowCount - 41 + t];
      for (let m = 0; m < 128; m++) assert.equal(window![m * 41 + t], Math.fround(row[m]), `row ${mel.rowCount - 41 + t} mel ${m}`);
    }
  }
});

test("ears wait for full windows, pad short hops and return rows per slot", async () => {
  const seen: number[][] = [];
  const session = {
    async run(feeds: Record<string, OrtTensor>) {
      const n = feeds.mel.dims[0];
      seen.push(Array.from(feeds.mel.dims));
      // tap [n, 3 features, 4 rows]: value = slot*100 + feature*10 + row
      const tap = new Float32Array(n * 12);
      for (let s = 0; s < n; s++) for (let d = 0; d < 3; d++) for (let r = 0; r < 4; r++) tap[s * 12 + d * 4 + r] = s * 100 + d * 10 + r;
      return { tap: { data: tap, dims: [n, 3, 4] }, c_out: { data: Float32Array.from(feeds.c.data as Float32Array, (v) => v + 1), dims: [n, 1] } };
    },
  };
  const spec: ModelSpec = {
    file: "stub",
    batch_axis: 0,
    slots: ["mic", "playback"],
    cadence: { sample_rate: 16000, hop_samples: 5120, rows_per_hop: 4 },
    frontend: { kind: "log-mel", spec: "nemotron-128", window_rows: 41, layout: "batch,mel,time" },
    inputs: { mel: { dtype: "float32", shape: ["streams", 128, 41], from: "frontend" } },
    state: [{ input: "c", output: "c_out", dtype: "float32", shape: ["streams", 1], init: 0 }],
    outputs: { tap: { dtype: "float32", shape: ["streams", 3, 4], layout: "batch,feature,row" } },
  };
  const ears = new Ears(new StreamModel(session, spec), spec);
  const hop = new Array(5120).fill(0.01);
  assert.equal(await ears.hop([hop, []]), null, "first hop: 31 rows, the window needs 41");
  const rows = await ears.hop([hop, new Array(100).fill(0.02)]);
  assert.deepEqual(seen, [[2, 128, 41]]);
  assert.deepEqual(rows!.map((slot) => slot.map((r) => Array.from(r))), [
    [[0, 10, 20], [1, 11, 21], [2, 12, 22], [3, 13, 23]],
    [[100, 110, 120], [101, 111, 121], [102, 112, 122], [103, 113, 123]],
  ]);
});
