// The 320 ms turn prefix as the decision chain's encoder (the split tier,
// legacy docs/voice-tyger-ondevice.md § "Ruling: the split tier is what
// ships"): layers 0-3 of the Nemotron 3.5 streaming encoder, cache-aware, both
// ears in one call per hop, then the student refit on its rows. Port of
// tyger-swift TurnPrefixModel + TurnRuntime's streaming branch; the plumbing
// (frontend, caches, batching, settled ears) is the shared models layer, and
// this file is only what tyger's outputs mean.

import type { Ears } from "../models/ears.ts";
import type { StreamModel } from "../models/stream-model.ts";
import { runStep, type TurnEngine } from "./engine.ts";
import { frameEnergy, HOP_FRAMES } from "./rules.ts";

export class TygerPrefixEngine implements TurnEngine {
  private ears: Ears;
  private step: StreamModel;

  constructor(ears: Ears, step: StreamModel) {
    this.ears = ears;
    this.step = step;
  }

  /// The heads' context starts over; the ears' streams do not. A cold encoder
  /// cache costs ~4 cosine points for ~6 hops, so resetting it at every rules
  /// reset point is exactly what this tier must not do.
  reset(): void {
    this.step.reset();
  }

  /// A real stream restart (a new call): caches and frontends start over.
  restartStreams(): void {
    this.ears.reset();
    this.step.reset();
  }

  async hop(
    userHop: ArrayLike<number>, agentHop: ArrayLike<number>, prevState: number,
    onFrame?: (out8: number[], frame: number, actDb: number, left: number) => number,
  ): Promise<number[][]> {
    const rows = await this.ears.hop([userHop, agentHop]);
    if (!rows) return []; // the first hop only fills the frontends' windows
    const [hu, ha] = rows;
    // the hops are 320 ms, so the hop's own energy is the window tail's energy
    // the windowed path computes
    const act = frameEnergy(userHop);
    const n = Math.min(HOP_FRAMES, hu.length, ha.length, act.length);
    const out: number[][] = [];
    let state = prevState;
    for (let i = 0; i < n; i++) {
      const actDb = act[act.length - n + i];
      const o = await runStep(this.step, hu[hu.length - n + i], ha[ha.length - n + i], actDb, state);
      out.push(o);
      if (onFrame) state = onFrame(o, i, actDb, n - 1 - i);
    }
    return out;
  }
}
