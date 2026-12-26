//! Input-sharing sessions with paired peers.
//!
//! Exactly one connection per pair of machines: the machine with the smaller id dials,
//! the other accepts. (iroh also misbehaves with several connections to one peer.)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::endpoint::{
    ConnectError, ConnectingError, Connection, ConnectionError, PathList, RecvStream, SendStream,
};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointId};
use legato_proto::features::{self, Negotiated};
use legato_proto::{
    Control, Datagram, Greeting, Hello, PROTOCOL_VERSION, SESSION_ALPN, Screens, VideoFrameHeader,
};
use n0_future::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::timeout;

use crate::Shared;
use crate::framing::{expect_frame, read_payload, write_frame};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const BLOB_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_STALL_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_ACK_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_BUFFER_SIZE: usize = 256 * 1024;
const MISMATCH_GRACE: Duration = Duration::from_secs(2);
pub(crate) const MAX_CONCURRENT_BLOBS: usize = 4;
pub(crate) const MAX_CONCURRENT_FILES: usize = 8;
pub(crate) const MIN_BACKOFF: Duration = Duration::from_secs(1);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(10);
pub(crate) const ISSUE_BACKOFF: Duration = Duration::from_secs(60);
/// Stream priorities: input (the control stream, 0) beats video, which beats bulk data.
/// Adaptive quality's moving picture goes ahead of the sharp one, so a big sharpening
/// frame never holds up the next moving one.
const MOVING_VIDEO_PRIORITY: i32 = -1;
const VIDEO_PRIORITY: i32 = -2;
const BULK_PRIORITY: i32 = -3;

/// Actionable reason a paired peer cannot connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerIssue {
    /// The peer speaks a different wire protocol version.
    ProtocolMismatch {
        peer_protocol: u16,
        peer_version: String,
        our_protocol: u16,
    },
    /// Core greetings agree but a required feature has no common version.
    FeatureMismatch {
        feature: &'static str,
        peer_version: String,
    },
    /// The peer no longer has this machine paired.
    NotPaired,
}

#[derive(Debug)]
pub enum SessionEvent {
    Connected(Arc<Session>),
    /// The peer's selected transport path changed (for example from relay to direct).
    PathChanged {
        peer: EndpointId,
        path: Option<(PathKind, Duration)>,
    },
    /// A connection attempt failed for a reason the user can act on.
    PeerIssue {
        peer: EndpointId,
        issue: PeerIssue,
    },
    Control {
        peer: EndpointId,
        msg: Control,
    },
    Datagram {
        peer: EndpointId,
        msg: Datagram,
    },
    /// A small bulk transfer (clipboard contents), read into memory.
    Blob {
        peer: EndpointId,
        tag: u8,
        data: Vec<u8>,
    },
    /// A file transfer. Read it with [`IncomingFile::recv`].
    File {
        peer: EndpointId,
        file: IncomingFile,
    },
    /// A video stream (virtual monitor mode). Read frames with [`IncomingVideo::next`].
    Video {
        peer: EndpointId,
        video: IncomingVideo,
    },
    Disconnected {
        peer: EndpointId,
        reason: String,
    },
}

/// A file arriving on its own stream.
#[derive(Debug)]
pub struct IncomingFile {
    pub header: legato_proto::FileHeader,
    recv: Option<RecvStream>,
    reply: Option<SendStream>,
    permit: Option<OwnedSemaphorePermit>,
}

impl IncomingFile {
    /// Streams the file's bytes into `out`. Can only be called once.
    pub async fn recv(&mut self, out: &mut (impl tokio::io::AsyncWrite + Unpin)) -> Result<u64> {
        self.recv_with_timeout(out, FILE_STALL_TIMEOUT).await
    }

    pub(crate) async fn recv_with_timeout(
        &mut self,
        out: &mut (impl tokio::io::AsyncWrite + Unpin),
        stall_timeout: Duration,
    ) -> Result<u64> {
        let mut recv = self.recv.take().context("already received")?;
        let size = self.header.size.unwrap_or(0);
        let mut copied = 0u64;
        if size > 0 {
            let mut buf = vec![0u8; FILE_BUFFER_SIZE.min(size as usize)];
            while copied < size {
                let want = ((size - copied) as usize).min(buf.len());
                let read = match timeout(stall_timeout, recv.read(&mut buf[..want])).await {
                    Ok(read) => read?,
                    Err(_) => {
                        let _ = recv.stop(1u32.into());
                        bail!("timed out receiving file");
                    }
                };
                let Some(n) = read else {
                    bail!("expected {size} bytes, got {copied}");
                };
                out.write_all(&buf[..n]).await?;
                copied += n as u64;
            }
        }
        let mut extra = [0u8; 1];
        let trailing = match timeout(stall_timeout, recv.read(&mut extra)).await {
            Ok(read) => read?,
            Err(_) => {
                let _ = recv.stop(1u32.into());
                bail!("timed out waiting for end of file");
            }
        };
        if trailing.is_some() {
            let _ = recv.stop(1u32.into());
            bail!("file exceeds its declared size");
        }
        Ok(copied)
    }

