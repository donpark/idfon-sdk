// Audio frontends for streaming models, by the name a manifest gives them
// (`frontend.spec`). One instance per stream: it takes audio as it arrives and
// holds the last `window_rows` feature rows, which is what a cache-aware
// encoder reads each call; nothing is re-extracted over a long window.

import { hopLength, melRowOf, nFFT, nMels, preemphasis } from "./mel.ts";
import type { ModelSpec } from "./spec.ts";

export interface Frontend {
  /// Append audio (at the model's sample rate).
  push(audio: ArrayLike<number>): void;
  /// The last `window_rows` rows in the declared layout, once that many exist.
  window(): Float32Array | null;
  /// Back to the start of a stream.
  reset(): void;
}

// carried-state: scope=process, ends=process exit; silentRow fills it once from the fixed mel constants and nothing writes it again
let zeroRow: number[] | null = null;

/// The row of an all-zero frame, computed once (rows are never written).
function silentRow(): number[] {
  zeroRow ??= melRowOf(new Float64Array(nFFT));
  return zeroRow;
}

export function createFrontend(spec: NonNullable<ModelSpec["frontend"]>): Frontend {
  if (spec.kind === "log-mel" && spec.spec === "nemotron-128") {
    if (spec.layout !== "batch,mel,time") throw new Error(`frontend ${spec.spec}: layout ${spec.layout} not supported`);
    return new StreamingLogMel(spec.window_rows);
  }
  throw new Error(`no frontend ${spec.kind}/${spec.spec}`);
}

/// The Nemotron extractor's log-mel (mel.ts `process`), row by row as audio
/// arrives (port of tyger-swift StreamingMel). The STFT is centered: row g's
/// window is samples [g*160-256, g*160+256), so a row exists only once its
/// right half has arrived; it is never emitted with a partly missing window.
/// Rows equal `process`'s rows over the whole signal bit for bit (except the
/// extractor's trailing masked row, which has no streaming counterpart).
export class StreamingLogMel implements Frontend {
  private samples: number[] = [];
  /// Stream index of samples[0].
  private base = 0;
  private nextRow = 0;
  private rows: number[][] = [];
  private re = new Float64Array(nFFT);
  private im = new Float64Array(nFFT);
  private frame = new Float64Array(nFFT);

  private windowRows: number;

  constructor(windowRows: number) {
    this.windowRows = windowRows;
  }

  /// Whole rows emitted since the stream started.
  get rowCount(): number {
    return this.nextRow;
  }

  push(audio: ArrayLike<number>): void {
    for (let i = 0; i < audio.length; i++) this.samples.push(audio[i]);
    const half = nFFT / 2;
    const at = (t: number) => (t >= this.base && t < this.base + this.samples.length ? this.samples[t - this.base] : 0);
    for (;;) {
      const start = this.nextRow * hopLength - half;
      if (start + nFFT > this.base + this.samples.length) break;
      // preemphasis as process() computes it: y[t] = x[t] - 0.97 x[t-1], x[-1] = 0,
      // and zeros outside the signal
      let silent = true;
      for (let i = 0; i < nFFT; i++) {
        const t = start + i;
        this.frame[i] = t < 0 ? 0 : at(t) - preemphasis * at(t - 1);
        if (this.frame[i] !== 0) silent = false;
      }
      // a frame of zeros always has the same row (an idle ear's every row)
      this.rows.push(silent ? silentRow() : melRowOf(this.frame, this.re, this.im));
      if (this.rows.length > this.windowRows) this.rows.shift();
      this.nextRow++;
      const keepFrom = this.nextRow * hopLength - half - 1;
      if (keepFrom > this.base) {
        this.samples.splice(0, keepFrom - this.base);
        this.base = keepFrom;
      }
    }
  }

  /// The last `windowRows` rows, mel-major ([mel][time]).
  window(): Float32Array | null {
    if (this.rows.length < this.windowRows) return null;
    const T = this.windowRows;
    const out = new Float32Array(nMels * T);
    for (let t = 0; t < T; t++) {
      const row = this.rows[t];
      for (let m = 0; m < nMels; m++) out[m * T + t] = row[m];
    }
    return out;
  }

  reset(): void {
    this.samples = [];
    this.base = 0;
    this.nextRow = 0;
    this.rows = [];
  }
}
