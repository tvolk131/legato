# Current architecture

This describes the implementation, checked against main `38d4f25` in November
2026. [RESEARCH.md](../RESEARCH.md) records the original feasibility work and
investigations; proposals there do not imply a feature is implemented. Hardware
validation and release readiness are tracked in the
[0.3.0 plan](releases/0.3.0-plan.md).

Legato supports macOS 26+ on Apple silicon and Windows 11 on x64 and ARM64.
Each machine captures and injects input. The control policy either follows local
input or designates one controller. A Mac can host an extra display streamed to
Windows; the opposite direction and Linux are outside the supported scope.

## Workspace and runtime

| Crate | Responsibility |
| --- | --- |
| `legato-proto` | Postcard wire types, framing, protocol version, pairing code derivation |
| `legato-core` | Pure layout geometry, controller/receiver state machines, keymaps, Caps Lock reconciliation, display placement |
| `legato-net` | iroh identity and peers, discovery, pairing, sessions, stream transport |
| `legato-macos` | macOS display enumeration, event-tap capture, injection, permissions, Caps Lock |
| `legato-windows` | Windows display enumeration, hooks, injection, drag capture, Caps Lock |
| `legato-screen` | Mac virtual display/capture/H.264 encoding; Windows decoding; cursor classification |
| `legato-audio` | Native system playback capture, selected-output rendering, Opus and clock correction |
| `legato-engine` | Shared application engine, settings, input routing, clipboard, files, streaming lifecycle |
| `legato-app` | Windows Iced/iced-m3 tray UI, display viewer and crash recovery (it also builds on Mac for development) |
| `legato-swift-bridge` | C ABI and JSON contract linking the engine into the SwiftUI Mac app in `native/macos` |
| `legato-cli` | Pairing, layout, diagnostics, and sharing from the terminal |

The Windows app runs Iced on its main thread and bridges to the engine's Tokio
runtime. The Mac app is SwiftUI: it calls the bridge off the main thread, and the
engine notifies it when its state changes. Both apps read `legato_engine::desktop::State`
for devices, input ownership, pairing and peer displays. The engine updates these
facts before publishing events. A busy UI can skip intermediate revisions and
read the latest state. Transfer notifications, file reveals and viewer closure
are consumed separately in order. Settings and physical displays have their own
change subscriptions, as do audio, diagnostics and video. Both apps use the
same engine commands for pairing, forgetting, positioning and settings edits. Native capture has its own event-tap or Windows hook/message-loop thread.
Capture runs the pure controller synchronously so it can immediately swallow or
pass each OS event. Injection and clipboard work are kept off the UI loop.
The app and CLI use the same engine and state-directory lock; quit the tray app
before invoking a CLI command that starts the engine, including `doctor`.

The sharing loop routes input without waiting for virtual-display operations or
filesystem reservations. A Mac host worker serializes display lifetimes. Each
viewer request owns a fresh change channel: replacing or stopping it invalidates
late capture updates, and requests made during startup retain only the latest
resize, arrangement and path plus pending keyframe requests per track. An ordered
storage worker owns incoming batches, dispatches blocking name reservations and
settings writes, and leaves data transfer concurrent. Shutdown releases native
input before waiting for the workers to finish.

Physical displays are re-enumerated once a second outside the input loop, even
when sharing is stopped. The Mac virtual display is excluded from the physical
shared desk. Changes update the UI, peers, and capture geometry.

The newest handshake attempt for a paired device owns registration and any
connection error. A disconnect closes that session's event sender before
announcing the end. A reconnect gets a fresh engine machine ID, even for the
same paired endpoint. Capture actions, input ownership, local takeover reports,
queued policy edits and transfer completions are scoped to the connection.
The injection thread releases held input when the connection ends or its
controller loses permission. Work already handed to the OS can still finish.

Both sides apply the control policy to outgoing and incoming input. Policy
edits advance the saved clock at least one step, even within a second. The
highest clock wins. For equal clocks a designated controller wins over
follow-input, then the lexicographically greater full endpoint ID wins. Relaying a
winning setting preserves its clock. A later change can select either mode.
Clock skew can still affect which independent edit wins.

## Pointer and held input

There is one shared pointer position. The computer hosting the physical screen
shows its own native cursor. The Windows viewer therefore shows the Windows
cursor and omits the Mac cursor from captured video.

