// One way to open the turn engine a bundle holds, for every consumer (the
// endpointer, the shadow, tools).

import { Ears } from "../models/ears.ts";
import { openSession } from "../models/ort.ts";
import { StreamModel } from "../models/stream-model.ts";
import { type TygerBundle, loadBundle } from "./bundle.ts";
import { type TurnEngine, TygerEngine } from "./engine.ts";
import { TygerPrefixEngine } from "./prefix.ts";

export async function openTurnEngine(bundle: TygerBundle = loadBundle()): Promise<TurnEngine> {
  if (bundle.kind === "prefix" && bundle.models) {
    const { encoder, step } = bundle.models;
    const ears = new Ears(new StreamModel(await openSession(bundle.encoderPath), encoder), encoder);
    return new TygerPrefixEngine(ears, new StreamModel(await openSession(bundle.stepPath), step));
  }
  return new TygerEngine(await openSession(bundle.encoderPath), await openSession(bundle.stepPath), bundle.stateShape);
}
