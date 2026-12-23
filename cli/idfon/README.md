# idfon

Peer-to-peer content transfer and live audio over [iroh](https://www.iroh.computer).
`npx idfon` runs the CLI with no install; the npm package wraps prebuilt
platform binaries (no Node code, no compile step).

```sh
# once, before anything else: idfon's relays, your own, or none (direct connections only)
npx idfon config set relay.urls https://relay.idfon.net:8443,https://icn.relay.idfon.net,https://ewr.relay.idfon.net

# daemon status / identity
npx idfon status

# peerless transfer: blob tickets via stdout
npx idfon put demo.mp4               # prints a BlobTicket
npx idfon get <ticket> -o demo.mp4

# peer-directed: chat, signaled blobs, 1:1 live audio
npx idfon send PEER "hello"
npx idfon send PEER --file demo.mp4
npx idfon call PEER --file audio.wav # the peer runs `idfon answer`

# broadcast: prints a live ticket, the daemon keeps playing
npx idfon live publish audio.wav --loop
```

There is no default relay: until `relay.urls` (or `IDFON_RELAY_URLS`) is set,
the daemon doesn't start. Two devices reach each other only through a relay
both list, or directly. See
[relay-config.md](https://github.com/donpark/idfon-core/blob/main/docs/relay-config.md).

Supported platforms: macOS (arm64, x64), Linux (x64, arm64). The first command
starts a background daemon (`idfond`, shipped in the same package); see the
[repo](https://github.com/donpark/idfon-sdk) for the full CLI reference.
