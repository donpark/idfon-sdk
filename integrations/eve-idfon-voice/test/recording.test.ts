// Voice messages reach the voice tools as Ogg Opus (agents, the CLI) or WAV
// (the iPhone and Mac apps record 16 kHz 16-bit PCM): both become s16le mono
// 24 kHz.
import { test } from "node:test";
import assert from "node:assert/strict";
import { recordingFormat, wavFileToPcm24k } from "../src/recording.ts";

const RATE = 24_000;

/** A PCM WAV of `frames` frames; `value(frame, channel)` in -1…1. */
function wav(rate: number, channels: number, frames: number, value: (frame: number, channel: number) => number,
  float = false): Buffer {
  const width = float ? 4 : 2;
  const data = Buffer.alloc(frames * channels * width);
  for (let frame = 0; frame < frames; frame += 1) {
    for (let channel = 0; channel < channels; channel += 1) {
      const at = (frame * channels + channel) * width;
      const v = value(frame, channel);
      if (float) data.writeFloatLE(v, at);
      else data.writeInt16LE(Math.round(v * 32767), at);
    }
  }
  const header = Buffer.alloc(44);
  header.write("RIFF", 0);
  header.writeUInt32LE(36 + data.length, 4);
  header.write("WAVE", 8);
  header.write("fmt ", 12);
  header.writeUInt32LE(16, 16);
  header.writeUInt16LE(float ? 3 : 1, 20);
  header.writeUInt16LE(channels, 22);
  header.writeUInt32LE(rate, 24);
  header.writeUInt32LE(rate * channels * width, 28);
  header.writeUInt16LE(channels * width, 32);
  header.writeUInt16LE(width * 8, 34);
  header.write("data", 36);
  header.writeUInt32LE(data.length, 40);
  return Buffer.concat([header, data]);
}

test("an app's 16 kHz mono WAV becomes 24 kHz PCM of the same length", () => {
  const file = wav(16_000, 1, 16_000, () => 0.5);
  assert.equal(recordingFormat(file), "wav");
  const pcm = wavFileToPcm24k(file);
  assert.equal(pcm.length / 2, RATE); // one second
  assert.ok(Math.abs(pcm.readInt16LE(1000) - 16384) <= 1);
});

test("stereo is mixed to mono, and float WAVs read too", () => {
  const stereo = wavFileToPcm24k(wav(16_000, 2, 1600, (_, channel) => (channel === 0 ? 0.5 : -0.5)));
  assert.equal(stereo.readInt16LE(100), 0);
  const float = wavFileToPcm24k(wav(48_000, 1, 4800, () => -0.25, true));
  assert.equal(float.length / 2, 2400);
  assert.ok(Math.abs(float.readInt16LE(50) + 8192) <= 1);
});

test("Ogg is told apart, and anything else is refused by name", () => {
  assert.equal(recordingFormat(Buffer.from("OggS\0\x02rest")), "ogg-opus");
  assert.equal(recordingFormat(Buffer.from("not audio at all")), undefined);
  const eightBit = wav(16_000, 1, 10, () => 0);
  eightBit.writeUInt16LE(8, 34);
  assert.throws(() => wavFileToPcm24k(eightBit), /unsupported WAV/);
  assert.throws(() => wavFileToPcm24k(Buffer.concat([Buffer.from("RIFF\0\0\0\0WAVE")])), /no fmt or data/);
});

test("a header that would blow the output up is refused", () => {
  // The sender writes the header: 1 Hz would make a 24 000× larger output.
  assert.throws(() => wavFileToPcm24k(wav(1, 1, 1000, () => 0)), /unsupported WAV/);
  assert.throws(() => wavFileToPcm24k(wav(16_000, 64, 10, () => 0)), /unsupported WAV/);
  assert.throws(() => wavFileToPcm24k(wav(1_000_000, 1, 10, () => 0)), /unsupported WAV/);
});
