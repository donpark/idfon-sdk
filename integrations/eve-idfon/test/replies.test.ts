// npm test  (builds, then runs against dist, like bridge.test.ts)
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { test } from "node:test";

import { deliverReply } from "../dist/extension/replies.mjs";

const member = (peerId: string) => ({ messageId: `${peerId}:m1`, peerId, endpointId: peerId });
const target = (...peers: string[]) => ({
  conversation: null,
  lastPeerId: peers[0],
  turnMessageId: `${peers[0]}:m1`,
  members: Object.fromEntries(peers.map((peer) => [peer, member(peer)])),
  approvals: [],
});

test("a phone out of reach holds up only its own session's replies", async () => {
  const arrived: string[] = [];
  let reachable = () => {};
  const asleep = new Promise<void>((resolve) => (reachable = resolve));
  const server = createServer((req, res) => {
    let data = "";
    req.on("data", (chunk) => (data += chunk));
    req.on("end", async () => {
      const { peer_id, text } = JSON.parse(data) as { peer_id: string; text: string };
      if (peer_id === "asleep") await asleep;
      arrived.push(`${peer_id}: ${text}`);
      res.end("{}");
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  process.env.IDFON_BRIDGE_URL = `http://127.0.0.1:${(server.address() as { port: number }).port}`;
  process.env.IDFON_BRIDGE_SECRET = "s";
  try {
    const waiting = [
      deliverReply("s1", target("asleep"), "one"),
      deliverReply("s1", target("asleep"), "two"),
      deliverReply("room", target("asleep", "ann", "bob"), "hello"),
    ];
    // Another person's session, and the other members of the room.
    await deliverReply("s2", target("carol"), "hi");
    while (arrived.length < 3) await new Promise((resolve) => setTimeout(resolve, 5));
    assert.deepEqual(arrived.toSorted(), ["ann: hello", "bob: hello", "carol: hi"]);
    reachable();
    await Promise.all(waiting);
    const own = arrived.filter((line) => line === "asleep: one" || line === "asleep: two");
    assert.deepEqual(own, ["asleep: one", "asleep: two"]);
  } finally {
    server.close();
  }
});
