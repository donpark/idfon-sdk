import idfon from "eve-idfon";

export default idfon({
  bridgeUrl: process.env.IDFON_BRIDGE_URL ?? "http://127.0.0.1:18766",
  // Per instance, from the serve script. No default: a known value would let
  // any local process drive the bridge. Unset (as during `eve build`), every
  // channel route refuses.
  secret: process.env.IDFON_BRIDGE_SECRET || undefined,
  // Agent-specific live-call metadata. Mirrors agents/gpt-live-1/live.json,
  // which the serve script forwards to the holder's live-call handler
  // (`serve --live-config`); the platform never reads these values.
  //
  // This `live` block opts the holder into the GPT-Live-1 full-duplex backend
  // (one engine a voice agent can run; see docs/voice-agent.md). Copy it to
  // another agent only when that agent really should run GPT-Live.
  live: {
    live_url: "wss://ai-gateway.vercel.sh/v1/live/sessions",
    model: "openai/gpt-live-1",
    api_key_env: "AI_GATEWAY_API_KEY",
    broadcast: "idfon-live-agent",
    source: "gpt-live-delegation",
    // A call left on overnight must not bill until morning.
    call_max_seconds: 3600,
  },
});
