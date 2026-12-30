# crates/idfon-cli

The `idfon` CLI: a thin client over the daemon's Unix socket. clap noun-verb
subcommands (`idfon peer add`, `idfon live stop`, …) map one-to-one onto daemon
methods (`peer.add`, `media.live.stop`, …). All networking and state live in the
daemon; the CLI keeps only what it already showed you (`inbox --new`, `recv`).

Output shapes are contracts — scripts depend on them: `--json` prints the full
`Response` envelope; `put` and `live publish` print a bare ticket;
`get` and `live watch` stream bytes; bare `wait` prints one JSON line per event.

- **Kind:** binary (`idfon`)
- **Read more:** `docs/cli-architecture.md`, `docs/cli-data.md`,
  idfon-core's `docs/protocol.md`

```sh
cargo test -p idfon-cli
```
