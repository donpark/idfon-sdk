import { defineTool } from "eve/tools";
import { emitEnvelope } from "eve-idfon/outbox";
import { envelopes } from "eve-idfon/envelopes";
import { z } from "zod";

import { RATE, recordingToPcm24k, wavWrap } from "../audio";
import { putAudio } from "../bridge";
import { createVoiceProvider, engineConfig } from "../providers";
import { forwardToWrapped, wrapTarget } from "../wrap";

// Wrapping relay: the voice agent is the liaison between the caller and a
// wrapped agent.
//
//   caller voice memo -> STT -> text to the wrapped agent (A2A, await reply)
//                     -> TTS -> reply audio blob, attached to the reply (outbox)
//
// The caller hears the wrapped agent; the wrapped agent only ever sees text.
export function voiceRelayTool() {
  return defineTool({
    description:
      "Relay a caller's voice memo to a wrapped agent and speak its reply back. " +
      "Transcribes the memo, forwards the text to the wrapped agent (endpoint id " +
      "+ ticket), and attaches the spoken reply to your reply automatically (do not write " +
      "the ticket or any IDFON-* text). Returns both texts.",
    inputSchema: z.object({
      path: z
        .string()
        .min(1)
        .optional()
        .describe("Sandbox path of the staged voice recording; omit to auto-detect the newest"),
      wrappedPeerId: z.string().optional().describe("Wrapped agent peer id (defaults to IDFON_VOICE_ENGINE.wrap)"),
      wrappedEndpointId: z.string().optional(),
      wrappedTicket: z.record(z.string(), z.unknown()).optional(),
      timeoutMs: z.number().int().positive().optional().describe("Reply timeout in ms (default 60000)"),
    }),
    async execute({ path, wrappedPeerId, wrappedEndpointId, wrappedTicket, timeoutMs }, ctx) {
      const sandbox = await ctx.getSandbox();
      if (!path) {
        const found = await sandbox.run({
          command:
            "find /workspace/attachments -type f 2>/dev/null | xargs ls -t 2>/dev/null | head -n 1",
        });
        path = found.stdout.trim();
        if (!path) throw new Error("no staged voice recording found");
      }
      const recording = await sandbox.readBinaryFile({ path });
      if (!recording || recording.length < 4) throw new Error(`recording not found at ${path}`);
      const pcm = await recordingToPcm24k(recording);

      const engine = engineConfig();
      const stt = await createVoiceProvider(engine.stt, "stt");
      if (!stt.transcribe) throw new Error(`voice provider '${stt.name}' has no STT`);
      const transcript = (await stt.transcribe(pcm, RATE)).trim();
      if (!transcript) throw new Error("no speech transcribed from the recording");

      const target = wrapTarget({
        peerId: wrappedPeerId,
        endpointId: wrappedEndpointId,
        ticket: wrappedTicket,
      });
      const reply = await forwardToWrapped(transcript, target, timeoutMs);
      if (!reply) throw new Error("wrapped agent returned no reply");

      const tts = await createVoiceProvider(engine.tts, "tts");
      if (!tts.synthesize) throw new Error(`voice provider '${tts.name}' has no TTS`);
      const wav = wavWrap(await tts.synthesize(reply));
      const blob = await putAudio(wav);
      emitEnvelope(ctx.session.id, envelopes.data(blob.ticket, blob.size_bytes));

      return {
        transcript,
        reply,
        ticket: blob.ticket,
        size_bytes: blob.size_bytes,
        delivered: "attached to your reply",
        reply_seconds: Math.round((wav.length / (RATE * 2)) * 10) / 10,
      };
    },
  });
}
