# macOS system audio

`legato_audio::mac::Backend` is a native backend for Apple silicon on macOS 26+.
For CLI routing see [audio mirroring](audio.md). Listing outputs reads device
metadata only. Playback uses an output-only HAL Audio Unit pinned to a Core Audio
device UID. The app's **Follow Mac output** option listens for changes to
the default playback device and reopens playback on its UID. Selecting a
device by name pins that UID. Neither mode changes the system default.

## Permission and behavior

The desktop apps can start or resume a route chosen on either paired computer.
The CLI requires an explicit audio option. A private Core Audio process tap
captures a stereo mix of other apps, excluding the current Legato process. The
private aggregate contains only that tap. It never opens the microphone or a
screen capture stream. Mirror leaves the original audio playing. Redirect uses
`CATapMutedWhenTapped` for the duration of the read. It makes no persistent volume
or routing changes.

The app's `NSAudioCaptureUsageDescription` explains the first-use prompt. Check
**System Settings → Privacy & Security → Screen & System Audio Recording** for
the responsible app and relaunch it if requested. A terminal test and the signed
app can have different grants. Core Audio can supply silence when permission is
missing or material is protected. Silent samples alone cannot establish whether
access was granted. Verify with known audible, unprotected sound in another app.

Open, poll and drop on a control thread. Callbacks must return promptly without
blocking, allocating, logging or touching the UI. Capture expects one stereo
float PCM stream, interleaved or planar, at an integral sample rate. The caller
handles buffering and resampling. Poll
`AudioStream::check()` regularly, for example every 250 ms, and **drop the stream
on the first error** to end any redirect. Device loss, changed format or rate,
callback failure, or three seconds without callback progress require a new
stream. Re-enumerate outputs and confirm the selected UID is still available.
If Core Audio refuses to unregister a callback, teardown logs a warning and
keeps an inert context alive so a late native callback cannot use freed memory.

## Opt-in hardware checks

Normal tests use synthetic buffers. These ignored tests never write audio to
disk. The first two commands check process and device metadata without opening
a stream. Run the remaining checks individually on a test Mac with permission
to capture other apps. Lower the output volume first and use the exact UID from
`list_outputs`.

```sh
cargo test --locked -p legato-audio --lib -- --ignored --exact mac::hal::resolves_own_process_before_opening_a_stream
cargo test --locked -p legato-audio --test mac_audio -- --ignored --exact list_outputs --nocapture
export LEGATO_AUDIO_OUTPUT_UID='chosen device UID'
cargo test --locked -p legato-audio --test mac_audio -- --ignored --exact playback
```

Check that only the chosen device plays the quiet two-second tone, even with
another default. Repeat while unplugging that output. Expect an error and no
fallback. Then play steady audio in another app for each five-second capture.

```sh
LEGATO_AUDIO_CAPTURE=mirror cargo test --locked -p legato-audio --test mac_audio -- --ignored --exact capture
LEGATO_AUDIO_CAPTURE=redirect cargo test --locked -p legato-audio --test mac_audio -- --ignored --exact capture
```

Confirm local playback continues in Mirror, silences during Redirect and
resumes immediately on drop. Repeat start/stop, check for leftover devices and
verify first-run denial and recovery on a clean test account. Also verify
permission behavior with the signed app once integrated.

After a successful capture, silence all other apps and notifications. The test
tone should be audible on the selected device and absent from the tap.

```sh
LEGATO_AUDIO_CAPTURE=exclusion cargo test --locked -p legato-audio --test mac_audio -- --ignored --exact self_exclusion
```