    /// Acknowledge the application's save result, only after flushing its output.
    /// A missing acknowledgment is a failed transfer, never a successful save.
    pub async fn complete(mut self, result: &Result<()>) -> Result<()> {
        if result.is_err()
            && let Some(mut recv) = self.recv.take()
        {
            let _ = recv.stop(1u32.into());
        }
        let ack = async {
            let mut reply = self.reply.take().context("already acknowledged")?;
            let result: std::result::Result<(), String> = result
                .as_ref()
                .map(|_| ())
                .map_err(|e| format!("{e:#}").chars().take(1024).collect());
            write_frame(&mut reply, &result).await?;
            reply.finish()?;
            Ok(())
        }
        .await;
        self.permit.take();
        ack
    }
}

/// One frame from a video stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// How long the sender spent on it before sending (see [`VideoFrameHeader`]).
    pub sender_time: Duration,
    /// Pictures the sender skipped or dropped just before this one.
    pub skipped: u16,
    /// When the picture appeared, from the start of the stream (the same clock on every
    /// track).
    pub pts: Duration,
}

/// A video stream arriving from a peer.
#[derive(Debug)]
pub struct IncomingVideo {
    /// Which [`legato_proto::video_track`] it carries.
    pub track: u8,
    recv: RecvStream,
}

impl IncomingVideo {
    /// The next frame, or `None` once the stream ends.
    pub async fn next(&mut self) -> Result<Option<VideoFrame>> {
        let mut header = [0u8; VideoFrameHeader::SIZE];
        match self.recv.read_exact(&mut header).await {
            Ok(()) => {}
            Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let header = VideoFrameHeader::decode(header).context("bad video frame header")?;
        let mut data = vec![0u8; header.len as usize];
        self.recv.read_exact(&mut data).await?;
        Ok(Some(VideoFrame {
            data,
            keyframe: header.keyframe,
            sender_time: Duration::from_micros(header.sender_us.into()),
            skipped: header.skipped,
            pts: Duration::from_micros(header.pts_us),
        }))
    }
}

/// Sends frames on a video stream, in order.
#[derive(Debug)]
pub struct VideoSender {
    send: SendStream,
}

impl VideoSender {
    /// Resolves once the frame is handed to the connection (not when it arrives).
    /// `frame.sender_time` is how long this machine has spent on it so far.
    pub async fn send(&mut self, frame: &VideoFrame) -> Result<()> {
        let header = VideoFrameHeader {
            len: frame.data.len().try_into().context("frame too large")?,
            keyframe: frame.keyframe,
            sender_us: frame.sender_time.as_micros().min(u32::MAX.into()) as u32,
            skipped: frame.skipped,
            pts_us: frame.pts.as_micros() as u64,
        };
        self.send.write_all(&header.encode()).await?;
        self.send.write_all(&frame.data).await?;
        Ok(())
    }

    pub fn finish(mut self) {
        let _ = self.send.finish();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Straight between the two machines (LAN, or hole-punched).
    Direct,
    /// Through a relay server.
    Relay,
}

/// Latest-wins mailbox for outbound blobs of a single tag.
#[derive(Debug, Default)]
struct BlobSlot {
    pending: std::sync::Mutex<Option<Bytes>>,
    notify: Notify,
}

/// A live session with one peer. Sending never blocks, so it's safe from input hooks.
#[derive(Debug)]
pub struct Session {
    pub peer: EndpointId,
    /// The peer's `Hello`.
    pub remote: Hello,
    /// Features supported by both endpoints for the lifetime of this connection.
    pub features: Negotiated,
    pub(crate) audio: Option<Arc<crate::audio::Inbox>>,
    pub(crate) conn: Connection,
    control: mpsc::UnboundedSender<Control>,
    datagram_failed: AtomicBool,
    blobs: std::sync::Mutex<HashMap<u8, Arc<BlobSlot>>>,
}

impl Session {
    /// Returns false if this feature is unavailable or the session has ended.
    pub fn send(&self, msg: Control) -> bool {
        self.features.supports(msg.feature()) && self.control.send(msg).is_ok()
    }

    /// Sends an unreliable datagram. Returns false if it couldn't be sent.
    pub fn send_datagram(&self, msg: &Datagram) -> bool {
        let mut buf = [0u8; 32];
        let bytes = Bytes::copy_from_slice(legato_proto::encode_datagram_into(msg, &mut buf));
        match self.conn.send_datagram(bytes) {
            Ok(()) => {
                self.datagram_failed.store(false, Ordering::Relaxed);
                true
            }
            Err(e) => {
                if !self.datagram_failed.swap(true, Ordering::Relaxed) {
                    tracing::debug!(peer = %self.peer.fmt_short(), "dropping datagram: {e}");
                }
                false
            }
        }
    }

