// The endpointer glue: chunk -> resample -> hop accumulation -> rules events,
// driven by a stub engine (the model itself is gated by the parity runs; this
// pins the wiring: rates, hop pairing, event mapping, mode/reset plumbing).
import { test } from "node:test";
import assert from "node:assert/strict";
import { TygerEndpointer } from "../src/tyger/endpointer.ts";
import { TurnSession } from "../src/tyger/rules.ts";

/// Drives the rules to a fast ENDPOINT: p_end = 1, everything else quiet.
const stubEngine = () => {
  const hops: number[] = [];
  return {
    hops,
    winU: [] as number[],
    resetCalled: 0,
    reset() {
      this.resetCalled++;
    },
    async hop(_userHop: ArrayLike<number>, _agentHop: ArrayLike<number>, _prev: number, onFrame?: CallableFunction) {
      hops.push(1);
      let state = 0;
      for (let i = 0; i < 4; i++) {
        const out8 = [0, 0, 0, 0, 0.1, 0.1, 0.1, 1.0];
        if (onFrame) state = onFrame(out8, i, -20, 3 - i); // actDb -20 = voiced
      }
      return [];
    },
  };
};

test("endpoint fires through the glue and hops accumulate at 16k", async () => {
  const engine = stubEngine();
  const ep = new TygerEndpointer(engine as never, new TurnSession());
  const chunk = new Uint8Array(2400); // 50 ms at 24 kHz s16
  const view = new DataView(chunk.buffer);
  for (let i = 0; i < chunk.length / 2; i++) view.setInt16(i * 2, 8000, true); // voiced

  let events: string[] = [];
  // 50 ms chunks; ENDPOINT needs 8 frames = 2 hops (640 ms at 16 kHz)
  for (let i = 0; i < 20 && !events.length; i++) {
    events = await ep.push(chunk);
  }
  assert.ok(engine.hops.length >= 1, `hops: ${engine.hops.length}`);
  assert.deepEqual(events, ["endpoint"], `events: ${events}`);
});

test("endpoint survives a turn reset (second turn fires again)", async () => {
  const engine = stubEngine();
  const ep = new TygerEndpointer(engine as never, new TurnSession());
  const chunk = new Uint8Array(2400);
  const view = new DataView(chunk.buffer);
  for (let i = 0; i < chunk.length / 2; i++) view.setInt16(i * 2, 8000, true);

  const seen: string[] = [];
  for (let turn = 0; turn < 2; turn++) {
    for (let i = 0; i < 20; i++) {
      const evs = await ep.push(chunk);
      if (evs.length) {
        seen.push(...evs);
        break;
      }
    }
  }
  assert.deepEqual(seen, ["endpoint", "endpoint"], `events: ${seen}`);
  assert.ok(engine.resetCalled >= 1, "reset plumbs to the engine");
});

test("a call reset leaves nothing of the last call behind", async () => {
  // The pushes until ENDPOINT for a voiced run, from a given endpointer.
  const voiced = new Uint8Array(2400);
  const view = new DataView(voiced.buffer);
  for (let i = 0; i < voiced.length / 2; i++) view.setInt16(i * 2, 8000, true);
  const odd = voiced.subarray(0, 1000); // leaves resampler phase and a part hop behind
  const pushesToEndpoint = async (ep: TygerEndpointer) => {
    for (let i = 1; i <= 40; i++) {
      if ((await ep.push(voiced)).includes("endpoint")) return i;
    }
    return -1;
  };
  const fresh = await pushesToEndpoint(new TygerEndpointer(stubEngine() as never, new TurnSession()));

  const engine = stubEngine();
  const ep = new TygerEndpointer(engine as never, new TurnSession());
  // The last call: half an utterance, odd-sized chunks, the agent speaking.
  ep.setMode("speaking");
  await ep.push(odd);
  await ep.push(odd);
  ep.reset();
  assert.equal(await pushesToEndpoint(ep), fresh);
  assert.ok(engine.resetCalled >= 1);
});
