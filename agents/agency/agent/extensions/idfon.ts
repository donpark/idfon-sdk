import idfon from "eve-idfon";

export default idfon({
  bridgeUrl: process.env.IDFON_BRIDGE_URL ?? "http://127.0.0.1:18766",
  // Per instance, from the serve script. No default: a known value would let
  // any local process drive the bridge. Unset (as during `eve build`), every
  // channel route refuses.
  secret: process.env.IDFON_BRIDGE_SECRET || undefined,
});
