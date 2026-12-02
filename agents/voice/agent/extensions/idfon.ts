import idfon from "eve-idfon";

// Generic voice agent: no `live` block. The holder's live config
// (live.json / providers/*.json) selects the voice backend and provider; this
// agent only handles the resulting text.
export default idfon({
  bridgeUrl: process.env.IDFON_BRIDGE_URL ?? "http://127.0.0.1:18766",
  // Per instance, from the serve script. No default: a known value would let
  // any local process drive the bridge. Unset (as during `eve build`), every
  // channel route refuses.
  secret: process.env.IDFON_BRIDGE_SECRET || undefined,
});