    /// How the connection currently travels, and its round-trip time.
    pub fn path(&self) -> Option<(PathKind, Duration)> {
        selected_path(&self.conn.paths())
    }

    pub fn close(&self) {
        self.close_with(0, b"closed");
    }

    pub(crate) fn close_with(&self, code: u32, reason: &[u8]) {
        self.conn.close(code.into(), reason);
    }

    /// Sends a blob on its own stream, below input in priority, without waiting.
    ///
    /// Outbound blobs for the same `tag` are latest-wins: if a previous blob of the
    /// same tag is still in flight when a newer one is queued, the older stream is
    /// reset and replaced so a slow transfer cannot overwrite a newer clipboard copy.
    pub fn send_blob(&self, tag: u8, data: impl Into<Bytes>) {
        if tag != legato_proto::blob::CLIPBOARD
            || !self.features.supports(features::CLIPBOARD)
            || self.conn.close_reason().is_some()
        {
            return;
        }
        let slot = {
            let mut blobs = self.blobs.lock().unwrap();
            blobs
                .entry(tag)
                .or_insert_with(|| {
                    let slot = Arc::new(BlobSlot::default());
                    tokio::spawn(blob_sender(self.conn.clone(), tag, slot.clone()));
                    slot
                })
                .clone()
        };
        *slot.pending.lock().unwrap() = Some(data.into());
        slot.notify.notify_one();
    }

    /// Streams a file below input in priority. Resolves only after the receiver saves it.
    pub async fn send_file(
        &self,
        header: legato_proto::FileHeader,
        data: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> Result<()> {
        if !self.features.allows_file(header.purpose) {
            bail!("file sharing is unavailable for this peer");
        }
        let (mut send, mut reply) = self.conn.open_bi().await?;
        send.set_priority(BULK_PRIORITY)?;
        let size = header.size.unwrap_or(0);
        write_frame(&mut send, &header).await?;
        let sending = async {
            let mut sent = 0u64;
            if size > 0 {
                let mut buf = vec![0u8; FILE_BUFFER_SIZE.min(size as usize)];
                while sent < size {
                    let want = ((size - sent) as usize).min(buf.len());
                    let n = data.read(&mut buf[..want]).await?;
                    if n == 0 {
                        bail!("file changed while sending ({sent} of {size} bytes)");
                    }
                    send.write_all(&buf[..n]).await?;
                    sent += n as u64;
                }
            }
            send.finish()?;
            Ok::<_, anyhow::Error>(())
        };
        let saved = expect_frame::<std::result::Result<(), String>>(&mut reply);
        tokio::pin!(saved);
        tokio::select! {
            result = sending => result?,
            saved = &mut saved => {
                match saved? {
                    Ok(()) => bail!("receiver acknowledged before the file was sent"),
                    Err(reason) => bail!("receiver could not save the file: {reason}"),
                }
            }
        }
        let saved: std::result::Result<(), String> = timeout(FILE_ACK_TIMEOUT, saved)
            .await
            .context("timed out waiting for the receiver to save the file")??;
        saved.map_err(|reason| anyhow::anyhow!("receiver could not save the file: {reason}"))
    }

    /// Opens a stream to the peer for one [`legato_proto::video_track`].
    pub async fn open_video(&self, track: u8) -> Result<VideoSender> {
        if !self.features.supports(features::DISPLAY) {
            bail!("display sharing is unavailable for this peer");
        }
        let mut send = self.conn.open_uni().await?;
        send.set_priority(if track == legato_proto::video_track::MOVING {
            MOVING_VIDEO_PRIORITY
        } else {
            VIDEO_PRIORITY
        })?;
        send.write_all(&[legato_proto::blob::VIDEO, track]).await?;
        Ok(VideoSender { send })
    }
}

enum BlobOutcome {
    Closed,
    Superseded,
    Done(std::result::Result<Result<()>, tokio::time::error::Elapsed>),
}

async fn send_one_blob(
    conn: &Connection,
    tag: u8,
    data: &[u8],
    slot: &mut Option<SendStream>,
) -> Result<()> {
    let send = conn.open_uni().await?;
    send.set_priority(BULK_PRIORITY)?;
    let send = slot.insert(send);
    send.write_all(&[tag]).await?;
    send.write_all(&(data.len() as u64).to_le_bytes()).await?;
    send.write_all(data).await?;
    send.finish()?;
    let _ = send.stopped().await;
    *slot = None;
    Ok(())
}

async fn blob_sender(conn: Connection, tag: u8, slot: Arc<BlobSlot>) {
    let closed = conn.closed();
    tokio::pin!(closed);
    loop {
        let data = loop {
            let notified = slot.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(data) = slot.pending.lock().unwrap().take() {
                break data;
            }
            tokio::select! {
                _ = &mut closed => return,
                _ = &mut notified => {}
            }
        };
        let superseded = async {
            loop {
                let notified = slot.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if slot.pending.lock().unwrap().is_some() {
                    return;
                }
                notified.await;
            }
        };
        let mut stream: Option<SendStream> = None;
        let outcome = {
            let send = timeout(BLOB_TIMEOUT, send_one_blob(&conn, tag, &data, &mut stream));
            tokio::select! {
                _ = &mut closed => BlobOutcome::Closed,
                _ = superseded => BlobOutcome::Superseded,
                result = send => BlobOutcome::Done(result),
            }
        };
        match outcome {
            BlobOutcome::Closed => {
                if let Some(mut send) = stream {
                    let _ = send.reset(1u32.into());
                }
                return;
            }
            BlobOutcome::Superseded => {
                if let Some(mut send) = stream {
                    let _ = send.reset(1u32.into());
                }
                tracing::debug!("replaced in-flight blob (tag {tag}) with newer payload");
            }
            BlobOutcome::Done(Ok(Ok(()))) => {}
            BlobOutcome::Done(Ok(Err(e))) => {
                if let Some(mut send) = stream {
                    let _ = send.reset(1u32.into());
                }
                tracing::debug!("sending blob failed: {e:#}");
            }
            BlobOutcome::Done(Err(_)) => {
                if let Some(mut send) = stream {
                    let _ = send.reset(1u32.into());
                }
                tracing::debug!("sending blob timed out");
            }
        }
    }
}

fn selected_path(list: &PathList<'_>) -> Option<(PathKind, Duration)> {
    list.iter().find(|p| p.is_selected()).map(|p| {
        let kind = if p.is_relay() {
            PathKind::Relay
        } else {
            PathKind::Direct
        };
        (kind, p.rtt())
    })
}

#[derive(Debug)]
pub(crate) struct Dialer {
    task: tokio::task::JoinHandle<()>,
    wake: Arc<Notify>,
}

/// Session state while sessions are running.
#[derive(Debug)]
pub(crate) struct Hub {
    hello: Hello,
    audio_peers: HashSet<EndpointId>,
    events: mpsc::UnboundedSender<SessionEvent>,
    active: HashMap<EndpointId, Arc<Session>>,
    /// One dial loop per peer: a second would keep replacing the first's connection.
    pub(crate) dialers: HashMap<EndpointId, Dialer>,
    /// Last actionable connection issue reported per peer, to avoid spamming on retries.
    issues: HashMap<EndpointId, PeerIssue>,
}

impl Hub {
    pub(crate) fn update_screens(&mut self, screens: Screens) {
        self.hello.screens = screens.clone();
        for session in self.active.values() {
            session.send(Control::Screens(screens.clone()));
        }
    }

