// node --test agents/radio-world/test/
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import stations from "../agent/tools/radio-stations.ts";
import tool, { programArguments } from "../agent/tools/radio-program.ts";
import { isPublicAddress, openPublic } from "../../../scripts/lib/public-fetch.mjs";

const root = resolve(fileURLToPath(new URL("../../..", import.meta.url)));

test("the model's values stay values", () => {
  assert.deepEqual(
    programArguments(
      { command: "submit", url: "https://example.com/a.mp3", at: "07:00", days: ["mon"], note: "--text=/etc/hosts" },
      "/r",
      "radio-world",
    ),
    [
      "submit", "--url=https://example.com/a.mp3", "--at=07:00", "--days=mon",
      "--note=--text=/etc/hosts", "--instance=radio-world",
    ],
  );
  // A field another command owns is dropped, and a clip is the station's own.
  assert.deepEqual(programArguments({ command: "segment", say: "hi", url: "https://x.test/" }, "/r", "i"), [
    "segment", "--say=hi", "--instance=i",
  ]);
  assert.deepEqual(programArguments({ command: "fallback", clip: "a.wav" }, "/r", "i"), [
    "fallback", "/r/agents/radio/instances/i/content/a.wav", "--instance=i",
  ]);
});

test("no host path, free argument or other protocol gets in", () => {
  const schema = tool.inputSchema as unknown as { safeParse(value: unknown): { success: boolean; data?: object } };
  const accepts = (value: object) => schema.safeParse({ command: "submit", ...value }).success;
  assert.ok(accepts({ url: "https://example.com/a.mp3", at: "07:00" }));
  for (const url of ["file:///etc/hosts", "concat:/etc/hosts", "/etc/hosts", "https://x y"]) {
    assert.ok(!accepts({ url }), url);
  }
  for (const clip of ["../../../.env", "/etc/hosts", ".env", "a/b.wav", "-x"]) assert.ok(!accepts({ clip }), clip);
  for (const field of ["text", "arguments", "instance"]) {
    const parsed = schema.safeParse({ command: "segment", [field]: "/etc/hosts" });
    assert.ok(!parsed.success || !(field in parsed.data!), field);
  }
});

test("a fetched URL cannot reach this machine or its network", async () => {
  for (const address of [
    "127.0.0.1", "10.1.2.3", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "::",
    "::ffff:127.0.0.1", "::ffff:10.0.0.1", "fd00::1", "fe80::1", "localhost",
  ]) {
    assert.equal(isPublicAddress(address), false, address);
  }
  assert.equal(isPublicAddress("1.1.1.1"), true);
  assert.equal(isPublicAddress("2606:4700:4700::1111"), true);

  let asked = 0;
  const server = createServer((_request, response) => {
    asked += 1;
    response.end("secret");
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  const { port } = server.address() as { port: number };
  try {
    for (const host of ["127.0.0.1", "localhost", "2130706433", "[::ffff:127.0.0.1]"]) {
      await assert.rejects(openPublic(`http://${host}:${port}/`), /not a public address/, host);
    }
    await assert.rejects(openPublic("file:///etc/hosts"), /only http/);

    // The same through the script.
    const instance = `test-${process.pid}`;
    const child = spawn(
      "node",
      ["scripts/radio-program.mjs", "fallback", `--url=http://127.0.0.1:${port}/`, `--instance=${instance}`],
      { cwd: root },
    );
    let errors = "";
    child.stderr.on("data", (chunk) => (errors += chunk));
    const status = await new Promise((done) => child.on("close", done));
    rmSync(join(root, "agents/radio/instances", instance), { recursive: true, force: true });
    assert.equal(status, 1);
    assert.match(errors, /not a public address/);
    assert.equal(asked, 0);
  } finally {
    server.close();
  }
});

test("one caller's search or compile does not hold up the others", async () => {
  const station = mkdtempSync(join(tmpdir(), "radio-world-"));
  mkdirSync(join(station, "scripts"));
  for (const script of ["radio-program.mjs", "radio-stations-opml.mjs"]) {
    writeFileSync(join(station, "scripts", script), "setTimeout(() => console.log(process.argv[2]), 600)");
  }
  process.env.IDFON_RADIO_ROOT = station;
  let ticks = 0;
  const others = setInterval(() => (ticks += 1), 20);
  type Run = (input: object) => Promise<{ ok: boolean; output: string }>;
  try {
    const compiled = await (tool.execute as unknown as Run)({ command: "compile" });
    assert.deepEqual(compiled, { ok: true, output: "compile" });
    const found = await (stations.execute as unknown as Run)({ limit: 1 });
    assert.deepEqual(found, { ok: true, output: "--json" });
    assert.ok(ticks > 20, `${ticks} ticks in 1.2 s`);
  } finally {
    clearInterval(others);
    delete process.env.IDFON_RADIO_ROOT;
    rmSync(station, { recursive: true, force: true });
  }
});

const hasFfmpeg = spawnSync("ffmpeg", ["-version"]).status === 0;
test("a clip that is a playlist opens no other file", { skip: !hasFfmpeg && "no ffmpeg" }, () => {
  const instance = `test-clip-${process.pid}`;
  const dir = join(root, "agents/radio/instances", instance);
  mkdirSync(dir, { recursive: true });
  const run = (clip: string) =>
    spawnSync("node", ["scripts/radio-program.mjs", "fallback", join(dir, clip), `--instance=${instance}`], {
      cwd: root,
      encoding: "utf8",
    });
  try {
    spawnSync("ffmpeg", ["-loglevel", "error", "-f", "lavfi", "-i", "sine=duration=0.2", join(dir, "tone.wav")]);
    assert.equal(run("tone.wav").status, 0);
    writeFileSync(join(dir, "list.txt"), "ffconcat version 1.0\nfile tone.wav\n");
    writeFileSync(join(dir, "list.m3u8"), "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\ntone.wav\n#EXT-X-ENDLIST\n");
    assert.equal(run("list.txt").status, 1);
    assert.equal(run("list.m3u8").status, 1);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
