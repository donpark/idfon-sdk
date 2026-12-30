# CLI & npm Distribution Architecture

`cli/` is the npm distribution of the `idfon` CLI: a thin JS launcher plus
per-platform packages containing prebuilt Rust binaries. The CLI's source is in
`crates/idfon-cli`; the daemon and the libraries under it are in idfon-core.

```text
crates/                        # this repo
└── idfon-cli/                 # `idfon` binary: clap noun-verb subcommands
                               #   (peer add, live stop, ...) → daemon methods
                               #   auto-spawns idfond next to itself;
                               #   daemon idles out when no clients (--keep-alive)

../idfon-core/crates/          # idfon-core
├── idfond/                    # the daemon: Unix-socket JSON IPC, iroh sessions
├── idfon-client/              # socket framing client (read_frame/write_frame)
├── idfon-protocol/            # shared request/response types
├── idfon-core/                # identity/keys/session core (ed25519 + iroh)
└── idfon-media/               # media pipeline

cli/                           # npm layout (pnpm workspace)
├── idfon/                     # `idfon` npm package
│   ├── package.json           # optionalDependencies → platform packages
│   └── bin/idfon.js           # launcher: picks idfon-<platform> by
│                              #   platform-arch, execs the binary; repo-layout
│                              #   fallback for uninstalled dev checkouts
└── idfon-<darwin-arm64|darwin-x64|linux-arm64|linux-x64>/
    └── bin/                   # idfon, idfond, libiroh_c_ffi.dylib/.so
                               #   (populated by scripts/build-cli.sh, gitignored)
```

```mermaid
flowchart TD
    U[user shell] --> L[cli/idfon/bin/idfon.js<br/>platform picker launcher]
    L --> P[idfon-darwin-arm64 etc.<br/>bin/idfon + bin/idfond + lib]
    P --> C[idfon CLI Rust binary<br/>clap subcommands]
    C -->|spawn if not running| D[idfond daemon<br/>sibling, idles out]
    C -->|Unix socket JSON IPC| D
    D --> IROH[iroh / moq]
```

Key facts:

- **CLI is a thin client**: `crates/idfon-cli` only parses args and maps them onto
  daemon methods; all networking lives in `idfond`. The CLI auto-starts `idfond`
  (located next to its own binary) which exits after an idle timeout when no
  clients remain. `IDFON_NO_AUTOSTART=1` turns that off (an error instead):
  `scripts/lib/core.sh` sets it, so a script polling its own daemon never
  races a second one onto the same data dir.
- **One daemon, many clients**: the mac app and the CLI share the default
  `/tmp/idfon/idfond.sock` and can talk to the same daemon.
- **No win32**: idfond IPC is a Unix socket (`std::os::unix`); Windows needs a
  named-pipe transport first (noted in `idfon.js`).
- **Contact vCards**: `idfon contact export [--peer REF] [--out F]` wraps a
  contact ticket (this identity's `contact.ticket`, or a saved peer's primary
  pair) in a vCard 3.0 card twice: `X-IDFON-TICKET` (ticket token) and
  `URL:idfon://add/<base64url>` (the deep link that survives an AirDrop
  round-trip through the Contacts app, which strips unknown X- properties but
  keeps standard `URL` fields). `idfon contact import [FILE|-]` adds every
  idfon card in a .vcf via `peer.add`, reading either slot (foreign cards are
  skipped). Codec: `crates/idfon-protocol/src/vcf.rs`.
