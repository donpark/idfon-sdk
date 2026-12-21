// Relay caller text to the wrapped agent (`IDFON_VOICE_ENGINE.wrap`) over the
// served agent's bridge and return its reply text. Shared by live-relay.mjs and
// tyger-relay.mjs; plain Node, no package imports. `signal` aborts the wait
// (live-relay.mjs: the call ended, its turn must not answer into the next).
export async function forwardToWrap({ bridge, secret, wrap }, text, signal) {
  const replyTo = `wrap-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
  const response = await fetch(`${bridge}/send`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-idfon-channel-secret": secret },
    body: JSON.stringify({
      peer_id: wrap.peer_id, endpoint_id: wrap.endpoint_id,
      // A local wrap posts straight to this instance's agent: no holder ticket
      // is involved, and the bridge rejects a ticket it cannot use.
      ...(wrap.local === true ? {} : { capability_ticket: wrap.ticket }),
      text, a2a_depth: 1, await_reply: true, reply_to: replyTo, reply_timeout_ms: 60_000,
      local: wrap.local === true, // wrap = this instance's own agent: bridge routes locally
    }),
    signal,
  });
  if (!response.ok) throw new Error(`send HTTP ${response.status}`);
  return ((await response.json()).reply?.text ?? "").trim();
}
