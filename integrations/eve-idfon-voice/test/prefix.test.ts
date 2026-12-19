// The 320 ms turn prefix bundle end to end through the relay's code (shared
// models layer + TygerPrefixEngine), against the torch chain it was exported
// from: legacy ports/tyger-student/export_relay_prefix.py wrote
// fixtures/tyger-prefix.json from the same synthetic signal (generated here
// too, so no audio is stored). Skips when the bundle is not installed
// (~/.idfon/models/tyger-prefix, or IDFON_TYGER_PREFIX_BUNDLE).
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

import { Ears } from "../src/models/ears.ts";
import { openSession } from "../src/models/ort.ts";
import { StreamModel } from "../src/models/stream-model.ts";
import { loadBundle } from "../src/tyger/bundle.ts";
import { TygerPrefixEngine } from "../src/tyger/prefix.ts";
import { HOP_N } from "../src/tyger/rules.ts";

const dir = process.env.IDFON_TYGER_PREFIX_BUNDLE ?? join(homedir(), ".idfon/models/tyger-prefix");
const haveBundle = existsSync(join(dir, "manifest.json"));
const fixture = JSON.parse(readFileSync(new URL("./fixtures/tyger-prefix.json", import.meta.url), "utf8"));

/// export_relay_prefix.py synthetic(), sample for sample.
function synthetic(n: number): { mic: Int16Array; playback: Int16Array } {
  const mic = new Float64Array(n);
  const play = new Float64Array(n);
  let x = 7;
  for (let i = 0; i < n; i++) {
    const t = i / 16000;
    for (const [start, f0] of [[0.3, 140], [1.4, 210], [2.3, 170]]) {
      if (start <= t && t < start + 0.7) {
        const env = Math.sin((Math.PI * (t - start)) / 0.7) ** 2;
        let sum = 0;
        for (let k = 1; k < 8; k++) sum += (0.12 / k) * Math.sin(2 * Math.PI * f0 * k * t);
        mic[i] += env * sum;
      }
    }
    x = (x * 48271) % 2147483647;
    mic[i] += 0.008 * (x / 2147483647 - 0.5);
    if (1.0 <= t && t < 1.6) play[i] = 0.05 * Math.sin(2 * Math.PI * 300 * t);
  }
  const to16 = (v: Float64Array) => Int16Array.from(v, (s) => Math.max(-32768, Math.min(32767, Math.floor(s * 32767 + 0.5))));
  return { mic: to16(mic), playback: to16(play) };
}

async function open() {
  const bundle = loadBundle(dir);
  assert.equal(bundle.kind, "prefix");
  const { encoder, step } = bundle.models!;
  const model = new StreamModel(await openSession(bundle.encoderPath), encoder);
  const engine = new TygerPrefixEngine(new Ears(model, encoder), new StreamModel(await openSession(bundle.stepPath), step));
  return { engine, model };
}

const hops = (x: Int16Array) => Array.from({ length: Math.floor(x.length / HOP_N) }, (_, h) =>
  Array.from(x.subarray(h * HOP_N, (h + 1) * HOP_N), (s) => s / 32768));

test("the prefix bundle's 8-vectors match the torch chain it was exported from", { skip: !haveBundle }, async () => {
  const { mic, playback } = synthetic(fixture.samples);
  const absSum = (x: Int16Array) => x.reduce((a, b) => a + Math.abs(b), 0);
  assert.equal(absSum(mic), fixture.mic_abs_sum, "synthetic mic matches the exporter's");
  assert.equal(absSum(playback), fixture.playback_abs_sum, "synthetic playback matches the exporter's");
  const { engine } = await open();
  const micHops = hops(mic);
  const playHops = hops(playback);
  const eight: number[][] = [];
  for (let h = 0; h < micHops.length; h++) eight.push(...(await engine.hop(micHops[h], playHops[h], 0)));
  assert.equal(eight.length, fixture.eight.length);
  let worst = 0;
  eight.forEach((row, i) => row.forEach((v, j) => (worst = Math.max(worst, Math.abs(v - fixture.eight[i][j])))));
  assert.ok(worst <= 1e-3, `8-vector max|d| ${worst} vs the torch chain`);
});

test("a silent playback ear settles and stops costing encoder work", { skip: !haveBundle }, async () => {
  const { engine, model } = await open();
  const { mic } = synthetic(HOP_N * 3);
  const micHops = hops(mic);
  const silence = new Array(HOP_N).fill(0);
  let settledAt = -1;
  for (let h = 0; h < 60; h++) {
    await engine.hop(micHops[h % micHops.length], silence, 0);
    if (settledAt < 0 && model.isFrozen(1)) settledAt = h;
  }
  assert.ok(settledAt > 0 && settledAt < 60, `settled at hop ${settledAt}`);
  assert.ok(!model.isFrozen(0), "the mic ear keeps running");
  assert.ok(model.stats.skipped >= 60 - settledAt - 1, `skipped ${model.stats.skipped}`);
});
