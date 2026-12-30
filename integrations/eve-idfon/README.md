# eve-idfon

Eve ingress **channel** that makes an idfon peer a first-class Eve agent
contact. The caller authenticates with its idfon endpoint key instead of a
bearer token, and the agent needs no public endpoint, DNS name, or TLS cert.

A human idfon client and another agent reach the channel the same way: they
send `message.send` over iroh, the provider's endpoint holder verifies the
peer, and the turn lands in an Eve session with the peer as the principal.

## Requirements

- Node.js >= 24 (Eve's requirement)
- A holder binary for your platform. It will ship as an optional platform
  package (`eve-idfon-{darwin,linux}-{arm64,x64}`), resolved automatically;
  there is no Windows package (a Windows build of the holder is untested).
  For an unsupported platform or a self-built holder, pass `--holder-command`
  (or set `EVE_IDFON_HOLDER`) pointing at
  `cargo build --release -p eve-idfon` output from the
  [idfon-sdk workspace](https://github.com/donpark/idfon-sdk).

## Install

The packages aren't on npm yet. Until they are, use this one from a checkout of
[idfon-sdk](https://github.com/donpark/idfon-sdk) (idfon-core beside it), and
build the holder as above. With pnpm inside that workspace:

```sh
pnpm add eve-idfon --filter <your-eve-app>
```

## Use in an Eve app

```ts
// agent/extensions/idfon.ts
import idfon from "eve-idfon";

export default idfon({
  bridgeUrl: "http://127.0.0.1:18766",
  secret: process.env.IDFON_BRIDGE_SECRET!,
});
```

`bridgeUrl` must point at the holder's bridge routes (loopback only). The channel
handler requires the same `secret` on every request.

The `idfon__send`, `idfon__put`, `idfon__publish-live`, and
`idfon__stop-live` tools are available at `eve-idfon/tools`.

**Tools deliver; the model never writes envelopes.** `idfon__put`,
`idfon__publish-live`, `issue-card`, `speak`, `add_artifact` and the view
tools attach their `IDFON-*/1` envelope to the turn's reply automatically.
To hand something to a *different* peer, call `idfon__send` with
`attach: [{kind: "data" | "live" | "card", ...}]`. The full rule is in
`docs/reply-blocks.md` ("Who writes an envelope").

### Calling the bridge from your own tools

Use the shared client instead of hand-writing `fetch` + the secret header:

```ts
import { bridge, createBridge } from "eve-idfon/bridge";   // typed bridge client
import { envelopes } from "eve-idfon/envelopes";          // every IDFON-*/1 string
import { emitEnvelope } from "eve-idfon/outbox";          // deliver with the reply

const { ticket, size_bytes } = await bridge.putBlob(bytes.toString("base64"));
emitEnvelope(ctx.session.id, envelopes.data(ticket, size_bytes));
```

`bridge` reads the extension config, else `IDFON_BRIDGE_URL` /
`IDFON_BRIDGE_SECRET` (the older `EVE_IDFON_BRIDGE_URL`, `EVE_IDFON_SECRET`
and `IDFON_CHANNEL_SECRET` still work). A non-2xx response throws
`BridgeError` with the path, status and the bridge's message.

## Run the managed sidecar

`managed.mjs` runs the holder as its one child process, takes a lock on the
home, forwards termination, and cleans up on exit. The holder serves the bridge
routes on `127.0.0.1:--port` itself and posts turns to Eve at `--target`; it
refuses to start without `IDFON_BRIDGE_SECRET` in its environment (never on
the command line). Eve 0.55 has no custom-channel startup hook, so this is the
deployment entrypoint.

```sh
IDFON_BRIDGE_SECRET=... npx eve-idfon \
  --key-file  ~/.config/idfon/eve.key \
  --home      ~/.local/share/idfon/eve \
  --target    http://127.0.0.1:52776 \
  --port      18766
```

`--home` holds the turn journal (`turns-open/`, `turns.jsonl`), `stats.jsonl`
and, unless `--blob-dir` moves it, `blobs/`. The holder keeps running while
Eve is down; turns it could not deliver are resent from the journal.

`--holder-command` defaults to the installed platform package's binary (with a
repo-layout fallback for checkouts). Pass `--allow <PEER_ID>` (repeatable) to
admit peers, and `--live-ttl-secs` to cap abandoned live publishers
(default 3600).

## License

MIT OR Apache-2.0. See `LICENSE-MIT` and `LICENSE-APACHE`.