Input positions use the target machine's native global coordinates: macOS points
or Windows physical pixels. Layout uses desk units for placement and speed
scaling. `Screens::native_per_desk` relates these units. Pointer reports describe
the sender's native position; placement and virtual-display messages each specify
their own coordinate spaces in `legato-proto`.

The controller tracks a remote position while local input drives another machine.
On Mac, parking/return warps contaminate the next event's delta; only that first
motion uses location correction. Real trackpads can move the hidden cursor even
when their events are dropped, so later motion must use per-event deltas.
Windows capture derives motion relative to its parked cursor. Pointer reports
keep a machine that yielded control aligned for the next takeover and also align
the viewer when the Mac's own trackpad moves over its extra display.

Keys use physical USB HID usages. The default Windows-to-Mac map sends Alt as
Command and Win as Option. The receiver repeats held keys at its own configured
rate. `Leave`, local takeover, or disconnect releases remote keys/buttons. The
controller then drops their old routes and swallows subsequent physical releases,
so they do not become unmatched releases on another machine. Drag transitions
that remain within one Mac visit retain the held button.

While a peer drives the Mac, keys posted by another Mac program (dictation, voice
control) pass through without taking control back; only a real keyboard's keys do.
Motion, clicks and scrolling take control whoever posts them, because motion and
clicks move the shared pointer and scroll-smoothing tools repost the user's own
scrolling. macOS marks the difference with the event's source process ID. A tool
that reposts the user's keys, such as some key remappers, therefore does not take
control until the pointer moves. Windows ignores all injected input here, including
motion, clicks and scrolling.

`Enter` starts a fresh input visit, including on resume after a yield. Moving
between the viewer and another screen on the same Mac during a drag keeps the
visit. `Enter`, both `Button` edges and `Scroll` carry the visit ID, a wrapping
32-bit sequence number and the absolute position. Each `Motion` datagram names
its visit and the sequence of the last such reliable position. These boundaries
keep a late move from turning a click into a drag. Within a visit the receiver
holds at most one newer position that overtook its boundary, applying it after
that event. If the final movement of a drag was lost, the receiver moves to
the release position while the button is still held. `Pointer` reports follow
the separate capture path for parking and viewer alignment.

`Enter` carries no held modifiers or lock state. Num Lock and Scroll Lock
are not shared. Automatic Secure Input
switching prevention and a warning are not implemented; password-field behavior
remains a manual validation gap. Windows elevated windows and the secure desktop
also have injection restrictions; no SYSTEM service is provided.

### Shared Caps Lock

Each sharing run chooses a random 128-bit origin and proposes its initial native
state as the baseline for an epoch of the same ID. The desired state is the
baseline flipped once for each press across all origins. The capture callback
publishes a physical toggle immediately, independently of the pointer owner.
Windows counts the first key-down and ignores Legato's tagged input. macOS uses
the accepted Caps Lock flag transition and records its own HID writes to avoid
counting them again. Mapping Caps Lock to a different key suppresses the shared
toggle. Mapping another key to Caps Lock produces one shared toggle.

Input v3 reserves the former lock kind 7 and uses two reliable messages.

- `CapsSnapshot` (9) carries the epoch, baseline and cumulative press counts.
  The first counter identifies the sender for this connection. Each side
  announces a snapshot before routing keys to a new connection. An established
  group takes precedence over a solo run. Ties, including two groups meeting,
  use the lower epoch ID. Merge each origin by maximum, preserving presses made
  while disconnected. Changing the baseline never resets an origin's count.
  Relay learned counters in snapshots so peers can converge through a third
  computer. Stop relaying once nothing changes.
- `CapsProgress` (10) carries the epoch and the sender's cumulative count. Ignore
  progress outside the agreed epoch. Until the other side announces that epoch,
  send a full snapshot so typing during connection setup stays ordered.

A restart gets a fresh origin and inherits the surviving group's baseline and
counts. With no surviving state a new group starts from a fresh baseline.
Snapshots retain disconnected origins for deduplication, up to 1,024 origins
including restarts. No counters are written to disk.

The injector processes changes in the same queue as incoming keys. It also
checks the desired state on entry. A local physical press passes through to
the OS first. Readback begins after 30 ms, with at most three local retries
and a warning if the OS still disagrees. A new target supersedes pending
work immediately. Readback never generates a network press. Typing waits
for neither a peer acknowledgment nor a readback timer.

## Connections and protocol

