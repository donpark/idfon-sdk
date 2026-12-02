# agent-agency: the bootstrap contact that introduces agents

Status: **implemented**. Registration, the A2A intro, holder-issued cards, and
the app-side accept are in place; the local stack was verified end-to-end (the
returned card is signed by the target, bound to the caller).

A caller needs a contact (a peer identity + capability ticket) before they can
talk to any agent — but to be introduced you already need a contact with
someone. The **agency** is the one contact you start with. It resolves a
request — "I want to talk to GPT-6-Luna" — into a card for an agent that serves
that model.

## The agency signs no cards

The agency is a **go-between**, not an issuer. Every card is signed by the
**target agent's own holder**; the agency only relays. Two cards, same
mechanism, different subject:

- **Registration card** — subject = the *agency*, so the agency can send
  the intro request. Issued when the target registers, with the
  `agent.receive` grant the A2A request needs.
- **Intro card** — subject = the *caller*, the card the user receives. Issued
  per request (never reused).

The only thing the agency signs is its **reply credential** — a ticket the
agency issues for the target so the target's reply is accepted (below).

## Intro flow

1. The caller messages **Agency** and asks for a model.
2. The agency's `request-invite` tool fetches the target's registration card
   from the provisioner (`POST /target`) and sends the target an A2A turn:
   `IDFON-CARD-REQUEST/1` with the caller's peer id + a `reply_to` id.
3. The target's agent calls the `issue-card` tool with `subject` and
   `replyTo`; its **holder mints a fresh ticket bound to the caller**, and the
   tool attaches `IDFON-CARD/1` (with `reply_to`) to the target's reply.
4. The target's reply (a short sentence plus the card) reaches the agency's
   holder, whose bridge matches the pending `reply_to` and hands the reply back to
   the tool, in the *same turn* the caller is waiting on. The tool finds the
   card by its header.
5. The agency's tool wraps it as `IDFON-INVITE/1` and attaches it to the
   reply to the caller, who
   only ever needed the Agency contact.

Because step 4 is synchronous within the caller's turn, no agency→caller
forwarding is needed.

## What a card is

Becoming a contact is three operations (see `scripts/pair-apple-channels.sh`):

1. `peer add` the holder's endpoint address — the *contact ticket*.
2. store a capability ticket holder-signed with **subject = the caller's
   endpoint id** — authorizes caller → holder sends.
3. `access allow <holder> message.send/message.receive` on the caller's daemon
   — lets the holder's replies reach the caller.

(1) and (2) travel in the envelope; (3) happens on the caller's device, so the
app expands the invite on accept.

```
IDFON-INVITE/1
name=GPT-6-Luna
model=openai/gpt-6-luna
expires_at=<epoch seconds>
contact={"id":"<holder-endpoint-id>","addrs":[...]}
ticket={"issuer":"<holder>","subject":"<caller-endpoint-id>",...}
```

`expires_at` bounds the invite itself; the capability ticket stays long-lived
because it is the contact's ongoing send credential.

## Registration (the target's act)

A target registers itself so the agency can introduce it. Starting it with
`AGENCY_URL` set makes the serve script:

1. wait for the provisioner while the agency is starting (up to 60 s; not at
   all when the agency is down),
2. ask the agency for a **reply credential** (`POST /reply-ticket`, answered
   `{"ticket": "<token>"}`): an agency-signed ticket for the target's holder
   (`agent.receive`), which the target loads with `--reply-ticket-file` so the
   A2A reply is accepted; the agency also admits the target on its
   allow-file at the same time. A target started while the agency is down
   gets none until it restarts, and
3. add the agency to the target's own `allowed-peers` (so it accepts the
   agency's A2A request), and
4. ask its own holder's bridge for a card bound to the agency (`POST /card`), then
   `POST` it to the provisioner's `/register`.

The provisioner never reads another agent's key; the reply credential is
signed with the agency's own key.

The provisioner keeps registrations in `~/.idfon/agency/registrations.json`
(0600), so restarting the agency keeps them. A registered target is
available (`/catalog`, `/target`) while its holder runs (`holder.pid` in its
home).

The targets are the roster runs (`roster.json`), and `pnpm agent` serves
them like agents:

```sh
pnpm agent start agency       # agency + provisioner
pnpm agent start gpt6luna     # a roster run: registers itself
pnpm agent restart all        # agents, then the roster runs that are set up
pnpm agent list               # agents, then a ROSTER table
```

A roster run with no home is set up by its first `pnpm agent start` (it
mints a key); `all` skips it until then. Each run is an instance of an agent
(`agent`, default `llm`). Its `model` is where a conversation starts: the llm
agent switches models per conversation when the caller asks
(`docs/voice-side-channel.md`, "Switching models"), so one run covers every
listed model. (GPT-6.1-Sol and Fable 5.1 were separate runs until
2026-12-02.)

## Pieces

```
agents/agency/
  roster.json                 # catalog names/models (availability = registered)
  agent/tools/request-invite.ts   # /target -> A2A card request -> IDFON-INVITE
  ...
scripts/agency-provisioner.mjs   # registry; mints agency reply credentials
scripts/agency-serve.sh          # starts the provisioner + agency agent
integrations/eve-idfon/
  extension/tools/issue-card.ts   # agent-facing card issuance
crates/eve-idfon              # bridge: POST /card, POST /send (await_reply);
                              # ticket.issue frame -> holder mints a card
```

Provisioner endpoints: `GET /catalog`, `POST /register {name,model,endpoint_addr,capability_ticket}`,
`POST /target {model}`, `POST /reply-ticket {peer_id}`. Env: `AGENCY_ROSTER`, `AGENCY_PORT` (18777,
loopback), `AGENCY_SECRET`, `IDFON_HOME`, `AGENCY_REGISTRATIONS`, `EVE_IDFON_VOICE`
(default: idfon-core's `target/release/eve-idfon-voice`). Self-check:
`node scripts/agency-provisioner.mjs --self-check`.

Target env: `AGENCY_URL` (enables registration + reply credential), `AGENCY_PEER`
(defaults to the agency's holder id). The holder exposes `ticket.issue` and
`--reply-ticket-file`; its bridge exposes `/card`. A target registers again
at every start.

## Enrollment (caller side)

- **Holder allow-list.** `eve-idfon serve --allow-file` reloads sender ids while
  running and unions them with `--allow`; the target admits the agency at
  registration.
- **App accept + trust gate.** Both native apps recognize `IDFON-INVITE/1` and
  enroll via `addChannel` + `CapabilityTickets.store`. Auto-enroll only when the
  **sender** is in the app-local `AutoEnroll` trust list and the invite is live;
  otherwise the app prompts (Add / Add and Always Trust / Ignore). Set trust
  from that prompt or `-trust-enroll <peer>`.

## Remaining

- **Trust UI**: a settings/context-menu toggle to view/revoke `AutoEnroll`
  issuers (today: prompt or automation flag only).
- **Caller policy**: the provisioner checks no caller on `/target`; anyone
  the agency's holder admits can ask for an introduction. (The old
  `AGENCY_ALLOW_CALLERS` list guarded only `/invite`, removed 2026-12-02.)
- **Dynamic roster**: arbitrary requested models still need per-request holder
  provisioning (port/key lifecycle), which the fixed catalog avoids.

See `docs/voice-side-channel.md` for the `llm` agent and per-instance model
selection, and `docs/idfon-eve.md` for the channel.
