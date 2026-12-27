//! Virtual monitor mode: a Mac's extra display, shown in a window on a Windows PC.
//!
//! The viewer asks with `ExtendRequest`. The Mac adds a display, streams it on one video
//! stream per track (two with adaptive quality, see `legato_screen::adaptive`), and
//! replies `Extended` with where the display sits. The viewer shows whichever track's
//! picture is newest. While the pointer is over the viewer window's picture, the
//! viewer's capture sends input there (a portal).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use legato_proto::{CursorShape, Rect};
use tokio::sync::watch;

mod timing;
pub use timing::Uploads;

/// A picture from the Mac's extra display, ready to draw.
pub type ViewerFrame = Arc<Picture>;

#[derive(Debug)]
pub struct Picture {
    /// Distinguishes a first frame after reopen even when the watch
    /// channel coalesces the old viewer's final empty update.
    pub generation: u64,
    pub uploads: Uploads,
    pub nv12: legato_screen::Nv12,
    /// When decoding finished, so the viewer can tell how long it took to show.
    pub decoded_at: Instant,
    /// How long it spent on the Mac, on the network and in the decoder.
    pub mac: Duration,
    pub network: Duration,
    pub decode: Duration,
}

/// How the extra display's stream is doing, averaged over the last half second or so.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewerStats {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub received: u32,
    pub decoded: u32,
    pub published: u32,
    pub uploaded: u32,
    pub stale: u32,
    pub megabits_per_second: f32,
    /// Capture, encoding and queueing on the Mac.
    pub mac: Duration,
    /// Half the round trip.
    pub network: Duration,
    pub queue: Duration,
    pub upload: Duration,
    pub decode: Duration,
    pub relayed: bool,
    /// The worst frames: what stutters.
    pub mac_max: Duration,
    pub decode_max: Duration,
    pub queue_max: Duration,
    pub upload_max: Duration,
    /// The longest wait between pictures while they were coming (pauses of more than a
    /// quarter of a second are the screen standing still, not a stutter).
    pub longest_gap: Duration,
    /// Pictures superseded while waiting for the encoder, skipped under network
    /// backpressure, or dropped by the encoder.
    pub skipped: u32,
    /// Adaptive quality: the picture shown is the smaller one sent while the screen
    /// moves.
    pub moving: bool,
}

/// How often the stats are updated.
const STATS_EVERY: Duration = Duration::from_millis(500);
/// Longer than this between pictures is the screen standing still, not a stutter.
const STILL: Duration = Duration::from_millis(250);

/// Running totals for [`ViewerStats`].
#[derive(Debug, Default)]
struct Totals {
    frames: u32,
    received: u32,
    decoded: u32,
    published: u32,
    stale: u32,
    bytes: u64,
    mac: Duration,
    queue: Duration,
    queue_max: Duration,
    decode: Duration,
    mac_max: Duration,
    decode_max: Duration,
    longest_gap: Duration,
    skipped: u32,
}

/// A frame from the Mac, decoded, for the stats.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Decoded {
    pub(crate) outputs: u32,
    pub(crate) queue: Duration,
    /// How long it spent on the Mac.
    pub(crate) mac: Duration,
    pub(crate) decode: Duration,
}

/// The pictures of the display being shown, from all of its tracks: the newest is shown,
/// and the stats cover them all.
#[derive(Debug)]
pub(crate) struct Showing {
    uploads: Uploads,
    inner: Mutex<ShowingInner>,
    frames: watch::Sender<Option<ViewerFrame>>,
    stats: watch::Sender<Option<ViewerStats>>,
    cursor: watch::Sender<CursorShape>,
}