    pub(crate) fn wake_peer(&self, peer: &EndpointId) {
        if !self.active.contains_key(peer)
            && let Some(dialer) = self.dialers.get(peer)
        {
            dialer.wake.notify_one();
        }
    }

    /// Wakes a sleeping dialer when mDNS spots the peer, except when the peer explicitly
    /// reported us unpaired (re-pairing clears the issue and calls [`Self::wake_peer`]).
    pub(crate) fn wake_discovered(&self, peer: &EndpointId) {
        if !self.active.contains_key(peer)
            && !matches!(self.issues.get(peer), Some(PeerIssue::NotPaired))
            && let Some(dialer) = self.dialers.get(peer)
        {
            dialer.wake.notify_one();
        }
    }

    /// Wakes all disconnected dialers that do not have an active [`PeerIssue`].
    pub(crate) fn wake_all(&self) {
        for (peer, dialer) in &self.dialers {
            if !self.active.contains_key(peer) && !self.issues.contains_key(peer) {
                dialer.wake.notify_one();
            }
        }
    }

    pub(crate) fn unpair(&mut self, peer: &EndpointId) {
        self.issues.remove(peer);
        self.audio_peers.remove(peer);
        if let Some(session) = self.active.remove(peer) {
            session.close_with(crate::NOT_PAIRED_CODE, b"unpaired");
            // Report the disconnect here before aborting any dialer task (which runs
            // `run()` for outbound sessions) so the engine always releases held input.
            let _ = self.events.send(SessionEvent::Disconnected {
                peer: *peer,
                reason: "unpaired".into(),
            });
        }
        if let Some(dialer) = self.dialers.remove(peer) {
            dialer.task.abort();
        }
    }

