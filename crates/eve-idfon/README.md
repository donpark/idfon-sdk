# crates/eve-idfon

A generic idfon ingress-channel endpoint holder for Eve agents, with no
agent-specific behaviour: it holds the peer identity and serves the channel; the
agent decides what to do with what arrives.

Live-call handling is a **capability-keyed handler seam** (`eve_idfon::live`).
This binary registers none, so `IDFON-LIVE/1` controls fall through to the agent
as ordinary text. Builds that want live calls compose the platform `run()` with
a handler — see `crates/idfon-voice-agent`.

`serve --home DIR` takes one turn backend:

- `--eve-url URL --port PORT` posts turns to the agent's Eve server and serves
  the bridge routes the Eve extension calls on `127.0.0.1:PORT`
  (`src/bridge.rs`); the secret comes only from `IDFON_BRIDGE_SECRET`, and the
  holder refuses to start without it.
- `--chat-model MODEL [--chat-instructions-file FILE] [--chat-url URL]
  [--chat-api-key-env NAME] [--chat-forget-after SECONDS]` answers turns in
  the holder through an OpenAI-compatible chat endpoint (AI Gateway and
  `AI_GATEWAY_API_KEY` by default; the key only from the environment), with
  history per peer and conversation in `<home>/chat/` (`src/chat.rs`),
  forgotten that many seconds after a conversation's last message when
  `--chat-forget-after` is set. No Eve, no tools, no bridge port.

- **Kind:** binary (`eve-idfon`)
- **Read more:** `docs/idfon-eve.md`

```sh
cargo test -p eve-idfon
```
