# Windows 11 audio backend

`legato_audio::win::Backend` provides local I/O on Windows 11 x64 and ARM64.
There is no app control or network transport in this phase. Listing active
render endpoints reads their IDs, names and multimedia default without
starting a stream. Playback opens only the selected ID in shared mode.
A missing output is an error. Re-enumerate and explicitly choose another one.

Mirror uses [WASAPI process loopback](https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/ApplicationLoopback)
across outputs, excluding the current process and its descendants. It leaves
local playback audible and never opens a microphone. Other apps' calls,
notifications and any microphone audio they play through the system may be
included. Protected or exclusive playback may be unavailable. Silence can
produce zero samples or no packets. There is no endpoint-loopback fallback.

Both callbacks use 48 kHz stereo floats. WASAPI handles device conversion.
Callbacks must return promptly. Poll `AudioStream::check()` even while idle.
Drop the handle to stop and join its worker. Device errors require a new
stream. Legato does not change the Windows default or follow default changes.

## Validate on hardware

Run these ignored tests separately in PowerShell on each architecture.
Use non-sensitive audio and low speaker volume. The tests keep no recordings
and write no audio files. Record the build, Windows version, architecture,
output type and results. Cross-compilation does not test the Windows audio path.

1. Compare names and the starred default with Windows Sound settings. Copy
   the complete ID of a non-default output if possible.

   ```powershell
   cargo test --locked -p legato-audio --test windows_audio enumerate_render_outputs -- --ignored --nocapture
   ```

2. Play a sustained sound from an unrelated app. Confirm local playback
   continues while the three-second capture test detects a signal.

   ```powershell
   cargo test --locked -p legato-audio --test windows_audio mirror_another_process -- --ignored --nocapture
   ```

3. Silence other apps and notifications. The next test captures while playing
   a one-second quiet tone. Listen for it only on the chosen output and
   confirm the default stays unchanged. Run step 2 first because a dead
   capture stream could also pass a silence check.

   ```powershell
   $env:LEGATO_TEST_OUTPUT_ID = '<paste the full endpoint ID>'
   cargo test --locked -p legato-audio --test windows_audio play_selected_output -- --ignored --nocapture
   ```

4. Repeat after switching the default and with a USB output at 44.1 kHz.
   Unplug it during playback and check for a reported error and no switch
   to speakers. With the output still unplugged, verify its ID is rejected.

   ```powershell
   cargo test --locked -p legato-audio --test windows_audio reject_disconnected_output -- --ignored --nocapture
   ```

   Reconnect, enumerate again and repeat to check cleanup and reopening.

## Redirect feasibility

Process loopback copies playback and offers no way to suppress it locally.
Muting a device or individual sessions would affect unrelated sound, miss
new sessions or outputs, and risk leaving settings changed after a crash.
Redirect fails before activation. A future implementation would need a
separate routing mechanism, potentially a signed virtual audio endpoint,
with explicit routing, coverage for new sessions and reliable restoration
on disconnect or crash.
