# CLI data transfer and live streaming

The `idfon` CLI moves arbitrary data between two idfon endpoints with
bash-pipe semantics, and publishes live audio streams. File transfers ride
the daemon's blob path (`media.resource.put`/`media.resource.fetch` over
iroh-blobs), not the chat message path, so size is bounded by disk, not by
IPC frames. Live streaming rides iroh-live (`media.live.*` daemon methods).

## Commands

```sh
# Sender: FILE or stdin. Prints a bare BlobTicket (one line) on success.
idfon put recording.wav > ticket.txt
cat recording.wav | idfon put > ticket.txt

# Receiver: streams the blob to stdout (or -o FILE).
idfon get "$(cat ticket.txt)" > copy.wav
idfon get "$(cat ticket.txt)" -o copy.wav
```

- The BlobTicket is the capability: anyone holding it can fetch the data
  from the sender's endpoint. Distribute it over any channel (the GUI chat
  path, SSH, QR, out of band).
- `--resource-id ID` names the sender-side stored resource; without it a
  unique `data-<nanos>-<pid>` id is generated.
- `--json` on `put` prints the full daemon response (includes
  `content_hash`, `size_bytes`, `mime`). `get --json` without `--out` saves
  to a temp file and names it in `result.out` (stdout carries the JSON).
- `put` with no FILE reads stdin; empty stdin is an error (`no data on
  stdin; pass FILE`), not an empty blob.
- The resource's mime type is inferred from the file extension (e.g. `video/mp4`)
  and can be overridden with `--mime`.
- `--socket PATH` / `--identity ID` select the daemon and identity as usual.

## Durable publication

`put` is liveness-bound: the sender must stay online to serve the ticket. To
pin a file on the edge's always-on store (`docs/durable-files.md`):

```sh
idfon publish report.pdf                 # prints the content-addressed URL
idfon publish bundle.json --name site/bundle.json
```

- The daemon computes SHA-256, skips the upload when the edge already has the
  object, and streams the file (no size cap); the returned URL is
  `https://<edge>/files[/<dir>]/sha256/<hash>`.
- `--name NAME` also writes the bytes at the stable mutable path
  `/files/<NAME>` (use it for a `bundle.json` next to hashed files).
- User pins last **24 hours** by default and at most 24 hours (no paid tier
  yet); `--expires-in 1h` shortens it (`s`/`m`/`h`/`d`/`w`). After the term
  the edge answers `410`, then deletes the bytes after its grace period.
- `--permanent` marks a file the service needs (model packs, manifests): it
  never expires and uses the edge operations token (`IDFON_FILES_OPS_TOKEN`).
- User uploads are capped per file by the edge (default 2 MB, about four
  minutes of 32–48 kbps Opus speech; enough for a self-contained HTML file with
  inline images and scripts). System/operational files have no per-file limit.
  An oversized
  file fails with `413`. Live broadcasts and calls are not affected.
- Edge config: `IDFON_EDGE_URL`, and `IDFON_FILES_TOKEN` (falls back to
  `IDFON_EDGE_TOKEN`) for the upload bearer. `--url` picks another edge, and
  `--token-env NAME` the environment variable that holds its token.

## Chunking

The CLI splits transfers into 200 KB chunks:

- `put` appends `media.resource.put {append:true}` chunks and publishes with
  a final `{finish:true}` request, so payloads are not limited by the 1 MB
  IPC frame.
- `get` reads `media.resource.fetch {offset,length}` slices until
  `total_size` is reached. `blob::fetch` caches the transfer as
  `blobs-fetched/{hash}.blob` and checks its blake3 before serving it, so
  only the first slice transfers over the network and each later slice is a
  local read. The cache file is written to a temp path, fsynced, and renamed,
  so a partial file is never served.
- One-shot put/fetch (single `bytes` array, no flags) still works for small
  payloads and is what the daemon unit tests cover.

## Retry behavior

`put` waits (up to 5 s) for its endpoint to come online before minting the
ticket, so the ticket carries a usable relay/direct address. A `fetch` may
still arrive before the provider is reachable. `blob::fetch` therefore
retries with a fresh endpoint up to six times, one second apart, with a
30 s timeout per download attempt.

Each request's `FsStore` is closed with `shutdown()` rather than dropped: a
background drop can lose the completion state it just wrote (turning every
chunk request into a full re-download) and leaves `blobs.db` locked long
enough for the next attempt to fail.

