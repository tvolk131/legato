# Streaming audio on a worker

`legato_audio::stream` converts the stereo float frames used by the
[macOS](macos-audio.md) and [Windows](windows-audio.md) backends to and from
Opus. Run it on a worker, with bounded queues between the worker and native
callbacks. Packet storage, resampler setup and the codec can allocate.

## Capture and packet format

Create one `Encoder` per capture stream. Pass each block to
`push(frames, rate, emit)`. Blocks may have any length. The encoder retains
partial input and calls `emit` synchronously once per complete 10 ms. Copy
the packet before the callback returns. Assign a wrapping `u32` sequence
number to each emitted packet, including packets dropped before transmission.

Each payload contains one 480-frame, 48 kHz Opus frame with stereo input.
The encoder uses the audio application and targets 128 kbit/s VBR.
`MAX_PACKET_BYTES` is 1000 bytes, excluding transport headers. Silence
supplied as PCM keeps the packet clock running. A capture backend that stops
delivering samples emits nothing until capture resumes.

The codec is [kodecs-opus](https://github.com/moq-dev/kodecs), a safe Rust
port of libopus 1.6.1. [Rubato](https://github.com/HEnquist/rubato) performs
windowed-sinc sample rate conversion, including anti-alias filtering. Both
compile into Legato. No external codec, DLL, Homebrew package or CMake build
step is needed. The release archives include the [notices](../licenses/audio/NOTICE).

## Playback and mixing

Create one `Playout` per source and pass each arriving packet to
`push(seq, packet)`. Drop a packet on a framing error. The queue remains
usable. The receiver ignores duplicates and packets older than audio already
played. It orders sequence numbers modulo 2³² assuming differences smaller
than half a cycle. A new route or sequence space needs a fresh instance.

Pace `mix(output, rate, gain)` from playback demand, typically in 5 ms blocks.
Start each block at zero, add all sources into the same block, then clamp the
sum to the device range once. Linear gain ranges from 0 to 8, with 1 for
unity. Muted sources still advance. Both directions accept integral device
rates from 8 through 384 kHz. Recreate the affected stream on a rate change.

- The reorder queue holds at most 16 packet slots including holes. A jump
  outside that window discards stale audio and keeps recent packets near the
  target depth.
- Playback starts with three slots or after 20 ms of device demand following
  the first arrival, whichever comes first. This also plays short sounds.
  A brief underrun followed by fresh audio raises the target by one slot,
  up to eight (70 ms maximum startup wait). Ten seconds of stable playback
  lower it by one. These waits exclude device, filter, codec and network delay.
- Missing packets use Opus loss concealment. After three consecutive misses
  the last block fades out. The player skips any remaining gap, waits for
  fresh audio and resets decoder and resampler history on restart. Idle
  sources add nothing. A sender that paused during silence can resume at
  the sequence immediately following its last real packet.
- A moving average of queue depth steers playback speed. The resampler
  ramps to each correction, bounded to ±0.5%. This compensates for
  independent device clocks and can slightly change pitch.

`Playout::stats()` reports decoded, concealed, invalid, late and duplicate
packet counts, overflow resynchronizations, queue span, target depth and
the current correction in parts per million. Positive values speed playback.
Concealment includes underflows at the end of a sound, so its count alone
cannot establish network loss.

## Verification

`cargo test --locked -p legato-audio --lib stream::` uses synthetic stereo
tones, real Opus packets and simulated clocks. It opens no audio devices.
Validate latency, long-running drift, dropouts and recovery on both physical
machines with the same candidate before relying on hardware behavior.