#[derive(Debug)]
struct ShowingInner {
    /// The timestamp and track of the picture on screen.
    newest: Option<(Duration, u8)>,
    size: (u32, u32),
    last_shown: Option<Instant>,
    totals: Totals,
    since: Instant,
    closed: bool,
    readers: Vec<tokio::task::AbortHandle>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Showing {
    fn new(
        frames: watch::Sender<Option<ViewerFrame>>,
        stats: watch::Sender<Option<ViewerStats>>,
        cursor: watch::Sender<CursorShape>,
    ) -> Self {
        Self {
            uploads: Uploads::default(),
            inner: Mutex::new(ShowingInner {
                newest: None,
                size: (0, 0),
                last_shown: None,
                totals: Totals::default(),
                since: Instant::now(),
                closed: false,
                readers: Vec::new(),
            }),
            frames,
            stats,
            cursor,
        }
    }

    /// Shows `picture` (from `track`, taken at `pts`) if it's newer than the
    /// one there. Returns whether it was.
    pub(crate) fn show(&self, track: u8, pts: Duration, picture: Picture) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return false;
        }
        if inner.newest.is_some_and(|(newest, _)| pts <= newest) {
            inner.totals.stale += 1;
            return false;
        }
        inner.totals.published += 1;
        inner.newest = Some((pts, track));
        inner.size = (picture.nv12.width, picture.nv12.height);
        let at = picture.decoded_at;
        if let Some(previous) = inner.last_shown.replace(at) {
            let gap = at.saturating_duration_since(previous);
            if gap < STILL {
                inner.totals.longest_gap = inner.totals.longest_gap.max(gap);
            }
        }
        // Under the lock, so a slower track can't show an older picture after this one.
        self.frames.send_replace(Some(Arc::new(picture)));
        true
    }

    fn received(&self, bytes: usize, skipped: u16) {
        let mut inner = self.inner.lock().unwrap();
        let totals = &mut inner.totals;
        totals.received += 1;
        totals.bytes += bytes as u64;
        totals.skipped += u32::from(skipped);
    }

    /// Counts a frame. Every [`STATS_EVERY`], publishes the stats under the same lock
    /// as close, so an old worker cannot overwrite a replacement viewer's stats.
    pub(crate) fn record(&self, frame: Decoded, network: Duration, relayed: bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return false;
        }
        let t = &mut inner.totals;
        t.frames += 1;
        t.decoded += frame.outputs;
        t.queue += frame.queue;
        t.queue_max = t.queue_max.max(frame.queue);
        t.mac += frame.mac;
        t.decode += frame.decode;
        t.mac_max = t.mac_max.max(frame.mac);
        t.decode_max = t.decode_max.max(frame.decode);
        let elapsed = inner.since.elapsed();
        if elapsed < STATS_EVERY {
            return false;
        }
        let t = std::mem::take(&mut inner.totals);
        inner.since = Instant::now();
        let secs = elapsed.as_secs_f32();
        let uploads = self.uploads.take();
        tracing::debug!(
            received = t.received,
            decoded = t.decoded,
            published = t.published,
            stale = t.stale,
            uploaded = uploads.count,
            secs,
            "Video frame counts"
        );
        self.stats.send_replace(Some(ViewerStats {
            width: inner.size.0,
            height: inner.size.1,
            fps: uploads.count as f32 / secs,
            received: t.received,
            decoded: t.decoded,
            published: t.published,
            stale: t.stale,
            uploaded: uploads.count,
            megabits_per_second: t.bytes as f32 * 8.0 / secs / 1e6,
            mac: t.mac / t.frames,
            network,
            queue: t.queue / t.frames,
            queue_max: t.queue_max,
            upload: uploads.total / uploads.count.max(1),
            upload_max: uploads.worst,
            decode: t.decode / t.frames,
            relayed,
            mac_max: t.mac_max,
            decode_max: t.decode_max,
            longest_gap: t.longest_gap,
            skipped: t.skipped,
            moving: inner
                .newest
                .is_some_and(|(_, track)| track == legato_proto::video_track::MOVING),
        }));
        true
    }

    /// Closing and every publication share this lock. After close returns, no old
    /// worker can publish or enqueue a control message, even if GPU work finishes late.
    fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        inner.closed = true;
        for reader in &inner.readers {
            reader.abort();
        }
        self.frames.send_replace(None);
        self.stats.send_replace(None);
        self.cursor.send_replace(CursorShape::Arrow);
    }

    fn is_open(&self) -> bool {
        !self.inner.lock().unwrap().closed
    }

    /// Only for quick, nonblocking effects such as enqueueing a control message.
    fn when_open(&self, effect: impl FnOnce()) {
        let inner = self.inner.lock().unwrap();
        if !inner.closed {
            effect();
        }
    }

    fn set_cursor(&self, shape: CursorShape) {
        self.when_open(|| {
            self.cursor.send_if_modified(|current| {
                if *current == shape {
                    return false;
                }
                *current = shape;
                true
            });
        });
    }

    fn decoder_started(self: &Arc<Self>, reader: tokio::task::AbortHandle) -> Option<Decoding> {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            reader.abort();
            return None;
        }
        inner.readers.push(reader.clone());
        Some(Decoding {
            showing: self.clone(),
            reader,
        })
    }
}

