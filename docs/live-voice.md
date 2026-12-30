# live-voice: a voice agent on the idfon channel

`agents/gpt-live-1` is an Eve agent that answers idfon voice messages with
a spoken reply. Text turns go to a gateway text model; a voice memo is
decoded to 24 kHz PCM and answered by OpenAI's `gpt-live-1` full-duplex voice
model over its AI Gateway Live WebSocket, with deep work delegated to
`openai/gpt-6-luna`. It is a normal idfon peer — the Apple apps chat with it
exactly as with a human.

Companion to `docs/idfon-eve.md` (the channel design) and
the apps' `docs/audio-media.md` (recording formats).

## Architecture

```
idfon peer ──IDFON-RECORDING/1──▶ daemon ──▶ holder ──bridge──▶ Eve app
                                                                │
                                              ┌─────────────────┤
                                              ▼                 ▼
                                    gpt-6-luna (text,     GPT-Live WS session
                                    delegation, orch.)    (PCM 24k in/out)
                                              │                 │
                                              └────────┬────────┘
                                                       ▼
                                        reply WAV blob ──IDFON-DATA/1──▶ peer
```

- **Inbound voice**: the holder's envelope parser accepts both
  `IDFON-DATA/1` and `IDFON-RECORDING/1` (both carry `ticket=`), so a voice
  memo becomes an Eve file part. Eve stages it in the sandbox at
  `/workspace/attachments/<sha>/file-<sha>` (extensionless — the channel
  stamps `application/octet-stream`).
- **`voice_reply` tool** (`agent/tools/voice-reply.ts`): reads the staged
  recording and turns it into s16le mono 24 kHz (`recordingToPcm24k`): Ogg
  Opus (48 kHz, from agents and the CLI) decodes via WASM
  (`ogg-opus-decoder`) and decimates 2:1; the apps' WAV (16-bit PCM, 16 kHz,
  mono or stereo) is mixed down and resampled. It then opens one GPT-Live session
  (`wss://ai-gateway.vercel.sh/v1/live/sessions`), pumps input at the 20 ms
  pace the protocol expects, collects `session.output_audio.delta` +
  transcripts, closes on reply quiet (energy-keyed — Live streams silence
  deltas continuously, so quiet detection must key on |s16| > 300, not delta
  recency), WAV-wraps the reply and stores it through the bridge `/blob/put`.
  Returns the spoken transcript plus an `IDFON-DATA/1` envelope the model
  includes in its reply text.
- **Delegation**: on `session.delegation.created` the tool runs
  `openai/gpt-6-luna` (`generateText`, conversation-so-far as context, ≤300
  tokens) and returns the result on `session.commentary.append` so GPT-Live
  speaks it; failures go to `session.thinking.append`. Delegated calls bill
  separately from the $0.05/min voice session.
- **Orchestration**: the Eve agent's model (`EVE_IDFON_MODEL`, default
  `openai/gpt-6-luna`) handles text turns and decides to call `voice_reply`.
  claude-haiku-4.5 announced "I'll transcribe" and ended the turn without
  calling the tool; gpt-6-luna calls it reliably.
- **GPT-Live is not the Realtime API**: separate endpoint, `session.start` /
  `session.input_audio.append` / `session.close` event names, no
  `session.update`/`response.create`, WebSocket only, PCM 24 kHz only (no
  Opus input — the one decode on the way in is mandatory; the reply is stored
  as WAV, so no encode).

**Platform/agent separation (#16).** The live-call relay is an agent-side
handler (`crates/idfon-voice-agent/src/gpt_live.rs`), registered against the
holder's
capability-keyed live-call seam (`crates/eve-idfon/src/live.rs`:
`LiveCallHandler` + `LiveCallRegistry`). The generic holder names no model
vendor; a build that wants live calls links the backend into the voice-agent
runner (`eve-idfon-voice --features gpt-live`). Provider values — endpoint,
model, credential env
name, persona/instructions, broadcast id, delegation tag, time limit — come from
the channel's `live` metadata (`agents/gpt-live-1/live.json`, forwarded by
`serve --live-config`; the same block rides in the Eve extension config).
A call lasts until someone hangs up. `call_max_seconds` ends it, with a stop to
the caller, after that long: set it on a holder that anyone may call, where each
minute costs. (`reply_max_seconds` is gone: it was meant for one spoken turn,
but cut the caller off after that many seconds of the call.)

