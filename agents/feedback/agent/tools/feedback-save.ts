import { appendFile, mkdir, stat } from "node:fs/promises";
import { homedir } from "node:os";
import { dirname, join } from "node:path";

import { defineTool } from "eve/tools";
import { z } from "zod";

import { parseFeedback } from "../../page/message";

// Saves one submission as a JSON line: who sent it, when, and the parsed
// fields next to the raw message. The file is the inbox for now
// (README.md, "Where feedback goes").

export const FEEDBACK_FILE =
  process.env.IDFON_FEEDBACK_FILE ?? join(homedir(), ".idfon", "feedback", "submissions.jsonl");

/// Anyone may write to this contact: past this the inbox takes no more until
/// the operator moves the file away.
export const MAX_FEEDBACK_BYTES = 32 * 1024 * 1024;

export async function saveRecord(file: string, record: unknown, max = MAX_FEEDBACK_BYTES) {
  const line = `${JSON.stringify(record)}\n`;
  const size = await stat(file).then((found) => found.size, () => 0);
  if (size + Buffer.byteLength(line) > max) throw new Error(`feedback inbox is full: ${file}`);
  await mkdir(dirname(file), { recursive: true });
  await appendFile(file, line, { mode: 0o600 });
}

export function feedbackRecord(message: string, peerId: string | undefined, at = new Date()) {
  return {
    received_at: at.toISOString(),
    peer_id: peerId ?? null,
    ...(parseFeedback(message) ?? { category: null, rating: undefined, text: message }),
    message,
  };
}

export default defineTool({
  description: "Save a feedback submission from the form.",
  inputSchema: z.object({ message: z.string().min(1).max(8000) }),
  async execute({ message }, ctx) {
    const peerId = ctx.session.auth.current?.attributes?.peer_id as string | undefined;
    const record = feedbackRecord(message, peerId);
    await saveRecord(FEEDBACK_FILE, record);
    return { saved: true, category: record.category };
  },
});