- **Invites**: `idfon contact invite` prints a new invite to the
  identity's card for one person (`https://idfon.net/c/<slug>`, daemon
  `contact.link {invite}`; idfon-core `docs/protocol.md` "Swap tokens"): it
  works once, for 7 days, and whoever adds you from it is added back. `idfon
  peer add` takes a short link too: `contact.resolve` turns it into the
  `idfon://add/…` link behind it, and the add goes on as for that link
  (`https://idfon.net/go/add/…` works the same way). When the link carries a
  swap token (an invite, or an app's QR code), `peer add` passes it on,
  grants chat both ways (`message.send`, `message.receive`, as the apps do
  on every add), and sends "Hi, it's <name>. I just added you." (an outbox
  item), which adds you on their side. `scripts/invite-e2e.sh` checks it
  against a real edge and three daemons. `contact import` does the same for a .vcf whose card
  link carries one. Public Link (one permanent link to your card) is parked
  (idfon-home docs/one-way-cards.md).
- **Publish flow**: `scripts/build-cli.sh` populates `cli/idfon-*/bin/`,
  `scripts/publish-cli.sh` publishes from this machine. The usual way is CI: an
  `npm-v<version>` tag makes the CI workflow `cli.yml` build all four
  platforms and publish (a manual run only builds). The packages are `idfon` and
  `idfon-*`; see
  [npm-distribution.md](npm-distribution.md).

## For agents

The CLI is judged by how easily an agent uses it from the skill alone
(`tools/cli-eval/`). The pieces that serve agents:

- **The skill ships in the binary**: `idfon skill` prints
  `skills/idfon/SKILL.md` as built into this version (`include_str!`), so an
  installed CLI never disagrees with its guide.
- **`idfon mcp server`** speaks MCP over stdio (`2026-07-28`, and the older
  `initialize` handshake). The commands on its list (`TOOLS`) are tools,
  generated from the clap definitions (`card send` → `card_send`, flags →
  arguments); a new command is none until it is added. A call runs the same
  binary and returns its output. Peer text reaches the model through the
  tools, so any call may be a prompt injection: the list has what reads and
  what speaks to existing contacts. What changes who may reach the user
  (contacts, requests, blocks, groups, grants, tickets, invites) or the daemon
  (`rpc`, `config set`/`unset`, `provider`, `gateway`, `mcp …`, `shutdown`)
  stays terminal-only, and asking for it is an error that names the command
  the user can run. `--follow` is left out (it blocks). The skill is the
  server's instructions. Code:
  `crates/idfon-cli/src/mcp_server.rs`.
- **Files under `idfon mcp server`** (`crates/idfon-cli/src/mcp_files.rs`):
  tools get one folder, `mcp.files_dir` (default `~/idfon-files`; relative
  paths are in it, links and `..` are resolved before the check).

  | A tool wants to | In the folder | Anywhere else |
  | --- | --- | --- |
  | share a file (`send`, `put`, `call`, `live_publish`) | goes | asks |
  | save one (`get`, `recv`, `answer`, `live_watch`, `fetch`, `contact_export`) | on a new name only | refused |
  | `publish` | asks | asks |

  "Asks" is an `idfon ask` card to `ask.peer` with the real path, the size and
  the recipient: one Allow is for one call; deny, no answer in 2 minutes or no
  `ask.peer` is a no. The approver must be set by id (`config set ask.peer
  NAME` saves the id), because another contact can be given its name, and only
  an answer signed by that id counts. `publish` has no `url` or `token` here.
  `FILE_ARGS` holds each argument's rule; a new file argument without one
  fails `every_file_argument_has_a_rule`. An agent with a shell can run the CLI
  itself: these limits are for the server's tools only. (With `json: true` and
  no `out`, a save still goes to the CLI's own new temp file.)
- **A tool call ends with its client**: `notifications/cancelled`, or the end
  of the server's input, kills the call's `idfon` process, so a `card_wait` or
  an `answer` nobody waits for doesn't run on (and take the next answer or
  call). A cancelled call gets no response. An approval already on the phone
  stays there until it expires; its Allow then does nothing.
- **A send says what is known**: `send` and `card send` print `queued for bob
  (OP)`, since the daemon delivers from there, and `room send` names how many
  members it is queued for and who not. `operation wait OP` exits non-zero
  unless the message was delivered (`--json`: `error`, with the operation still
  under `result`); `--wait` ends at once when the message can't arrive, and
  tells `not delivered` from `delivered, but no reply`.