/// Owns a track's reader and registration before its OS thread is even spawned.
/// Dropping the spawn closure on failure, early returns, and normal exit all clean up.
#[cfg_attr(not(windows), allow(dead_code))]
struct Decoding {
    showing: Arc<Showing>,
    reader: tokio::task::AbortHandle,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Decoding {
    fn next<T>(&self, frames: &mut tokio::sync::mpsc::Receiver<T>) -> Option<T> {
        let frame = frames.blocking_recv()?;
        // Cancellation may have left frames queued. Never start decoding those.
        self.showing.is_open().then_some(frame)
    }
}

impl Drop for Decoding {
    fn drop(&mut self) {
        // Also wakes a reader awaiting network data when decoder initialization fails.
        self.reader.abort();
        let mut inner = self.showing.inner.lock().unwrap();
        inner
            .readers
            .retain(|reader| reader.id() != self.reader.id());
        if !inner.closed && inner.readers.is_empty() {
            self.showing.stats.send_replace(None);
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use host::Host;

#[cfg(target_os = "macos")]
mod queue;

#[cfg(any(target_os = "macos", test))]
async fn mirror_cursor(
    mut read: impl FnMut(tokio::sync::oneshot::Sender<CursorShape>),
    mut send: impl FnMut(CursorShape),
) {
    let mut last = None;
    let mut publish = |shape| {
        if last.replace(shape) != Some(shape) {
            send(shape);
        }
    };
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        read(tx);
        let sample = match tokio::time::timeout(Duration::from_millis(250), &mut rx).await {
            Ok(sample) => sample,
            Err(_) => {
                // A blocked/missing AppKit loop must not leave a stale resize/hand
                // cursor behind. Keep just this one pending read until it recovers.
                publish(CursorShape::Arrow);
                rx.await
            }
        };
        match sample {
            Ok(shape) => publish(shape),
            Err(_) => {
                publish(CursorShape::Arrow);
                return;
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod host {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::Result;
    use legato_net::{PathKind, Session, VideoFrame, VideoSender};
    use legato_proto::{Control, ExtendRequest, Rect, video_track};
    use legato_screen::mac::{DisplayStream, StreamConfig};

    use super::queue;

    fn to_rect(r: objc2_core_foundation::CGRect) -> Rect {
        Rect::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
    }

    fn log_config(what: &str, c: StreamConfig, relayed: bool) {
        let moving = c.moving.map_or(String::new(), |(w, h)| {
            format!(
                ", {w}x{h} while moving ({:.1} Mbps, sharp at up to {} fps)",
                f64::from(c.moving_bitrate) / 1e6,
                c.sharp_fps
            )
        });
        let path = if relayed { " [relayed]" } else { "" };
        tracing::info!(
            "{what}: {}x{}, sent at {}x{} and {} fps ({:.1} Mbps{path}){moving}",
            c.width,
            c.height,
            c.stream_width,
            c.stream_height,
            c.fps,
            f64::from(c.bitrate) / 1e6
        );
    }

    /// This Mac's extra display, streaming to one viewer.
    pub(crate) struct Host {
        generation: u64,
        request: ExtendRequest,
        relayed: bool,
        session: Arc<Session>,
        stream: Arc<DisplayStream>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    /// What the stream should be for `request`, within what the Mac can encode and
    /// adapted to whether the session currently travels via a relay.
    pub(super) fn stream_config(request: ExtendRequest, relayed: bool) -> StreamConfig {
        use legato_core::extend::{fit_within, max_fps, track_bitrates, usable_size};
        let (width, height) = usable_size(request.width, request.height);
        let stream = if request.stream_width == 0 {
            (width, height)
        } else {
            fit_within(
                usable_size(request.stream_width, request.stream_height),
                (width, height),
            )
        };
        let moving = (request.moving_width > 0)
            .then(|| {
                fit_within(
                    usable_size(request.moving_width, request.moving_height),
                    stream,
                )
            })
            .filter(|&moving| moving != stream);
        // Encoding sets the pace, at the size sent while things move.
        let pace = moving.unwrap_or(stream);
        let fps = request.fps.clamp(1, max_fps(pace.0, pace.1));
        let sharp_fps = max_fps(stream.0, stream.1);
        let (bitrate, moving_bitrate) = track_bitrates(
            request.bitrate,
            stream,
            if moving.is_some() {
                sharp_fps.clamp(1, fps.max(1))
            } else {
                fps
            },
            moving.map(|size| (size, fps)),
            relayed,
        );
        StreamConfig {
            width,
            height,
            hidpi: request.hidpi,
            stream_width: stream.0,
            stream_height: stream.1,
            moving,
            refresh: request
                .fps
                .clamp(1, *legato_core::extend::FRAME_RATES.last().unwrap_or(&60)),
            fps,
            sharp_fps,
            bitrate,
            moving_bitrate: moving_bitrate.unwrap_or(bitrate),
        }
    }

    /// Sends one track's frames, opening its stream when the first comes.
    async fn send_track(
        session: Arc<Session>,
        stream: Arc<DisplayStream>,
        generation: u64,
        track: u8,
        mut frames: queue::Receiver,
    ) {
        let result = async {
            let mut video: Option<VideoSender> = None;
            let mut delays = super::timing::Delays::new();
            while let Some(frame) = frames.recv().await {
                let started = Instant::now();
                queue::while_sending(|b| stream.set_backlogged(track, b), async {
                    let sender = match &mut video {
                        Some(sender) => sender,
                        None => video.insert(session.open_video(generation, track).await?),
                    };
                    sender
                        .send(&VideoFrame {
                            sender_time: frame.shown_at.map_or(Duration::ZERO, |t| t.elapsed()),
                            skipped: stream
                                .take_missed()
                                .saturating_add(frames.take_missed())
                                .min(u16::MAX.into()) as u16,
                            keyframe: frame.keyframe,
                            pts: frame.pts,
                            data: frame.data,
                        })
                        .await
                })
                .await?;
                delays.record(track, "open/write", started.elapsed());
                if frames.needs_keyframe() {
                    // There is room again. Re-send the cached picture even if the
                    // display became still while the network was blocked.
                    let stream = stream.clone();
                    tokio::task::spawn_blocking(move || stream.request_keyframe(track)).await?;
                }
            }
            if let Some(video) = video {
                video.finish();
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(e) = result {
            tracing::debug!("video stream ended: {e:#}");
        }
    }

    impl Host {
        pub(crate) async fn start(
            session: Arc<Session>,
            request: ExtendRequest,
            generation: u64,
            current: impl Fn() -> bool + Send + 'static,
        ) -> Result<Self> {
            let (sharp_tx, sharp_rx) = queue::channel();
            let (moving_tx, moving_rx) = queue::channel();
            let relayed = matches!(session.path(), Some((PathKind::Relay, _)));
            let config = stream_config(request, relayed);
            let stream = tokio::task::spawn_blocking(move || {
                anyhow::ensure!(current(), "viewer closed before startup");
                let stream = DisplayStream::start("Legato", config, move |frame| {
                    if frame.track == video_track::MOVING {
                        moving_tx.push(frame);
                    } else {
                        sharp_tx.push(frame);
                    }
                })?;
                anyhow::ensure!(current(), "viewer closed during startup");
                Ok::<_, anyhow::Error>(stream)
            })
            .await??;
            let stream = Arc::new(stream);
            let mut bounds = to_rect(stream.display().bounds());
            session.send(Control::Extended { generation, bounds });
            log_config("showing an extra display", config, relayed);
            let mut tasks = vec![
                tokio::spawn({
                    let session = session.clone();
                    let display = stream.display().id();
                    super::mirror_cursor(
                        move |tx| {
                            legato_screen::mac::cursor::sample_cursor(display, move |shape| {
                                let _ = tx.send(shape);
                            })
                        },
                        move |shape| {
                            session.send(Control::CursorShape { generation, shape });
                        },
                    )
                }),
                tokio::spawn(send_track(
                    session.clone(),
                    stream.clone(),
                    generation,
                    video_track::SHARP,
                    sharp_rx,
                )),
                tokio::spawn(send_track(
                    session.clone(),
                    stream.clone(),
                    generation,
                    video_track::MOVING,
                    moving_rx,
                )),
            ];
            tasks.push({
                let stream = stream.clone();
                let session = session.clone();
                tokio::spawn(async move {
                    let mut check = tokio::time::interval(Duration::from_secs(1));
                    loop {
                        check.tick().await;
                        // The user may rearrange displays in System Settings.
                        let now = to_rect(stream.display().bounds());
                        if now != bounds {
                            bounds = now;
                            session.send(Control::Extended { generation, bounds });
                        }
                    }
                })
            });
            Ok(Self {
                generation,
                request,
                relayed,
                session,
                stream,
                tasks,
            })
        }

        /// Adjusts encoder bitrates live when the transport switches between direct and
        /// relayed paths.
        pub(crate) async fn set_relayed(&mut self, relayed: bool) {
            if self.relayed == relayed {
                return;
            }
            self.relayed = relayed;
            let config = stream_config(self.request, relayed);
            let stream = self.stream.clone();
            match tokio::task::spawn_blocking(move || {
                stream.set_bitrates(config.bitrate, config.moving_bitrate)
            })
            .await
            {
                Ok(Ok(())) => log_config("extra display bitrate updated", config, relayed),
                Ok(Err(e)) => tracing::warn!("couldn't update extra display bitrate: {e:#}"),
                Err(e) => tracing::warn!("couldn't update extra display bitrate: {e}"),
            }
        }

        pub(crate) async fn request_keyframe(&self, track: u8) {
            let stream = self.stream.clone();
            // Re-encoding a still picture takes a few milliseconds.
            if let Err(error) =
                tokio::task::spawn_blocking(move || stream.request_keyframe(track)).await
            {
                tracing::warn!("couldn't request keyframe: {error}");
            }
        }

        /// Where the display is, in this Mac's native coordinates.
        pub(crate) fn bounds(&self) -> Rect {
            to_rect(self.stream.display().bounds())
        }

        pub(crate) fn display_id(&self) -> u32 {
            self.stream.display().id()
        }

        /// Tells the viewer where the display is now.
        fn report_bounds(&self) {
            let bounds = to_rect(self.stream.display().bounds());
            self.session.send(Control::Extended {
                generation: self.generation,
                bounds,
            });
        }

        /// Changes the display's size or frame rate, as the viewer asked.
        pub(crate) async fn reconfigure(&mut self, request: ExtendRequest) {
            self.request = request;
            let config = stream_config(request, self.relayed);
            let stream = self.stream.clone();
            match tokio::task::spawn_blocking(move || stream.reconfigure(config)).await {
                Ok(Ok(())) => {
                    log_config("extra display changed", config, self.relayed);
                    self.report_bounds();
                }
                Ok(Err(e)) => tracing::warn!("couldn't resize the extra display: {e:#}"),
                Err(e) => tracing::warn!("couldn't resize the extra display: {e}"),
            }
        }

        /// Moves the display in the Mac's arrangement, as the viewer asked.
        pub(crate) async fn arrange(&self, origin: legato_proto::Point) {
            let stream = self.stream.clone();
            let (x, y) = (origin.x.round() as i32, origin.y.round() as i32);
            match tokio::task::spawn_blocking(move || stream.display().set_origin(x, y)).await {
                Ok(Ok(())) => self.report_bounds(),
                Ok(Err(e)) => tracing::warn!("couldn't arrange the extra display: {e:#}"),
                Err(e) => tracing::warn!("couldn't arrange the extra display: {e}"),
            }
        }

        /// Stops streaming and removes the display.
        pub(crate) async fn stop(self) {
            for task in self.tasks {
                task.abort();
                let _ = task.await;
            }
            let stream = self.stream;
            // Stopping capture waits on ScreenCaptureKit.
            let _ = tokio::task::spawn_blocking(move || drop(stream)).await;
            tracing::info!("stopped showing the extra display");
        }
    }
}

#[cfg(windows)]
pub(crate) use viewer::decode;

#[cfg(windows)]
mod viewer {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use legato_net::{IncomingVideo, PathKind, Session, VideoFrame};
    use legato_proto::Control;
    use legato_screen::win::Decoder;
    use tokio::sync::mpsc;

    use super::{Decoded, Picture, Showing};

    /// Decodes one of the Mac's video tracks until it ends, showing its pictures in
    /// the viewer when they're the newest of any track.
    pub(crate) fn decode(mut video: IncomingVideo, session: Arc<Session>, showing: Arc<Showing>) {
        let track = video.track;
        let generation = video.generation;
        // Bounded, so a slow decoder slows the stream down (and the Mac skips pictures)
        // rather than falling ever further behind.
        let (tx, mut rx) = mpsc::channel::<(VideoFrame, Instant)>(4);
        let receiving = showing.clone();
        let reader = tokio::spawn(async move {
            loop {
                match video.next().await {
                    Ok(Some(frame)) => {
                        let received = Instant::now();
                        receiving.received(frame.data.len(), frame.skipped);
                        if tx.send((frame, received)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!("video stream ended: {e:#}");
                        break;
                    }
                }
            }
        });
        let Some(decoding) = showing.decoder_started(reader.abort_handle()) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name(format!("legato-decode-{track}"))
            .spawn(move || {
                if !showing.is_open() {
                    return;
                }
                let mut decoder = match Decoder::new() {
                    Ok(d) => d,
                    Err(e) => {
                        showing.when_open(|| {
                            session.send(Control::ExtendStop {
                                generation,
                                reason: format!("{e:#}"),
                            });
                        });
                        return;
                    }
                };
                // Pictures only make sense from a keyframe on.
                let mut synced = false;
                let mut delays = super::timing::Delays::new();
                while let Some((frame, received)) = decoding.next(&mut rx) {
                    if !synced && !frame.keyframe {
                        continue;
                    }
                    synced = true;
                    let path = session.path();
                    let network = path.map_or(Duration::ZERO, |(_, rtt)| rtt / 2);
                    let started = Instant::now();
                    let queue = started.duration_since(received);
                    match decoder.decode(&frame.data) {
                        Ok(pictures) => {
                            let decoded_at = Instant::now();
                            let decode = decoded_at - started;
                            let outputs = pictures.len() as u32;
                            if let Some(nv12) = pictures.into_iter().last() {
                                let picture = Picture {
                                    generation,
                                    uploads: showing.uploads.clone(),
                                    nv12,
                                    decoded_at,
                                    mac: frame.sender_time,
                                    network,
                                    decode,
                                };
                                showing.show(track, frame.pts, picture);
                            }
                            let decoded = Decoded {
                                outputs,
                                queue,
                                mac: frame.sender_time,
                                decode,
                            };
                            let relayed = matches!(path, Some((PathKind::Relay, _)));
                            showing.record(decoded, network, relayed);
                            delays.record(track, "decoder queue", queue);
                        }
                        Err(e) => {
                            if !showing.is_open() {
                                break;
                            }
                            tracing::debug!("{e:#}; asking for a keyframe");
                            synced = false;
                            if let Err(reset) = decoder.reset_after_error(&e) {
                                showing.when_open(|| {
                                    session.send(Control::ExtendStop {
                                        generation,
                                        reason: format!(
                                            "couldn't restart video decoding: {reset:#}"
                                        ),
                                    });
                                });
                                break;
                            }
                            showing.when_open(|| {
                                session.send(Control::Keyframe { generation, track });
                            });
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("couldn't start decoding: {e}");
        }
    }
}

/// What the viewer knows about the display it's showing.
#[derive(Debug)]
pub(crate) struct Viewing {
    pub(crate) peer: legato_net::EndpointId,
    pub(crate) generation: u64,
    /// Its pictures, from every track.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) showing: Arc<Showing>,
    /// Where the display sits on the Mac, once it exists.
    pub(crate) bounds: Option<Rect>,
    /// Where it's shown here, in native coordinates.
    pub(crate) area: Option<Rect>,
    /// The last requested placement, so layout/client changes are noticed without
    /// repeating requests when macOS nudges the display a little.
    arranged_for: Option<(legato_proto::Point, Rect)>,
}

impl Viewing {
    pub(crate) fn next_generation() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn new(
        peer: legato_net::EndpointId,
        generation: u64,
        frames: watch::Sender<Option<ViewerFrame>>,
        stats: watch::Sender<Option<ViewerStats>>,
        cursor: watch::Sender<CursorShape>,
    ) -> Self {
        cursor.send_replace(CursorShape::Arrow);
        Self {
            peer,
            generation,
            showing: Arc::new(Showing::new(frames, stats, cursor)),
            bounds: None,
            area: None,
            arranged_for: None,
        }
    }

    pub(crate) fn matches(&self, peer: legato_net::EndpointId, generation: u64) -> bool {
        self.peer == peer && self.generation == generation
    }

    pub(crate) fn cursor(&self, peer: legato_net::EndpointId, generation: u64, shape: CursorShape) {
        if self.matches(peer, generation) {
            self.showing.set_cursor(shape);
        }
    }

    /// Where the Mac should put the display so it matches where it's shown here, and
    /// where its picture is here, if that hasn't been sent already. `client` is the
    /// window's contents, where the OS reports them more exactly than `area`.
    pub(crate) fn arrangement(
        &mut self,
        layout: &legato_core::Layout,
        machine: legato_core::MachineId,
        client: Option<Rect>,
    ) -> Option<(legato_proto::Point, Rect)> {
        let (bounds, area) = (self.bounds?, self.area?);
        let origin = legato_core::extend::place_extra_display(
            layout,
            machine,
            area,
            (bounds.width, bounds.height),
        )?;
        let picture = legato_core::controller::fit_picture(
            (bounds.width, bounds.height),
            client.unwrap_or(area),
        );
        let placement = (origin, picture);
        (self.arranged_for.replace(placement) != Some(placement)).then_some(placement)
    }
}

impl Drop for Viewing {
    fn drop(&mut self) {
        self.showing.close();
    }
}

#[cfg(test)]
mod tests;
