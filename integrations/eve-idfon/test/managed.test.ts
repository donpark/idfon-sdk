// The runner's home lock (managed.mjs): a lock left by a crash must not keep
// the home locked, and a live runner of the same home must.
import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const managed = join(dirname(fileURLToPath(import.meta.url)), "..", "managed.mjs");

function run(home: string, holder: string): ChildProcess {
  return spawn(
    process.execPath,
    [managed, "--holder-command", holder, "--target", "http://127.0.0.1:9", "--home", home,
      "--key-file", "/dev/null", "--port", "1"],
    { env: { ...process.env, IDFON_BRIDGE_SECRET: "s" }, stdio: ["ignore", "pipe", "pipe"] },
  );
}

/// The runner's first stdout line (the holder's ticket), or its exit code.
function started(child: ChildProcess): Promise<string | number> {
  return new Promise((resolve) => {
    let out = "";
    child.stdout!.on("data", (chunk) => {
      out += chunk;
      if (out.includes("\n")) resolve(out.trim());
    });
    child.once("exit", (code) => resolve(code ?? -1));
  });
}

function stop(child: ChildProcess): Promise<void> {
  return new Promise((resolve) => {
    if (child.exitCode !== null) return resolve();
    child.once("exit", () => resolve());
    child.kill("SIGTERM");
  });
}

test("a stale lock is taken over; a live runner's lock holds", async () => {
  const dir = mkdtempSync(join(tmpdir(), "managed-lock-"));
  const home = join(dir, "home");
  const holder = join(dir, "holder.sh");
  writeFileSync(holder, '#!/bin/sh\necho \'{"id":"holder"}\'\nexec sleep 30\n');
  chmodSync(holder, 0o755);
  // A crash left the lock naming a pid that some other process has now.
  const stranger = spawn("sleep", ["30"]);
  mkdirSync(home, { recursive: true });
  writeFileSync(join(home, "holder.lock"), `${stranger.pid}\n`);
  const first = run(home, holder);
  const others: ChildProcess[] = [];
  try {
    assert.equal(await started(first), '{"id":"holder"}');
    assert.equal(readFileSync(join(home, "holder.lock"), "utf8").trim(), String(first.pid));
    // The stranger was not touched.
    assert.equal(stranger.exitCode, null);
    // A second runner on the same home is refused while the first runs,
    // however it spells the path.
    symlinkSync(dir, join(dir, "link"));
    for (const spelling of [home, `${home}/`, join(dir, "link", "home"), join(dir, ".", "home")]) {
      const other = run(spelling, holder);
      others.push(other);
      assert.equal(await started(other), 1, `a runner on ${spelling}`);
    }
  } finally {
    await stop(first);
    for (const other of others) await stop(other);
    stranger.kill();
  }
  assert.ok(!existsSync(join(home, "holder.lock")), "the lock goes with its runner");
});
