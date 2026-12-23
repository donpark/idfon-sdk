// node --test agents/bench/test/
import assert from "node:assert/strict";
import { test } from "node:test";

import msgRtt from "../agent/tools/msg-rtt.ts";
import relayMatrix from "../agent/tools/relay-matrix.ts";

test("msg-rtt writes only to the operator's bench peers", async () => {
  for (const peers of [undefined, "", "mini, laptop"]) {
    if (peers === undefined) delete process.env.IDFON_BENCH_PEERS;
    else process.env.IDFON_BENCH_PEERS = peers;
    for (const peer of ["someone", "--file", "mini,laptop", ""]) {
      await assert.rejects(msgRtt.execute({ peer } as never, {} as never), /not a bench peer/);
    }
  }
});

test("relay-matrix takes no relay URL: the daemons send it our token", () => {
  const schema = relayMatrix.inputSchema as unknown as { safeParse(value: unknown): { success: boolean; data?: object } };
  const parsed = schema.safeParse({ quick: true, relayUrl: "https://relay.example" });
  assert.ok(!parsed.success || !("relayUrl" in parsed.data!));
});