Unpaired devices are discovered through LAN mDNS. Both users compare and accept a
six-digit code derived from the live TLS session using the label
`legato pairing code v1`. A device accepts pairing requests only in listening
mode: while its Add a device window is open, or during `legato pair`. Others are
refused with "not in pairing mode", and the requesting app says to open Add a
device there too. Pairing allows one concurrent attempt and has timeouts; it has no
attempt-rate limiter. Paired devices reconnect
by endpoint identity using mDNS, DNS/pkarr, and iroh relays, with direct-path
upgrades where possible. Traffic is end-to-end encrypted.

The session ALPN is `legato/1` and pairing uses `legato/pair/1`. The core wire
version is 18. Both peers must upgrade together from older versions. The first
message keeps protocol 13's greeting layout so either side can report a
mismatch before exchanging feature offers. Use the same application build on
both machines for hardware validation.

Each peer sends a length-prefixed Postcard sequence of at most 32 distinct
`(feature, min, max)` triples after the greeting. All three fields are nonzero
`u16` values. Each side selects the highest shared version per feature for this
connection. Input (1) requires version 3. Layout (2) requires version 1.
If either lacks a shared version, the devices report an incompatibility and
recommend updating both. Clipboard (3), files (4) and display (5) can be
omitted independently. Clipboard files require both clipboard and files.
Desktop apps offer optional audio (6) to paired peers. CLI runs offer it only
to explicitly selected peers.
A negotiated feature describes protocol support. Local sharing settings still apply.

Clipboard and display each require feature version 2. A peer offering only
version 1 of one of these features disables just that feature. Explicit file
transfers still use files version 1.

Each subsequent control frame has a little-endian `u32` length, then three
little-endian `u16` fields for feature, selected version and message kind,
followed by the Postcard fields for that message. The 64 KiB limit includes
the six header bytes after the length. The receiver skips unnegotiated
features without decoding the body. A wrong version, unknown kind or invalid
payload in a negotiated feature ends the session. Keep IDs stable in
`legato-proto/src/control.rs` and add a new feature version for schema changes.
Datagrams and bulk streams use the negotiated versions of their respective
features. Pairing and file acknowledgments retain their existing framing.

| Transport | Contents |
| --- | --- |
| One reliable bidirectional control stream | Hello, feature offers, input except motion, placement/screens, control policy, Caps Lock, extra-display lifecycle, cursor shapes and audio signaling |
| Unreliable datagrams | Absolute `Motion` and shared-pointer `Pointer` reports with sequence numbers, and tagged Opus frames |
| Unidirectional streams | Clipboard text/PNG blobs and one ordered H.264 stream per video track |
| Bidirectional streams per file/directory | Header, file bytes if present, and acknowledgment after writing/flushing or creating a directory |

Control stream priority is 0, moving video −1, sharp video −2, and bulk transfers
−3. QUIC keep-alive is one second and the idle timeout is five seconds. There is
no application-level motion-acknowledgment or ping/pong protocol, transfer resume,
or file-content hash field. See `legato-net/src/session.rs` for framing and
`legato-proto/src/lib.rs` for the wire contract.

## Clipboard and files

The engine polls native clipboard change counters and reads supported content
with arboard. Copied text and PNG images are pushed to connected peers while
sharing, with echo suppression. It does not wait for a pointer switch, send
clipboard offers, or transmit HTML. Copied files use the file-transfer path and
become pasteable only after the complete batch arrives.

Each clipboard blob carries a little-endian 64-bit copy number before its
length. Clipboard files use the same counter in the batch ID, allocated before
the folder scan. Only a newer number on that connection can supersede a copy.
Across senders, the latest new header observed locally wins. A local clipboard
edit, cancellation, disconnect or settings toggle can invalidate a pending
write. The worker checks again after image decoding and reports files ready
only after the OS accepts the list. Change counters are polled and the native
write is not atomic with the last check. A remote copy whose first header has
yet to arrive cannot be ordered against a local edit. Superseded or interrupted
transfers can leave completed files in the temporary cache until cleanup.

Explicit sends and Windows edge drags save into `Downloads/Legato`; clipboard
files use a temporary cache. Folder scans preserve empty directories and internal
links but reject dangling links, ancestor cycles, and nested links outside the
selection. An explicit link selection selects its target. Name reservation avoids
truncating existing destinations. Failed/cancelled batches remove partial files
while preserving completed files. Finder drag-out and native drops at the remote
pointer are not implemented.

