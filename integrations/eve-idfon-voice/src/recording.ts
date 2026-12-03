// Voice-message audio as it arrives: Ogg Opus from agents and the CLI, or
// the apps' WAV (16-bit PCM, 16 kHz, mono or stereo). Dependency-free, so the
// tests load it directly; `recordingToPcm24k` in audio.ts dispatches on it.

/** What a voice message's bytes are, from their first bytes; undefined when neither. */
export function recordingFormat(bytes: Uint8Array): "ogg-opus" | "wav" | undefined {
  const text = (from: number, to: number) => String.fromCharCode(...bytes.subarray(from, to));
  if (bytes.length >= 4 && text(0, 4) === "OggS") return "ogg-opus";
  if (bytes.length >= 12 && text(0, 4) === "RIFF" && text(8, 12) === "WAVE") return "wav";
  return undefined;
}

/** Header bounds for a voice message's WAV: telephone rate up to studio rate, at most 7.1. */
const MIN_RATE = 8_000;
const MAX_RATE = 192_000;
const MAX_CHANNELS = 8;

/**
 * A PCM WAV (16-bit integer or 32-bit float, any rate and channel count) →
 * s16le mono at `outRate` (24 kHz, the voice plane): channels averaged,
 * linear resampling.
 */
export function wavFileToPcm24k(bytes: Buffer, outRate = 24_000): Buffer {
  let format: { tag: number; channels: number; rate: number; bits: number } | undefined;
  let data: Buffer | undefined;
  let offset = 12;
  while (offset + 8 <= bytes.length && !(format && data)) {
    const id = bytes.subarray(offset, offset + 4).toString("latin1");
    const size = bytes.readUInt32LE(offset + 4);
    const start = offset + 8;
    const end = Math.min(start + size, bytes.length);
    if (id === "fmt " && end - start >= 16) {
      let tag = bytes.readUInt16LE(start);
      // WAVE_FORMAT_EXTENSIBLE: the real format is the subformat GUID's first two bytes.
      if (tag === 0xfffe && end - start >= 26) tag = bytes.readUInt16LE(start + 24);
      format = {
        tag,
        channels: bytes.readUInt16LE(start + 2),
        rate: bytes.readUInt32LE(start + 4),
        bits: bytes.readUInt16LE(start + 14),
      };
    } else if (id === "data") {
      data = bytes.subarray(start, end);
    }
    offset = start + size + (size & 1);
  }
  if (!format || !data) throw new Error("WAV has no fmt or data chunk");
  const { tag, channels, rate, bits } = format;
  const integer = tag === 1 && bits === 16;
  const float = tag === 3 && bits === 32;
  // The header comes from whoever sent the message: a rate this low or this
  // many channels would make the output (or the work) many times the input.
  if (!(integer || float) || channels < 1 || channels > MAX_CHANNELS || rate < MIN_RATE || rate > MAX_RATE) {
    throw new Error(`unsupported WAV (format ${tag}, ${bits}-bit, ${channels} ch, ${rate} Hz)`);
  }
  const width = bits / 8;
  const frames = Math.floor(data.length / (width * channels));
  const sample = (frame: number) => {
    let sum = 0;
    for (let channel = 0; channel < channels; channel += 1) {
      const at = (frame * channels + channel) * width;
      sum += integer ? data.readInt16LE(at) / 32768 : data.readFloatLE(at);
    }
    return sum / channels;
  };
  const outFrames = Math.floor((frames * outRate) / rate);
  const out = Buffer.alloc(outFrames * 2);
  for (let index = 0; index < outFrames; index += 1) {
    const position = (index * rate) / outRate;
    const base = Math.floor(position);
    const a = sample(Math.min(base, frames - 1));
    const b = sample(Math.min(base + 1, frames - 1));
    const v = a + (b - a) * (position - base);
    out.writeInt16LE(Math.round(Math.max(-1, Math.min(1, v)) * 32767), index * 2);
  }
  return out;
}
