# Mirror playback to one computer

Install the same build on all participating computers. The apps support audio
starting in 0.4.0-alpha.2. Protocol 17 requires updating both ends, including
CLI users. Audio starts off by default. It works without a virtual display
and independently of who controls the pointer.

**Privacy.** Mirroring can include calls, notifications, browser audio and
anything else other apps play, across outputs. Legato excludes its own
playback, never opens the microphone and never changes the system default.
It leaves the original sound audible. Protected content may be silent.

Choose the speaker or headphones directly. Legato opens one exact output ID.
macOS excludes devices identified as virtual, aggregate or multi-output.
Windows can also list virtual endpoints. Their drivers can forward audio to
several destinations, so check the selected device before sharing.

## Play your Windows PC through your Mac

1. Pair the computers and start sharing on both. Open **Audio** on the Mac.
   Choose a local output, for example **MacBook Pro · Studio Headphones**.
2. Under **Sources**, turn on the Windows PC. This lets it see the selected
   output name and play here. The Mac keeps its other device names private.
3. On the PC open **Audio → Choose output…**. Under **Paired computers**,
   select the Mac. Choosing it authorizes mirroring system playback to that
   computer. If you selected it first, **Awaiting approval** means the Mac
   still needs to connect and allow this PC.
4. Play a non-sensitive sound at low volume. Look for active meters on both
   computers. Adjust the PC’s contribution on the Mac. The PC still plays
   its original sound. Mac apps that already use those headphones need no
   extra routing.

For more sources, repeat steps 2 and 3 for each paired computer. For the
reverse direction, select the physical output on Windows and approve the Mac,
then select **Mirror to** on the Mac. Check **System Settings → Privacy &
Security → Screen & System Audio Recording** for the signed app if macOS
requests access or playback from the Mac is silent.

### Switch and stop

- Switch physical outputs on the computer that owns them. Use the Mac menu
  bar or Windows tray for quick changes. The other computers follow the
  owner’s current selection. Each source sends to one paired computer at a
  time. It cannot forward the received mix.
- A source’s volume and mute controls affect the mirror. On the sender,
  mute pauses capture. On the receiver, mute silences that contribution
  while continuing to receive it. Disable the source to revoke approval.
- When the owner’s own apps play elsewhere, enable its local source to add a
  mirrored copy while a remote source participates. Leave this off if those
  apps already use the chosen output. Switching physical outputs keeps peer
  approvals and clears this local option.
- If a device disconnects, Legato stops playing on it. It never chooses
  replacement speakers. Reconnect it and use **Retry**, or choose a
  different output. **Refresh** updates the list when a device is missing.
- **Remember this arrangement** is opt-in on each computer. Turn it on at
  both ends to resume across launches. Temporary choices last until sharing
  stops. Changing roles clears the previous approvals. Choosing **Off**
  clears the selection and saved settings on this computer and leaves input
  sharing running. Unpairing invalidates that pairing’s approval.

Open [Diagnostics](diagnostics.md) on the receiver to check buffering, clock
correction and packet counters. Save a report immediately after a dropout.

## Windows to a Mac from the CLI

CLI options apply only to the current run. A plain `legato run` ignores
saved desktop audio settings. The CLI also runs normal input, clipboard and
file sharing, with their usual settings and permissions.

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

### Other CLI arrangements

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
Check input during that failure. In the apps, switch outputs while dragging
a window, mute each source separately and revoke one approval. Confirm
restarting each app restores only remembered selections. Unpair and pair
again, then confirm both sides must opt in again. Repeat with several sources at different
volumes and with the viewer, file transfers, sleep/wake and a network change.
Check for increasing delay during a long session. Use `-v` for end-of-stream
playout counters. Concealment can include pauses at the end of sounds.

For native-only checks see [Windows](windows-audio.md) and [macOS](macos-audio.md).
The [streaming notes](audio-streaming.md) describe buffering and resampling.
