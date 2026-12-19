# eve-idfon-voice

Shared TypeScript toolkit for idfon voice agents: STT/TTS provider seam, audio
helpers, channel glue, turn heuristics, and voice tool factories. Runs as
source (Node ≥ 24 type-stripping); `node --test test/` is the suite.

## Modules

- `src/providers.ts` — the STT/TTS provider seam (OpenAI-compatible gateway and friends)
- `src/turn.ts` — turn heuristics shared with the Rust `idfon-voice` crate (energy endpointer, silence trim, clause batching, echo suppression)
- `src/audio.ts`, `src/bridge.ts`, `src/wrap.ts`, `src/tools/` — channel glue and voice tool factories
- `src/observe/` — per-call observation record (JSONL): user/agent habit stats,
  raw friction events, and turn timings and sizes (no text) with a reserved
  paralinguistic slot (`src/observe/README.md`); emitted by `live-relay.mjs` at
  call teardown

## `src/models/` — the shared models layer

idfon bundles models that give voice agents more than audio samples; tyger is
one of them and will be swapped as better ones appear. The plumbing every model
needs lives here once, so a fix lands for all of them:

- `ort.ts` — onnxruntime-node loaded once (the CJS-only Tensor class), output
  copies (ORT may recycle an output buffer on the next run), tensor helpers.
- `spec.ts` — the manifest (version 2): files with sizes and sha256, and per
  graph its inputs (constant ones filled from the manifest), carried state
  (`output` of one call feeds `input` of the next, `init` at a stream start),
  outputs, stream axis, cadence and audio frontend.
- `stream-model.ts` — `StreamModel`: runs a stateful graph once per tick over
  independent streams. A stream whose state stops changing bit for bit has
  reached a fixed point: its outputs are reused and it is left out of the call
  while its input stays the same (exact; the turn prefix's silent playback ear
  settles in 41 hops and then costs nothing).
- `frontends.ts` — audio frontends by manifest name; `StreamingLogMel` emits
  the Nemotron log-mel row by row, equal to `mel.ts` over the whole signal bit
  for bit.
- `ears.ts` — `Ears`: one hop of each audio stream through its frontend and
  one batched call, every stream advanced every hop.
- `mel.ts` / `mel-filters.ts` — the Nemotron feature extractor (validated ≤2e-3
  vs the Python extractor; measured 1.9e-6).

A new model is a manifest plus a small adapter for what its outputs mean (see
`src/tyger/prefix.ts`). `src/bcd/` runs its caches through `StreamModel` too.

## `src/tyger/` — the tyger decision model in-process

The `nineninesix/tyger` turn-taker as the voice loop's decision layer (the
`tyger` option in `docs/voice-tyger-option.md`; artifacts + gates in
`ports/tyger-onnx/`). No Python in this path: the ONNX bundle runs via
onnxruntime-node.

- `rules.ts` — the tyger rules (ENDPOINT/BARGE/BACKCHANNEL, warmup, MIN_SPEECH,
  debounce, backchannel refractory). Byte-identical to the Python oracle
  (`crates/idfon-voice/tests/data/turns-fixtures.json`).
- `prefix.ts` — `TygerPrefixEngine`, the default: the 320 ms turn prefix
  (layers 0–3 of the Nemotron 3.5 streaming encoder, cache-aware, both ears in
  one call) and the student refit on its rows. ~5.6 ms per hop on an M-series
  host, against ~85 ms for the windowed engine. Bundle:
  `~/.idfon/models/tyger-prefix`, from idfon-legacy
  `ports/tyger-student/export_relay_prefix.py`; `test/prefix.test.ts` checks
  it against the torch chain it was exported from.
- `engine.ts` — `TygerEngine`, the windowed engine: growing 8 s windows →
  16-layer encoder ×2/hop → 4× step per hop (composed chain: max|Δ| 1.4e-5 vs
  torch); and the `TurnEngine` interface both engines implement.
- `bundle.ts` — `loadBundle()`: the verified model bundle. `IDFON_TYGER_BUNDLE`
  names one; otherwise `~/.idfon/models/tyger-prefix` when it is installed
  (`IDFON_TURN_PREFIX=0` skips it, as in the apps), else `~/.idfon/models/tyger`.
- `open.ts` — `openTurnEngine()`: the engine a bundle holds.
- `endpointer.ts` — `TygerEndpointer`: wire PCM in, turn decisions out. Used by
  `live-relay.mjs` as the authoritative endpointer with the energy path as
  fail-open fallback (`IDFON_ENDPOINTER=energy` opts out).
- `shadow.ts` — the shadow turn-taker: decision logs from a live call's audio
  (the swap-over convention), plus the shared stream helpers (`stream.ts`).
- `language.ts` — the `IDFON_VOICE_LANG` knob (STT language + the bundle ASR's
  prompt ids).

Corpus decision agreement vs the fp32 oracle: **99.89%** (916/917, ±2 frames)
over 72 min of the `dualturn-otospeech` corpus — see `ports/tyger-onnx/README.md`.
That is the windowed engine. The prefix is a different decision surface
(the student refit on streaming rows, live-call thresholds and temperature):
idfon-legacy `docs/voice-tyger-ondevice.md` § "The 320 refit" measured its
endpoint bars at parity with the 560 ms path (same early and miss counts,
+50 ms median) and backchannel recall 2 points lower.