## Building

The agent consumes the workspace extension, so build the extension before the
agent. `pnpm eve build` does both (extension first, then every installed
agent); `pnpm agent` manages one agent at a time:

```sh
pnpm eve build                    # eve-idfon + all agents
pnpm eve clean                    # remove dist/.output everywhere

pnpm agent build llm      # eve build in agents/llm
pnpm agent clean llm
pnpm agent restart gpt-live-1     # stop then start
pnpm agent kill gpt-live-1        # force-stop the manager + holder/eve
pnpm agent list                   # agents, mode, pid/status, port, home
```

`pnpm agent build all` / `clean all` cover every `agents/*` directory and skip
agents without an installed `eve`. `start`/`stop`/`restart`/`kill all` cover
the agents with an `agents/<name>/agent/agent.ts` (served by their own
`scripts/<name>-serve.sh` when there is one, else by `live-voice-serve.sh`).
radio is not among them: its serve script needs an instance argument
(`scripts/radio-serve.sh <instance>`). `stop` is graceful — the serve script's
trap tears down its holder/eve children; `kill` is a forced SIGKILL that
also reaps them.

### Serving agents: what must hold

`pnpm agent restart all` should bring every agent up from any shell, including
an AI session's. Each item below broke it once (2026-11-26):

- **Keys come from `idfon-sdk/.env`.** `scripts/lib/core.sh`, sourced by every
  script, loads that gitignored file (`KEY=VALUE`); a variable already set in
  the shell wins. The agents only inherit the environment. Gateway models
  (`provider/model`) need `AI_GATEWAY_API_KEY`. An AI session's shell exports
  no keys, so if the file lacks one, ask the owner; don't search shell
  profiles or secrets files.
- **The relays come from `.env` too.**
  `IDFON_RELAY_URLS=https://relay.idfon.net:8443,https://icn.relay.idfon.net,https://ewr.relay.idfon.net`
  (idfon's relays; list them all: an agent reaches a phone only through
  relays it lists, and phones home on the closest). idfon-core has no default
  relay and never uses n0's, so a
  start without it stops at once (`no relay configured`); the e2e scripts run
  their own relay on loopback instead (`idfon_local_relay` in
  `scripts/lib/core.sh`).
- **Saved profiles override the agent.** A start sources
  `~/.idfon/<instance>/instance.env` when it exists, and its `EVE_AGENT`,
  `EVE_INSTANCE` and `EVE_LIVE_CONFIG` win. Nothing writes these files any
  more; old ones hold absolute paths and agent names. After moving the repo or
  renaming an agent, check `grep -H . ~/.idfon/*/instance.env`. Symptoms:
  `EVE_LIVE_CONFIG points at a missing live config` or `no agent '<name>'`,
  both of which name the profile.
- **Builds take turns.** A start rebuilds the holder (and the core dylib,
  `idfond`, the CLI) when any Rust source is newer, then `codesign`s them.
  `all` starts every agent at once, so the build runs under
  `$core_target/.serve-build.lock`; concurrent `codesign`s of the shared dylib
  fail. Keep any new build step inside that lock. After a core change, the
  first agent builds and the rest wait.
- **Pinned ports are unique.** Each instance pins its holder's UDP port in
  `~/.idfon/<instance>/endpoint-port` so its address survives restarts. A new
  pin is `58000 + cksum(instance) % 1000`, moved past ports another instance
  holds (monitor and radio-world collide at 58330). A saved collision prints a
  warning; delete the second agent's `endpoint-port` to re-pin it.
