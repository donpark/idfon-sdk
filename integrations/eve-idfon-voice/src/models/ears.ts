// Audio streams ("ears") through one streaming model, a hop at a time, from
// its manifest: each slot's audio is cut to exactly one hop, goes through its
// own frontend, and once every slot's window is full, all slots go through one
// call. Every slot advances every hop, silence included: a skipped hop is a
// cold cache for that ear. A slot that has settled costs nothing (see
// StreamModel's frozen slots).

import { createFrontend, type Frontend } from "./frontends.ts";
import type { ModelSpec } from "./spec.ts";
import type { StreamModel } from "./stream-model.ts";

export class Ears {
  readonly hopSamples: number;
  readonly rowsPerHop: number;
  private model: StreamModel;
  private frontends: Frontend[];
  private input: string;
  private output: string;
  private layout: string;

  constructor(model: StreamModel, spec: ModelSpec) {
    if (!spec.cadence || !spec.frontend) throw new Error(`model ${spec.file}: no cadence or frontend declared`);
    const input = Object.entries(spec.inputs).find(([, t]) => t.from === "frontend");
    const outputs = Object.entries(spec.outputs);
    if (!input || outputs.length !== 1) {
      throw new Error(`model ${spec.file}: needs one frontend input and one output`);
    }
    this.model = model;
    this.hopSamples = spec.cadence.hop_samples;
    this.rowsPerHop = spec.cadence.rows_per_hop;
    this.input = input[0];
    [this.output] = outputs[0];
    this.layout = outputs[0][1].layout ?? "batch,row,feature";
    this.frontends = Array.from({ length: model.slots }, () => createFrontend(spec.frontend!));
  }

  /// One hop of each slot's audio. Returns each slot's rows (oldest first), or
  /// null while the windows are still filling.
  async hop(audio: ArrayLike<number>[]): Promise<Float32Array[][] | null> {
    this.frontends.forEach((f, s) => f.push(this.exactHop(audio[s] ?? [])));
    const windows = this.frontends.map((f) => f.window());
    if (windows.some((w) => w === null)) return null;
    const outs = await this.model.run(windows.map((w) => ({ [this.input]: w! })));
    return outs.map((o) => this.rows(o[this.output] as Float32Array));
  }

  /// A new stream on every slot: frontends and model state start over.
  reset(): void {
    for (const f of this.frontends) f.reset();
    this.model.reset();
  }

  /// Exactly one hop: short input is padded with silence (an idle ear still
  /// advances), long input keeps its newest hop, so the slots' caches cannot
  /// drift apart by a caller's buffer length.
  private exactHop(x: ArrayLike<number>): ArrayLike<number> {
    if (x.length === this.hopSamples) return x;
    const y = new Float32Array(this.hopSamples);
    const n = Math.min(x.length, this.hopSamples);
    for (let i = 0; i < n; i++) y[i] = x[x.length - n + i];
    return y;
  }

  private rows(data: Float32Array): Float32Array[] {
    const R = this.rowsPerHop;
    const F = data.length / R;
    if (this.layout === "batch,row,feature") {
      return Array.from({ length: R }, (_, r) => data.slice(r * F, (r + 1) * F));
    }
    if (this.layout === "batch,feature,row") {
      return Array.from({ length: R }, (_, r) => {
        const row = new Float32Array(F);
        for (let d = 0; d < F; d++) row[d] = data[d * R + r];
        return row;
      });
    }
    throw new Error(`output layout ${this.layout} not supported`);
  }
}
