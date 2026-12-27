# Live diagnostics

Legato samples connected sessions locally about once a second and when the
connection list changes. Opening diagnostics sends no probes and grants no
permissions. An unchanged dashboard produces no UI update. With no connected
session, sampling stops. One timer clears any remaining history.

## Reading the dashboard

| Measurement | Meaning |
| --- | --- |
| Connection number | A local counter for this run of the engine. A reconnect gets a new number and a fresh throughput baseline. |
| Path and round trip | iroh's selected direct or relay path and estimated RTT. An unknown path has no RTT measurement. |
| QUIC packets lost | Cumulative packets the local QUIC transport has declared lost across all paths of this connection. This includes recoverable loss and can include reordered packets. It does not count lost mouse movements or audio frames specifically. |
| Send / receive | Changes in QUIC byte counters across all paths divided by actual sample time, in decimal bits per second. Includes transport traffic and retransmissions. The first sample has no rate. |
| Local input write | Median and 99th percentile time from enqueuing a reliable input message until the local QUIC stream accepts its bytes. Includes queueing, encoding, and write backpressure. Each sample covers at most the last 256 completed enter, leave, key, button, scroll and yield messages since the previous reading. Motion datagrams bypass this queue. No completions means no reading. |
| Audio sender | Cumulative packets dropped locally under congestion. Only the playback computer can measure playout. |
| Playback | Each active source with statistics has a current jitter-buffer span and target in milliseconds, including holes. Clock correction in parts per million is the commanded rate adjustment. Positive values consume input faster. Packet counters for the stream cover decoding, concealment, late arrivals and evictions from a full receiver queue. Concealment can also reflect starvation or invalid packets. Source numbers follow the current row order and can change as sources come and go. |
| Display | On the viewer, the newest fresh statistics window (roughly half a second). Frames per second counts uploads. The video rate covers encoded picture data. Times are means for Mac capture through queueing for send, viewer queueing, decoding and upload. Upload time appears only for windows with uploads. The longest picture gap excludes pauses of 250 ms or more. Skipped counts sender skips and stale counts superseded viewer frames in that window. |

Local input writes exclude network delivery and remote injection. Legato has
no input acknowledgment or synchronized capture and display clocks. Similarly,
buffer depth and video stages alone cannot measure speaker or screen latency.
A still or stalled viewer can produce no new statistics.

## Saving a report

Reproduce the issue, then save diagnostics within 30 seconds. Legato keeps up
to 30 samples in memory, including recent history after disconnecting. Each
save creates a new `Legato-diagnostics-*.json` in the user's Downloads folder.
Nothing is uploaded. An empty history gives an empty `samples` array.

Format 1 records the Legato and protocol versions and samples oldest first.
`age_ms` is relative to the save. Durations use the indicated `_us` or `_ms`
units. Rates use `_bps` for the connection and `mbps` for video. Video also
includes peak stage times and counts of frames received, decoded, published
and uploaded within that viewer window. A missing measurement can be null.
The report contains only selected numerical
measurements and fixed categories. It excludes computer and device names,
endpoint and hardware IDs, addresses, filesystem paths, wall-clock timestamps,
settings, logs, key values, pointer positions, clipboard contents, file names,
audio samples and pictures. It can still show activity patterns and streamed
resolution. Review it before sharing. Ordinary app logs have different contents.

## Deterministic regressions

Run `cargo test --locked -p legato-engine diagnostics` for the export, history
and simulation tests. The simulation uses virtual time and an 800 kbit/s link
with scripted packet delays, drops, duplication and competing bulk bytes.
It needs no network, system audio, desktop input or screen capture.

- Real control and datagram codecs feed the core input receiver. The test
  checks drag boundaries, sequence wrap, lost final motion, movement overtaking
  both button edges, and held-key release.
- Real Opus encoding, audio packet framing, jitter buffering, decoding and
  mixing run against a simulated output clock. A 200 ms burst of competing
  traffic tests starvation, queue bounds, and return to audible playback.

The link models ordered reliable delivery and datagram impairments. It does
not emulate QUIC's congestion controller, stream scheduler or relay behavior.
`cargo test --locked -p legato-net paired_peers_connect_and_exchange_input`
checks real direct-path counters and input timing over iroh loopback.
Real devices and networks are still needed to verify relay transitions,
physical input, audio latency and GPU performance. See [TESTING.md](../TESTING.md).