- **One holder process per agent.** The holder (`serve --home $home
  --eve-url ... --port ...`) posts turns to the agent's Nitro server and
  serves the bridge routes the agent calls (`IDFON_BRIDGE_URL`); there is no
  separate bridge process (`bridge.mjs` was folded in 2026-12-02). The secret
  is `$home/bridge-secret`, passed as `IDFON_BRIDGE_SECRET`; the holder
  refuses to start without it. The holder runs until killed: while Nitro is
  down or restarting, turns wait in `$home/turns-open/` and are resent.
  `$home/holder.log` holds the holder's log, the old bridge lines
  (`idfon.bridge`: "forwarding to agent", "agent replied", "delivery
  failed", "agent rejected turn") included.

- **Instances of one agent share its build.** llm, the `voice` contact and
  the agency's roster runs all serve `agents/llm/.output`. A start builds
  under `agents/<agent>/.eve/serve-build.lock`, and only when the build is
  stale. Every agent reads `EVE_IDFON_MODEL` when its server starts (mounting
  the turn limit makes Eve load `agent.ts` at runtime), so one build serves any
  model. Their Eve sessions are not shared: each server runs in `~/.idfon/<instance>/eve/` (0700) and
  keeps its local world in `.eve/.workflow-data` there (Eve allows one
  process per world folder, and a starting server recovers every active run
  in it). The
  build's just-bash template is linked into that folder's
  `.eve/sandbox-cache`; without it, a turn that opens the sandbox fails with
  `SandboxTemplateNotProvisionedError`.
- **An Eve upgrade starts every conversation afresh.** A new build on the same
  Eve version resumes the sessions in its world; a new Eve version cannot, so
  the next message opens a session with no history, and a turn or approval that
  was open at the restart is gone. Restart agents when nobody is waiting on one.
- **The agency comes first.** `all` starts the agents, then the roster runs
  whose home has a key. A run waits for the agency's provisioner (while the
  agency is starting), fetches its reply ticket and registers. The
  provisioner keeps registrations across its own restarts.
- **A stop takes over strays.** `stop` and `restart` also stop a serve
  started by hand (`running*` in `list`), and after the serve script exits,
  whatever it left running.

To check: `pnpm agent list`, then the last line of
`~/.idfon/<agent>/serve-manager.log` (`serving; Ctrl-C to stop` when up).

**Agents and sessions.** An *agent* is an identity + config + process: one
home (`~/.idfon/<agent>`), one keypair, one pinned port. `pnpm agent` is
agent-scoped (`start|stop|restart|kill|list <agent>`) — there is no
`<agent>:<instance>` target. Callers are *sessions*: runtime-only per-sender
state the holder creates on a caller's first turn and drops when the agent
stops. Sessions are never managed or stored by the CLI; an agent that wants
persistence implements it itself.

Config is an agent-level initial parameter (a preference the agent may honor
or ignore). The multi-model contacts the agency introduces (`agents/agency/roster.json`)
are separately-configured runs of an agent, with their own identity and home
(`EVE_INSTANCE`). `pnpm agent` serves them by instance name
(`pnpm agent restart gpt6luna`) and lists them in its ROSTER table.

The extension is also rebuilt by its
`prepare` script on `pnpm install`, and lazily by an agent's `eve build` when
`dist/extension/_manifest.json` is stale.

## Serving the agent

`scripts/live-voice-serve.sh` runs the whole stack against the real daemon
as a long-lived local service: the holder (which also serves the agent's
bridge routes) and the agent's Nitro server, plus the voice relay for
`backend=relay` configs. The holder key persists at
`${EVE_VOICE_HOME:-$HOME/.idfon/live-voice}` so the agent keeps one
identity across restarts — pair once.

```sh
AI_GATEWAY_API_KEY=... scripts/live-voice-serve.sh   # foreground
```

