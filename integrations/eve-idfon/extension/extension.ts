import { defineExtension } from "eve/extension";
import { z } from "zod";

export default defineExtension({
  config: z.object({
    bridgeUrl: z.string().url().refine((value) => {
      const host = new URL(value).hostname;
      return host === "localhost" || host === "127.0.0.1" || host === "[::1]" || host === "::1";
    }, "bridgeUrl must point to the local managed bridge"),
    // Per instance, from the serve script. Optional only because `eve build`
    // evaluates this config without the runtime environment: with no secret,
    // every channel route refuses (channels/idfon.ts) and the bridge client
    // throws. Never give it a default.
    secret: z.string().min(1).optional(),
    // Agent-specific live-call metadata. Opaque to the platform: the holder's
    // registered live-call handler receives it verbatim (serve --live-config),
    // so no vendor/model value is baked into the channel or holder code.
    live: z.record(z.string(), z.unknown()).optional(),
  }),
});
