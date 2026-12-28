import { appendFileSync } from "node:fs";

/** Calls a tool on every step of a "loop" turn; answers any other message. */
export function respond({ lastUserMessage }: { lastUserMessage: string | null }) {
  if (lastUserMessage !== "loop") return "still here";
  appendFileSync(process.env.LOOP_CALLS!, "model\n");
  return { toolCalls: [{ name: "again", input: {} }] };
}
