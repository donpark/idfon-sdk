// The backchannel detector's feed loop, in-process: one 40 ms chunk (640
// samples @ 16 kHz) per run(), the causal caches + GRU state threaded between
// calls (each `*_out` fed back as its `*_input`). Outputs are per 20 ms frame
// (2 per chunk): intent softmax (continuer, assessment, negative, floor_take,
// non_speech), aux vad (user voice activity), aux vap (8 bins).
//
// Sessions are duck-typed onnxruntime-node InferenceSessions (test mocks fit).
// State shapes are verified against the graph's input metadata and model.json's
// state_names (loadBundle() refuses a divergent model.json). The caches are
// carried by the shared StreamModel (src/models).

import type { OrtSession } from "../models/ort.ts";
import type { ModelSpec } from "../models/spec.ts";
import { StreamModel } from "../models/stream-model.ts";

export type { OrtSession };

export const CHUNK_N = 640; // 40 ms at 16 kHz
export const FRAMES_PER_CHUNK = 2; // 20 ms frames

const STATE_SHAPES: Record<string, number[]> = {
  audio_cache: [1, 240],
  stem_cache: [1, 80, 4],
  block0_cache: [1, 128, 4],
  block1_cache: [1, 128, 8],
  block2_cache: [1, 128, 16],
  block3_cache: [1, 128, 32],
  gru_state: [2, 1, 192],
};

/// The graph's contract, as a models-layer spec: each `<name>_out` is fed back
/// as `<name>` on the next chunk.
export const BCD_SPEC: ModelSpec = {
  file: "backchannel",
  inputs: {
    chunk: { dtype: "float32", shape: [1, 640] },
    bot_state: { dtype: "float32", shape: [1, 2, 8] },
  },
  state: Object.entries(STATE_SHAPES).map(([name, shape]) => ({
    input: name, output: `${name}_out`, dtype: "float32" as const, shape, init: 0,
  })),
  outputs: {
    intent: { dtype: "float32", shape: [1, 2, 5] },
    vad: { dtype: "float32", shape: [1, 2] },
    vap: { dtype: "float32", shape: [1, 2, 8] },
  },
};

export interface FrameOut {
  intent: number[]; // softmax: continuer, assessment, negative, floor_take, non_speech
  vad: number; // user voice activity (auxiliary)
  vap: number[]; // user then bot activity at 0-0.2 / 0.2-0.6 / 0.6-1.2 / 1.2-2.0 s ahead
}

/// One bot_state frame row: [bot_speaking, since_onset/5, since_last_200ms_pause/5,
/// since_stop/5, filler_playing, 0, 0, 0], each seconds value clipped to [0, 5].
export function botStateRow(
  botSpeaking: boolean,
  sinceOnsetS: number,
  sinceLastPause200msS: number,
  sinceStopS: number,
  fillerPlaying = false,
): number[] {
  const clip = (s: number) => Math.min(Math.max(s, 0), 5) / 5;
  return [
    botSpeaking ? 1 : 0,
    clip(sinceOnsetS),
    clip(sinceLastPause200msS),
    clip(sinceStopS),
    fillerPlaying ? 1 : 0,
    0,
    0,
    0,
  ];
}

export class BcdEngine {
  private model: StreamModel;

  constructor(session: OrtSession) {
    this.model = new StreamModel(session, BCD_SPEC);
  }

  reset(): void {
    this.model.reset();
  }

  /// One 40 ms chunk -> the 2 new frames' outputs. `botState` is two
  /// botStateRow() rows (16 floats), one per 20 ms frame.
  async chunk(pcm: ArrayLike<number>, botState: ArrayLike<number>): Promise<FrameOut[]> {
    if (pcm.length !== CHUNK_N) {
      throw new Error(`bcd: chunk is ${pcm.length} samples, want ${CHUNK_N} (40 ms @ 16 kHz)`);
    }
    if (botState.length !== 16) {
      throw new Error(`bcd: bot_state is ${botState.length} floats, want 16 (two rows of 8)`);
    }
    const [r] = await this.model.run([{ chunk: Float32Array.from(pcm), bot_state: Float32Array.from(botState) }]);
    const intent = r.intent as Float32Array;
    const vad = r.vad as Float32Array;
    const vap = r.vap as Float32Array;
    const out: FrameOut[] = [];
    for (let f = 0; f < FRAMES_PER_CHUNK; f++) {
      out.push({
        intent: Array.from(intent.slice(f * 5, f * 5 + 5)),
        vad: vad[f],
        vap: Array.from(vap.slice(f * 8, f * 8 + 8)),
      });
    }
    return out;
  }
}
