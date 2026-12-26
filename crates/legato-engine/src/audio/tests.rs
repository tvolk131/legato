//! Real paired iroh sessions, codec and worker threads. Only the native
//! devices are replaced. Never starts desktop input or hardware audio.
use super::*;
use anyhow::bail;
use legato_audio::{AudioStream, CaptureMode, Frame};
use legato_net::{Net, NetConfig, SessionEvent, Store};
use legato_proto::{Hello, Os, PROTOCOL_VERSION, Screens};
use std::sync::atomic::AtomicUsize;
use tokio::time::timeout;

struct Source {
    source: Net,
    outgoing: Arc<Session>,
    incoming: Arc<Session>,
    source_events: Events,
}

type Events = tokio::sync::mpsc::UnboundedReceiver<SessionEvent>;

async fn connected(events: &mut Events) -> Result<Arc<Session>> {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::Connected(session)) => return Ok(session),
                Some(SessionEvent::PathChanged { .. }) => {}
                event => bail!("loopback session failed: {event:?}"),
            }
        }
    })
    .await?
}

async fn network<const N: usize>() -> Result<(tempfile::TempDir, Net, [Source; N])> {
    let dir = tempfile::tempdir()?;
    let dst = Store::open(dir.path().join("sink"))?;
    let mut stores = Vec::new();
    for i in 0..N {
        let name = format!("PC{i}");
        let src = Store::open(dir.path().join(&name))?;
        src.add_peer(dst.identity()?.public(), "Mac".into(), Os::MacOs)?;
        dst.add_peer(src.identity()?.public(), name.clone(), Os::Windows)?;
        stores.push((src, name));
    }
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
    let sink = node(&dst, "Mac", Os::MacOs).await?;
    let sessions = |net: &Net, peers| {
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
            peers,
        )
    };
    let mut nodes = Vec::new();
    for (src, name) in stores {
        let source = node(&src, &name, Os::Windows).await?;
        source.remember(sink.addr());
        sink.remember(source.addr());
        nodes.push(source);
    }
    let mut dst_events = sessions(&sink, nodes.iter().map(Net::id).collect());
    let mut sources = Vec::new();
    // Start each source in turn so the incoming session has a known owner.
    for source in nodes {
        let mut source_events = sessions(&source, HashSet::from([sink.id()]));
        let (outgoing, incoming) =
            tokio::try_join!(connected(&mut source_events), connected(&mut dst_events))?;
        assert_eq!(incoming.peer, source.id());
        sources.push(Source {
            source,
            outgoing,
            incoming,
            source_events,
        });
    }
    Ok((
        dir,
        sink,
        sources.try_into().unwrap_or_else(|_| unreachable!()),
    ))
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
            CAPTURING.fetch_sub(1, Ordering::Release);
        }
    }
}

// These simulated devices are exclusive to the end-to-end test below.
struct Synthetic;
static CAPTURING: AtomicUsize = AtomicUsize::new(0);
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
        CAPTURING.fetch_add(1, Ordering::AcqRel);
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
    let (_dir, sink_node, [p, q]) = network().await?;
    let (status, mut events) = broadcast::channel(16);
    let from = Route::MirrorTo(sink_node.id());
    let to = Route::Output {
        id: "headset-uid".into(),
        sources: HashMap::from([(p.source.id(), 0.5), (q.source.id(), 0.25)]),
        local_gain: None,
    };
    from.validate(&p.source)?;
    to.validate(&sink_node)?;
    let source = Worker::spawn::<Synthetic>(from, status.clone())?;
    source.connected(&p.outgoing);
    let second = Worker::spawn::<Synthetic>(Route::MirrorTo(sink_node.id()), status.clone())?;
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
    assert_eq!(CAPTURING.load(Ordering::Acquire), 1);
    second.connected(&q.outgoing);
    sink.connected(&q.incoming);
    timeout(Duration::from_secs(10), async {
        while CAPTURING.load(Ordering::Acquire) != 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("second source did not start")?;
    source.shutdown().await?;
    assert_eq!(CAPTURING.load(Ordering::Acquire), 1);
    // More frames than the output queue and jitter window can retain.
    let before = AUDIBLE_FRAMES.load(Ordering::Acquire);
    timeout(Duration::from_secs(10), async {
        while AUDIBLE_FRAMES.load(Ordering::Acquire) < before + 24_000 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("remaining source went silent")?;
    assert_eq!(OUTPUT_OPENS.load(Ordering::Acquire), 1);
    UNPLUGGED.store(true, Ordering::Release);
    let event = timeout(Duration::from_secs(5), events.recv()).await??;
    assert!(
        matches!(&event, Status::Problem(reason) if reason.contains("headset disconnected")),
        "{event:?}"
    );
    timeout(Duration::from_secs(5), async {
        while CAPTURING.load(Ordering::Acquire) != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("capture did not stop on unplug")?;
    assert_eq!(OUTPUT_OPENS.load(Ordering::Acquire), 1);
    assert!(!p.outgoing.is_closed(), "losing audio must not stop input");
    assert!(!q.outgoing.is_closed());
    second.shutdown().await?;
    sink.shutdown().await?;
    q.source.shutdown().await;
    p.source.shutdown().await;
    sink_node.shutdown().await;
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
async fn stop_queued_after_accept_does_not_open_capture() -> Result<()> {
    let (_dir, sink_node, [mut p]) = network().await?;
    let (status, mut events) = broadcast::channel(16);
    let mut source = Router::<Closed>::new(Route::MirrorTo(sink_node.id()), status);
    source.connect(p.outgoing.clone());
    let id = source.links[&sink_node.id()].id.unwrap();
    assert!(p.incoming.send(Control::Audio(Signal::Accept(id))));
    assert!(p.incoming.send(Control::Audio(Signal::Stop(id))));
    // A reliable control following the revocation proves both signals have
    // reached the worker queue before the next tick.
    assert!(p.incoming.send(Control::Yield));
    timeout(Duration::from_secs(5), async {
        loop {
            match p.source_events.recv().await {
                Some(SessionEvent::Control {
                    msg: Control::Yield,
                    ..
                }) => break,
                Some(SessionEvent::PathChanged { .. }) => {}
                event => panic!("unexpected event {event:?}"),
            }
        }
    })
    .await?;
    source.tick(false, &AtomicBool::new(false));
    assert!(source.links.is_empty());
    assert!(events.try_recv().is_err());
    assert!(!p.outgoing.is_closed());
    p.source.shutdown().await;
    sink_node.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn an_idle_worker_can_always_stop() -> Result<()> {
    let (status, _) = broadcast::channel(16);
    let id = iroh::SecretKey::from_bytes(&[1; 32]).public();
    let worker = Worker::spawn::<Closed>(Route::MirrorTo(id), status)?;
    timeout(Duration::from_secs(5), worker.shutdown()).await??;
    Ok(())
}

#[tokio::test]
async fn stale_acceptance_and_a_missing_output_cannot_start_capture() -> Result<()> {
    let (_dir, sink_node, [p]) = network().await?;
    let (status, mut events) = broadcast::channel(16);
    let mut source = Router::<Closed>::new(Route::MirrorTo(sink_node.id()), status.clone());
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
    let offered = source.links[&sink_node.id()].id.unwrap();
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
