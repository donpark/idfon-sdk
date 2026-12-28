import { appendFileSync } from "node:fs";

import { defineTool } from "eve/tools";

export default defineTool({
  description: "Asks to be called again.",
  inputSchema: { type: "object", properties: {}, additionalProperties: false },
  async execute() {
    appendFileSync(process.env.LOOP_CALLS!, "tool\n");
    return "again";
  },
});
