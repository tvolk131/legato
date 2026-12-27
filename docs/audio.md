# Mirror playback to one computer

Use the same build of 0.4.0-alpha.1 or later on every participating computer.
Audio is opt-in in the CLI. The desktop apps and a plain `legato run` leave it off.
Audio works without opening a virtual display. The CLI also runs normal input,
clipboard and file sharing, with their usual settings and permissions.

**Privacy.** Mirroring can include calls, notifications, browser audio and
anything else other apps play, across outputs. Legato excludes its own
playback, never opens the microphone and never changes the system default.
It leaves the original sound audible. Protected content may be silent.

Choose the speaker or headphones directly. Legato opens one exact output ID.
macOS excludes devices identified as virtual, aggregate or multi-output.
Windows can also list virtual endpoints. Their drivers can forward audio to
several destinations, so check the selected device before sharing.

## Windows to a Mac

Pair first, quit both tray apps completely, and use `legato devices` to find
each paired device's full name or unique ID prefix. Substitute those names
for `Gaming PC` and `MacBook` below. The Windows CLI is in the archive's
`cli` directory. Each terminal needs the executable on its path or an explicit
path to it.

1. On the Mac list local outputs. Copy the ID below the physical device name.
   Listing devices starts no audio streams.

   ```sh
   legato audio-outputs
   ```

2. On the Mac accept sound from the PC at 75% volume. Use the exact output
   ID, including any spaces or punctuation. Keep the command running.

   ```sh
   legato run --audio-output 'OUTPUT_ID' --audio-from 'Gaming PC=75'
   ```

3. On Windows explicitly authorize mirroring to that Mac.

   ```powershell
   legato.exe run --mirror-to 'MacBook'
   ```

4. Start with low speaker volume. Play a non-sensitive sound on the PC.
   Listen for it on the PC and the selected Mac output. The Mac's own apps
   keep playing normally. Only the PC captures audio in this example.

Press Ctrl+C to stop sharing on either computer. The selection is never saved.
If the same paired computers reconnect during the run, they negotiate a fresh
stream with the same selection. Quit the command to revoke that consent.
If the chosen device disappears, Legato stops the route. It never selects
another speaker. Reconnect the output and restart the commands to try again.

## Other arrangements

- Reverse the roles to play Mac audio on Windows. Use `legato.exe audio-outputs`
  on Windows and quote the full ID in PowerShell. On Mac, system audio capture
  may require **Screen & System Audio Recording** access for the responsible
  app or terminal. CLI permissions can differ from the signed app's permissions.
- For several sources, pair each with the output owner. Repeat
  `--audio-from 'Laptop=60' --audio-from 'Gaming PC=80'` on the output owner.
  Each source runs its own `--mirror-to` command. Gain is 0–100, with 100 as
  the default. A zero gain mutes the mix contribution and still receives audio.
- If the receiving computer's own apps play elsewhere, add `--audio-local 60`
  to its output command to mirror them into the same mix. This explicitly
  starts local capture while a remote source participates. Its audio stays on
  that computer. Omit this option when apps already use the chosen device or
  you can hear a delayed second copy.
- Change the selected output, participants or gains by restarting the commands.
  Audio selection is independent of which computer controls the pointer.

## Hardware verification

Record OS, architecture, build and output type. Check both directions with
a known signal and silence. Verify only the authorized peers can hear it.
Disconnect the selected headphones during playback and confirm the log reports
device loss, the source stops mirroring and no other speaker takes over.
Check input during that failure. Repeat with several sources at different
volumes and with the viewer, file transfers, sleep/wake and a network change.
Check for increasing delay during a long session. Use `-v` for end-of-stream
playout counters. Concealment can include pauses at the end of sounds.

For native-only checks see [Windows](windows-audio.md) and [macOS](macos-audio.md).
The [streaming notes](audio-streaming.md) describe buffering and resampling.
