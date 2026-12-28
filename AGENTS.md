# Agent notes: idfon-sdk

## Documentation

Start at **`docs/README.md`** (the index) and read only the entries relevant to
the task. Do not bulk-read `docs/`. If you add or materially change a doc,
update the index.

## Layout

- `crates/`: idfon-cli (the `idfon` binary; `idfon mcp server` serves its
  commands as MCP tools), eve-idfon (the Eve holder), idfon-voice-agent (the
  `eve-idfon-voice` runner), idfon-live-media, idfon-radio. They depend on idfon-core crates by path
  (`../idfon-core/crates/...`).
- `cli/`: the npm packaging (`idfon` shim + per-platform packages);
  `scripts/build-cli.sh` fills them.
- `integrations/`: the eve-idfon extension (bridge client, envelopes, outbox,
  tools) and eve-idfon-voice. `agents/`: the Eve agents; `agents/README.md`
  says how to add one.
- `skills/idfon/SKILL.md`: the CLI skill; `tools/cli-eval/`: the agent eval.
- `scripts/`: end-to-end tests (`test-cli.sh`, `test-e2e.sh`, `eve-*-e2e.sh`,
  …), agent serving (`agent.sh`, `live-voice-serve.sh`), CLI packaging.

## idfon-core

idfon-sdk is developed as a directory of a private repository, beside
idfon-core, and published from there to the public `idfon-sdk` repo one
commit at a time. A commit that touches this directory touches nothing
outside it, and its message is public: a change that needs core too is two
commits.

It builds the idfon-core beside it (default `../idfon-core`, or
`IDFON_CORE`). Scripts source `scripts/lib/core.sh`, which sets `$core`,
`$core_target` (the shared target dir) and `core_cargo` (cargo inside core).
Use `core_cargo build -p idfond` / `-p iroh-c-ffi`; `cargo build -p idfon-cli`
for the crates here. A core change that breaks the SDK is fixed in core.

## Security invariants

From the security review of 2026-11-26 (the private repo's
`docs/security-review-2026-11-26.md`). Peer text (messages, names, cards,
fetched pages) reaches models through every agent and tool here, so treat any
model-chosen value as attacker-chosen.

- **AI tools are an approved list.** `idfon mcp server` offers the commands in
  `TOOLS` (`crates/idfon-cli/src/mcp_server.rs`) and nothing else, so a new
  command is no tool until it is added there. Add one only if a
  prompt-injected model may run it: it reads, or it speaks to people who are
  contacts already. Never one that changes who may reach the user or whom a
  name reaches (contacts, devices, requests, blocks, groups, grants, tickets,
  invites), reconfigures the daemon, writes to a caller-chosen path or sends
  stored tokens: `rpc mcp.configure` with a grant of `mcp.transport` once
  handed a peer `sh -c`, and `peer add` then `send` sent anything to anyone. A
  new *flag* on a listed command is offered at once: ask the same of it. Tests:
  `every_command_is_a_tool_or_left_out_on_purpose` (fails until a new command
  is in one of its two lists), `a_new_command_is_not_a_tool`,
  `tools_cannot_change_who_may_reach_you`; never move a name between their
  lists to make a test pass.
- **A tool call reaches files only through `mcp_files`.** `idfon mcp server`
  shares files from one folder (`mcp.files_dir`) and asks the user's phone
  about any other; it saves only in that folder, never over a file; `publish`
  always asks and takes no `url` or `token`. Give every new file argument a
  rule in `FILE_ARGS` (`crates/idfon-cli/src/mcp_files.rs`). The approver is a
  contact id read at start, never a name a tool call can reassign. Tests:
  `every_file_argument_has_a_rule`, `any_other_file_needs_an_allow`,
  `links_and_dots_do_not_hide_an_outside_file`,
  `saves_anywhere_else_are_refused_and_never_asked_about`,
  `without_an_approver_by_id_the_answer_is_no`,
  `publish_cannot_choose_the_server_or_token`, and end to end
  `scripts/mcp-server-e2e.sh`.
