# idfon

Peer-to-peer content transfer and live audio over [iroh](https://www.iroh.computer).
`npx idfon` runs the CLI with no install; the npm package wraps prebuilt
platform binaries (no Node code, no compile step).

```sh
# once, before anything else: idfon's relays, your own relay's URL, or none (direct connections only)
npx idfon config set relay.urls idfon

# daemon status / identity
npx idfon status

# peerless transfer: blob tickets via stdout
npx idfon put demo.mp4               # prints a BlobTicket
npx idfon get <ticket> -o demo.mp4

# add someone, once: swap cards, then allow messages between you
npx idfon contact export > me.vcf    # give them this; they do the same
npx idfon peer add bob.vcf --name bob
npx idfon access grant bob

# peer-directed: chat, signaled blobs, 1:1 live audio
npx idfon send bob "hello"
npx idfon send bob --file demo.mp4
npx idfon call bob --file audio.wav  # bob runs `idfon answer`

# broadcast: prints a live ticket, the daemon keeps playing
npx idfon live publish audio.wav --loop
```

There is no default relay: until `relay.urls` (or `IDFON_RELAY_URLS`) is set,
the daemon doesn't start. Two devices reach each other only through a relay
both list, or directly. See
[relay-config.md](https://github.com/donpark/idfon-core/blob/main/docs/relay-config.md).

Supported platforms: macOS 15 or later (arm64, x64) and Linux with glibc 2.34
or later (x64, arm64). On Linux the daemon needs the ALSA library, which
servers often lack: `apt install libasound2` (`libasound2t64` on Ubuntu 24.04).

The first command
starts a background daemon (`idfond`, shipped in the same package); see the
[repo](https://github.com/donpark/idfon-sdk) for the full CLI reference.
