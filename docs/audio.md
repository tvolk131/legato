# Mirror playback to one computer

Install the same build on all participating computers. Protocol 18 requires
updating both ends, including CLI users. Audio starts off by default. It
works without a virtual display and independently of who controls the pointer.

**Only pair computers you trust.** While Sharing is on, any paired desktop
can start mirroring system audio in either direction without a second prompt
from Legato. The app shows a notice when another computer selects your
audio. Mirroring can include calls, notifications, browser audio and
anything else other apps play, across outputs. Legato excludes its own
playback, never opens the microphone and never changes the system default.
It leaves the original sound audible. Protected content may be silent.

Legato opens one physical output at a time.
macOS excludes devices identified as virtual, aggregate or multi-output.
Windows can also list virtual endpoints. Their drivers can forward audio to
several destinations, so check the selected device before sharing.

## Play your Windows PC through your Mac

Pair the computers and start Sharing on both. Choose one of these ways to
set up audio.

- **From the Mac**, open **Audio** or the menu bar picker. Choose
  **Follow Mac output** or a named speaker or headset. If the PC is your only paired
  computer, you’re done. If you have several, choose the computers to hear
  under **Sources** in Audio.
- **From the PC**, open **Audio → Choose output…** and select the Mac.
  The Mac uses its selected speaker. If it has none selected, it saves its
  current system output. To switch speakers later, use the Mac.

Play a quiet test sound. Check the meters on both computers and adjust the
PC’s volume in the Mac’s mixer. The PC still plays the original sound.
Mac apps that already use those speakers need no extra routing.

To reverse direction, choose the PC’s speakers on Windows or choose
**Mirror to** on the Mac. Check **System Settings → Privacy &
Security → Screen & System Audio Recording** for the signed app if macOS
requests access or playback from the Mac is silent.

### Switch between AirPods and speakers

Select **Follow Mac output** once on the Mac. When macOS changes its sound
output, Legato moves the incoming mix to that device even with the menu
closed. Check the selected output in Control Center if connecting AirPods
doesn’t switch playback. Legato follows macOS and leaves its settings alone.

**Sound can return to the speakers when headphones disconnect.** For private
listening, choose the headphones by name. Named outputs stay pinned. Existing
saved choices keep their behavior until you change them.

### Switch and stop

- Switch physical outputs on the computer that owns them. Use the Mac menu
  bar or Windows tray for quick changes. The other computers follow the
  owner’s current selection. Each source sends to one paired computer at a
  time. It cannot forward the received mix.
- A source’s volume and mute controls affect the mirror. On the sender,
  mute pauses capture. On the receiver, mute silences that contribution
  while continuing to receive it. Disable the source to stop its stream.
- When the owner’s own apps play elsewhere, enable its local source to add a
  mirrored copy while a remote source participates. Leave this off if those
  apps already use the chosen output. Switching speakers keeps the selected
  computers and clears this local option.
- If a named device disconnects, Legato stops playing on it. Reconnect it
  and use **Retry**, or choose a different output. **Follow Mac output**
  pauses while macOS has no supported default and resumes when one is available.
- Both apps save changes automatically. Stopping Sharing pauses audio.
  Restarting or reconnecting restores the arrangement. If only one computer
  had saved an arrangement in an older build, select the output again or
  use **Retry** to apply it to both computers.
- **Off** clears the selection and stops those streams on both ends. It also
  works offline and takes effect on the other computer when it reconnects.
  Other inputs and unrelated sources keep working. A paired computer can
  start a new arrangement later. To withdraw trust, stop Sharing or unpair.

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
Select **Follow Mac output** and close the menu. Switch from MacBook speakers
to AirPods and back using Control Center. Check that playback follows each
switch and that the volume setting survives. Then choose the headphones by
name and disconnect them. Confirm mirroring stops and no other speaker takes over.
Check input during that failure. In the apps, switch outputs while dragging
a window, mute each source separately and disable one. Set up Windows to Mac
from just the Mac, then from just the PC. Verify the exact speaker and mix
survive a restart. Turn audio off while disconnected and confirm it stays off
after reconnecting. Unpair and pair again, then confirm the old route stays
inactive until a new choice. Repeat with several sources at different
volumes and with the viewer, file transfers, sleep/wake and a network change.
Check for increasing delay during a long session. Use `-v` for end-of-stream
playout counters. Concealment can include pauses at the end of sounds.

For native-only checks see [Windows](windows-audio.md) and [macOS](macos-audio.md).
The [streaming notes](audio-streaming.md) describe buffering and resampling.
