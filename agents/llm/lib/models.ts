// The models a caller can switch the llm agent to (the switch-model tool).
//
// Operator-owned: the tool takes an id from this list, never free text from the
// model, so a prompt cannot pick an arbitrary or costly model. Every id must be
// in the AI Gateway catalog the build records (.eve/cache/model-catalog.json).
export const MODELS = [
  { id: "openai/gpt-6-luna", name: "GPT-6-Luna" },
  { id: "openai/gpt-6.1-sol", name: "GPT-6.1-Sol" },
  { id: "anthropic/claude-fable-5.2", name: "Claude Fable 5.2" },
  { id: "anthropic/claude-sonnet-5.5", name: "Claude Sonnet 5.5" },
] as const;

export type ModelId = (typeof MODELS)[number]["id"];

export const MODEL_IDS = MODELS.map((model) => model.id) as [ModelId, ...ModelId[]];

export const SWITCH_TOOL = "switch-model";

const DEFAULT_MODEL = "openai/gpt-6-luna";

/** The model a conversation starts on: the instance's EVE_IDFON_MODEL, read at runtime. */
export function initialModel(): string {
  return process.env.EVE_IDFON_MODEL || DEFAULT_MODEL;
}

export function modelName(id: string): string {
  return MODELS.find((model) => model.id === id)?.name ?? id;
}

export function isListed(id: unknown): id is ModelId {
  return typeof id === "string" && MODELS.some((model) => model.id === id);
}

/** A switch-model call as the session view reports it. */
export interface SwitchCall {
  readonly outcome?: string;
  readonly output?: unknown;
}

/**
 * The model the conversation runs on: the last completed switch to a listed
 * model, else the initial model.
 */
export function currentModel(switches: readonly SwitchCall[], initial: string = initialModel()): string {
  for (let i = switches.length - 1; i >= 0; i--) {
    const call = switches[i];
    if (call.outcome !== "completed") continue;
    const id = (call.output as { model?: unknown } | undefined)?.model;
    if (isListed(id)) return id;
  }
  return initial;
}
