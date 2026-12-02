import { defineTool } from "eve/tools";
import { z } from "zod";
import { MODELS, MODEL_IDS, modelName } from "../../lib/models";

// Switches the model that answers this conversation (the session). The agent's
// model (agent.ts) reads the last completed call, so the new model writes the
// very next reply. The contact's own model is only where a conversation starts.
export default defineTool({
  description:
    "Switch the AI model that answers this conversation, when the caller asks to talk to another model. " +
    "Takes effect from your next reply and lasts for the conversation. Models: " +
    MODELS.map((model) => `${model.name} (${model.id})`).join(", ") +
    ".",
  inputSchema: z.object({
    model: z.enum(MODEL_IDS).describe("Id of the model to switch to."),
  }),
  async execute({ model }) {
    return { model, name: modelName(model) };
  },
});