    pub(crate) fn close_all(&self) {
        for session in self.active.values() {
            session.close();
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        for dialer in self.dialers.values() {
            dialer.task.abort();
        }
    }
}

fn spawn_dialer(shared: Arc<Shared>, endpoint: Endpoint, peer: EndpointId) -> Dialer {
    let wake = Arc::new(Notify::new());
    let task = tokio::spawn(dial_loop(shared, endpoint, peer, wake.clone()));
    Dialer { task, wake }
}

pub(crate) fn start(
    shared: Arc<Shared>,
    endpoint: Endpoint,
    hello: Hello,
    audio_peers: HashSet<EndpointId>,
) -> mpsc::UnboundedReceiver<SessionEvent> {
    let (events, rx) = mpsc::unbounded_channel();
    let own = endpoint.id();
    let dialers = shared
        .store
        .peer_ids()
        .into_iter()
        .filter(|peer| should_dial(own, *peer))
        .map(|peer| (peer, spawn_dialer(shared.clone(), endpoint.clone(), peer)))
        .collect();
    let old = shared.sessions.lock().unwrap().replace(Hub {
        hello,
        audio_peers,
        events,
        active: HashMap::new(),
        dialers,
        issues: HashMap::new(),
    });
    if let Some(old) = old {
        old.close_all();
    }
    rx
}

/// Starts dialing a newly paired peer if sessions are running and it's our turn to dial.
/// Pairing again with a peer that is still paired keeps its running dial loop, waking it
/// immediately if it isn't connected yet.
pub(crate) fn add_peer(shared: &Arc<Shared>, endpoint: &Endpoint, peer: EndpointId) {
    let mut hub = shared.sessions.lock().unwrap();
    if let Some(hub) = hub.as_mut() {
        hub.issues.remove(&peer);
        if should_dial(endpoint.id(), peer) {
            if hub.dialers.get(&peer).is_none_or(|d| d.task.is_finished()) {
                hub.dialers
                    .insert(peer, spawn_dialer(shared.clone(), endpoint.clone(), peer));
            } else {
                hub.wake_peer(&peer);
            }
        }
    }
}

/// The machine with the smaller id dials.
fn should_dial(own: EndpointId, peer: EndpointId) -> bool {
    own.as_bytes() < peer.as_bytes()
}

/// Returns `(sleep_duration, next_backoff)` after a dial attempt or session ends.
pub(crate) fn next_dial_wait(
    backoff: Duration,
    elapsed: Duration,
    has_issue: bool,
) -> (Duration, Duration) {
    if has_issue {
        return (ISSUE_BACKOFF, backoff);
    }
    let current = if elapsed > Duration::from_secs(30) {
        MIN_BACKOFF
    } else {
        backoff
    };
    (current, (current * 2).min(MAX_BACKOFF))
}

async fn dial_loop(shared: Arc<Shared>, endpoint: Endpoint, peer: EndpointId, wake: Arc<Notify>) {
    let mut backoff = MIN_BACKOFF;
    loop {
        if !shared.allowed.read().unwrap().contains(&peer) {
            return;
        }
        let started = Instant::now();
        if let Err(e) = dial(&shared, &endpoint, peer).await {
            tracing::debug!(peer = %peer.fmt_short(), "session attempt failed: {e:#}");
        }
        if !shared.allowed.read().unwrap().contains(&peer) {
            return;
        }
        let has_issue = shared
            .sessions
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|hub| hub.issues.contains_key(&peer));
        let (wait, next_backoff) = next_dial_wait(backoff, started.elapsed(), has_issue);
        tokio::select! {
            _ = tokio::time::sleep(wait) => {
                backoff = next_backoff;
            }
            _ = wake.notified() => {
                backoff = MIN_BACKOFF;
            }
        }
    }
}

fn is_not_paired_close(err: &ConnectionError) -> bool {
    matches!(
        err,
        ConnectionError::ApplicationClosed(close)
            if close.error_code == crate::NOT_PAIRED_CODE.into()
    )
}

fn is_not_paired_connect_err(err: &ConnectError) -> bool {
    match err {
        ConnectError::Connection { source, .. } => is_not_paired_close(source),
        ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        } => is_not_paired_close(source),
        _ => false,
    }
}

fn report_issue(shared: &Shared, peer: EndpointId, issue: PeerIssue) {
    if !shared.allowed.read().unwrap().contains(&peer) {
        return;
    }
    let events = {
        let mut hub = shared.sessions.lock().unwrap();
        let Some(hub) = hub.as_mut() else { return };
        if hub.issues.get(&peer) == Some(&issue) {
            return;
        }
        hub.issues.insert(peer, issue.clone());
        hub.events.clone()
    };
    tracing::warn!(peer = %peer.fmt_short(), "{issue}");
    let _ = events.send(SessionEvent::PeerIssue { peer, issue });
}

impl std::fmt::Display for PeerIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeerIssue::ProtocolMismatch {
                peer_protocol,
                peer_version,
                our_protocol,
            } => write!(
                f,
                "peer speaks protocol {peer_protocol} (Legato {peer_version}), we speak {our_protocol}"
            ),
            PeerIssue::FeatureMismatch {
                feature,
                peer_version,
            } => write!(
                f,
                "no common {feature} version with peer running Legato {peer_version}"
            ),
            PeerIssue::NotPaired => {
                write!(f, "peer refused session: this device is not paired there")
            }
        }
    }
}

