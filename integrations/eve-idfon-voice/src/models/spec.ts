// What a model bundle declares, so the agent drives each model from its
// manifest instead of from model-specific code: its files (verified by size and
// sha256), and per graph its inputs, its carried state (which output feeds
// which input next call, and the first call's value), its outputs, and for an
// audio model its cadence and frontend. A new model is a manifest plus a small
// adapter for what its outputs mean; the plumbing is shared.
//
// Manifest version 2 (version 1 bundles have `files` and `io` only and are
// read by their own loaders).

import { createHash } from "node:crypto";
import { readFileSync, statSync } from "node:fs";
import { join } from "node:path";

import type { DType } from "./ort.ts";

export interface BundleFile {
  name: string;
  bytes: number;
  sha256: string;
}

/// A graph input or output. `shape` is the graph's, with the stream axis
/// named (a string) when the graph takes any number of streams.
export interface TensorSpec {
  dtype: DType;
  shape: (number | string)[];
  /// A constant input: every element is this value.
  fill?: number;
  /// Where an input comes from, when not from the caller ("frontend").
  from?: string;
  /// Axis names, outermost first (e.g. "batch,feature,row").
  layout?: string;
}

/// Carried state: `output` of one call is `input` of the next; `init` fills it
/// at the start of a stream.
export interface StateSpec {
  input: string;
  output: string;
  dtype: DType;
  shape: (number | string)[];
  init: number;
}

export interface ModelSpec {
  file: string;
  inputs: Record<string, TensorSpec>;
  state: StateSpec[];
  outputs: Record<string, TensorSpec>;
  /// The axis that stacks independent streams in every input, state and
  /// output; absent for a single-stream graph.
  batch_axis?: number;
  /// Stream names, one per slot (e.g. ["mic", "playback"]).
  slots?: string[];
  cadence?: { sample_rate: number; hop_samples: number; rows_per_hop: number };
  frontend?: { kind: string; spec: string; window_rows: number; layout: string };
  calibration?: Record<string, unknown>;
}

export interface Manifest {
  version: number;
  created: string;
  source: Record<string, unknown>;
  files: BundleFile[];
  models?: Record<string, ModelSpec>;
  /// File with the rules' thresholds for this bundle.
  traits?: string;
  io?: Record<string, unknown>;
}

/// Read `manifest.json` in `root` and check every file it lists. Throws naming
/// the file on any mismatch.
export function readManifest(root: string): Manifest {
  const manifest: Manifest = JSON.parse(readFileSync(join(root, "manifest.json"), "utf8"));
  verifyFiles(root, manifest.files);
  return manifest;
}

export function verifyFiles(root: string, files: BundleFile[]): void {
  for (const f of files) {
    const path = join(root, f.name);
    const bytes = statSync(path).size;
    if (bytes !== f.bytes) {
      throw new Error(`bundle corrupt: ${f.name} is ${bytes} bytes, manifest says ${f.bytes}`);
    }
    const sha = createHash("sha256").update(readFileSync(path)).digest("hex");
    if (sha !== f.sha256) {
      throw new Error(`bundle corrupt: ${f.name} sha256 ${sha.slice(0, 12)} != ${f.sha256.slice(0, 12)}`);
    }
  }
}

/// Elements per stream: the product of a shape's dims without the stream axis.
export function perSlot(shape: (number | string)[], batchAxis?: number): number {
  return shape.reduce<number>((n, d, i) => (i === batchAxis ? n : n * Number(d)), 1);
}
