import { defineDynamic } from "eve";
import { defineInstructions } from "eve/instructions";
import { MODELS, modelName } from "../../lib/models";

// Tells the model which model it is: after a switch-model call the next reply
// comes from another model, which would otherwise not know.
export default defineDynamic((ctx) =>
  defineInstructions({
    content:
      `You are currently running on ${modelName(ctx.model.id)} (${ctx.model.id}). ` +
      `The caller can switch you to: ${MODELS.map((model) => model.name).join(", ")}.`,
  }),
);