The script stays in the foreground — run it in a terminal tab, tmux pane, or
background it yourself; it is not a launchd/daemon service and dies with the
shell that owns it. Re-running it is safe: it stops the previous instance's
processes (tracked via pid files in the home dir), rebuilds only when the
agent source changed, and restarts on the same identity. A pid file is
trusted only while its pid still runs the command it was started with
(`scripts/lib/pidfile.sh`, `scripts/test-pidfile.sh`): a file left by a
crash or a kill -9 is removed at the next start and never kills whatever
process has that pid now. The voice relay runs under
`scripts/lib/live-relay-supervisor.sh HOME/` (restarted when it exits).

Check it is alive:

```sh
ps -p "$(cat ~/.idfon/live-voice/holder.pid)" -o command= | grep -q -- "--home" && echo up
# or end to end:
idfon --socket /tmp/idfon/idfond.sock send live-voice \
  --text "ping" --capability-ticket "$(cat ~/.idfon/live-voice/capability-ticket.json)"
```

It prints the two artifacts pairing needs (also written to
`~/.idfon/live-voice/`): the **contact** (endpoint-addr JSON) and the
**capability ticket** (holder-signed, subject-bound to the daemon).

## Pairing the Apple apps

`pnpm agent:pair <agent...|all>` does all of the below for running agents:
it adds each agent to the mac daemon (replacing a contact of the same name),
stores the mac's capability ticket, then adds the agents to one iPhone in a
single launch and installs each iPhone ticket (one launch per ticket; the
monitor last, with `-diagpeer`). Set `IPHONE_UDID` or `IPHONE_NAME` when more
than one iPhone is paired; `--drop NAME` removes a renamed or retired
agent's old contact. `pnpm agent:rekey <agent...|weak>` rotates
identity keys (stop, move `holder.key` aside, start, wait, pair); a rotated
agent has a new endpoint id, so phones other than the paired one must re-add
its card. The rules behind both are in `AGENTS.md` ("Agent pairing"). The
manual steps:

```sh
# 1. contacts: adds the agent peer to the mac and iOS daemons
pnpm pair --eve-ticket "$(head -1 ~/.idfon/live-voice/holder.ticket)"

# 2. capability tickets (the holder gates ingress; each app needs the ticket
#    subject-bound to ITS OWN identity key, the key it signs with
#    (`daemon.status` → `identity.public_key`), not its endpoint id: they
#    differ since identities split from endpoints — one file per peer in the
#    home dir):
#    mac — launch with the automation arg:
open -a Idfon --args \
  -pair-ticket "$HOLDER_PID" "$(cat ~/.idfon/live-voice/capability-ticket.json)"
#    iOS (<IOS_PID> = the iPhone's identity key; `pnpm agent:pair` reads it
#    from the phone, since the mac's `iphone` contact can be out of date):
xcrun devicectl device process launch --device <udid> --terminate-existing \
  com.idfon.ios -- -pair-ticket "$HOLDER_PID" \
  "$(cat ~/.idfon/live-voice/capability-ticket-$IOS_PID.json)"
```

`$HOLDER_PID` is the holder's endpoint id (printed by the serve script; the
first field of the contact JSON). Two rules the pairing flow learned the hard
way:

- **The peer id must be the holder's key.** A holder runs one key for both
  its account and its endpoint, so its peer needs `id == endpoint id`
  (`doctor` reports UNSIGNED otherwise: a daemon takes an endpoint other
  than the account only from the account's signed device set, which holders
  do not have). Grant subjects are matched against `peer.id` — a peer added
  under a display name breaks the reply path with misleading
  handshake-timeout errors.
- **Grant subjects are account ids, not names or endpoints.** The serve
  script grants `message.send`/`message.receive` for the holder's key on the
  daemon side; the apps grant their own side via the pair flow. A daemon's
  or an app's account id is its `public_key`, never its `endpoint_id`.

After pairing, chat with the `live-voice` peer from either app: text gets
a text reply, a voice memo gets transcript text plus an `IDFON-DATA/1`
envelope whose ticket fetches the playable WAV reply.

