import { execFile } from "node:child_process";

export type Ran = { ok: boolean; output: string };

// carried-state: scope=process, ends=never; the end of the script line, a settled promise when none runs
let last: Promise<unknown> = Promise.resolve();

/// Runs one of the station's scripts and returns what it printed. Never the
/// `Sync` kind: this process serves every caller, and a station search or a
/// compile would hold all of them up for as long as it takes. One at a time:
/// the scripts rewrite the menu and the schedule.
export function runScript(args: string[], cwd: string, timeoutMs: number): Promise<Ran> {
  const ran = last.then(() => run(args, cwd, timeoutMs));
  last = ran;
  return ran;
}

function run(args: string[], cwd: string, timeoutMs: number): Promise<Ran> {
  return new Promise((resolve) => {
    execFile("node", args, { cwd, timeout: timeoutMs, maxBuffer: 16 * 1024 * 1024 }, (error, stdout, stderr) => {
      const printed = `${stdout}${stderr}`.trim();
      const stopped = error && typeof error.code !== "number";
      const output = stopped ? (error.killed ? `stopped after ${timeoutMs / 1000} s` : String(error)) : printed;
      resolve({ ok: !error, output: output.length > 4000 ? `${output.slice(0, 4000)}…` : output });
    });
  });
}
