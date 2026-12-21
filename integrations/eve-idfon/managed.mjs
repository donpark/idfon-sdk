#!/usr/bin/env node
import { execFileSync, spawn } from "node:child_process";
import { existsSync, promises as fs, realpathSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { logger } from "./log.mjs";

// Runs the holder for one Eve agent: the holder owns the idfon endpoint,
// posts turns to the agent's Eve server (--target) and serves the bridge
// routes the extension calls on 127.0.0.1:--port. One child process; this
// runner adds the binary lookup, a lock on the home, and signal forwarding.
const here = dirname(fileURLToPath(import.meta.url));
const log = logger("idfon.managed");
const require = createRequire(import.meta.url);

// The holder ships as per-platform packages (optional dependencies of this
// package), mirroring cli/idfon. --holder-command / EVE_IDFON_HOLDER
// override the lookup.
const holderPackages = {
  "darwin-arm64": "eve-idfon-darwin-arm64",
  "darwin-x64": "eve-idfon-darwin-x64",
  "linux-arm64": "eve-idfon-linux-arm64",
  "linux-x64": "eve-idfon-linux-x64",
  // ponytail: no win32 yet. The holder's Unix-socket mode is gone (hosting
  // step 3b); an eve-idfon-win32-x64 pkg can follow once a Windows build is
  // tested.
};

function resolveHolder() {
  const pkg = holderPackages[`${process.platform}-${process.arch}`];
  if (!pkg) return undefined;
  let dir;
  try {
    dir = dirname(require.resolve(`${pkg}/package.json`));
  } catch {
    // Repo-layout fallback: platform packages sitting at integrations/* from
    // scripts/build-eve.sh (no node_modules install).
    dir = resolve(here, "..", pkg);
  }
  return resolve(dir, "bin", "eve-idfon");
}
const args = process.argv.slice(2);
// carried-state: scope=launch, ends=process exit (this run's argv)
const values = new Map();
const allows = [];
for (let i = 0; i < args.length; i += 1) {
  const key = args[i];
  if (key === "--allow") allows.push(args[++i]);
  else if (key.startsWith("--")) values.set(key, args[++i]);
  else usage(`unexpected argument ${key}`);
}

const holderCommand =
  values.get("--holder-command") || process.env.EVE_IDFON_HOLDER || resolveHolder();
const target = values.get("--target");
// From the environment, never argv: a command line shows in `ps`.
// The holder reads it from the environment it inherits (it refuses to start
// without one); checked here for a clear usage error.
const secret = process.env.IDFON_BRIDGE_SECRET;
const home = values.get("--home");
const keyFile = values.get("--key-file");
const blobDir = values.get("--blob-dir");
const port = Number(values.get("--port"));
const liveTtlSecs = Number(values.get("--live-ttl-secs") || 3600);
const liveConfig = values.get("--live-config");
if (!holderCommand || !target || !secret || !home || !keyFile || !Number.isInteger(port) || port < 1 || port > 65535) {
  usage(
    `IDFON_BRIDGE_SECRET, --target, --home, --key-file, and --port are required, and a` +
      ` holder binary must be available for ${process.platform}-${process.arch}` +
      " (via --holder-command, EVE_IDFON_HOLDER, or a platform package)"
  );
}
if (!existsSync(holderCommand)) {
  usage(`holder binary not found at ${holderCommand}` +
    " — pass --holder-command or install the eve-idfon platform package for this system");
}
if (!Number.isInteger(liveTtlSecs) || liveTtlSecs < 1) usage("--live-ttl-secs must be a positive integer");
const targetUrl = new URL(target);
if (!["localhost", "127.0.0.1", "[::1]", "::1"].includes(targetUrl.hostname)) {
  usage("--target must point to the local Eve HTTP server");
}

function usage(error) {
  if (error) log.error("usage", { error: String(error) });
  console.error("usage: IDFON_BRIDGE_SECRET=... managed.mjs [--holder-command PATH] [--live-config FILE] --target URL --home DIR --key-file FILE --port PORT [--blob-dir PATH] [--allow PEER_ID]...");
  process.exit(2);
}

// One holder per home: the turn journal lives there.
const lockPath = join(home, "holder.lock");
// carried-state: scope=launch, ends=cleanup() at exit removes the lock and stops the holder
let lockHeld = false;
let holder;
let stopping = false;

/// A home path as one spelling: absolute (a relative one against `cwd`), no
/// trailing slash, symlinks resolved when it exists.
function canonicalHome(path, cwd = process.cwd()) {
  const absolute = resolve(cwd, path);
  try {
    return realpathSync(absolute);
  } catch {
    return absolute;
  }
}

/// The working directory of `pid`, when lsof can tell (for a relative
/// `--home` on its command line).
function cwdOf(pid) {
  try {
    const out = execFileSync("lsof", ["-a", "-p", String(pid), "-d", "cwd", "-Fn"], { encoding: "utf8" });
    return out.split("\n").find((line) => line.startsWith("n"))?.slice(1) || null;
  } catch {
    return null;
  }
}

/// Whether `pid` still serves this home: alive, and its command line names
/// `--home <home>` (every runner's does) in any spelling of the same path.
/// A lock left by a crash (kill -9, a reboot) names a pid that may belong to
/// anything by now; trusting any live pid kept such a home locked until
/// someone deleted the file by hand.
function servesHome(pid) {
  if (!Number.isInteger(pid) || pid <= 1) return false;
  try {
    process.kill(pid, 0);
  } catch {
    // Gone, or alive but another user's (EPERM): not our runner.
    return false;
  }
  let command;
  try {
    command = execFileSync("ps", ["-p", String(pid), "-o", "command="], { encoding: "utf8" });
  } catch {
    // No `ps` to ask: a live pid keeps the lock (two holders on one
    // journal is the worse failure).
    try {
      process.kill(pid, 0);
      return true;
    } catch {
      return false;
    }
  }
  // The value runs to the next ` --flag` (a home may hold spaces).
  const named = /(?:^|\s)--home\s+(.+?)(?=\s+--\S|$)/.exec(command.trim())?.[1];
  if (!named) return false;
  let theirs;
  if (isAbsolute(named)) {
    theirs = canonicalHome(named);
  } else {
    const cwd = cwdOf(pid);
    // A relative home we cannot place: a live runner keeps the lock.
    if (!cwd) return true;
    theirs = canonicalHome(named, cwd);
  }
  return theirs === canonicalHome(home);
}

async function acquireLock() {
  await fs.mkdir(home, { recursive: true });
  for (;;) {
    try {
      await fs.writeFile(lockPath, `${process.pid}\n`, { flag: "wx" });
      lockHeld = true;
      return;
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
      const held = (await fs.readFile(lockPath, "utf8").catch(() => "")).trim();
      const pid = Number(held);
      if (servesHome(pid)) throw new Error(`managed holder already running (pid ${pid})`);
      log.warn("stale holder lock removed", { lock: lockPath, pid: held || null });
      await fs.rm(lockPath, { force: true });
    }
  }
}

function waitForEndpoint(child) {
  return new Promise((resolveTicket, reject) => {
    let buffer = "";
    const onData = (chunk) => {
      buffer += chunk.toString();
      for (;;) {
        const newline = buffer.indexOf("\n");
        if (newline < 0) return;
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        try {
          const ticket = JSON.parse(line);
          child.stdout.off("data", onData);
          resolveTicket(ticket);
          if (buffer) process.stdout.write(buffer);
          return;
        } catch {
          process.stdout.write(`${line}\n`);
        }
      }
    };
    child.stdout.on("data", onData);
    child.once("error", reject);
    child.once("exit", (code, signal) => reject(new Error(`holder exited before startup (${code ?? signal})`)));
  });
}

function stop(child) {
  return new Promise((resolveStop) => {
    if (!child || child.exitCode !== null || child.signalCode !== null) return resolveStop();
    const timer = setTimeout(() => child.kill("SIGKILL"), 3000);
    child.once("exit", () => {
      clearTimeout(timer);
      resolveStop();
    });
    child.kill("SIGTERM");
  });
}

async function cleanup(code = 0) {
  if (stopping) return;
  stopping = true;
  await stop(holder);
  if (lockHeld) await fs.rm(lockPath, { force: true });
  process.exitCode = code;
}

for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.once(signal, () => { void cleanup(0); });
}

try {
  await acquireLock();
  const holderArgs = [
    "--key-file", keyFile, "serve", "--home", home, "--eve-url", target, "--port", String(port),
    "--live-ttl-secs", String(liveTtlSecs),
  ];
  if (blobDir) holderArgs.push("--blob-dir", blobDir);
  for (const peer of allows) holderArgs.push("--allow", peer);
  // Opaque agent/channel metadata for a registered live-call handler.
  if (liveConfig) holderArgs.push("--live-config", liveConfig);
  holder = spawn(holderCommand, holderArgs, { stdio: ["ignore", "pipe", "inherit"] });
  const ticket = await waitForEndpoint(holder);
  process.stdout.write(`${JSON.stringify(ticket)}\n`);
  holder.once("exit", (code) => {
    if (!stopping) {
      log.info("holder exited", { code: code ?? "signal" });
      void cleanup(code || 1);
    }
  });
} catch (error) {
  log.error("startup failed", { error: error.message });
  await cleanup(1);
}
