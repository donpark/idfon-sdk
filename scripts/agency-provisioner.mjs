#!/usr/bin/env node
// Catalog provisioner for the `agency` agent (docs/agent-agency.md).
//
// The registry and the agency's own credential point: roster runs register
// the cards they issue for the agency, the agency looks them up to send an
// introduction, and roster runs fetch the reply ticket the agency's key signs
// for them. It never signs with another agent's key.
//
//   node scripts/agency-provisioner.mjs            # serve on 127.0.0.1:18777
//   node scripts/agency-provisioner.mjs --self-check
//
// Env:
//   AGENCY_ROSTER        roster JSON (default agents/agency/roster.json)
//   AGENCY_PORT          listen port (default 18777)
//   AGENCY_SECRET        shared secret (required; scripts/agency-serve.sh sets it)
//   EVE_IDFON_VOICE      holder binary (default <idfon-core>/target/release/eve-idfon-voice;
//                        idfon-core is IDFON_CORE, else ../idfon-core)
//   IDFON_HOME           holder home root (default ~/.idfon)
//   AGENCY_REGISTRATIONS registered cards, kept across restarts
//                        (default $IDFON_HOME/agency/registrations.json, 0600)

import { execFileSync, spawn } from "node:child_process";
import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { homedir, tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const expandHome = (p) => (p.startsWith("~") ? resolve(homedir(), p.slice(2)) : p);
// SDK builds land in idfon-core's target dir (scripts/lib/core.sh).
const defaultBin = () =>
  process.env.EVE_IDFON_VOICE ??
  resolve(process.env.IDFON_CORE ?? resolve(repoRoot, "../idfon-core"), "target/release/eve-idfon-voice");
const entryHome = (entry, idfonHome) => expandHome(entry.home ?? `${idfonHome}/${entry.instance}`);

export function loadRoster(path) {
  const raw = JSON.parse(readFileSync(path, "utf8"));
  const contacts = Array.isArray(raw) ? raw : raw.contacts;
  if (!Array.isArray(contacts) || contacts.length === 0) {
    throw new Error(`roster ${path} has no contacts`);
  }
  return contacts;
}

// Registration is the target's own act: the target issues a card bound to the
// agency (subject = agency peer id) and POSTs it here. The agency
// signs nothing and never reads another agent's key.
export function registerCard(registry, body) {
  const { name, model, endpoint_addr: endpointAddr, capability_ticket: ticket } = body;
  if (!model || !endpointAddr || !ticket) throw new Error("name/model/endpoint_addr/capability_ticket required");
  registry.set(model, { name: name ?? model, model, endpoint_addr: endpointAddr, capability_ticket: ticket });
  return registry.get(model);
}

// Registrations outlive the provisioner (it restarts with the agency), so a
// roster run registered once stays registered until it registers again. The
// file holds capability tickets: 0600, replaced whole.
export function loadRegistrations(path, roster) {
  const registry = new Map();
  if (!existsSync(path)) return registry;
  const models = new Set(roster.map((e) => e.model));
  for (const record of JSON.parse(readFileSync(path, "utf8"))) {
    if (models.has(record.model)) registry.set(record.model, record);
  }
  return registry;
}

export function saveRegistrations(path, registry) {
  const temp = `${path}.${process.pid}.tmp`;
  writeFileSync(temp, JSON.stringify([...registry.values()], null, 2) + "\n", { mode: 0o600 });
  chmodSync(temp, 0o600);
  renameSync(temp, path);
}

// A pid's command line (`ps -o command=`), or "" when it has none.
function psCommand(pid) {
  try {
    return execFileSync("ps", ["-p", String(pid), "-o", "command="], { encoding: "utf8" }).trim();
  } catch {
    return "";
  }
}

// Whether the run's holder runs: holder.pid names a live process that still
// runs this home's holder (`* serve --home <home> *`, the check
// scripts/lib/pidfile.sh makes). A pid file outlives its process, and a
// reused pid may name anything.
export function holderRuns(entry, idfonHome, commandOf = psCommand) {
  const home = entryHome(entry, idfonHome);
  let pid;
  try {
    pid = Number(readFileSync(`${home}/holder.pid`, "utf8").trim());
  } catch {
    return false;
  }
  if (!Number.isInteger(pid) || pid <= 1) return false;
  try {
    process.kill(pid, 0);
  } catch (error) {
    if (error.code !== "EPERM") return false;
  }
  return commandOf(pid).includes(` serve --home ${home} `);
}

// The endpoint id the run's holder serves: the first line of holder.ticket,
// which the holder writes at start. null while unreadable (a start that has
// not written it yet).
export function servedEndpointId(entry, idfonHome) {
  try {
    const first = readFileSync(`${entryHome(entry, idfonHome)}/holder.ticket`, "utf8").split("\n")[0];
    const id = JSON.parse(first)?.id;
    return typeof id === "string" && id ? id : null;
  } catch {
    return null;
  }
}

// A registered run is available while its holder runs and serves the
// endpoint it registered. After a rekey whose re-registration failed, the
// registration names an endpoint nobody serves: unknown is not fresh.
export function isServing(entry, idfonHome, registration, commandOf = psCommand) {
  if (!holderRuns(entry, idfonHome, commandOf)) return false;
  const served = servedEndpointId(entry, idfonHome);
  return served !== null && served === registration?.endpoint_addr?.id;
}

// Drops registrations whose run's home serves another endpoint (it was
// rekeyed; its next start registers again) and returns their models.
export function dropStaleRegistrations(registry, roster, idfonHome) {
  const dropped = [];
  for (const [model, registration] of registry) {
    const entry = roster.find((e) => e.model === model);
    const served = entry ? servedEndpointId(entry, idfonHome) : null;
    if (served !== null && served !== registration.endpoint_addr?.id) {
      registry.delete(model);
      dropped.push(model);
    }
  }
  return dropped;
}

// The reply leg needs a ticket the *agency* issued for the target (subject =
// target holder, grant agent.receive) so the target's reply is accepted. The
// agency's holder is the issuer, so this shells out to the holder binary with
// the agency's OWN key (never another agent's). It also admits the target as a
// sender on the agency holder's allow-file, which reloads while running.
// The holder prints the ticket as one token, the form `--reply-ticket-file`
// reads.
export function mintReplyTicket(peerId, options = {}) {
  // One id a line in the allow file: a line break would admit a second peer.
  if (!/^[0-9a-f]{64}$/.test(peerId)) throw new Error("peer_id must be 64 hex digits");
  const idfonHome = options.idfonHome ?? expandHome(process.env.IDFON_HOME ?? "~/.idfon");
  const bin = options.bin ?? defaultBin();
  const run = options.run ?? ((args) => execFileSync(bin, args, { encoding: "utf8" }));
  const ticket = run([
    "--key-file",
    `${idfonHome}/agency/holder.key`,
    "ticket",
    "--subject",
    peerId,
    "--capability",
    "agent.receive",
  ]).trim();
  if (!ticket || /\s/.test(ticket)) throw new Error("holder printed no ticket");
  const allowFile = `${idfonHome}/agency/allowed-peers`;
  const admitted = existsSync(allowFile) ? readFileSync(allowFile, "utf8").split("\n").includes(peerId) : false;
  if (!admitted) appendFileSync(allowFile, `${peerId}\n`);
  return ticket;
}

function serve() {
  const rosterPath = resolve(repoRoot, process.env.AGENCY_ROSTER ?? "agents/agency/roster.json");
  const port = Number(process.env.AGENCY_PORT ?? 18777);
  const secret = process.env.AGENCY_SECRET;
  if (!secret) {
    console.error("AGENCY_SECRET is not set (scripts/agency-serve.sh sets it)");
    process.exit(2);
  }
  const bin = defaultBin();
  const roster = loadRoster(rosterPath);
  const idfonHome = expandHome(process.env.IDFON_HOME ?? "~/.idfon");
  const registrationsPath = expandHome(process.env.AGENCY_REGISTRATIONS ?? `${idfonHome}/agency/registrations.json`);
  /// model -> target-issued registration card (endpoint_addr + agency-subject ticket).
  const registered = loadRegistrations(registrationsPath, roster);
  // Heals what is saved, at start and at each lookup: a registration for an
  // endpoint its run no longer serves is dropped (and logged).
  const heal = (when) => {
    const dropped = dropStaleRegistrations(registered, roster, idfonHome);
    if (dropped.length === 0) return;
    saveRegistrations(registrationsPath, registered);
    console.error(`[agency-provisioner] ${when}: dropped stale registrations (their run serves another endpoint): ${dropped.join(", ")}`);
  };
  heal("start");

  const serving = (model) => {
    const entry = roster.find((e) => e.model === model);
    return Boolean(entry) && isServing(entry, idfonHome, registered.get(model));
  };
  const available = (e) => registered.has(e.model) && serving(e.model);

  const send = (res, code, body) => {
    res.writeHead(code, { "content-type": "application/json" });
    res.end(JSON.stringify(body));
  };
  const readJson = (req, res, handle) => {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      let parsed;
      try {
        parsed = JSON.parse(body || "{}");
      } catch {
        return send(res, 400, { error: "invalid JSON" });
      }
      handle(parsed);
    });
  };

  const server = createServer((req, res) => {
    if (req.headers["x-idfon-provisioner-secret"] !== secret) {
      return send(res, 401, { error: "unauthorized" });
    }
    if (req.method === "GET" && req.url === "/catalog") {
      heal("catalog");
      return send(res, 200, {
        contacts: roster.map((e) => ({ name: e.name, model: e.model, available: available(e) })),
      });
    }
    if (req.method !== "POST") return send(res, 404, { error: "not found" });
    if (req.url === "/register") {
      return readJson(req, res, (body) => {
        try {
          const record = registerCard(registered, body);
          saveRegistrations(registrationsPath, registered);
          console.error(`[agency-provisioner] registered ${record.model} (${record.name})`);
          send(res, 200, { ok: true, model: record.model });
        } catch (error) {
          send(res, 400, { error: String(error.message ?? error) });
        }
      });
    }
    if (req.url === "/target") {
      return readJson(req, res, ({ model: query }) => {
        heal("target");
        const q = String(query ?? "").trim().toLowerCase();
        const entry = [...registered.values()].find(
          (e) => e.model.toLowerCase() === q || e.name.toLowerCase() === q,
        );
        if (!entry) return send(res, 404, { error: `${query} is not registered` });
        if (!serving(entry.model)) return send(res, 404, { error: `${query} is not running` });
        send(res, 200, entry);
      });
    }
    if (req.url === "/reply-ticket") {
      return readJson(req, res, ({ peer_id: peerId }) => {
        if (!peerId) return send(res, 400, { error: "peer_id is required" });
        try {
          send(res, 200, { ticket: mintReplyTicket(String(peerId), { bin, idfonHome }) });
        } catch (error) {
          send(res, 502, { error: String(error.message ?? error) });
        }
      });
    }
    send(res, 404, { error: "not found" });
  });
  server.listen(port, "127.0.0.1", () => {
    console.error(
      `[agency-provisioner] catalog on http://127.0.0.1:${port} (${roster.length} contacts, ${registered.size} registered)`,
    );
  });
}