## End-to-end test

`scripts/test-e2e.sh` starts two `idfond` endpoints in temp dirs and
exercises the CLI path end to end:

1. a one-chunk binary file (FILE argument, `-o` sink),
2. a 1.25 MB multi-chunk transfer through bash pipes on both ends,
3. a WAV audio file round trip.

Every case must be byte-identical (`cmp`) to its original.

```sh
scripts/test-e2e.sh
```

## Signaled transfer through the message path

`send --file`/`recv` close the loop: the BlobTicket travels through idfon's
own message path, so no side channel is needed.

```sh
# Sender endpoint (paired with the receiver; see pairing below):
idfon send bob --file data.bin              # returns once it is delivered
idfon send bob "the data" --file data.bin   # ...then sends the message
cat data.bin | idfon send bob --file        # bare --file reads stdin
# Receiver endpoint:
idfon recv -o data.bin                      # takes a recent file, else waits
```

- `send PEER --file FILE` (or stdin with bare `--file`) stores the data as a
  blob, sends an `IDFON-FILE/1` envelope (`name=`, `size=`, `ticket=`) via
  `message.send`, which the apps show as a file to open, and waits until it is
  delivered (non-zero if it isn't; `--json` has the ticket). `--retries N`
  covers transient connection handshakes. A MESSAGE is sent after the file, as
  a message of its own. `--retries`, `--delivery`, `--endpoint-id`,
  `--device-class`, `--capability-ticket` and `--idempotency-key` hold for
  both; `--wait` and `--timeout` are for a text's reply and are refused.
  Running it again sends the file again; the same `--idempotency-key` doesn't.
- `recv` takes the oldest file message (`IDFON-FILE/1`, or `IDFON-DATA/1` from
  an agent or an older CLI) that arrived within the last 2 minutes
  (`--since`) and that no `recv` saved yet, else waits (default 60 s,
  `--timeout`) for the next one, fetches the blob, and streams it to stdout or
  `-o FILE`. So one `recv` per file saves them all, in order. A file it can't
  fetch is named on stderr and the next one taken. `--from PEER`
  filters by sender. The declared size is verified against the fetched byte
  count.
- Received text messages that are not file envelopes are ignored, so `recv`
  coexists with normal chat traffic.

### Pairing two endpoints (CLI)

The first transfer between two fresh daemons needs two one-time steps per
direction: cross peer registration and a grant. Between real users, exchange
cards (`idfon contact export --out me.vcf`, then `idfon peer add me.vcf` on
the other side). Two local test daemons can pass the same card as JSON:
`status` prints it as `contact_ticket`. A peer's id is its account key (hex
of the Ed25519 public key); its endpoint is a different key, one per
device, and the card's signed device set proves the account owns it
(idfon-core `docs/multi-device.md` §5).

```sh
card() { idfon --socket "$1" status --json | jq -c .result.contact_ticket; }

# On daemon A: register B as a peer and allow sending to it:
idfon --socket /tmp/idfon-a/idfond.sock peer add "$(card /tmp/idfon-b/idfond.sock)" --name bob
idfon --socket /tmp/idfon-a/idfond.sock access grant bob message.send

# On daemon B: register A as a peer and allow receiving from it
# (B's receive gate checks message.receive for A's peer id, or a verified
# capability ticket presented by the sender):
idfon --socket /tmp/idfon-b/idfond.sock peer add "$(card /tmp/idfon-a/idfond.sock)" --name alice
idfon --socket /tmp/idfon-b/idfond.sock access grant alice message.receive
```

The same with explicit fields: `peer add <public_key> --endpoint-id
<endpoint_id> --device-set <device_set> --endpoint-addr <ticket>`, each
from the other daemon's `status` (`identity.public_key`,
`identity.endpoint_id`, `identity.device_set`, `ticket`). An endpoint other
than the id without its device set is refused.

`access grant PEER` with no capabilities grants both `message.send` and
`message.receive`. `access grant`, `check` and `ticket` resolve PEER to a
saved peer (name, alias, id or endpoint id) and use its peer id, which is
what the daemon's checks look up: an endpoint id of a peer whose id differs
(an MCP contact, for example) resolves to that id. A 64-hex key that is no
saved peer is used as is, so a key can be granted before its contact is
added. A name that matches no saved peer, or a PEER that matches more than
one (`ambiguous_peer`), is an error. So is a capability idfon doesn't know,
which is most likely a typo: the error lists the known names. The daemon keeps
a grant for any name, so `--custom` grants another program's own.