See [configuration and diagnostics](configuration.md) for paths and limits, and
[TESTING.md](../TESTING.md) for regression and hardware checks.

## Extra Mac display

The Mac creates a virtual display through an isolated private CoreGraphics API,
captures with ScreenCaptureKit, and encodes H.264 using VideoToolbox. A single slot
retains only the newest picture waiting for the encoder. Per-track bounded queues
apply network backpressure and recover with a keyframe when needed.

Adaptive quality uses independent sharp and moving video tracks. The Windows
viewer decodes and displays the newest timestamp across both tracks. Media
Foundation first tests D3D11 hardware decoding with a committed Mac color fixture;
setup failure uses software, and a live failure requests a keyframe and keeps
that track in software for the session. NV12 GPU readback and CPU copying are
included in decode timings; frames are uploaded to the viewer's shader afterward.

The display refresh rate and stream frame budget are separate. The former follows
the user's choice; the host limits encoding by stream size. Resolution changes
validate logical points, backing pixels, and refresh, selecting a matching mode
when necessary. Historical user recovery does not establish the underlying cause;
repeat the Windows-options sequence on a release candidate.

The pointer over an uncovered viewer picture forms a portal into the Mac. Each
viewer request has a fresh generation shared by every display control and both
video tracks. Each track sends this little-endian 64-bit value after its track
byte. The engine checks it before starting a decoder. Window callbacks and end
notifications also identify the viewer they belong to, so a delayed close
cannot tear down a reopened viewer. Cursor shape is sampled
on AppKit's main thread at 20 Hz while streaming, sent reliably when it changes,
and mapped to stock Windows cursors. Custom/unavailable shapes fall back to arrow.
No cursor bitmap is transmitted. The complete two-machine cursor interaction and
physical-GPU performance still need hardware checks.

## Audio transport

Desktop peers exchange the saved direction of their own link on connection and
on changes. Audio v3 (feature 6, kind 6) carries a nonzero per-pair revision
and Off, Send or Receive relative to the sender. Higher revisions win. At
equal revisions, Off wins, then the lower endpoint ID breaks a disagreement.
The apps retain Off across restarts. A peer cannot redirect an unrelated mix
or select a native device ID. The receiver uses its chosen output or pins its
current default on first use. The Mac app also offers **Follow Mac output**.
It listens for Core Audio default-output and device-list changes while the
app is running. The engine resolves the current supported default to a
physical UID on each refresh. The saved choice, gains and pairing revisions
stay unchanged across switches. CLI routes remain explicit and run-scoped.

Arrangement updates coalesce separately from per-stream controls. The
output owner sends each selected source a bounded display name (feature 6,
kind 5). Sending an empty option withdraws the invitation. Only a source that
has also selected this peer may offer a nonzero stream ID. The owner opens the
chosen endpoint and accepts, then the source starts capture and confirms.
Either peer can stop that ID. Offer, accept, started and stop are reliable
controls with kinds 1 through 4 respectively. Native device IDs stay local.
Fresh invitations and stream IDs allow switching on the same input connection.

Each media datagram contains tag `0xa1`, a little-endian `u64` stream ID, a
wrapping little-endian `u32` sequence number and 1 to 1,000 bytes of Opus
(10 ms stereo at 48 kHz). Sequence numbers advance on congestion loss. Senders
reserve 4 KiB of the 8 KiB QUIC datagram queue for input. Each connection has
a separate 12-packet audio inbox, dropping oldest first. Control overflow
fails the audio route. Audio never goes through the pointer event queue.

Desktop apps automatically save the [audio arrangement](audio.md) against
the local identity and exact pairings. A dedicated thread owns the native
handles, encoder, per-source players and output mix.
Device callbacks use preallocated, wait-free single-producer/single-consumer
PCM queues and wake the worker. The output callback sets the mix clock.
The worker drops stale capture blocks on overflow
and refills playback based on current demand. It closes the selected output
when the last source leaves. Removing an audible contributor invalidates queued
samples from the previous mix. A new connection needs a fresh offer and acceptance.
Stopping revokes the run immediately. If native startup or teardown blocks for
more than 500 ms, the worker retains its own handles until the OS returns.
An activation that finishes after cancellation cannot start sending audio.
See the [codec and jitter buffer](audio-streaming.md) for timing details.