impl std::error::Error for PeerIssue {}

pub(crate) async fn dial(
    shared: &Arc<Shared>,
    endpoint: &Endpoint,
    peer: EndpointId,
) -> Result<()> {
    let conn = match timeout(CONNECT_TIMEOUT, endpoint.connect(peer, SESSION_ALPN)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            if is_not_paired_connect_err(&e) {
                report_issue(shared, peer, PeerIssue::NotPaired);
            }
            return Err(e.into());
        }
        Err(_) => bail!("timed out connecting"),
    };
    let handshake = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        let (hello, audio) = our_hello(shared, peer)?;
        let (remote, features) = handshake(&mut send, &mut recv, &hello, audio).await?;
        Ok::<_, anyhow::Error>((send, recv, remote, features, hello.screens))
    }
    .await;
    let (send, recv, remote, features, screens) = match handshake {
        Ok(ok) => ok,
        Err(e) => {
            if let Some(issue) = e.downcast_ref::<PeerIssue>() {
                report_issue(shared, peer, issue.clone());
            } else if conn
                .close_reason()
                .as_ref()
                .is_some_and(is_not_paired_close)
            {
                report_issue(shared, peer, PeerIssue::NotPaired);
            }
            conn.close(0u32.into(), b"handshake failed");
            return Err(e);
        }
    };
    run(shared, conn, send, recv, remote, features, screens).await
}

fn our_hello(shared: &Shared, peer: EndpointId) -> Result<(Hello, bool)> {
    shared
        .sessions
        .lock()
        .unwrap()
        .as_ref()
        .map(|hub| (hub.hello.clone(), hub.audio_peers.contains(&peer)))
        .context("sessions are not running")
}

async fn handshake(
    send: &mut SendStream,
    recv: &mut RecvStream,
    ours: &Hello,
    audio: bool,
) -> Result<(Hello, Negotiated)> {
    // Both sides write first so even a protocol 13 peer can show both versions.
    write_frame(send, &Greeting::Hello(ours.clone())).await?;
    let Greeting::Hello(hello) = timeout(HELLO_TIMEOUT, expect_frame::<Greeting>(recv))
        .await
        .context("timed out waiting for hello")??;
    if hello.protocol != PROTOCOL_VERSION {
        return Err(PeerIssue::ProtocolMismatch {
            peer_protocol: hello.protocol,
            peer_version: hello.app_version,
            our_protocol: PROTOCOL_VERSION,
        }
        .into());
    }
    write_frame(send, &features::offer(audio)).await?;
    let offer = timeout(HELLO_TIMEOUT, read_payload(recv))
        .await
        .context("timed out waiting for feature offer")??
        .context("peer closed before feature negotiation")?;
    match Negotiated::negotiate_for(&offer, audio) {
        Ok(features) => Ok((hello, features)),
        Err(legato_proto::DecodeError::RequiredFeature(feature)) => {
            // Either side can read the other's offer before its own has
            // arrived. Exchange FINs so both can diagnose the mismatch.
            let _ = send.finish();
            let _ = timeout(MISMATCH_GRACE, recv.read(&mut [0; 1])).await;
            Err(PeerIssue::FeatureMismatch {
                feature,
                peer_version: hello.app_version,
            }
            .into())
        }
        Err(e) => Err(e.into()),
    }
}