- **Agent tools take no host paths or free-form command lines from the model.**
  Map model choices onto operator-owned values (an id from a list, a file
  under the instance's content dir); a model-chosen path or URL is a file read
  or SSRF for whoever messages the agent. A URL somebody else chose is fetched
  through `scripts/lib/public-fetch.mjs` (public addresses only, checked on
  each connection), never by ffmpeg, which reads local files of plain audio
  formats only; words go to a program on stdin; `publish-live` reads only
  `<home>/live`; the bench writes only to `IDFON_BENCH_PEERS`. Tests:
  `agents/radio-world/test/`, `agents/bench/test/`,
  `live_publish_reads_only_the_live_folder`.
- **Every agent sets `defaultTools: false`.** Eve's bash runs curl with the
  host's loopback and LAN in reach. Add back only the tool an agent needs, as
  a file in its `agent/tools/`. Test: `no agent carries Eve's default tools`
  (`integrations/eve-idfon/test/security.test.ts`).
- **An Eve session belongs to the signed sender.** `conversation` is the
  sender's text, so `sessionAddress` puts it under the sender's own peer id; a
  session is shared only for a group both the sender and the agent are in (the
  holder's `room` flag), and a reply goes to another peer only as a member of
  it. Tests: `a conversation the sender names never opens another peer's
  session`, `only_a_group_state_makes_a_sender_a_member`,
  `a_reply_reaches_others_only_as_room_members`, `scripts/eve-room-e2e.sh`.
- **Who is in a group is the merged state, and it is the gate.** The holder
  keeps its copy of each group with idfon-core's `GroupState` and merges what
  members send (`crates/eve-idfon/src/rooms.rs`); it never overwrites a copy,
  and nothing else decides membership. Every message in a group passes
  `RoomRegistry::judge` before anything reads it: someone who is out is refused
  for good (and told so), someone not named for now (and told nothing: the id is
  in every link to the group), and their states count for nothing. Being
  added takes the holder's ticket; a member's change does not. A state goes only
  to the endpoint the sender's message came from, never to an address a state
  names, at most once a minute per sender and group and never twice for the same
  two copies. What a sender can grow is bounded per sender, so nobody pushes out
  someone else's group. Tests:
  `two_changes_at_once_end_the_same_in_either_order`,
  `someone_taken_out_is_refused_for_good_and_an_old_state_does_not_put_them_back`,
  `someone_not_named_may_try_again_and_learns_nothing`,
  `the_agent_taken_out_stays_out_until_it_is_added_again`,
  `a_group_the_holder_has_not_heard_of_is_asked_for_only_of_someone_it_admits`,
  `copies_that_differ_are_answered_once_a_minute_and_never_twice_for_the_same_two`,
  `what_a_sender_can_grow_is_bounded`,
  `someone_out_of_a_group_never_reaches_the_agent_in_it`.
- **A turn that waits for an approval keeps its asker.** The holder forgets who
  asked only when the turn is over (`ends_turn`), not at
  `authorization.required`, or the answer after Approve or Deny goes nowhere.
  Tests: `a_turn_waiting_for_approval_keeps_its_asker`,
  `scripts/eve-hitl-e2e.sh`.
- **Only tools send `IDFON-*` envelopes.** The apps cut a reply at such a
  header anywhere, so model text goes through `escapeEnvelopes`
  (`escape_envelopes` in the holder's chat backend) before a tool's envelopes
  are added. Tests: `model text cannot carry an envelope`,
  `model_text_cannot_carry_an_envelope`.
- **A card is bound, limited and expires.** `card_spec`: one 64-hex subject,
  `message.receive` plus at most `agent.receive`, 180 days; the `issue-card`
  tool answers only a turn that holds `agent.receive` (the agency), and an
  introduction's reply counts only from the peer it was asked of. Tests:
  `a_card_is_bound_limited_and_expires`, `a card is minted only for a turn
  that holds agent.receive`, `an_intro_reply_is_consumed_and_acked_not_forwarded`.
- **One sender cannot stall or fail the others.** The holder fetches
  attachments off its main loop, `MAX_BLOB_FETCHES` at a time, and only up to
  `MAX_BLOB_FETCH_BYTES`; an error frame fails only the request it names;
  senders without a card of their own share one turn budget. Tests:
  `an_oversized_attachment_is_refused_before_it_is_downloaded`,
  `a_holder_error_fails_only_the_request_it_names`,
  `strangers_share_one_turn_budget`.
- **A voice agent's call belongs to its caller.** The agent runs one call
  per caller, side by side, keyed by the signed sender peer id (never a field
  in the text). Every contact who may call an agent can send `IDFON-LIVE/1`
  controls; a stop or caller text only reaches the sender's own call, and a
  stop naming another call id is ignored (`CallHandle`,
  `stop_call` in `crates/idfon-voice-agent/src/lib.rs`). Before, the agent
  had one call slot: any contact could hang up someone else's call, put words
  into it, or end it by calling. Tests:
  `another_contact_cannot_stop_or_speak_into_the_call`,
  `calls_from_different_contacts_run_side_by_side`,
  `the_caller_stops_the_call_but_not_with_a_stale_id`.
- **A sender's id names its own contact first.** A contact's endpoints are what
  its device set says, and a set can name someone else's id. The CLI matches a
  message to a contact only through `ux::peer_matches` and `ux::sender_name`
  (`crates/idfon-cli/src/ux.rs`): an id that is a contact's own is that
  contact's alone, for names, `--from`, `--wait`, card answers and approvals.
  Test: `a_senders_id_is_its_own_contacts_whatever_others_claim`.
- **Agent call media follows idfon-core's call invariants.** Every iroh
  endpoint an agent binds comes from `idfon_core::relay::endpoint_builder()`
  (hybrid post-quantum key exchange plus idfon's relay config): in
  idfon-live-media that is `bind_call_endpoint()`, never iroh-live's
  `EndpointConfig`, whose preset picks `ring` (X25519 only). The return leg is
  published with `publish_call()`: `Audience::Peers` holding the caller's media
  endpoint, under a random name; never `LiveLayout::publish`, which offers it
  to every peer. Tests: `call_endpoints_negotiate_hybrid_post_quantum`,
  `only_the_caller_can_subscribe_to_the_agent_call`.
- **The holder's TLS clients prefer hybrid post-quantum key exchange.**
  `eve_idfon::run` (the holder and the voice-agent runner) installs
  `idfon_core::tls::install_process_default()` before anything else, so the
  websockets and HTTPS to speech and LLM providers, which carry call audio
  and transcripts, offer X25519MLKEM768 first. Never install `ring` as the
  rustls provider (it has no ML-KEM). Test (idfon-core):
  `the_process_default_prefers_hybrid`.
- **What one contact sends holds up or ends nobody else.** Sends to a peer run
  in that peer's own queue, off the holder's frame loop
  (`crates/eve-idfon/src/lanes.rs`); envelopes that say nothing to an agent
  (group states, keys, settings) are never a turn; every wait on a speech provider
  ends; the MCP server's input and output are bounded. A new parser of what a
  contact or the model writes joins the seeded stress tests. Tests:
  `a_peer_out_of_reach_holds_up_only_their_own_sends`,
  `the_agent_hears_it_joined_a_group_not_every_change_to_it`,
  `a_phone_that_does_not_take_its_transcripts_is_still_heard`,
  `a_huge_output_is_cut_between_characters`, `stress_what_a_contact_writes`.
- **The CLI prints a contact's text without control characters.** Use
  `ux::peer_text` for one line and `ux::reply_text` for a whole reply. Test:
  `a_reply_keeps_its_lines_and_loses_its_escapes`.
- **Keys and secrets.** Generate keys and secrets with `openssl rand` under
  `umask 077` and keep the files 0600; never `$RANDOM` (eleven holder keys
  made that way were brute-forceable). Pass secrets by environment or file,
  never on a command line (`ps` shows it to every local user), and never fall
  back to a default secret.

## Agent pairing

Read this before pairing, renaming, rekeying or retiring an agent.
`docs/live-voice.md` ("Pairing the Apple apps") has the manual steps.

- **Use the scripts.** `pnpm agent:pair <name...|all> [--drop NAME]...` pairs
  running agents with the mac app and one iPhone; `pnpm agent:rekey
  <name...|weak>` rotates identity keys (stop, move `holder.key` aside, start,
  wait, pair). `scripts/agent-keys.sh` holds what they learned:
  - mac: the contact goes into the daemon on `/tmp/idfon/idfond.sock`
    (replacing one of the same name); the script never talks to a socket
    nobody listens on, since the CLI would spawn a blank daemon there. The
    holder ticket goes in `defaults com.idfon.mac idfon.capabilityTickets`.
  - iPhone: all contacts in one launch (`-unpair`/`-pair`, then `-pair-exit`),
    then **one launch per ticket**: the app reads only the first
    `-pair-ticket`. The phone must be unlocked (`Locked` launch errors).
  - monitor: the apps keep the diagnostics monitor **by id**
    (`idfon.diag.peer`), so a rekeyed monitor is re-set with `-diagpeer`.
- **Which iPhone.** `IPHONE_NAME` (or `IPHONE_UDID`) in the gitignored `.env`
  names the owner's phone. Other phones paired with this Mac belong to test
  users, who install TestFlight builds; never pair agents to them unless the
  owner asks.
- **Names.** A contact is named by its home's `pairing.txt` (`--name`, from
  `EVE_CONTACT_NAME`, else the instance). When a name changes, or an agent is
  retired, pass the old name with `--drop` so no stale contact stays behind.
- **A new key is a new endpoint id.** Every holder of the old card must re-add
  it (the scripts cover the mac and one iPhone). Rekey the agency first: the
  others admit its peer id and register with it at start.
- **Homes** (`~/.idfon/<instance>`) come from two launchers: `pnpm agent`
  (the agents in `agents/` and the agency's roster runs in
  `agents/agency/roster.json`) and radio stations (`scripts/radio-serve.sh
  <instance>`). A saved profile (`instance.env`) in a home overrides the
  launcher's settings. `pnpm agent:pair`/`rekey` cover the agents, not the
  roster runs (the agency introduces those). A home with no `holder.key` mints a
  strong one at its next start. Retired homes move to `~/.idfon/retired/`.

## Checks

- Rust: `cargo check --workspace --all-targets`; `cargo test -p <crate>`;
  `pnpm lint` (`cargo fmt --check`, then `cargo clippy --workspace
  --all-targets -- -D warnings`; keep it clean). CI runs `pnpm lint` in the
  public repo, after a commit is published there
  (`.github/workflows/lint.yml`), so run it before merging.
- Carried state (statics, singleton fields, module-level state) needs a `carried-state: scope=…, ends=…`
  comment (idfon-core `docs/carried-state.md`); `pnpm lint` and CI run its check (`pnpm carried-state`).
- Run `pnpm fmt` (rustfmt, `rustfmt.toml`, 120 columns) before every commit
  that touches Rust; `pnpm lint` checks it. Bulk reformat commits go in
  `.git-blame-ignore-revs`; run `git config blame.ignoreRevsFile
  .git-blame-ignore-revs` once per checkout. Logs from builds before c66892b
  carry the old line numbers: read them against the build's own rev.
  Never `cargo fmt --all` here: it also rewrites idfon-core's crates through
  the path deps.
- CLI end to end: `scripts/test-cli.sh`. Eve: the `scripts/eve-*-e2e.sh`
  scripts (mock models, no keys needed). What a script starts after
  `idfon_local_relay` listens on 127.0.0.1 only, so macOS doesn't ask about
  each new build; `fanout-e2e.sh` needs mDNS and is the exception.
- TypeScript: `npm test` in `integrations/eve-idfon` and in `agents/llm`
  (model switching).
- Scripts nothing else runs; run the one that covers what you change:
  - `scripts/mcp-server-e2e.sh`: `idfon mcp server` over stdio (discover,
    tools generated from the CLI, `put`, the file limits with a phone that
    allows and denies, a grant-gated `send`, `initialize`).
  - `scripts/mcp-daemon-e2e.sh`: the daemon MCP relay (`idfon mcp listen --to`
    to a peer daemon's MCP command), gated by `mcp.transport` both ways.
  - `scripts/mcp-ticket-e2e.sh`: a daemon adds an `idfon-mcp` contact ticket
    offline (cached `server/discover`), then discovers it live through the
    relay.
  - The bridge-only `idfon/mcp/1` test (`idfon-mcp serve`/`connect`, no
    daemon) is idfon-core's `scripts/mcp-e2e.sh`.
  - `scripts/group-e2e.sh`: a group on four daemons: changes at once, someone
    taken out while off, a block, a private name that stays private.
  - `scripts/room-e2e.sh`: one `room send` reaches two members under one
    conversation (runs `pnpm cli build` first).
  - `scripts/video-e2e.sh`: live H.264 between two daemons, broadcast and
    1:1 call, checked with ffprobe (needs ffmpeg). `scripts/stream-e2e.sh`
    is the audio twin.
  - `node scripts/radio-menu-check.mjs`: the radio-world station menu (OPML
    parse, `show=` paths, the `radio-menu` tool's json-render spec).
  - `scripts/test-pidfile.sh`: `scripts/lib/pidfile.sh`, the pid-file checks
    the serve scripts and `agent.sh` use (a stale file never kills a
    stranger or blocks a start).
  - `node --test integrations/eve-idfon-voice/test/`: the voice toolkit and
    `live-relay.mjs` (`live-relay.test.ts` runs two calls through one relay
    process against a mock bridge).
- Serving agents (`pnpm agent`, `scripts/live-voice-serve.sh`): read "Serving
  agents: what must hold" in `docs/live-voice.md` before changing them or
  debugging a start. Keys come from the gitignored `idfon-sdk/.env`; don't
  search shell profiles or secrets files for them.


- **Verify before retrying.** For network, device, or model checks, keep the returned operation ID and inspect that operation and its events before sending again. Reusing an idempotency key returns the existing operation; it does not re-run it. A new key creates a new request and may create another model turn.
- **MAST repeat/contradiction warning.** Stop and reconcile the latest tool result with the current process/config state before taking another action. Do not repeat the last command; state what evidence changed or switch to a read-only check.

- Rebuild scope: `docs/build.md` maps a change to the subprojects that must be
  rebuilt. When you change something shared, say which subprojects to rebuild.
- **Debugging calls/wakes/push: ask, don't grep.** Before any device-log
  archaeology (`devicectl` pulls, sysdiagnose, timestamp reconstruction), query
  the diagnostics the apps already report: `wake.trace` (one call's timeline:
  registration → ring → push → report → answer → media) and `diag.tail` via
  `idfon-mcp`; raw views at `<data-dir>/diag/`; edge health at `/_push/health`.
  See `docs/mcp-control.md` + `docs/diag.md`. (2026-11-10: hours were lost
  reconstructing from USB logs what the app was already reporting.)
- **No identifiers in public artifacts.** This directory is public, commit
  messages included, as is idfon-core; the apps, idfon-edge, idfon-site, the
  product docs and the archive are private. Keep APNs key ids, push tokens,
  peer/endpoint ids, call UUIDs, droplet IPs and SSH key names out of
  commits, issues and docs. Use placeholders
  (`<key-id>`, `<peer>`) and local files (`~/.idfon/edge.apns.keyid`).
- **Privacy posture lives in `README.md` ("Privacy").** Keep any new surface
  consistent with it: content end-to-end between the parties, the edge holds
  wake tokens + brief invites only, APNs payloads are identifiers-only,
  diagnostics are markers to a user-configured monitor, and control surfaces
  are tier-approved over iroh. If a change would add a new party to the table,
  update that table first.