The agent also has an `add_artifact` tool (`agent/tools/add-artifact.ts`):
when a turn produces something worth viewing (a report, table, JSON, chart),
it stores the bytes through the bridge's `/blob/put` and returns an
`IDFON-ARTIFACT/1` envelope the model appends to its reply. The apps split the
reply text from the envelope and show the artifact as an openable card in the
thread (see `docs/idfon-artifacts.md`). When the user points at part of an
artifact, the turn is an `IDFON-REF/1` envelope and the agent calls
`read_reference` (`agent/tools/read-reference.ts`) to fetch the referenced
content before answering.

## Testing

```sh
scripts/eve-voice-e2e.sh            # full loop; needs AI_GATEWAY_API_KEY, say, ffmpeg
scripts/voice-audio-check.mjs       # no-network pipeline check (decode/decimate/WAV)
```

The e2e synthesizes a question with `say`, sends it as an
`IDFON-RECORDING/1` message through a temp daemon, and asserts the reply
carries a transcript and an envelope whose blob is a valid 24 kHz mono WAV.
`KEEP=1` keeps the workdir for debugging.

## Live calls

For the `live-voice` peer, the iOS call button uses the audio-only
`LiveCall` path (other peers retain video-capable calls). Its start invite
carries `return_addr` (base64 serialized daemon `EndpointAddr`) so the holder
can dial the phone's advertised addresses, and the holder marks its return leg
with `return=1`. It also carries the per-contact `stt=`/`tts=` catalog
selection, `stt_side=client`/`tts_side=client` overrides for a half the caller
runs on-device (per-contact hybrid), and an optional `context_b64=` caller
context, which the holder folds into the agent's resolved pipeline (see
`docs/voice-agent.md`). The app ignores replayed return legs when
no outgoing call is active; startup recovery sends a versioned stop invite to
the holder.

The holder starts GPT-Live only after the return invite is acknowledged. It
opens a MoQ router for the outgoing audio broadcast, streams caller PCM16 mono
24 kHz, and sends `session.close` on hangup, waiting up to 15 seconds for
`session.closed` before dropping a stuck socket. GPT-Live handles listen/speak
turns over continuous input; the client does not run VAD or send a separate
commit event. Keep forwarding microphone audio continuously.

### Live transcripts and delegated artifacts

During a call the holder forwards GPT-Live's input and output transcripts to
the caller as `IDFON-CALL/1` message envelopes, so the chat view shows the
spoken turns as bubbles. Envelopes carry coalesced **snapshots** (the full text
so far for a `turn_id`), throttled to ~2.5/second; a turn starts on a speaker
switch or a >1.2 s pause, and `final: true` closes the bubble. Both apps upsert
by `turn_id` (append on first snapshot, replace the bubble thereafter) and
persist the raw envelope, so reload restores the same coalesced bubbles.

GPT-Live's Live API has no tools, so the holder starts the session with
`delegation: {type: "client"}`. On `session.delegation.created` the holder runs
the delegated request as a normal Eve turn through the bridge (the same
`turn.in` → `/reply` path a chat message uses), with the caller's identity as
the session address. The agent's reply — text plus any `IDFON-ARTIFACT/1`
envelope from `add_artifact` — is routed to the caller's thread mid-call, and
the envelope-stripped text is appended back to the session as
`session.commentary.append` (`delegation_id` pinned) so GPT-Live speaks the
result. The live instructions tell the model to keep spoken turns short and
delegate anything the caller should look at.

The iOS embedded daemon's event cursor must keep increasing after its 1,000
event retention limit. Otherwise, the holder's return invite is persisted but
isn't delivered to `ChatStore` after the saved cursor.

Mid-call dead air on the phone (track ending early, silent re-subscribe
behavior, pacing) is covered in `docs/troubleshooting.md` → "iOS live call
goes silent after the first reply". Low GPT-Live playback volume on iOS is
covered there too ("iOS live-call audio too quiet"): `.voiceChat` routes
through VoiceProcessingIO, whose output gain has no public API, so the phone
compensates with a soft-clipped makeup gain (`IDFON_PLAYBACK_GAIN_DB`, iOS
only).

