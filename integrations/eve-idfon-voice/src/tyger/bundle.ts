// The tyger decision-model bundle: where the ONNX artifacts live on disk and
// that every byte is what was packed. Two kinds:
//
// - "prefix" (manifest version 2, legacy ports/tyger-student/
//   export_relay_prefix.py): the 320 ms streaming turn prefix and its student
//   step, each declared in the manifest's `models` and driven by the shared
//   models layer.
// - "windowed" (version 1, ports/tyger-onnx/pack-bundle.mjs): the 16-layer
//   encoder re-run over an 8 s window every hop, and a step.
//
// Resolution: IDFON_TYGER_BUNDLE (a bundle dir), else ~/.idfon/models/tyger-prefix
// when it holds a manifest (IDFON_TURN_PREFIX=0 skips it, as in the apps), else
// ~/.idfon/models/tyger.

import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

import { type Manifest, type ModelSpec, readManifest } from "../models/spec.ts";
import type { Thresholds } from "./rules.ts";

export type { BundleFile } from "../models/spec.ts";
export type BundleManifest = Manifest;

export interface TygerBundle {
  dir: string;
  manifest: Manifest;
  kind: "prefix" | "windowed";
  encoderPath: string;
  stepPath: string;
  /// The step's carried GRU state shape: teacher 3x768, student 2x256.
  stateShape: number[];
  /// The student's calibrated rules knobs — thresholds are per-model and do
  /// not transfer from the teacher. null: rules defaults.
  traits: Partial<Thresholds> | null;
  /// The prefix bundle's declared graphs.
  models?: { encoder: ModelSpec; step: ModelSpec };
}

/// Step preference: the distilled student first (5.3 MB), then the teacher's
/// int8/fp32 steps. The encoder is shared by both.
const STEP_ORDER = ["StudentStep.onnx", "StudentStepInt8.onnx", "TygerStepInt8.onnx", "TygerStep.onnx"];

/// The apps' switch (tyger-swift TurnPrefix.isEnabled): unset is on; 1/true/yes/on
/// is on; any other value keeps the windowed tier.
export function prefixEnabled(env: Record<string, string | undefined> = process.env): boolean {
  const raw = env.IDFON_TURN_PREFIX?.toLowerCase();
  return raw === undefined || ["1", "true", "yes", "on"].includes(raw);
}

export function defaultBundleDir(env: Record<string, string | undefined> = process.env): string {
  if (env.IDFON_TYGER_BUNDLE) return env.IDFON_TYGER_BUNDLE;
  const prefix = join(homedir(), ".idfon/models/tyger-prefix");
  if (prefixEnabled(env) && existsSync(join(prefix, "manifest.json"))) return prefix;
  return join(homedir(), ".idfon/models/tyger");
}

/// Load (and verify) the bundle. Throws naming the file on any mismatch.
export function loadBundle(dir?: string): TygerBundle {
  const root = dir ?? defaultBundleDir();
  const manifest = readManifest(root);
  const encoder = manifest.models?.encoder;
  const step = manifest.models?.step;
  if (manifest.version >= 2 && encoder && step) {
    const traitsPath = manifest.traits ? join(root, manifest.traits) : null;
    return {
      dir: root,
      manifest,
      kind: "prefix",
      encoderPath: join(root, encoder.file),
      stepPath: join(root, step.file),
      stateShape: step.state[0].shape.map(Number),
      traits: traitsPath ? readDecider(traitsPath) : null,
      models: { encoder, step },
    };
  }
  const stepPath = STEP_ORDER.map((name) => join(root, name)).find((path) => existsSync(path))
    ?? join(root, "TygerStep.onnx");
  // `io.step.inputs.state` is the packer's contract (`pack-bundle.mjs`). Older
  // bundles predate it — they only ever carried the teacher's 3x768 state.
  const io = manifest.io?.step as { inputs?: Record<string, string[]> } | undefined;
  const dims = io?.inputs?.state?.map(Number);
  const stateShape = dims?.length === 3 && dims.every(Number.isFinite) ? dims : [3, 1, 768];
  // The student ships its own calibrated knobs beside the step (the teacher's
  // optimum costs it ~9 pts of event agreement on live audio). A bundle packed
  // before 2026-11-01 has none: fall back to the rules defaults.
  const traitsPath = join(root, "student.traits.json");
  const traits = stepPath.includes("StudentStep") && existsSync(traitsPath) ? readDecider(traitsPath) : null;
  return {
    dir: root,
    manifest,
    kind: "windowed",
    encoderPath: join(root, "TygerEncoderDyn.onnx"),
    stepPath,
    stateShape,
    traits,
  };
}

function readDecider(path: string): Partial<Thresholds> | null {
  return (JSON.parse(readFileSync(path, "utf8")) as { decider?: Partial<Thresholds> }).decider ?? null;
}
