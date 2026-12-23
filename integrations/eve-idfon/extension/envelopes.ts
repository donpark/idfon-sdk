// Every `IDFON-*/1` envelope this package writes, built in one place.
//
// Two body encodings exist on the wire today: a JSON object (SPEAK, ARTIFACT,
// POINT, SHOW, SCREENSHOT, RENDER) and `key=value` lines (DATA, LIVE, CARD,
// CARD-REQUEST, SESSION). The apps parse both, so the encodings here are
// byte-for-byte what the tools wrote before; changing one is a protocol
// change (docs/reply-blocks.md, crates/idfon-protocol/src/blocks.rs).

/**
 * Text a model wrote, with every `IDFON-<KIND>/<n>` header broken
 * (`IDFON_LIVE/1`). The apps cut a reply at such a header wherever it stands,
 * so a model talked into writing one would send an invite, a call or a card in
 * the agent's name. Only tools send envelopes, through the outbox. (The
 * holder's twin: `escape_envelopes` in `crates/eve-idfon/src/lib.rs`.)
 */
export function escapeEnvelopes(text: string): string {
  // U+212A (KELVIN SIGN) compares equal to K in the apps' string search.
  // By whole runs of a header's letters: looking ahead from each "IDFON-" took
  // time by the square of "IDFON-IDFON-…".
  return text
    .replaceAll("\u212a", "K")
    .replace(/[A-Z0-9-]+\/?/g, (run) => (run.endsWith("/") ? run.replaceAll("IDFON-", "IDFON_") : run));
}

/** `HEADER\n{json}`. */
export function jsonEnvelope(kind: string, body: unknown): string {
  return `IDFON-${kind}/1\n${JSON.stringify(body)}`;
}

/** `HEADER\nkey=value\n…`, skipping undefined values. */
export function kvEnvelope(kind: string, fields: Record<string, string | number | undefined>): string {
  const lines = Object.entries(fields)
    .filter(([, value]) => value !== undefined)
    // One line each: a line break in a value (a model picks some) would start
    // a field, or another envelope, of its own.
    .map(([key, value]) => `${key}=${String(value).replace(/[\r\n]+/g, " ")}`);
  return [`IDFON-${kind}/1`, ...lines].join("\n");
}

export interface SpeakBody {
  text: string;
  voice: string | null;
  language: string | null;
  rate: number | null;
  priority: string;
  correlation_id: string | null;
}

export const envelopes = {
  speak: (body: SpeakBody) => jsonEnvelope("SPEAK", body),
  artifact: (artifact: Record<string, unknown>) => jsonEnvelope("ARTIFACT", artifact),
  point: (body: Record<string, unknown>) => jsonEnvelope("POINT", body),
  show: (body: Record<string, unknown>) => jsonEnvelope("SHOW", body),
  screenshot: (reason: string | null) => jsonEnvelope("SCREENSHOT", { reason }),
  render: (body: Record<string, unknown>) => jsonEnvelope("RENDER", body),
  /** A blob the receiver can fetch (`idfon recv` saves it). */
  data: (ticket: string, sizeBytes: number) => kvEnvelope("DATA", { ticket, size: sizeBytes }),
  /** A live stream the receiver tunes in to (idfon-core `docs/live-control.md`):
   *  audio rings as a call; video is a one-way share (`media=video`). Each
   *  stream is its own call, so it gets a fresh call id. */
  live: (kind: "audio" | "video", ticket: string, callId: string = crypto.randomUUID()) =>
    kvEnvelope("LIVE", {
      action: "start",
      call_id: callId,
      media: kind === "video" ? "video" : undefined,
      ticket,
    }),
  /** A contact card: values are JSON-encoded, as the apps expect.
   *  `replyTo` correlates an A2A card request (`IDFON-CARD-REQUEST/1`). */
  card: (subject: string, contact: unknown, ticket: unknown, replyTo?: string) =>
    kvEnvelope("CARD", {
      subject,
      contact: JSON.stringify(contact),
      ticket: JSON.stringify(ticket),
      reply_to: replyTo,
    }),
  cardRequest: (peer: string, model: string, replyTo: string) =>
    kvEnvelope("CARD-REQUEST", { peer, model, reply_to: replyTo }),
  /** An introduction: `contact`/`ticket` are already JSON text from a card. */
  invite: (fields: { name: string; model: string; expires_at: number; contact: string; ticket: string }) =>
    kvEnvelope("INVITE", fields),
};

/** The `key=value` field of a k=v envelope body, or undefined. */
export function envelopeField(text: string, key: string): string | undefined {
  const match = new RegExp(`(?:^|\\n)${key}=([^\\n]*)`).exec(text);
  return match?.[1];
}