/// Runs a session until the connection ends.
async fn run(
    shared: &Arc<Shared>,
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    remote: Hello,
    features: Negotiated,
    announced: Screens,
) -> Result<()> {
    let peer = conn.remote_id();
    let (control, mut outgoing) = mpsc::unbounded_channel();
    let audio = features
        .supports(features::AUDIO)
        .then(|| Arc::new(crate::audio::Inbox::new()));
    let session = Arc::new(Session {
        audio: audio.clone(),
        peer,
        remote,
        features,
        conn: conn.clone(),
        control,
        datagram_failed: AtomicBool::new(false),
        blobs: std::sync::Mutex::new(HashMap::new()),
    });
    let events = {
        let mut hub = shared.sessions.lock().unwrap();
        let hub = hub.as_mut().context("sessions are not running")?;
        // Unpairing during the handshake found no session to close: check again here,
        // under the lock `Net::unpair` takes after removing the peer from `allowed`.
        if !shared.allowed.read().unwrap().contains(&peer) {
            conn.close(crate::NOT_PAIRED_CODE.into(), b"unpaired");
            bail!("{} was unpaired during the handshake", peer.fmt_short());
        }
        if audio.is_some() && !hub.audio_peers.contains(&peer) {
            conn.close(0u32.into(), b"audio selection changed");
            bail!("audio selection changed during the handshake");
        }
        hub.issues.remove(&peer);
        if let Some(old) = hub.active.insert(peer, session.clone()) {
            old.close();
            // The old session's `run` sees it is no longer active and stays silent, so
            // report its end here, before the new connection: the engine must release
            // keys and buttons held through the old one.
            let _ = hub.events.send(SessionEvent::Disconnected {
                peer,
                reason: "replaced by a new connection".into(),
            });
        }
        // A display change during the handshake must not be lost before registration.
        if hub.hello.screens != announced {
            session.send(Control::Screens(hub.hello.screens.clone()));
        }
        let _ = hub.events.send(SessionEvent::Connected(session.clone()));
        hub.events.clone()
    };
    let initial_path = session.path();

    // Run each session loop on its own task so datagram bursts do not repeatedly
    // re-poll accept_bi/accept_uni and contend on the shared QUIC connection lock.
    let mut tasks: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();
    tasks.spawn({
        let conn = conn.clone();
        let events = events.clone();
        async move {
            let mut stream = conn.paths_stream();
            let mut last_kind = initial_path.map(|(k, _)| k);
            while let Some(list) = stream.next().await {
                let current = selected_path(&list);
                let kind = current.map(|(k, _)| k);
                if kind != last_kind {
                    last_kind = kind;
                    let _ = events.send(SessionEvent::PathChanged {
                        peer,
                        path: current,
                    });
                }
            }
            // Let the real stream/datagram tasks observe and report connection closure.
            std::future::pending::<Result<()>>().await
        }
    });
    tasks.spawn({
        let events = events.clone();
        let audio = audio.clone();
        async move {
            while let Some(frame) = read_payload(&mut recv).await? {
                match Control::decode(&frame, features)? {
                    Some(Control::Audio(signal)) => {
                        if let Some(inbox) = &audio {
                            inbox.signal(signal);
                        }
                    }
                    Some(msg) => {
                        let _ = events.send(SessionEvent::Control { peer, msg });
                    }
                    None => {}
                }
            }
            Ok(())
        }
    });
    tasks.spawn({
        let conn = conn.clone();
        let events = events.clone();
        async move {
            loop {
                let bytes = conn.read_datagram().await?;
                if bytes.first() == Some(&legato_proto::audio::TAG) {
                    if let Some(inbox) = &audio {
                        inbox.receive(bytes);
                    }
                    continue;
                }
                match legato_proto::decode_datagram(&bytes) {
                    Ok(msg) => {
                        let _ = events.send(SessionEvent::Datagram { peer, msg });
                    }
                    Err(e) => tracing::debug!("ignoring bad datagram: {e}"),
                }
            }
        }
    });
    tasks.spawn(async move {
        while let Some(msg) = outgoing.recv().await {
            send.write_all(&msg.encode(features)?).await?;
        }
        Ok(())
    });
    let bulk = BulkEvents {
        shared: shared.clone(),
        session: session.clone(),
    };
    let blob_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_BLOBS));
    tasks.spawn({
        let conn = conn.clone();
        let bulk = bulk.clone();
        async move {
            loop {
                let recv = conn.accept_uni().await?;
                let bulk = bulk.clone();
                let limit = blob_limit.clone();
                tokio::spawn(async move {
                    match receive_blob(peer, recv, limit, features).await {
                        Ok(event) => bulk.publish(event),
                        Err(e) => tracing::debug!("receiving blob failed: {e:#}"),
                    }
                });
            }
        }
    });
    let file_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_FILES));
    tasks.spawn({
        let conn = conn.clone();
        async move {
            loop {
                let permit = file_limit
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("file semaphore never closes");
                let (reply, mut recv) = conn.accept_bi().await?;
                let bulk = bulk.clone();
                tokio::spawn(async move {
                    match timeout(
                        HELLO_TIMEOUT,
                        expect_frame::<legato_proto::FileHeader>(&mut recv),
                    )
                    .await
                    {
                        Ok(Ok(header)) if features.allows_file(header.purpose) => {
                            let file = IncomingFile {
                                header,
                                recv: Some(recv),
                                reply: Some(reply),
                                permit: Some(permit),
                            };
                            bulk.publish(SessionEvent::File { peer, file });
                        }
                        Ok(Ok(_)) => tracing::debug!("ignoring unnegotiated file transfer"),
                        error => {
                            drop(permit);
                            tracing::debug!(?error, "receiving file header failed");
                        }
                    }
                });
            }
        }
    });
    let result = match tasks.join_next().await {
        Some(Ok(r)) => r,
        Some(Err(e)) => Err(e.into()),
        None => Ok(()),
    };
    tasks.abort_all();
    let peer_unpaired = conn
        .close_reason()
        .as_ref()
        .is_some_and(is_not_paired_close);
    conn.close(0u32.into(), b"bye");

    let reason = if peer_unpaired {
        "the other device unpaired this one".to_string()
    } else {
        match &result {
            Ok(()) => "peer ended the session".to_string(),
            Err(e) => format!("{e:#}"),
        }
    };
    let still_active = {
        let mut hub = shared.sessions.lock().unwrap();
        match hub.as_mut() {
            Some(hub)
                if hub
                    .active
                    .get(&peer)
                    .is_some_and(|s| Arc::ptr_eq(s, &session)) =>
            {
                hub.active.remove(&peer);
                let _ = hub.events.send(SessionEvent::Disconnected { peer, reason });
                true
            }
            _ => false,
        }
    };
    if still_active && peer_unpaired {
        report_issue(shared, peer, PeerIssue::NotPaired);
    }
    result
}

