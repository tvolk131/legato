//! Real paired iroh sessions, codec and worker threads. Only the native
//! devices are replaced. Never starts desktop input or hardware audio.
use super::*;
use legato_audio::{AudioStream, CaptureMode, Frame};
use legato_net::{Net, NetConfig, SessionEvent, Store};
use legato_proto::{Hello, Os, PROTOCOL_VERSION, Screens};
use std::sync::atomic::AtomicUsize;
use tokio::time::timeout;

struct Pair {
    _dir: tempfile::TempDir,
    source: Net,
    sink: Net,
    outgoing: Arc<Session>,
    incoming: Arc<Session>,
}

async fn pair() -> Result<Pair> {
    let dir = tempfile::tempdir()?;
    let src = Store::open(dir.path().join("source"))?;
    let dst = Store::open(dir.path().join("sink"))?;
    src.add_peer(dst.identity()?.public(), "Mac".into(), Os::MacOs)?;
    dst.add_peer(src.identity()?.public(), "PC".into(), Os::Windows)?;
    let node = |store: &Store, name: &str, os| {
        Net::start(NetConfig {
            store_dir: Some(store.dir().to_owned()),
            name: name.into(),
            os,
            app_version: "test".into(),
            relays: false,
            mdns: false,
        })
    };
    let source = node(&src, "PC", Os::Windows).await?;
    let sink = node(&dst, "Mac", Os::MacOs).await?;
    let sessions = |net: &Net, peer: &Net| {
        net.remember(peer.addr());
        net.start_sessions_with_audio(
            Hello {
                protocol: PROTOCOL_VERSION,
                name: net.config().name.clone(),
                app_version: "test".into(),
                os: net.config().os,
                screens: Screens {
                    displays: vec![],
                    native_per_desk: 1.,
                },
            },
            HashSet::from([peer.id()]),
        )
    };
    let mut src_events = sessions(&source, &sink);
    let mut dst_events = sessions(&sink, &source);
    let (Some(SessionEvent::Connected(outgoing)), Some(SessionEvent::Connected(incoming))) =
        timeout(Duration::from_secs(10), async {
            tokio::join!(src_events.recv(), dst_events.recv())
        })
        .await?
    else {
        bail!("loopback session failed")
    };
    Ok(Pair {
        _dir: dir,
        source,
        sink,
        outgoing,
        incoming,
    })
}

struct TestStream {
    stopped: Arc<AtomicBool>,
    task: Option<thread::JoinHandle<()>>,
    playback: bool,
}

impl AudioStream for TestStream {
    fn check(&self) -> Result<()> {
        ensure!(
            !self.playback || !UNPLUGGED.load(Ordering::Acquire),
            "headset disconnected"
        );
        Ok(())
    }
}

impl Drop for TestStream {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.task.take().unwrap().join().unwrap();
        if !self.playback {
            CAPTURING.store(false, Ordering::Release);
        }
    }
}

// These simulated devices are exclusive to the end-to-end test below.
struct Synthetic;
static CAPTURING: AtomicBool = AtomicBool::new(false);
static UNPLUGGED: AtomicBool = AtomicBool::new(false);
static OUTPUT_OPENS: AtomicUsize = AtomicUsize::new(0);
static AUDIBLE_FRAMES: AtomicUsize = AtomicUsize::new(0);

impl AudioBackend for Synthetic {
    type Capture = TestStream;
    type Playback = TestStream;

    fn outputs() -> Result<Vec<Output>> {
        unreachable!()
    }

