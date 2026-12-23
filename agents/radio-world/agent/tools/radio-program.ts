import { spawnSync } from "node:child_process";
import path from "node:path";

import { defineTool } from "eve/tools";
import { z } from "zod";

// The programming surface (scripts/radio-program.mjs) as an agent tool
// (docs/live-radio.md "The radio-world agent"): deterministic planning the
// caller would otherwise run as CLI scripts. The model names a command and
// fills in fields; it never writes a command line or a host path, because
// anyone who can message the station steers it. A clip is a file name in the
// station's own content folder, and a URL is fetched from public addresses
// only (scripts/lib/public-fetch.mjs).

/** The fields each command takes, in the CLI's order. */
const FIELDS = {
  fallback: ["url"],
  submit: ["url", "at", "days", "topic", "title", "note"],
  find: ["topic", "limit"],
  compile: ["noFetch", "fill"],
  brief: ["topic", "query", "limit"],
  segment: ["say", "at", "days", "topic"],
} as const;

const text = (max: number) => z.string().min(1).max(max).optional();

const inputSchema = z.object({
  command: z.enum(["fallback", "submit", "find", "compile", "brief", "segment"]),
  clip: z
    .string()
    .regex(/^[A-Za-z0-9_][A-Za-z0-9._-]{0,120}$/)
    .optional()
    .describe("fallback, submit: a clip already in the station's content folder, by file name."),
  url: z
    .string()
    .max(2048)
    .regex(/^https?:\/\/\S+$/i)
    .optional()
    .describe("fallback, submit: an audio file's http(s) URL, instead of clip."),
  at: z.string().regex(/^\d{1,2}:\d{2}$/).optional().describe("submit, segment: the slot, HH:MM."),
  days: z
    .array(z.enum(["mon", "tue", "wed", "thu", "fri", "sat", "sun"]))
    .optional()
    .describe("submit, segment: the days it airs; omit for every day."),
  topic: text(200).describe("What it is about. A submit with a topic and no audio is a pitch that compile fills."),
  title: text(200).describe("submit: the programme's title."),
  note: text(1000).describe("submit: the pitch."),
  say: text(4000).describe("segment: the words to speak into a clip."),
  query: text(200).describe("brief: better search words than the topic."),
  limit: z.number().int().min(1).max(20).optional().describe("find, brief: how many results."),
  noFetch: z.boolean().optional().describe("compile: plan only, download nothing."),
  fill: z.boolean().optional().describe("compile: speak a segment when there is nothing to play."),
});

type Input = z.infer<typeof inputSchema>;

/** The station's state folder, as radio-program.mjs lays it out. */
function stationDir(root: string, instance: string): string {
  const radio = path.join(root, "agents", "radio");
  return instance ? path.join(radio, "instances", instance) : radio;
}

/** The script's arguments for `input`; each value stays inside its own `--flag=value`. */
export function programArguments(input: Input, root: string, instance: string): string[] {
  const args: string[] = [input.command];
  if (input.clip && (input.command === "fallback" || input.command === "submit")) {
    if (input.url) throw new Error("give clip or url, not both");
    args.push(path.join(stationDir(root, instance), "content", input.clip));
  }
  for (const field of FIELDS[input.command]) {
    const value = input[field];
    if (value === undefined || value === false) continue;
    if (field === "noFetch") args.push("--no-fetch");
    else if (value === true) args.push(`--${field}`);
    else args.push(`--${field}=${Array.isArray(value) ? value.join(",") : value}`);
  }
  return [...args, `--instance=${instance}`];
}

export default defineTool({
  description:
    "Programme this station (what plays when). Commands: `fallback` (the clip " +
    "that loops when nothing is scheduled), `submit` (air a clip or an audio " +
    "file's URL in a slot, or pitch a topic), `find` (search episodes for the " +
    "pitched topics), `compile` (rewrite the schedule from submissions; its " +
    "output is the schedule), `brief` (gather sourced facts), `segment` (speak " +
    "words into a programme clip).",
  inputSchema,
  async execute(input) {
    const root = process.env.IDFON_RADIO_ROOT ?? process.cwd();
    const instance = process.env.IDFON_RADIO_INSTANCE ?? "radio-world";
    const script = path.join(root, "scripts", "radio-program.mjs");
    const result = spawnSync("node", [script, ...programArguments(input, root, instance)], {
      cwd: root,
      encoding: "utf8",
      timeout: 120_000,
    });
    const output = `${result.stdout ?? ""}${result.stderr ?? ""}`.trim();
    if (result.error) return { ok: false, output: String(result.error) };
    return {
      ok: result.status === 0,
      output: output.length > 4000 ? `${output.slice(0, 4000)}…` : output,
    };
  },
});
