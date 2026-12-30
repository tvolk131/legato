# Legato for Mac

The Mac app: a SwiftUI menu bar app for macOS 26+ on Apple silicon. It links the
Rust engine (`crates/legato-swift-bridge`) as a static library and shares its
identity, settings, protocol and state-directory lock with the CLI and with the
Iced app that Windows ships. Releases package it as `Legato.app`.

## Building

Requires Rust 1.99+ and Swift 6.2+ with the macOS 26 SDK. From the repository root:

```sh
native/macos/build-app.sh
open target/swiftui/Legato.app
```

The script builds a debug bridge and Swift binary, assembles the bundle with
`bundle.sh`, and signs it ad hoc (`LEGATO_SIGN_IDENTITY` picks another identity).
The development bundle's id is `io.github.tvolk131.legato.dev`, so its permissions
and login item stay apart from the released app's. It still uses this Mac's Legato
identity and state: quit the installed app first. Permissions granted to the
installed app don't carry over to a development build.

The release workflow builds the bridge and the Swift app in release mode, bundles
them with the same `bundle.sh`, and signs and notarizes the result; see
[the signing guide](../../docs/macos-signing.md). SwiftPM links the bridge from
`target/debug` unless `LEGATO_BRIDGE_LIB_DIR` points elsewhere.

## How it fits together

- `Sources/LegatoBridge/include/LegatoBridge.h` is the C ABI. The bridge uses
  JSON for commands and snapshots. The Rust tests write examples to
  `Tests/LegatoTests/Fixtures` and the Swift tests decode them.
  Regenerate them with `LEGATO_UPDATE_FIXTURES=1 cargo test -p legato-swift-bridge`.
- The engine signals a change and `AppModel` reads one snapshot. The mixer and
  diagnostics use independent watches, active only while their views are visible.
  The app loads audio outputs once at startup and keeps the latest panel in
  memory so the menu opens at its previous size while the outputs refresh.
  The `Bridge` actor runs commands and reads off the main thread.
- Arrangement editing and snapping live in `legato_engine::arrange`, shared with
  the Iced app.
- The window uses NavigationSplitView (Devices, Arrangement, Audio, Diagnostics),
  sheets for adding a device and pairing, a Settings scene (Command-comma) and
  a MenuBarExtra. Legato appears in the Dock only while its window is open.
  Closing the window leaves the engine running. Quit waits for sharing to stop
  and input to be restored.
- Opening a second copy shows the running one instead.
- "Open at login" registers `Contents/Library/LaunchAgents/<bundle id>.login.plist`
  ([LoginAgent.plist](LoginAgent.plist)) with SMAppService. It starts Legato with
  `--hidden`, in the menu bar only, and starts it again if it crashes (at most once
  a minute). The first launch replaces the Iced app's
  `~/Library/LaunchAgents/Legato.plist`, keeping it on if it was on.
- Logs go to `legato-app.log` in the state directory, like the other front ends.

The display viewer and display options are Windows-only.

## Audio and diagnostics

Choose **Follow Mac output** in Audio or from the menu bar to follow the
sound output selected in Control Center. Audio can return to speakers when
headphones disconnect. Choose a device by name to keep it pinned.
If you have one paired computer, you’ll hear it automatically. If you have
several, choose which computers to hear under **Sources**. Enable the Mac’s
own source only if its apps play elsewhere, or you’ll hear a second copy.

With Sharing on, either paired computer can start mirroring system playback,
including calls and alerts. Choose **Mirror to** to send the Mac’s sound to
another computer. It stays audible on the Mac. Legato saves the arrangement
automatically. **Off** stops audio and clears the selection. If the output
disappears, reconnect it and use Refresh or Retry.

In Diagnostics, **Save last 30 seconds** writes the recent metrics to a file.
The panel shows the path and can reveal the file in Finder.

## Tests

```sh
cargo test -p legato-swift-bridge
cargo test -p legato-engine desktop::
native/macos/test.sh
```

The bridge tests cover commands, watch updates, settings, notices and the JSON
contract. Shared engine tests cover pairing cancellation, the listener lifetime
and dashboard updates after a stall. The Swift suite decodes the contract fixtures,
checks command ordering and export results, and compares screenshots.
See [Tests/README.md](Tests/README.md) for snapshot details. CI runs both on macOS 26.

Screenshots show layout, not runtime behavior. Check these on real hardware with
the same candidate on both machines: pairing and arrangement with Windows, input
handover, clipboard and files, extra-display hosting, audio in both directions,
menu bar switching with the window closed, saved audio across a restart,
headphone removal and recovery, diagnostic exports, closing and reopening the
window during pairing, the login item and hidden launch, crash restart, and
permission retention across a signed upgrade from the Iced app.

Design references: [Apple's Liquid Glass adoption guide](https://developer.apple.com/documentation/TechnologyOverviews/adopting-liquid-glass),
[materials](https://developer.apple.com/design/human-interface-guidelines/materials),
and [native Settings](https://developer.apple.com/documentation/foundation/adding-a-settings-interface-to-your-app).
