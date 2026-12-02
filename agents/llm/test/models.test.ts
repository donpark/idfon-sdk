import assert from "node:assert/strict";
import { test } from "node:test";
import { MODEL_IDS, currentModel, initialModel, isListed } from "../lib/models.ts";

test("a conversation starts on the instance's model", () => {
  assert.equal(currentModel([], "openai/gpt-6-luna"), "openai/gpt-6-luna");
});

test("the last completed switch to a listed model wins", () => {
  const switches = [
    { outcome: "completed", output: { model: "openai/gpt-6.1-sol" } },
    { outcome: "completed", output: { model: "anthropic/claude-fable-5.2" } },
  ];
  assert.equal(currentModel(switches, "openai/gpt-6-luna"), "anthropic/claude-fable-5.2");
});

test("failed or unlisted switches are ignored", () => {
  const switches = [
    { outcome: "completed", output: { model: "openai/gpt-6.1-sol" } },
    { outcome: "failed", output: { model: "anthropic/claude-fable-5.2" } },
    { outcome: "completed", output: { model: "someone/expensive-model" } },
    { outcome: "completed", output: "not an object" },
  ];
  assert.equal(currentModel(switches, "openai/gpt-6-luna"), "openai/gpt-6.1-sol");
});

test("the initial model comes from EVE_IDFON_MODEL at runtime", () => {
  const saved = process.env.EVE_IDFON_MODEL;
  try {
    process.env.EVE_IDFON_MODEL = "openai/gpt-6.1-sol";
    assert.equal(initialModel(), "openai/gpt-6.1-sol");
    delete process.env.EVE_IDFON_MODEL;
    assert.equal(initialModel(), "openai/gpt-6-luna");
  } finally {
    if (saved === undefined) delete process.env.EVE_IDFON_MODEL;
    else process.env.EVE_IDFON_MODEL = saved;
  }
});

test("every listed model is in the recorded gateway catalog", async () => {
  const { readFile } = await import("node:fs/promises");
  const url = new URL("../.eve/cache/model-catalog.json", import.meta.url);
  let catalog: { models: Array<{ id?: string; slug?: string }> };
  try {
    catalog = JSON.parse(await readFile(url, "utf8"));
  } catch {
    return; // not built yet
  }
  const ids = new Set(catalog.models.map((model) => model.id ?? model.slug));
  for (const id of MODEL_IDS) assert.ok(ids.has(id), `${id} is not in the gateway catalog`);
  assert.ok(isListed("openai/gpt-6-luna"));
});