### Sessions and context (design note)

Text and voice are two separate LM sessions with separate contexts, by
necessity of the Live API — not a missing feature:

- **Text** runs on the orchestrator model (`EVE_IDFON_MODEL`, default
  `openai/gpt-6-luna`) in a persistent Eve session keyed by peer id.
- **Voice** runs on `openai/gpt-live-1` in an ephemeral session per memo/call.
  Its input channel is audio only (`session.input_audio.append`); text exists
  only as output/derived data (`*_transcript.delta`) and one-way steering
  (`commentary/thinking/instructions.append`). There is no text-turn input, so
  a typed message cannot be a turn in a Live session.

The two meet only at the delegation boundary: `session.delegation.created`
fires a synthetic one-shot turn into the orchestrator (so tools like
`add_artifact` run), and the result is spoken back via `commentary.append`.
`IDFON-CALL/1` transcript bubbles in the chat are display only — they are not
added to the orchestrator's prompt. So after a text exchange and a call, the
voice model does not know what was texted, and the text model sees the call
only through that one delegation.

There is no single established standard for unifying this; the choice is
**which context owner wins**, with four common shapes:

1. **One owner, voice as I/O adapter.** The orchestrator owns context; every
   voice turn's transcript is appended to it and replies are spoken back. Most
   common with realtime APIs, and the smallest step from today's plumbing.
2. **Shared memory both write.** Two live sessions reading/writing one store
   (summaries/rolling transcript), synced at turn boundaries. Native for each
   model; risks staleness and double-writing.
3. **Mode handoff.** Hand the text context in as the Live session's initial
   instructions; summarize the call back into the text context at hangup.
   Session-bounded, no continuous sync.
4. **Text into the realtime session.** The cleanest, but unavailable here:
   APIs like OpenAI Realtime accept `conversation.item.create` text, making
   typed and spoken turns the same session. GPT-Live has no such channel,
   which is what forces the split.

Recommended direction if this is ever picked up: (1)/(3) — let the Eve
orchestrator own context and drive speech through commentary. The pieces
exist (`IDFON-CALL/1` transcripts, `delegation`, `commentary.append`); the
missing link is piping call transcripts into the orchestrator session rather
than only into the chat UI.

## Decision: fix the coupling before swapping transport or front-end (2026-10-01)

Status: **decision, #1 implemented** (2026-10-01). Reached while reviewing whether to move
the GPT-Live connection off WebSocket to WebRTC.

**The fault line is context ownership, not transport.** GPT-Live currently owns
a voice context while the Eve orchestrator owns the text context, and the two
are never reconciled. Delegation is *not* the defect — it is the intended
pattern: `idfon-harness.md` states a passthrough proxy suffices only for pure
conversation or <1 s read-only tools, and the agent loop exists precisely
because audio needs <500 ms while multi-step, durable, and HITL work does not
fit inside it. The missing link is the transcript→orchestrator hop named
above (design option 1/3), not the split itself.

**WebRTC verdict is contingent, not a clear no.** `omini-duplex-omni.md`
records OpenAI's guidance: WebRTC for browsers/mobile clients, WebSocket for
server-to-server. The holder is middle-tier server, so the current
`wss://ai-gateway.vercel.sh/v1/live/sessions` connection (`crates/idfon-voice-agent/src/gpt_live.rs`,
`agents/gpt-live-1/agent/tools/voice-reply.ts`) is the recommended transport
for this topology. WebRTC only becomes worthwhile if the client is routed
directly to the voice session (proxy-minted ephemeral token, the thin-proxy
pattern in `idfon-harness.md`) — which removes the holder from the media path
and with it the delegation/artifact/identity layer. Confirm whether the
gateway exposes any SDP/WebRTC endpoint before treating this as an option.

