# Configuration and diagnostics

The tray app and CLI share state. Quit the app from its tray/menu-bar menu before
running CLI commands, including `legato doctor`; closing the window leaves the
app running. Only one process can hold a particular state directory's lock.

## State and settings

| Platform | Default state directory |
| --- | --- |
| macOS | `~/Library/Application Support/io.github.tvolk131.Legato/` |
| Windows | `%APPDATA%\tvolk131\Legato\data\` |

`LEGATO_HOME` overrides this directory for both front ends. CLI `--home DIR`
overrides the environment setting. Separate directories give separate identities,
pairings, and settings; they are useful for isolated tests.

| File | Purpose |
| --- | --- |
| `identity.key` | Persistent private device identity; keep it private |
| `peers.json` | Paired identities, pairing instances and names |
| `audio.json` | Automatically saved desktop output, sources, gains and per-pair revisions, including Off |
| `legato.toml` | Arrangement, switching, keys, scrolling, control policy, clipboard and extra-display settings |
| `screens.json` | Remembered peer display configurations |
| `legato.lock` | OS file lock held while the engine runs; a leftover file alone is harmless |
| `legato-app.log` | Current app run's diagnostics |
| `legato-app.previous.log` | Previous run's log, including the crash before an automatic restart |

The identity is stored in a file, not an OS keychain; signing does not migrate it.
Quit Legato before externally editing `legato.toml`, then restart to load it.
Prefer the app's controls for ordinary edits. TOML sections and defaults are
defined in [`config.rs`](../crates/legato-engine/src/config.rs); unknown fields are
rejected. Pairing and settings survive replacing the application binary.

### Device IDs and placement

`legato layout` and `legato unpair` accept a device name or a unique ID prefix.
Both commands check all pairings, including offline devices. If more than one
device matches, use a full ID from the error message.

Settings version 2 stores the full endpoint ID for each neighbor and for the
designated controller. With no `controller` in `[control]`, control follows input.
An unavailable controller stays selected until you change it or a newer policy
arrives. Each `[neighbor.<full ID>]` table has one position.

- `kind = "anchored"` comes from `legato layout`. It uses `side`, a one-based
  `display` number, and optional `align` and `nudge` along the shared edge.
- `kind = "absolute"` comes from the arrangement editor. It stores the top-left
  of the peer's display group in desk units, such as `top_left = [416.0, 1440.0]`.

On first load, Legato saves the unversioned file as `legato.toml.v1.bak` and
replaces `legato.toml` atomically. An existing backup is preserved.
An old `offset` takes precedence over its accompanying anchor fields. Device
prefixes must identify one paired device, or for the controller, one paired
device or this computer. Full IDs survive even when the device is unpaired.
Legato leaves the file untouched and reports an error if a prefix is ambiguous
or unknown, two entries refer to the same device, or the version is unsupported.
For a prefix error, replace the prefix with the full ID from `peers.json` or the
device's own settings. Older Legato versions cannot read version 2. To
downgrade, quit Legato, set aside the new settings and copy the original backup
back to `legato.toml`. The backup contains the settings from the first upgrade.

## Transfers

Explicit sends and Windows edge drops save to the user's `Downloads/Legato`
folder (or a `Legato` folder in the system temporary directory if Downloads cannot
be resolved). Files received for clipboard pasting use the system temporary directory
under `legato-clipboard`. Do not delete that cache while its file list is still
needed for pasting.

Clipboard text is limited to 8 MiB, images to 67,108,864 total pixels (8192×8192),
and a copied-file batch to 512 MiB. Encoded clipboard blobs are also bounded by
the protocol's 64 MiB limit. Use an explicit send for larger file batches; explicit
sends have no configured total-byte cap. They still depend on destination disk space.

## Reporting a problem

Keep the app version, both operating-system versions, display arrangement, exact
steps, and relevant log lines. `legato doctor` prints display, permission, network,
and paired-device diagnostics. The CLI logs to stderr; `-v` selects debug and
`-vv` trace logging. `LEGATO_LOG` overrides the log filter for either front end,
for example `LEGATO_LOG=debug` before launching from a terminal.

In the Windows viewer, **F10** toggles stream statistics and **F11** toggles full
screen. Save an F10 screenshot together with the decoder backend and timing log
lines. Decode time includes GPU waiting and NV12 readback/copy; the GPU-wait field
alone cannot identify a transfer bottleneck. The network component is estimated
from half the round trip. Queue time runs from receipt of the complete frame
through the start of decoding, including waits for space. Upload time runs from
decode completion through submission of the texture writes. FPS counts uploads,
not GPU presentation. The total is a stage estimate, not motion-to-photon latency.
Use sustained motion to assess throughput; a still screen's low frame rate is not
a throughput measurement.

F10 counts received frames, decoder outputs, pictures published to the viewer,
uploads, stale pictures rejected by timestamp, and Mac skips in each reporting
window. Stages can cross a window boundary. The gap measures publication, not
presentation. Compare the Mac capture/encode counts with `Video stage delay`
logs (per-track p50/p95/p99 in microseconds, up to 5 seconds or 1024 samples).
Mac open/write measures handing data to the connection, not acknowledgement;
it is reported separately rather than added to the F10 estimate.

The app attempts one automatic restart after a main-thread crash, suppressing
another restart within a minute. Preserve both logs when investigating a crash.
GPU errors are logged, but recovery does not establish the underlying cause.

For permission problems, check Accessibility and Input Monitoring for input
sharing, Screen Recording on the Mac hosting the extra display, and Local Network
access when prompted. Older ad-hoc alpha upgrades may need fresh grants. See
[macOS signing](macos-signing.md) and the
[release hardware gates](releases/0.3.0-plan.md) before resetting permissions.
