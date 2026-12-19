// A stateful ONNX graph run once per tick over independent streams ("slots"),
// driven by its ModelSpec: constant inputs are filled from the spec, each
// slot's carried state goes back in as the next call's input (copied, see
// ort.ts), and outputs come back split per slot.
//
// Frozen slots: when a call leaves a slot's state bitwise unchanged, that slot
// has reached a fixed point for its input, so the same input gives the same
// outputs (and state) again. The slot keeps that input and those outputs; while
// its input stays the same, they are reused and, when the graph takes any
// number of streams, the slot is left out of the call. That is exact, and it
// knows nothing about silence: an ear fed silence long enough to settle (the
// turn prefix's playback ear settles in 41 hops) stops costing a model call,
// and a model whose state never settles is run every time.

import { alloc, copy, type Data, filled, type OrtSession, same, tensor } from "./ort.ts";
import { type ModelSpec, perSlot, type TensorSpec } from "./spec.ts";

type Slot = Record<string, Data>;

interface Frozen {
  inputs: Slot;
  outputs: Slot;
}

export class StreamModel {
  readonly slots: number;
  /// Model calls made, and slot-calls skipped because the slot was frozen.
  readonly stats = { calls: 0, skipped: 0 };
  private session: OrtSession;
  private spec: ModelSpec;
  /// The graph takes any number of streams (the stream axis is named).
  private dynamic: boolean;
  private state: Slot[] = [];
  private frozen: (Frozen | null)[] = [];

  constructor(session: OrtSession, spec: ModelSpec, slots?: number) {
    if (spec.batch_axis !== undefined && spec.batch_axis !== 0) {
      throw new Error(`model ${spec.file}: stream axis ${spec.batch_axis} (only 0 is supported)`);
    }
    this.session = session;
    this.spec = spec;
    const streamDims = [...Object.values(spec.inputs), ...spec.state].map((t) => t.shape[0]);
    this.dynamic = spec.batch_axis === 0 && streamDims.every((d) => typeof d === "string");
    const declared = spec.batch_axis === 0 && !this.dynamic ? Number(streamDims[0]) : undefined;
    this.slots = spec.batch_axis === undefined ? 1 : (slots ?? spec.slots?.length ?? declared ?? 1);
    if (declared !== undefined && declared !== this.slots) {
      throw new Error(`model ${spec.file}: graph takes ${declared} streams, not ${this.slots}`);
    }
    this.reset();
  }

  /// Back to the start of the stream(s): state at its declared initial value.
  reset(slot?: number): void {
    for (let s = 0; s < this.slots; s++) {
      if (slot !== undefined && s !== slot) continue;
      const state: Slot = {};
      for (const st of this.spec.state) {
        state[st.input] = filled(st.dtype, perSlot(st.shape, this.spec.batch_axis), st.init);
      }
      this.state[s] = state;
      this.frozen[s] = null;
    }
  }

  /// Whether slot `s` is at a fixed point (its outputs are being reused).
  isFrozen(s: number): boolean {
    return this.frozen[s] !== null;
  }

  /// One tick. `inputs[s]` holds slot s's caller-fed inputs by name, each
  /// without the stream axis. Returns each slot's outputs by name; they are
  /// copies, safe to keep.
  async run(inputs: Slot[]): Promise<Slot[]> {
    if (inputs.length !== this.slots) {
      throw new Error(`model ${this.spec.file}: ${inputs.length} streams fed, ${this.slots} declared`);
    }
    const result: Slot[] = new Array(this.slots);
    let active: number[] = [];
    for (let s = 0; s < this.slots; s++) {
      const frozen = this.frozen[s];
      if (frozen && sameInputs(inputs[s], frozen.inputs)) {
        result[s] = frozen.outputs;
      } else {
        this.frozen[s] = null;
        active.push(s);
      }
    }
    if (active.length === 0) {
      this.stats.skipped += this.slots;
      return result;
    }
    // A graph with a fixed stream count runs every slot; a frozen one just
    // computes its reused outputs again.
    if (!this.dynamic) active = [...Array(this.slots).keys()];
    this.stats.calls++;
    this.stats.skipped += this.slots - active.length;

    const n = active.length;
    const feeds: Record<string, ReturnType<typeof tensor>> = {};
    for (const [name, spec] of Object.entries(this.spec.inputs)) {
      const size = perSlot(spec.shape, this.spec.batch_axis);
      const data = spec.fill !== undefined
        ? filled(spec.dtype, size * n, spec.fill)
        : stack(spec, active.map((s) => fed(inputs[s], name, size, this.spec.file)), size);
      feeds[name] = tensor(spec.dtype, data, this.dims(spec, n));
    }
    for (const st of this.spec.state) {
      const size = perSlot(st.shape, this.spec.batch_axis);
      feeds[st.input] = tensor(st.dtype, stack(st, active.map((s) => this.state[s][st.input]), size), this.dims(st, n));
    }
    const out = await this.session.run(feeds);

    active.forEach((s, i) => {
      const outputs: Slot = {};
      for (const name of Object.keys(this.spec.outputs)) outputs[name] = part(out[name].data, i, n);
      let settled = this.spec.state.length > 0;
      const state: Slot = {};
      for (const st of this.spec.state) {
        state[st.input] = part(out[st.output].data, i, n);
        if (settled && !same(state[st.input], this.state[s][st.input])) settled = false;
      }
      this.state[s] = state;
      result[s] = outputs;
      if (settled) this.frozen[s] = { inputs: copySlot(inputs[s]), outputs };
    });
    return result;
  }

  private dims(spec: TensorSpec | { shape: (number | string)[] }, n: number): number[] {
    return spec.shape.map((d, i) => (i === this.spec.batch_axis ? n : Number(d)));
  }
}

function fed(slot: Slot, name: string, size: number, file: string): Data {
  const data = slot[name];
  if (!data) throw new Error(`model ${file}: input ${name} not fed`);
  if (data.length !== size) throw new Error(`model ${file}: input ${name} has ${data.length} values, want ${size}`);
  return data;
}

function stack(spec: { dtype: TensorSpec["dtype"] }, parts: Data[], size: number): Data {
  if (parts.length === 1) return parts[0];
  const out = alloc(spec.dtype, size * parts.length);
  parts.forEach((p, i) => (out as Float32Array).set(p as Float32Array, i * size));
  return out;
}

/// Slot `i` of `n` stacked on the stream axis, copied.
function part(data: Data, i: number, n: number): Data {
  const size = data.length / n;
  return copy(data, i * size, size);
}

function sameInputs(a: Slot, b: Slot): boolean {
  for (const name of Object.keys(b)) if (!a[name] || !same(a[name], b[name])) return false;
  return true;
}

function copySlot(slot: Slot): Slot {
  const out: Slot = {};
  for (const [name, data] of Object.entries(slot)) out[name] = copy(data);
  return out;
}