async function selfCheck() {
  const idfonHome = mkdtempSync(join(tmpdir(), "dir-prov-"));
  const home = join(idfonHome, "unit");
  mkdirSync(home);
  mkdirSync(join(idfonHome, "agency"));
  const entry = { name: "Unit Model", model: "unit/model", instance: "unit" };

  // Reply ticket: the agency's key, the holder's token as is, the target admitted.
  let args;
  const target = "ab".repeat(32);
  for (const bad of ["target-ep", `${target}\n${target}`, "--public"]) {
    let refused = false;
    try {
      mintReplyTicket(bad, { idfonHome, run: () => "ajsstoken" });
    } catch {
      refused = true;
    }
    if (!refused) throw new Error(`reply ticket for a bad peer id: ${JSON.stringify(bad)}`);
  }
  const ticket = mintReplyTicket(target, {
    idfonHome,
    run: (a) => ((args = a), "ajsstoken\n"),
  });
  if (ticket !== "ajsstoken") throw new Error("reply ticket is not the holder's token");
  if (args[1] !== `${idfonHome}/agency/holder.key`) throw new Error("reply ticket not signed with the agency key");
  if (!readFileSync(join(idfonHome, "agency", "allowed-peers"), "utf8").includes(target)) {
    throw new Error("target not admitted to the agency allow-file");
  }

  // Registrations survive a restart, minus models the roster dropped.
  const path = join(idfonHome, "agency", "registrations.json");
  const saved = new Map();
  registerCard(saved, { name: "Unit Model", model: "unit/model", endpoint_addr: { id: "holder-ep" }, capability_ticket: "t1" });
  registerCard(saved, { name: "Gone", model: "gone/model", endpoint_addr: { id: "x" }, capability_ticket: "t2" });
  saveRegistrations(path, saved);
  if ((statSync(path).mode & 0o777) !== 0o600) throw new Error("registrations file is not 0600");
  const loaded = loadRegistrations(path, [entry]);
  if (loaded.size !== 1 || loaded.get("unit/model")?.endpoint_addr.id !== "holder-ep") {
    throw new Error("registrations did not survive a reload (or kept a model the roster dropped)");
  }

  // Available only while the run's own holder is up and serves the
  // registered endpoint.
  const registration = loaded.get("unit/model");
  if (isServing(entry, idfonHome, registration)) throw new Error("serving without a holder.pid");
  // A live pid that is not this home's holder (a stale file, a reused pid).
  writeFileSync(join(home, "holder.pid"), `${process.pid}\n`);
  if (isServing(entry, idfonHome, registration)) throw new Error("serving with a stranger's pid");
  const holder = spawn(process.execPath, ["-e", "setTimeout(() => {}, 30000)", "serve", "--home", home, "--port", "0"], {
    stdio: "ignore",
  });
  try {
    writeFileSync(join(home, "holder.pid"), `${holder.pid}\n`);
    for (let i = 0; i < 100 && !holderRuns(entry, idfonHome); i += 1) {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    if (!holderRuns(entry, idfonHome)) throw new Error("the home's holder is not seen running");
    if (isServing(entry, idfonHome, registration)) throw new Error("serving before the holder wrote its ticket");
    writeFileSync(join(home, "holder.ticket"), `${JSON.stringify({ id: "holder-ep", addrs: [] })}\n`);
    if (!isServing(entry, idfonHome, registration)) throw new Error("not serving with the home's holder up");
    // Rekeyed, and the re-registration failed: the old card names a dead endpoint.
    writeFileSync(join(home, "holder.ticket"), `${JSON.stringify({ id: "rekeyed-ep", addrs: [] })}\n`);
    if (isServing(entry, idfonHome, registration)) throw new Error("serving a registration for another endpoint");
    const dropped = dropStaleRegistrations(loaded, [entry], idfonHome);
    if (dropped.join() !== "unit/model" || loaded.size !== 0) throw new Error("stale registration not dropped");
  } finally {
    holder.kill();
  }
  console.log("PASS: reply ticket from the agency key, registrations kept, availability follows the home's own holder and endpoint");
}

if (process.argv.includes("--self-check")) await selfCheck();
else serve();