**Full-duplex is a category; GPT-Live-1 is one implementation.** The native
omni path is not dead — `omini-duplex-omni.md` documents a self-hosted Moshi +
local controller LM pattern (inner-monologue text stream as the bridge) that
directly implements "full-duplex voice front-end + local LM doing agentic
chores". Its costs are recorded there too: resource contention, latency
calibration (a slow controller needs barge-in/context-cancel), codec fidelity
(Mimi ~1.1 kbps, the "waterlogged" sound), and the same semantic-continuity
problem. Cascade trades those for rebuilding turn-taking (VAD, partial STT,
soft-abort, backchannel filter, semantic abort, AEC, spoken-vs-heard sync).

Decision:

1. **Couple first.** Pipe `IDFON-CALL/1` transcripts into the orchestrator
   session (design option 1/3). Every voice front-end is degraded until this
   exists, and it is required by both the cascade and native branches.
   **Implemented as P0** (#18): the holder buffers call transcripts + a hangup
   summary, and the `eve-idfon` extension drains them into the session as a
   user-role dynamic instruction at the next turn boundary — recording never
   triggers a turn. See `voice-side-channel.md` §P0 implementation.
2. **Voice is a channel capability, not an agent feature.** `voice_reply` is a
   per-agent tool today (`agents/gpt-live-1/agent/tools/voice-reply.ts`);
   the holder already owns the duplex transport, transcripts, and delegation.
   Expose `speak(text)` / `present(artifact)` from the channel so agents stay
   audio-agnostic.
3. **Front-end resolved to cascade STT + TTS.** With the coupling fixed, the
   voice side-channel is a shared service that renders agent text and returns
   user transcripts; its engine is STT + TTS behind the text boundary. This is
   chosen over a full-duplex model because the side-channel exists to serve
   *other agents'* content: cascade gives verbatim rendering, multi-voice
   selection, streaming partial transcripts, deterministic text logging, and a
   single context owner. Full-duplex models add native barge-in/backchannel,
   which is conversational polish, not a structural need — and the
   `speak(text, voice)` signature itself requires a multi-voice backend a
   single-voice realtime model cannot provide. GPT-Live-1 was adopted as a
   familiar/new model, not because duplex is load-bearing; full-duplex is
   demoted to an optional experiment judged only against the text boundary.
   A viral-trend voice belongs in **voice selection** (a TTS voice library),
   not in the transport/architecture.

The answer changes if: the product needs realtime conversational UX (a phone
call rather than spoken notifications/answers), or the gateway offers WebRTC
and client-direct realtime becomes viable. Because the boundary is text, that
swap happens inside the voice service with no change to any agent's contract —
which is the point of fixing the coupling first. Call latency should be
measured before blaming the WS hop rather than the phone→holder MoQ leg.

Follow-on: [`voice-side-channel.md`](voice-side-channel.md) turns this decision
into a service plan — requirements, STT/TTS candidate evaluation, and phasing.

## Known gaps

- Daemon-side network fetch of holder-held blobs returned `PeerOffline` when
  the fetch relied on pkarr alone. It now seeds the ticket's own addresses
  through `MemoryLookup` before downloading
  (`crates/idfon-daemon/src/blob.rs`); still needs a live holder+daemon e2e to
  confirm, since the existing e2e reads the holder's store directly.
- The first turn after a cold holder start can lose attachment staging
  (fetch races the holder connection); the e2e retries with a fresh
  recording, and the serve script's long-lived holder avoids it in practice.
- Blob tickets embed the holder's blob-provider endpoint, which is bound
  fresh on each holder start (`idfon_daemon::blob::put`), so a ticket issued
  before a holder restart can no longer be fetched (`PeerOffline`). Fine while
  the holder keeps running; a persisted provider identity would fix restarts.
- `IDFON-FILE/1` attachments are acknowledged but not interpreted.
- Live-call transcript turn boundaries are heuristic (speaker switch or a
  1.2 s gap); a long mid-turn pause splits one spoken turn into two bubbles.
- The voice-memo `voice_reply` path also uses client delegation but answers via
  `generateText` directly, so it does not produce artifacts; only the live-call
  path routes delegation through the Eve agent.
