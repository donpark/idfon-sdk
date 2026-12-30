# idfon-sdk

What developers use to build on Idfon:
the `idfon` CLI (and its npm packages), the MCP server, the Eve integration and
agents, the voice-agent runner, and the end-to-end tests that drive the daemon
through the CLI.

> **Status:** version 1.0.0. The `idfon` CLI is
> [on npm](https://www.npmjs.com/package/idfon); the iPhone and Android apps are
> coming soon ([idfon.com](https://idfon.com)). The Eve packages and the agents
> aren't on npm yet: build them from this repo.

## The idfon repositories

This repo is published from a private repository, one commit at a time. Pull
requests can't be merged here: open an issue instead.

| Repo | What it holds |
| --- | --- |
| [idfon-core](https://github.com/donpark/idfon-core) | protocol, identity, transport, media, the daemon (`idfond`), the C ABI the apps link, and the Swift packages the Apple apps use |
| [idfon-sdk](https://github.com/donpark/idfon-sdk) | the `idfon` CLI, the MCP server, the Eve integration and agents, the voice-agent runner, and the end-to-end tests |

The iPhone, Android and macOS apps and the `idfon.net` edge server are private.

To build, clone the two side by side (for example in `~/dev`). idfon-sdk
builds idfon-core from `../idfon-core`; set `IDFON_CORE` to use another
checkout.

## Building

```sh
# idfon-core checked out beside this repo (or IDFON_CORE=/path/to/idfon-core)
cargo check --workspace --all-targets
scripts/test-cli.sh        # builds core's idfond + dylib and this repo's CLI
pnpm install && pnpm build
```

Both cargo workspaces build into `../idfon-core/target` (see
`.cargo/config.toml`), so `idfon`, `idfond` and `libiroh_c_ffi` land side by
side; the CLI starts the daemon from its own directory.

## CLI installation

The npm package includes prebuilt binaries for macOS (arm64, x64) and Linux
(x64, arm64). The launcher requires Node.js 18 or later.

```sh
npm install --global idfon
idfon config set relay.urls idfon   # once: idfon's relays, your own relay's URL, or none
idfon status
```

There is no default relay: until one is set, the daemon doesn't start. See
[relay-config.md](https://github.com/donpark/idfon-core/blob/main/docs/relay-config.md).

Windows is not supported yet. To build from source, install Rust, check out
idfon-core beside this repo and run:

```sh
scripts/build-cli.sh
```

The binaries land in `cli/idfon-<os>-<arch>/bin`; `node cli/idfon/bin/idfon.js`
runs them.

## Daemon

`idfon` is a client for `idfond`, which owns the iroh endpoint and persistent
local state. The CLI starts `idfond` when needed and connects to it through a
Unix socket. By default the socket is `/tmp/idfon/idfond.sock`.

An automatically started daemon exits after its idle timeout. Use
`--keep-alive` to disable that behavior, or run `idfon shutdown` to stop it.
The daemon is also used by the native clients, so the CLI and an app can share
an identity and peer state.

## CLI

Run `idfon --help` for the complete command list. Common commands:

```sh
# Inspect and manage local state
idfon status
idfon identity list            # one you; contacts get tags instead
idfon tag add bob Work         # tags decide what contacts see (presence, photo)
idfon card send bob "Lunch?" --action yes=Yes --action no=No --wait   # buttons; prints the answer
idfon peer list
idfon peer add bob.vcf --name bob   # a card (`idfon contact export`), an idfon://add link or a ticket

# Store data and retrieve it by ticket
idfon put recording.wav > ticket.txt
idfon get "$(cat ticket.txt)" -o copy.wav

# Send text or a signaled file to a peer
idfon send bob "hello"                  # queued; `idfon operation wait OP` for delivery
idfon send bob "my notes" --file notes.pdf
idfon recv -o notes.pdf

# Publish or record live audio
idfon live publish audio.wav --loop > live-ticket.txt
idfon live watch "$(cat live-ticket.txt)" -o capture.wav

# A session-scoped 1:1 call
idfon call bob --file audio.wav
idfon answer -o reply.wav
```

`put` stores data and prints a `BlobTicket`. `get` fetches a blob ticket to
stdout or a file. The CLI chunks transfers and the daemon stores them. The
data does not go through the chat message path.

`send PEER --file` stores a blob and sends its ticket as a peer message, then
the text if you gave one. `recv` takes the oldest such message of the last 2
minutes that it hasn't saved yet, or waits for one, then fetches the blob.
Text and file delivery
require the relevant local capability grants. See
[CLI data transfer](docs/cli-data.md) for pairing and transfer details.

`live publish` broadcasts a file and prints an `ilv1:` ticket; it returns and
the daemon keeps broadcasting until `idfon live stop ID` (`live list` shows
them). `live watch TICKET` records a broadcast. `call PEER` opens a
session-scoped 1:1 stream instead, and `answer` takes it. The CLI supports
file sources. The native clients provide microphone capture, not this
command. `live publish --video` broadcasts video.

With `--json`, every command prints one JSON envelope on stdout, errors
included: `{"ok": true, "result": …}` or `{"ok": false, "error": {"code",
"message", "next"}}` with a non-zero exit. `inbox -f` and `events --follow`
print one JSON object per line.

Useful operational commands:

```sh
idfon events --follow
idfon wait --type message.received --timeout 60s
idfon operation wait <operation-id>   # fails if the message wasn't delivered
idfon access check bob message.receive
idfon mcp listen --to <peer>
idfon shutdown
```

Someone who adds you without being your contact, or whom you know only from a
group, reaches you as a **contact request**: their plain-text messages are held (capped) and nothing is accepted
automatically. `idfon request list` shows them, `idfon request accept REQ
[--name N] [--conversation ROOM]` adds the sender and delivers the held
messages as ordinary `message.received` events, and `idfon request decline REQ
[--block]` drops them. See "Contact requests" in idfon-core's
`docs/protocol.md`.

Use `--json` for response envelopes intended for scripts. `--socket`,
`--identity`, and `--keep-alive` are global options.

## MCP transport

Idfon includes an MCP transport bridge. It carries MCP stdio traffic over the
`idfon/mcp/1` iroh protocol. It does not implement MCP semantics.

```sh
# On the MCP-server side
idfon-mcp serve --command '<local-mcp-server>'

# On the client side
idfon-mcp connect --peer '<peer-ticket>'
```

`idfon-mcp --help` shows the exact bridge options. The daemon also has
`idfon mcp listen` and `idfon mcp configure` commands for daemon-backed
connections. This area is experimental. See
[MCP transport](https://github.com/donpark/idfon-core/blob/main/docs/mcp-transport.md).

To give an agent idfon itself as tools, run `idfon mcp server` (stdio). It
offers the CLI commands on a fixed list (`card send` is `card_send`): those
that read, and those that send to people who are your contacts already.
Commands that change who can reach you (contacts, requests, blocks, groups,
access, invites) or idfon's settings are not tools; you run them in a
terminal. The skill (`idfon skill`) is the server's instructions:

```json
{ "mcpServers": { "idfon": { "command": "idfon", "args": ["mcp", "server"] } } }
```

The agent works with files in one folder, `~/idfon-files`. Sending or sharing
any other file, and publishing anything, waits for your Allow on your phone;
saving anywhere else, or over a file, is refused. Say which contact is your
phone once, in a terminal, then restart the server:

```sh
idfon config set ask.peer PEER                  # the idfon app on your phone
idfon config set mcp.files_dir /path/to/folder  # optional: another folder
```

These limits cover the server's tools. An agent that can run commands in your
terminal can also run `idfon` there, without them.

## Eve extension and agents

Build the `eve-idfon` extension and the agents under `agents/` separately from
the native clients. `pnpm eve` builds the extension first, then every
installed agent:

```sh
pnpm eve build      # eve-idfon + all agents
pnpm eve clean      # remove dist/.output everywhere
```

Use `pnpm agent` to manage agents. Keys such as `AI_GATEWAY_API_KEY` go in the
gitignored `idfon-sdk/.env`, which the scripts load. If `restart all` leaves an
agent stopped, see "Serving agents: what must hold" in
[docs/live-voice.md](docs/live-voice.md).

```sh
pnpm agent build <name|all>     # eve build in agents/<name>
pnpm agent clean <name|all>
pnpm agent start <name|all>     # any agents/<name>/agent/agent.ts
pnpm agent restart <name|all>   # stop then start
pnpm agent stop <name|all>
pnpm agent list
```

The agents under `agents/` are:

| Agent | What it is |
| --- | --- |
| `gpt-live-1` | GPT-Live full-duplex voice agent (audio/video calls, artifacts) |
| `llm` | text-only agent reached by voice. The model is per-instance, so one agent can back several contacts |
| `voice` | voice agent whose speech runs on the server; the voice backend carries the caller's turns to it |
| `agency` | go-between. It introduces registered agents (A2A card relay) and signs nothing |
| `radio-world`, `radio` | talk-radio station contacts; the apps play them as channels ([live radio](docs/live-radio.md)) |
| `feedback` | collects feedback from inside the app; deterministic, needs no model |
| `monitor` | files the apps' diagnostic reports |
| `bench` | measures relay paths and voice-turn latency |
| `chat-echo` | deterministic echo mock used by the e2e scripts and `eve-spike` |

See [live-voice agent](docs/live-voice.md),
[voice side channel](docs/voice-side-channel.md) (the `llm` agent and
multi-contact model selection), [agent agency](docs/agent-agency.md),
and [Eve ingress channel](docs/idfon-eve.md).

## Documentation

Start at [docs/README.md](docs/README.md). The CLI's agent skill is
[skills/idfon/SKILL.md](skills/idfon/SKILL.md); `tools/cli-eval` measures how
easily an agent uses the CLI from it.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