- **One run, one message**: every `send`, a file too, gets its own idempotency
  key; `--idempotency-key KEY` is the way to repeat a command without sending
  twice.
- **Errors name the next command**: an error prints once, `idfon: <error>`,
  then for daemon errors a `hint:` line (`hint_for` in `main.rs`); timeouts
  say how to keep waiting (`idfon card wait … --card ID`, `idfon inbox --from
  bob --new`).
- **`--json` is one envelope**: every command prints one JSON value on
  stdout in the daemon's `Response` shape, errors included (`ok: false`,
  `error.code`/`message`, the hint in `error.next`, non-zero exit). Results
  the CLI composes (`card send`, `ask`, `doctor`, `config`, `inbox`, …) use
  `id: "cli"` and the command as `operation`. `inbox -f` and `events
  --follow` stream one JSON object per line. Under `idfon mcp server` a
  `json: true` call returns only that envelope.
- **Every wait has a deadline**: `wait` (default 30s) and `operation wait`
  (default 60s) take `--timeout DURATION` and exit non-zero when it passes
  (`no contact.request within 30s`). The daemon holds one `event.wait` or
  `operation.wait` for at most 5 minutes, so the CLI waits in rounds. Durations read
  `30s`, `1m30s`, `500ms`, `2h`, `30d`, as `human_duration` prints them.
- **`inbox --new`** shows messages since the last `inbox --new`; the mark is a
  cursor in `<idfon home>/cli/`, per daemon socket, identity and `--from`.
- **`recv` and `card wait --card` give each file and answer once**: they look
  at what already arrived before they wait, and keep the ids of the events they
  handed out in `<idfon home>/cli/taken-*.events` (the newest 2,000).
- **A reader that goes away ends the command**: `idfon inbox | head -1` exits 0
  without a word.
- **A stale daemon restarts itself**: when the daemon the CLI autostarted
  (`IDFON_AUTOSTARTED=1`) reports that its code changed on disk
  (`daemon.status` `build.stale`, after a rebuild or an upgrade), the next
  command shuts it down and starts a fresh one, unless another client is
  connected or a broadcast runs. The mac app's daemon and a daemon a script
  started are never touched. It runs in its own process group, so Ctrl-C on the
  command that started it doesn't end it.
- **`idfon ask`** puts an Allow/Deny card (`kind: "ask"`) on a contact's phone
  and exits 0 only on Allow; deny, error or no answer within `--timeout`
  (default 5m) is non-zero. Only that contact's answer to that card counts.
  The card is durable; if it isn't delivered within 3 s (the phone is asleep),
  the daemon rings the contact's doorbell (`peer.doorbell`, the existing "New
  message" push), and the woken iPhone shows the ask as a lock-screen
  notification whose Allow (after Face ID) and Deny answer without opening the
  app. On timeout, a card the phone never got is called off (operation
  cancel); one it got is replaced by an expired card, which removes the
  notification. The decider is `--to PEER` or the `ask.peer`
  setting, and must be another identity (typically the idfon app on your
  phone, added as a contact of the identity the agent uses).

`idfon ask` makes the phone the approval channel for any agent tool. For
example, a Claude Code hook that holds risky shell commands for a tap:

```sh
#!/bin/sh
# .claude/hooks/ask-on-phone.sh (PreToolUse, matcher "Bash")
cmd=$(jq -r '.tool_input.command')
case "$cmd" in
  *"git push"*|*"rm -rf"*) ;;
  *) exit 0 ;;
esac
idfon ask "Run: $cmd" --timeout 2m >/dev/null 2>&1 && exit 0
echo "Denied on the phone, or no answer: do not run it." >&2
exit 2
```

```json
{ "hooks": { "PreToolUse": [ { "matcher": "Bash",
  "hooks": [ { "type": "command", "command": ".claude/hooks/ask-on-phone.sh" } ] } ] } }
```

The agent cannot answer for you (the answer must come from the decider's
identity), but an agent with shell access can also edit the hook: this guards
against slips, not against a hostile agent.
