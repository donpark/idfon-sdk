// The tyger decision model's feed loop, in-process in the TS agent: growing
// 8 s windows -> mel -> encoder (user + agent, once per hop) -> 4x step per hop
// with the GRU state threaded. Mel rows carry over between hops (SlidingMel),
// and a silent agent ear is encoded once per window length. Port of the numeric chain in
// ports/tyger-swift/Sources/TygerVoice/TurnRuntime.swift (same semantics as
// ReferenceEars' drive: full-window re-encode, frames paired from the end).
// The rules half lives in ./rules.ts and consumes the 8-vectors.
//
// Sessions are duck-typed onnxruntime-node InferenceSessions (test mocks fit).
// Encoder: TygerEncoderDyn.onnx (mel (1,T,128) + mask (1,T) -> hidden (1,T',1024));
// step: TygerStep.onnx (hu/ha (1,1,1024) + act_db + prev_state + state -> 8 + state),
// run through the shared StreamModel, which carries its state.

import { type MelResult, process as melProcess, SlidingMel } from "../models/mel.ts";
import { type OrtSession, tensor } from "../models/ort.ts";
import type { ModelSpec } from "../models/spec.ts";
import { StreamModel } from "../models/stream-model.ts";
import { frameEnergy, HOP_FRAMES, HOP_N, SR, WINDOW_S } from "./rules.ts";

export type { OrtSession };

/// A turn engine: one 320 ms hop of each ear -> the new frames' 8-vectors.
/// `onFrame` (optional) gets each frame's 8-vector and returns the NEXT
/// prev_state (the oracle's interleave order: prev_state -> step -> on_frame).
export interface TurnEngine {
  /// Where the rules say the heads' context starts over.
  reset(): void;
  hop(
    userHop: ArrayLike<number>, agentHop: ArrayLike<number>, prevState: number,
    onFrame?: (out8: number[], frame: number, actDb: number, left: number) => number,
  ): Promise<number[][]>;
}

/// The decision step's contract (TygerStep / StudentStep), for bundles whose
/// manifest predates per-model declarations.
export function stepSpec(stateShape: number[]): ModelSpec {
  return {
    file: "step",
    inputs: {
      hu: { dtype: "float32", shape: [1, 1, 1024] },
      ha: { dtype: "float32", shape: [1, 1, 1024] },
      act_db: { dtype: "float32", shape: [1, 1] },
      prev_state: { dtype: "int64", shape: [1, 1] },
    },
    state: [{ input: "state", output: "state_out", dtype: "float32", shape: stateShape, init: 0 }],
    outputs: { out: { dtype: "float32", shape: [1, 8] } },
  };
}

/// One decision step through a step StreamModel.
export async function runStep(
  step: StreamModel, hu: Float32Array, ha: Float32Array, actDb: number, prevState: number,
): Promise<number[]> {
  const [out] = await step.run([{
    hu, ha, act_db: Float32Array.of(actDb), prev_state: BigInt64Array.of(BigInt(prevState)),
  }]);
  return Array.from(out.out as Float32Array);
}

export class TygerEngine implements TurnEngine {
  winU: number[] = [];
  winA: number[] = [];
  private encoder: OrtSession;
  private step: StreamModel;
  private melU = new SlidingMel();
  private melA = new SlidingMel();
  /// The agent ear's rows for an all-zero window, by window length. Without a
  /// TTS seam the agent ear is silence, and its encoding never changes.
  private silentA = new Map<number, Float32Array[]>();

  /// `stateShape`: the step's carried state, teacher (3,1,768) or student (2,1,256).
  constructor(encoder: OrtSession, step: OrtSession, stateShape: number[] = [3, 1, 768]) {
    this.encoder = encoder;
    this.step = new StreamModel(step, stepSpec(stateShape));
  }

  reset(): void {
    this.step.reset();
    this.winU = [];
    this.winA = [];
    this.melU.reset();
    this.melA.reset();
  }

  /// One 320 ms hop -> the new frames' 8-vectors (4 per full hop, fewer at the
  /// start). Without `onFrame` prevState is constant (the parity drive's contract).
  async hop(
    userHop: ArrayLike<number>, agentHop: ArrayLike<number>, prevState: number,
    onFrame?: (out8: number[], frame: number, actDb: number, left: number) => number,
  ): Promise<number[][]> {
    const cap = WINDOW_S * SR;
    const droppedU = slide(this.winU, userHop, cap);
    const droppedA = slide(this.winA, agentHop, cap);
    const hu = await this.encode(this.melU.process(this.winU, droppedU));
    const ha = await this.encodeAgent(droppedA);
    const act = frameEnergy(this.winU);
    const n = Math.min(HOP_FRAMES, hu.length, ha.length, act.length);
    const out: number[][] = [];
    // frames pair from the END (the oracle's -k indexing), act may be one shorter
    let state = prevState;
    for (let k = n, frame = 0; k >= 1; k--, frame++) {
      const actDb = act[act.length - k];
      const o = await runStep(this.step, hu[hu.length - k], ha[ha.length - k], actDb, state);
      out.push(o);
      if (onFrame) state = onFrame(o, frame, actDb, n - 1 - frame);
    }
    return out;
  }

  /// The agent window's rows: from the cache when the window is silent.
  private async encodeAgent(dropped: number): Promise<Float32Array[]> {
    if (!isSilent(this.winA)) return this.encode(this.melA.process(this.winA, dropped));
    this.melA.reset(); // it did not see this window
    const length = this.winA.length;
    let rows = this.silentA.get(length);
    if (!rows) {
      rows = await this.encode(melProcess(this.winA));
      if (this.silentA.size >= 64) this.silentA.clear();
      this.silentA.set(length, rows);
    }
    return rows;
  }

  /// mel window -> the last HOP_FRAMES hidden rows (of T' x 1024; a hop pairs
  /// only those), with the extractor's attention mask (ReferenceEars passes
  /// it; without it the encoder attends to the masked zero row and drifts
  /// ~0.06 on p_end).
  private async encode({ features, validFrames }: MelResult): Promise<Float32Array[]> {
    const T = features.length;
    const mel = new Float32Array(T * 128);
    for (let t = 0; t < T; t++) mel.set(features[t], t * 128);
    const mask = BigInt64Array.from({ length: T }, (_, t) => (t < validFrames ? 1n : 0n));
    const r = await this.encoder.run({
      mel: tensor("float32", mel, [1, T, 128]),
      mask: tensor("int64", mask, [1, T]),
    });
    const hidden = r.hidden;
    const rows = hidden.dims[1];
    const first = Math.max(0, rows - HOP_FRAMES);
    return Array.from(
      { length: rows - first },
      (_, i) => hidden.data.slice((first + i) * 1024, (first + i + 1) * 1024) as Float32Array,
    );
  }

}

/// Appends `hop` to `win` and trims it to `cap` from the start; returns how
/// many samples were trimmed.
function slide(win: number[], hop: ArrayLike<number>, cap: number): number {
  for (let i = 0; i < hop.length; i++) win.push(hop[i]);
  const over = win.length - cap;
  if (over <= 0) return 0;
  win.splice(0, over);
  return over;
}

function isSilent(win: number[]): boolean {
  for (let i = 0; i < win.length; i++) if (win[i] !== 0) return false;
  return true;
}

export { HOP_N, SR };
