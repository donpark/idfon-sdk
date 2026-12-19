// onnxruntime-node for every model the agent runs, loaded once, with the two
// things each model port used to rediscover:
//
// - require() not import: the native binding recognises only its own CJS Tensor
//   class (the ESM entry hands out a different one -> "Tensor.location must be a
//   string" at session.run).
// - outputs are copied before they are kept: ORT may recycle an output buffer on
//   the next run(), so a carried state that aliases it silently threads the wrong
//   state.

import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
export const ort = require("onnxruntime-node");

export type DType = "float32" | "int32" | "int64";
export type Data = Float32Array | Int32Array | BigInt64Array;

/// The parts of an ORT tensor the models read (test stubs fit).
export interface OrtTensor {
  data: Data;
  dims: readonly number[];
}

/// A duck-typed ORT InferenceSession (test stubs fit).
export interface OrtSession {
  run(feeds: Record<string, OrtTensor>): Promise<Record<string, OrtTensor>>;
}

export function alloc(dtype: DType, n: number): Data {
  if (dtype === "float32") return new Float32Array(n);
  if (dtype === "int32") return new Int32Array(n);
  return new BigInt64Array(n);
}

/// `n` values of `value` (numbers become BigInt for int64).
export function filled(dtype: DType, n: number, value: number): Data {
  if (dtype === "int64") return new BigInt64Array(n).fill(BigInt(value));
  const data = alloc(dtype, n) as Float32Array | Int32Array;
  return data.fill(value);
}

export function tensor(dtype: DType, data: Data, dims: readonly number[]): OrtTensor {
  return new ort.Tensor(dtype, data, dims);
}

/// A copy of `data` (or of `length` values from `offset`) that no later run() can touch.
export function copy(data: Data, offset = 0, length = data.length - offset): Data {
  return data.slice(offset, offset + length) as Data;
}

/// Bitwise equality of two value arrays of one dtype.
export function same(a: Data, b: Data): boolean {
  if (a.length !== b.length) return false;
  const x = new Uint8Array(a.buffer, a.byteOffset, a.byteLength);
  const y = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
  for (let i = 0; i < x.length; i++) if (x[i] !== y[i]) return false;
  return true;
}

export async function openSession(path: string): Promise<OrtSession> {
  return ort.InferenceSession.create(path, { graphOptimizationLevel: "all" });
}