    fn capture(
        mode: CaptureMode,
        mut receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<TestStream> {
        ensure!(mode == CaptureMode::Mirror);
        ensure!(
            OUTPUT_OPENS.load(Ordering::Acquire) == 1,
            "captured before output consent"
        );
        assert!(!CAPTURING.swap(true, Ordering::AcqRel));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let task = thread::spawn(move || {
            let samples: [Frame; 441] = std::array::from_fn(|i| {
                let s = (std::f32::consts::TAU * i as f32 / 44.1).sin() * 0.3;
                [s, s]
            });
            while !stop.load(Ordering::Acquire) {
                receive(&samples, 44_100);
                thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(TestStream {
            stopped,
            task: Some(task),
            playback: false,
        })
    }

    fn play(
        id: &str,
        mut render: impl FnMut(&mut [Frame], u32) + Send + 'static,
    ) -> Result<TestStream> {
        ensure!(id == "headset-uid", "wrong output");
        OUTPUT_OPENS.fetch_add(1, Ordering::Release);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let task = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let mut frames = [[0.; 2]; 480];
                render(&mut frames, 48_000);
                let audible = frames
                    .iter()
                    .filter(|[l, r]| l.abs() > 0.01 && r.abs() > 0.01)
                    .count();
                AUDIBLE_FRAMES.fetch_add(audible, Ordering::Release);
                thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(TestStream {
            stopped,
            task: Some(task),
            playback: true,
        })
    }
}

#[tokio::test]
async fn resampled_opus_reaches_the_selected_output_and_unplug_stops_capture() -> Result<()> {
    let p = pair().await?;
    let (status, mut events) = broadcast::channel(16);
    let from = Route::MirrorTo(p.sink.id());
    let to = Route::Output {
        id: "headset-uid".into(),
        sources: HashMap::from([(p.source.id(), 0.5)]),
        local_gain: None,
    };
    from.validate(&p.source)?;
    to.validate(&p.sink)?;
    let source = Worker::spawn::<Synthetic>(from, status.clone())?;
    source.connected(&p.outgoing);
    let sink = Worker::spawn::<Synthetic>(to, status)?;
    sink.connected(&p.incoming);

    timeout(Duration::from_secs(10), async {
        while AUDIBLE_FRAMES.load(Ordering::Acquire) < 2400 {
            if let Ok(problem) = events.try_recv() {
                panic!("{problem:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("no audio at the selected device")?;
    assert!(CAPTURING.load(Ordering::Acquire));
    UNPLUGGED.store(true, Ordering::Release);
    let event = timeout(Duration::from_secs(5), events.recv()).await??;
    assert!(
        matches!(&event, Status::Problem(reason) if reason.contains("headset disconnected")),
        "{event:?}"
    );
    timeout(Duration::from_secs(5), async {
        while CAPTURING.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("capture did not stop on unplug")?;
    assert_eq!(OUTPUT_OPENS.load(Ordering::Acquire), 1);
    assert!(!p.outgoing.is_closed(), "losing audio must not stop input");
    source.shutdown().await?;
    sink.shutdown().await?;
    p.source.shutdown().await;
    p.sink.shutdown().await;
    Ok(())
}

struct Closed;
impl AudioStream for Closed {
    fn check(&self) -> Result<()> {
        unreachable!()
    }
}
impl AudioBackend for Closed {
    type Capture = Self;
    type Playback = Self;
    fn outputs() -> Result<Vec<Output>> {
        unreachable!()
    }
    fn capture(_: CaptureMode, _: impl FnMut(&[Frame], u32) + Send + 'static) -> Result<Self> {
        panic!("must not start capture")
    }
    fn play(_: &str, _: impl FnMut(&mut [Frame], u32) + Send + 'static) -> Result<Self> {
        bail!("chosen device missing")
    }
}

#[tokio::test]
async fn stale_acceptance_and_a_missing_output_cannot_start_capture() -> Result<()> {
    let p = pair().await?;
    let (status, mut events) = broadcast::channel(16);
    let mut source = Router::<Closed>::new(Route::MirrorTo(p.sink.id()), status.clone());
    let mut sink = Router::<Closed>::new(
        Route::Output {
            id: "missing".into(),
            sources: HashMap::from([(p.source.id(), 1.)]),
            local_gain: None,
        },
        status,
    );
    source.connect(p.outgoing.clone());
    sink.connect(p.incoming.clone());
    let offered = source.links[&p.sink.id()].id.unwrap();
    let stale = NonZeroU64::new(offered.get() + 1).unwrap();
    assert!(p.incoming.send(Control::Audio(Signal::Accept(stale))));
    let stop = AtomicBool::new(false);
    timeout(Duration::from_secs(5), async {
        while !source.links.is_empty() {
            source.tick(false, &stop);
            sink.tick(false, &stop);
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(sink.output.is_none());
    assert!(
        matches!(events.try_recv(), Ok(Status::Problem(msg)) if msg.contains("chosen device missing"))
    );
    assert!(events.try_recv().is_err());
    assert!(!p.outgoing.is_closed());
    Ok(())
}