/// A detached reader can finish from buffered bytes after its connection
/// closes. Publish under the same lock as disconnect/replacement, and only
/// for the exact session that negotiated the transfer.
#[derive(Clone)]
pub(crate) struct BulkEvents {
    pub(crate) shared: Arc<Shared>,
    pub(crate) session: Arc<Session>,
}

impl BulkEvents {
    pub(crate) fn publish(&self, event: SessionEvent) {
        let sessions = self.shared.sessions.lock().unwrap();
        if let Some(hub) = sessions.as_ref()
            && hub
                .active
                .get(&self.session.peer)
                .is_some_and(|s| Arc::ptr_eq(s, &self.session))
        {
            let _ = hub.events.send(event);
        }
    }
}

async fn receive_blob(
    peer: EndpointId,
    mut recv: RecvStream,
    limit: Arc<Semaphore>,
    features: Negotiated,
) -> Result<SessionEvent> {
    let mut tag = [0u8; 1];
    timeout(HELLO_TIMEOUT, recv.read_exact(&mut tag))
        .await
        .context("timed out reading blob tag")??;
    if tag[0] == legato_proto::blob::VIDEO {
        if !features.supports(features::DISPLAY) {
            bail!("unnegotiated video stream");
        }
        let mut track = [0u8; 1];
        timeout(HELLO_TIMEOUT, recv.read_exact(&mut track))
            .await
            .context("timed out reading video track")??;
        let video = IncomingVideo {
            track: track[0],
            recv,
        };
        return Ok(SessionEvent::Video { peer, video });
    }
    if tag[0] != legato_proto::blob::CLIPBOARD || !features.supports(features::CLIPBOARD) {
        bail!("unsupported blob tag {}", tag[0]);
    }
    let _permit = timeout(BLOB_TIMEOUT, limit.acquire_owned())
        .await
        .context("timed out waiting for blob slot")??;
    let mut len = [0u8; 8];
    timeout(HELLO_TIMEOUT, recv.read_exact(&mut len))
        .await
        .context("timed out reading blob length")??;
    let len = u64::from_le_bytes(len);
    if len > legato_proto::MAX_BLOB_LEN {
        let _ = recv.stop(1u32.into());
        bail!("blob of {len} bytes is too large");
    }
    let data = timeout(BLOB_TIMEOUT, recv.read_to_end(len as usize))
        .await
        .context("timed out reading blob")??;
    if data.len() as u64 != len {
        bail!("blob ended early: expected {len} bytes, got {}", data.len());
    }
    Ok(SessionEvent::Blob {
        peer,
        tag: tag[0],
        data,
    })
}

/// Accepts sessions from paired peers (the allow-list hook has already checked).
#[derive(Debug, Clone)]
pub(crate) struct Handler(pub(crate) Arc<Shared>);

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let shared = &self.0;
        let peer = conn.remote_id();
        let (hello, audio) = match our_hello(shared, peer) {
            Ok(hello) => hello,
            Err(_) => {
                conn.close(1u32.into(), b"not sharing input right now");
                return Ok(());
            }
        };
        let handshake = async {
            let (mut send, mut recv) = timeout(HELLO_TIMEOUT, conn.accept_bi()).await??;
            match handshake(&mut send, &mut recv, &hello, audio).await {
                Ok((remote, features)) => Ok((send, recv, remote, features)),
                Err(e) => {
                    if let Some(issue) = e.downcast_ref::<PeerIssue>() {
                        report_issue(shared, peer, issue.clone());
                        let _ = send.finish();
                        let _ = timeout(MISMATCH_GRACE, conn.closed()).await;
                    }
                    Err(e)
                }
            }
        }
        .await;
        let result = match handshake {
            Ok((send, recv, remote, features)) => {
                run(
                    shared,
                    conn.clone(),
                    send,
                    recv,
                    remote,
                    features,
                    hello.screens,
                )
                .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::debug!(peer = %peer.fmt_short(), "session ended: {e:#}");
        }
        Ok(())
    }
}