`access list [PEER]` shows what was granted, one line per person and group,
and what was taken back. `access revoke PEER CAPABILITY...` takes it back: the
grants for groups too, and no ticket or group gives it again, one they never
used included. Only `access grant` does (or accepting them). A ticket nobody
has used yet is not in the list: idfon keeps no record of those.

Alternatively, a sender can present a capability ticket issued by the
receiver instead of a local grant: `idfon access ticket alice` (on B) prints
the ticket token, which `send --capability-ticket` accepts; a verified ticket
satisfies the receive gate and materializes grants on first delivery.

`scripts/test-e2e.sh` exercises the whole signaled flow (pairing,
`send --file`, `recv`) as its fourth case.

## Live audio streaming

`live publish` broadcasts a WAV file over iroh-live; `live watch` records a
live ticket, and `get` consumes any ticket, blob or live (dispatched on the
ticket's self-describing prefix: `blob…` vs `iroh-live:`). Sources and sinks
are files — no microphone or GUI required.

```sh
# Publisher endpoint: prints a bare live ticket (one line) and returns; the
# daemon keeps broadcasting.
idfon live publish speech.wav --loop > ticket.txt

# Consumer endpoint: records the broadcast to stdout (or -o FILE).
idfon live watch "$(cat ticket.txt)" -o copy.wav --duration 30s
idfon get "$(cat ticket.txt)" -o copy.wav --seconds 30
```

- The live ticket embeds the publisher's endpoint and broadcast name; it is
  the subscriber capability. No pairing, grants, or side channel needed —
  distribute it over any channel (chat, SSH, QR).
- `--loop` repeats the source indefinitely; without it the broadcast ends
  when the file does (the publisher stays reachable until stopped).
- `--name NAME` sets a stable broadcast name; default is
  `idfon-live-<nanos>`.
- `live watch --duration` (or `get --seconds`) caps the capture window
  (default 15 s; more than 600 s is refused); it returns when the window ends
  or the broadcast ends.
- `--no-relay` disables iroh relay transport entirely: subscribers connect
  straight to the publisher (loopback/LAN, found by mDNS), generating no
  relay traffic. Without it, the configured relay (ours; never n0's) is the
  discovery/hole-punch fallback.
- `--json` on `live publish` returns the id, name, kind, ticket and a
  wall-clock anchor (`wall_ms`); on a live `get`/`live watch` it includes
  duration, packet count, arrival jitter, and the playback-UX metrics
  described below.

Video broadcasts ride the same commands with `--video` (Annex B `.h264`
recording, `--quality` rendition selection); see
[video-media.md](video-media.md).

### 1:1 calls

`call PEER` dials a contact and streams a WAV file on that session only —
session-scoped, so no ticket exists and no third party can subscribe. It
requires a `message.send` grant for the peer. The callee runs `answer`,
which blocks waiting for an inbound call and records it:

```sh
# Callee (paired with the caller):
idfon answer -o call.wav --duration 15s --timeout 30s
# Caller:
idfon call bob --file speech.wav        # blocks until the callee hangs up
```

- The caller returns when the callee hangs up (its capture window ends) or
  `--duration` expires; the callee's capture ends when the caller's audio
  ends or the window ends (`answer --duration`, default 60 s; more than 600 s
  is refused).
- `call` without `--file` streams stdin (spooled by the CLI).
- `answer` takes calls from the identity's contacts only; `--from PEER`
  narrows that to one contact (name, alias, id or endpoint id), on any of its
  devices. A name two contacts share is refused (`ambiguous_peer`). A
  `--from` that is no contact must be an endpoint id, and then only that
  endpoint may call. `--timeout` bounds the wait for a caller (default 120 s,
  600 s at most).
- Calls ride the daemon's transport endpoint through a side-channel ALPN, so
  they do not require a separate port. The caller dials from its identity's
  endpoint too: the answer accepts only endpoint ids it knows, so a call
  from any other endpoint is never picked up.

### Publisher lifecycle

Publishers run inside the daemon and are kept in an in-memory registry
(not persisted across daemon restarts):

```sh
idfon live publish speech.wav --loop --name radio   # prints the ticket
idfon live list                                     # id, kind, ticket per broadcast
idfon live stop live-radio                          # graceful stop
```

The id is `live-` plus the broadcast name (without its `idfon-live-`
prefix). `stop` sends the underlying iroh session a graceful shutdown
before tearing it down — dropping the session without it would break
subscribers mid-stream.

### Implementation notes

- The file source decodes through symphonia (WAV/MP3/FLAC, resampled to
  48 kHz stereo) and encodes to Opus. It never opens the microphone:
  iroh-live's `AudioBackend` (which grabs the default input device for
  echo cancellation) is only needed for live mic input, a later extension.
- The publisher must hold its broadcast for the session's lifetime;
  dropping it silently kills the catalog and new subscribers fail with a
  confusing `not found`. The daemon owns the session in a registry so this
  cannot happen across CLI invocations.
- `scripts/stream-e2e.sh` runs the whole flow between two fresh daemons
  with a synthetic pip pattern and reports decode jitter, packet-arrival
  jitter, and a latency estimate; `scripts/audio-quality.sh` scores a TTS
  speech round trip objectively (envelope correlation, segmental SNR,
  high-band check) and keeps source/decoded WAVs for ear checks.
- `scripts/fanout-e2e.sh` baselines direct fan-out: N concurrent listeners
  on one publisher (sizes 1/4/16, `SIZES` env to change) with
  `--no-relay`, every listener gated on the playback-UX metrics.
- `scripts/geo-fanout.sh TICKET [N]` measures true internet fan-out: N
  ephemeral Vercel Sandbox VMs (forked from a prebuilt snapshot of the
  Linux listener) each capture the stream over the real network and report
  the playback-UX metrics. The publisher runs locally with relays on, so
  cloud listeners rendezvous through our relay (`IDFON_RELAY_URLS`) and
  connect after hole-punch. Requires the `vercel` CLI and a sandbox snapshot.

### Fan-out baselines

Measured 2026-09-04, publisher on a home-NAT macOS machine, Opus HQ,
12–15 s captures. Playback-UX gates: startup < 2 s, max gap < 500 ms,
no stalls, no timeline holes, required prebuffer < 200 ms.

| Scenario | startup | arrival jitter | max gap | prebuffer |
| --- | --- | --- | --- | --- |
| loopback, 2 local daemons | 1 ms | 2.4 ms | 30 ms | 8–11 ms |
| loopback, 16 concurrent listeners (`--no-relay`) | 0–2 ms | — | 25–54 ms | 0–29 ms |
| internet, 6 concurrent Vercel Sandbox VMs (iad1) | 66–72 ms | 2.9 ms | 33–35 ms | 6–15 ms |
| internet, 32 concurrent Vercel Sandbox VMs (iad1) | 67–919 ms | 5.3–8.5 ms | 129–189 ms | 92–170 ms |

All listeners in every scenario received the full stream with zero stalls
and zero pts holes — per-listener UX did not degrade at N=6 (internet) or
N=16 (loopback), and degraded only gracefully at N=32 (internet): startup
spread widened and required prebuffer rose to ~105 ms median, still 20×
inside the gate. No public-relay rate-limit errors were observed at any
scale; listeners launched in staggered waves (`WAVES` env) and every exec
runs under a hard local timeout (`EXEC_TIMEOUT`) so a wedged sandbox
cannot stall the run.

Scope and limits of these numbers:

- Sandbox fan-out exercised concurrent direct sessions from distinct
  cloud VMs in one region (iad1). Vercel snapshots are region-local, so
  geo-diverse runs need one build sandbox + snapshot per region; the
  team's available regions are iad1, sfo1, cle1, cdg1.
- Direct-vs-relayed transport was verified by wire capture: running
  `tcpdump` inside a listener sandbox during a capture showed ~580 UDP
  packets from the publisher's home IPv4 (media, direct) versus 9 packets
  to/from n0 relay + DNS infrastructure (signaling only; measured before
  idfon moved off n0's relays to its own, 2026-12-03). A reusable
  check: capture with `tcpdump -i any udp -w cap.pcap` in the sandbox
  while listening, then count sources; publisher addresses mean direct,
  `*.relay.n0.iroh.link` addresses mean relayed. A listener-side
  connection-type API would make this automatic (iroh 1.x does not
  expose it at the pinned version). Relayed listeners would be the ones exposed to n0 public
  relay rate limits (which are unspecified) — surfacing iroh's connection
  type per session is open instrumentation work.
- A media relay (iroh-live-relay) is only relevant once direct publisher
  egress — not the relay — becomes the bottleneck; these baselines are
  the reference point for that decision.
