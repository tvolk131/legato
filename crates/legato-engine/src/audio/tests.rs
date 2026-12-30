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

fn sessions(net: &Net, peers: HashSet<EndpointId>) -> Events {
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
        legato_net::AudioOffer::Only(peers),
    )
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
static DEVICES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CAPTURING: AtomicUsize = AtomicUsize::new(0);
static UNPLUGGED: AtomicBool = AtomicBool::new(false);
static OUTPUT_OPENS: AtomicUsize = AtomicUsize::new(0);
static AUDIBLE_FRAMES: AtomicUsize = AtomicUsize::new(0);

impl AudioBackend for Synthetic {
    type Capture = TestStream;
    type Playback = TestStream;

    fn outputs() -> Result<Vec<Output>> {
        Ok(vec![
            Output {
                id: "headset-uid".into(),
                name: "Headphones".into(),
                is_default: false,
            },
            Output {
                id: "usb-id".into(),
                name: "Studio".into(),
                is_default: true,
            },
        ])
    }

    fn capture(
        mode: CaptureMode,
        mut receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<TestStream> {
        ensure!(mode == CaptureMode::Mirror);
        ensure!(
            OUTPUT_OPENS.load(Ordering::Acquire) >= 1,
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
        ensure!(matches!(id, "headset-uid" | "usb-id"), "wrong output");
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
    let _devices = DEVICES.lock().await;
    reset_devices();
    let (_dir, sink_node, [p, q]) = network().await?;
    let (status, mut events) = tokio::sync::mpsc::unbounded_channel();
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
    let event = timeout(Duration::from_secs(5), events.recv())
        .await?
        .context("worker stopped")?;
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
    let (status, mut events) = tokio::sync::mpsc::unbounded_channel();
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
    let (status, _) = tokio::sync::mpsc::unbounded_channel();
    let id = iroh::SecretKey::from_bytes(&[1; 32]).public();
    let worker = Worker::spawn::<Closed>(Route::MirrorTo(id), status)?;
    timeout(Duration::from_secs(5), worker.shutdown()).await??;
    Ok(())
}

#[tokio::test]
async fn stale_acceptance_and_a_missing_output_cannot_start_capture() -> Result<()> {
    let (_dir, sink_node, [p]) = network().await?;
    let (status, mut events) = tokio::sync::mpsc::unbounded_channel();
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

struct Activation {
    entered: oneshot::Sender<()>,
    resume: mpsc::Receiver<()>,
    released: oneshot::Sender<()>,
}
static ACTIVATION: std::sync::Mutex<Option<Activation>> = std::sync::Mutex::new(None);

struct Delayed(Option<oneshot::Sender<()>>);

impl Drop for Delayed {
    fn drop(&mut self) {
        let _ = self.0.take().unwrap().send(());
    }
}

impl AudioStream for Delayed {
    fn check(&self) -> Result<()> {
        panic!("cancelled stream should be dropped immediately")
    }
}

impl AudioBackend for Delayed {
    type Capture = Self;
    type Playback = Closed;

    fn outputs() -> Result<Vec<Output>> {
        unreachable!()
    }

    fn play(_: &str, _: impl FnMut(&mut [Frame], u32) + Send + 'static) -> Result<Closed> {
        unreachable!()
    }

    fn capture(
        _: CaptureMode,
        mut receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<Self> {
        let gate = ACTIVATION.lock().unwrap().take().unwrap();
        gate.entered.send(()).unwrap();
        gate.resume.recv_timeout(Duration::from_secs(10))?;
        receive(&[[0.5; 2]; 480], 48_000);
        Ok(Self(Some(gate.released)))
    }
}

#[tokio::test]
async fn stopping_does_not_wait_for_a_permission_prompt_or_publish_late_audio() -> Result<()> {
    let (_dir, sink, [p]) = network().await?;
    let (entered, opening) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    let (released, dropped) = oneshot::channel();
    *ACTIVATION.lock().unwrap() = Some(Activation {
        entered,
        resume: wait,
        released,
    });
    let (status, _) = tokio::sync::mpsc::unbounded_channel();
    let source = Worker::spawn::<Delayed>(Route::MirrorTo(sink.id()), status)?;
    source.connected(&p.outgoing);
    assert!(
        p.incoming
            .send(Control::Audio(Signal::Output(Some("Speakers".into()))))
    );
    let inbox = p.incoming.audio().unwrap();
    let next = || async {
        loop {
            if let Some(signal) = inbox.next_signal().unwrap() {
                return signal;
            }
            tokio::task::yield_now().await;
        }
    };
    let limit = Duration::from_secs(3);
    let Signal::Offer(id) = timeout(limit, next()).await? else {
        panic!("expected an offer")
    };
    assert!(p.incoming.send(Control::Audio(Signal::Accept(id))));
    timeout(limit, opening).await??;
    timeout(limit, source.shutdown()).await??;
    // Leave the network connected to test the worker's own cancellation guard.
    resume.send(())?;
    timeout(limit, dropped).await??;
    assert_eq!(timeout(limit, next()).await?, Signal::Stop(id));
    assert!(inbox.next_packet().is_none());
    p.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

type Render = Box<dyn FnMut(&mut [Frame], u32) + Send>;
struct Manual(Render);

impl AudioStream for Manual {
    fn check(&self) -> Result<()> {
        Ok(())
    }
}

impl AudioBackend for Manual {
    type Capture = Self;
    type Playback = Self;

    fn outputs() -> Result<Vec<Output>> {
        unreachable!()
    }

    fn capture(
        _: CaptureMode,
        mut receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<Self> {
        Ok(Self(Box::new(move |frames, rate| receive(frames, rate))))
    }

    fn play(_: &str, mut render: impl FnMut(&mut [Frame], u32) + Send + 'static) -> Result<Self> {
        render(&mut [[0.; 2]; 128], 48_000);
        Ok(Self(Box::new(render)))
    }
}

#[test]
fn capture_overrun_discards_the_backlog_and_recovers_on_fresh_samples() -> Result<()> {
    let mut capture = Capture::<Manual>::start()?;
    let mut packet = [[0.25; 2]; 480];
    for _ in 0..100 {
        (capture.handle_mut().0)(&mut packet, 48_000);
    }
    capture.drain(|_, _| panic!("stale audio survived an overrun"))?;
    (capture.handle_mut().0)(&mut packet, 48_000);
    let mut seqs = Vec::new();
    capture.drain(|seq, _| {
        seqs.push(seq);
        Ok(())
    })?;
    assert_eq!(seqs, [1]);
    Ok(())
}

#[tokio::test]
async fn a_silent_peer_timing_out_keeps_the_other_sources_queued_samples() -> Result<()> {
    let (_dir, sink, [a, b]) = network().await?;
    let (status, _) = tokio::sync::mpsc::unbounded_channel();
    let mut router = Router::<Manual>::new(
        Route::Output {
            id: "speaker".into(),
            sources: HashMap::from([(a.source.id(), 1.), (b.source.id(), 1.)]),
            local_gain: None,
        },
        status,
    );
    router.connect(a.incoming);
    router.connect(b.incoming);
    router.links.get_mut(&a.source.id()).unwrap().phase = Phase::Playing(Box::new(Playout::new()?));
    router.links.get_mut(&b.source.id()).unwrap().deadline = Instant::now();
    let stop = AtomicBool::new(false);
    let mut output = OutputDevice::<Manual>::open("speaker", None, || false)?;
    // A recognisable block already mixed for A. No codec timing or sleeps.
    output.playback.fill(|frames, _| {
        frames.fill([0.25, -0.25]);
        Ok(())
    })?;
    router.output = Some(output);
    router.tick(false, &stop);
    assert_eq!(router.links.len(), 1);
    let playback = &mut router.output.as_mut().unwrap().playback;
    let mut frames = [[0.; 2]; 128];
    (playback.handle_mut().0)(&mut frames, 48_000);
    assert_eq!(frames, [[0.25, -0.25]; 128]);
    playback.clear();
    let mut silence = [[0.; 2]; 128];
    (playback.handle_mut().0)(&mut silence, 48_000);
    assert_eq!(silence, [[0.; 2]; 128]);
    playback.fill(|frames, _| {
        frames.fill([0.1; 2]);
        Ok(())
    })?;
    (playback.handle_mut().0)(&mut frames, 48_000);
    assert_eq!(frames, [[0.1; 2]; 128]);
    drop(router);
    a.source.shutdown().await;
    b.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

fn reset_devices() {
    UNPLUGGED.store(false, Ordering::Release);
    OUTPUT_OPENS.store(0, Ordering::Release);
    AUDIBLE_FRAMES.store(0, Ordering::Release);
    assert_eq!(CAPTURING.load(Ordering::Acquire), 0);
}

async fn until(condition: impl Fn() -> bool) -> Result<()> {
    timeout(Duration::from_secs(6), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn either_desktop_can_route_switch_mute_and_stop_on_one_input_session() -> Result<()> {
    let _devices = DEVICES.lock().await;
    reset_devices();
    let (_dir, sink, [p]) = network().await?;
    let (status, mut events) = tokio::sync::mpsc::unbounded_channel();
    let pc_state = tokio::sync::watch::Sender::default();
    let mac_state = tokio::sync::watch::Sender::default();
    let pc = Panel::new(&p.source, pc_state.clone());
    let mac = Panel::new(&sink, mac_state.clone());
    let source = Worker::launch::<Synthetic>(
        panel::Selection::default(),
        Some(pc.clone()),
        status.clone(),
    )?;
    let output =
        Worker::launch::<Synthetic>(panel::Selection::default(), Some(mac.clone()), status)?;
    source.connected(&p.outgoing);
    output.connected(&p.incoming);
    until(|| mac_state.borrow().outputs.len() == 4 && pc_state.borrow().outputs.len() == 3).await?;
    let destination = pc_state.borrow().outputs[2].id.clone();
    assert_eq!(CAPTURING.load(Ordering::Acquire), 0);
    let first = mac_state.borrow().outputs[1].id.clone();
    mac.edit(Command::Select { id: first }, None)?;
    let input = mac_state.borrow().sources[0].id.clone();
    // Just choosing the speaker on the Mac starts the PC.
    assert!(mac_state.borrow().sources[0].enabled);
    until(|| mac_state.borrow().sources[0].level > 0 && pc_state.borrow().sources[0].level > 0)
        .await
        .context("desktop meters did not start")?;
    assert!(pc_state.borrow().outputs[2].name.contains("Headphones"));
    assert!(!pc_state.borrow().outputs[2].name.contains("headset-uid"));
    mac.edit(
        Command::Volume {
            id: input.clone(),
            volume: 33,
        },
        None,
    )?;
    mac.edit(
        Command::Mute {
            id: input.clone(),
            muted: true,
        },
        None,
    )?;
    until(|| {
        let state = mac_state.borrow();
        let row = &state.sources[0];
        row.level == 0 && row.active && row.stats.as_ref().is_some_and(|s| s.decoded > 0)
    })
    .await
    .context("mute did not drain")?;
    mac.edit(
        Command::Mute {
            id: input.clone(),
            muted: false,
        },
        None,
    )?;
    until(|| mac_state.borrow().sources[0].level > 0).await?;
    assert_eq!(mac_state.borrow().sources[0].volume, 33);
    assert_eq!(OUTPUT_OPENS.load(Ordering::Acquire), 1);
    let second = mac_state.borrow().outputs[2].id.clone();
    mac.edit(Command::Select { id: second }, None)?;
    until(|| {
        OUTPUT_OPENS.load(Ordering::Acquire) == 2
            && pc_state.borrow().outputs[2].name.contains("Studio")
            && mac_state.borrow().sources[0].level > 0
    })
    .await
    .context("switch did not resume")?;
    assert_eq!(mac_state.borrow().sources[0].volume, 33);
    let local = pc_state.borrow().sources[0].id.clone();
    pc.edit(
        Command::Mute {
            id: local.clone(),
            muted: true,
        },
        None,
    )?;
    until(|| CAPTURING.load(Ordering::Acquire) == 0).await?;
    pc.edit(
        Command::Mute {
            id: local,
            muted: false,
        },
        None,
    )?;
    until(|| CAPTURING.load(Ordering::Acquire) == 1)
        .await
        .context("unmute did not resume")?;
    mac.edit(
        Command::Enable {
            id: input.clone(),
            enabled: false,
        },
        None,
    )?;
    until(|| CAPTURING.load(Ordering::Acquire) == 0 && pc_state.borrow().selected.is_none())
        .await?;
    mac.edit(
        Command::Select {
            id: "device:headset-uid".into(),
        },
        None,
    )?;
    assert!(!mac_state.borrow().sources[0].enabled);
    mac.edit(
        Command::Enable {
            id: input,
            enabled: true,
        },
        None,
    )?;
    until(|| CAPTURING.load(Ordering::Acquire) == 1).await?;
    pc.edit(Command::Off, None)?;
    until(|| CAPTURING.load(Ordering::Acquire) == 0 && mac_state.borrow().selected.is_none())
        .await?;
    // Or start on the PC. The Mac resolves its current default without user input.
    pc.edit(Command::Select { id: destination }, None)?;
    until(|| {
        CAPTURING.load(Ordering::Acquire) == 1
            && mac_state
                .borrow()
                .sources
                .first()
                .is_some_and(|s| s.level > 0)
    })
    .await?;
    assert_eq!(
        mac_state.borrow().selected.as_deref(),
        Some("device:usb-id")
    );
    // Reverse the live route from the PC in one step.
    pc.edit(
        Command::Select {
            id: "device:headset-uid".into(),
        },
        None,
    )?;
    until(|| {
        mac_state
            .borrow()
            .sources
            .first()
            .is_some_and(|s| s.local && s.active)
            && pc_state
                .borrow()
                .sources
                .first()
                .is_some_and(|s| !s.local && s.level > 0)
    })
    .await?;
    mac.edit(Command::Off, None)?;
    until(|| CAPTURING.load(Ordering::Acquire) == 0 && pc_state.borrow().selected.is_none())
        .await?;
    assert!(!p.incoming.is_closed() && !p.outgoing.is_closed());
    // The PC sees a notice for each new request from the Mac. Speaker
    // switches, gain edits and a route the PC chose itself stay quiet.
    for _ in 0..2 {
        assert!(
            matches!(events.try_recv(), Ok(Status::Notice(text)) if text.contains("Mac selected"))
        );
    }
    assert!(matches!(events.try_recv(), Ok(Status::Notice(text)) if text.contains("PC0 selected")));
    assert!(events.try_recv().is_err());
    source.shutdown().await?;
    output.shutdown().await?;
    p.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn follow_mac_output_tracks_the_default_without_changing_the_saved_mix() -> Result<()> {
    let _devices = DEVICES.lock().await;
    reset_devices();
    let (_dir, sink, [p]) = network().await?;
    let (status, _) = tokio::sync::mpsc::unbounded_channel();
    let pc_state = tokio::sync::watch::Sender::default();
    let mac_state = tokio::sync::watch::Sender::default();
    let pc = Panel::new(&p.source, pc_state.clone());
    let mac = Panel::new(&sink, mac_state.clone());
    let source = Worker::launch::<Synthetic>(Default::default(), Some(pc.clone()), status.clone())?;
    let output = Worker::launch::<Synthetic>(Default::default(), Some(mac.clone()), status)?;
    source.connected(&p.outgoing);
    output.connected(&p.incoming);
    until(|| mac_state.borrow().outputs[0].available && pc_state.borrow().outputs.len() == 3)
        .await?;
    let follow = mac_state.borrow().outputs[0].clone();
    assert_eq!(follow.name, "Follow Mac output · Studio");
    let select = Command::Select {
        id: follow.id.clone(),
    };
    assert!(pc.edit(select.clone(), None).is_err());
    mac.edit(select, None)?;
    let input = mac_state.borrow().sources[0].id.clone();
    mac.edit(
        Command::Volume {
            id: input,
            volume: 47,
        },
        None,
    )?;
    let file = sink.store().dir().join("audio.json");
    let saved = std::fs::read(&file)?;
    let playing = |speaker: &str| {
        pc_state.borrow().outputs[2].name.contains(speaker)
            && mac_state.borrow().sources[0].level > 0
    };
    until(|| playing("Studio")).await?;

    // Both devices remain connected. macOS changes which one is primary.
    let mut headphones = Synthetic::outputs()?;
    for d in &mut headphones {
        d.is_default = d.id == "headset-uid";
    }
    mac.edit(Command::Refresh, Some(headphones.clone()))?;
    until(|| playing("Headphones")).await?;
    assert_eq!(
        mac_state.borrow().outputs[0].name,
        "Follow Mac output · Headphones"
    );
    assert_eq!(mac_state.borrow().sources.len(), 1); // No duplicate local mirror.
    let stream = mac.selection.borrow().cancelled.clone();
    mac.edit(Command::Refresh, Some(headphones.clone()))?;
    assert!(!stream.load(Ordering::Acquire));

    // No eligible default during the transition. Never pick the first device.
    let mut missing = headphones.clone();
    missing[0].is_default = false;
    mac.edit(Command::Refresh, Some(missing))?;
    until(|| CAPTURING.load(Ordering::Acquire) == 0).await?;
    assert!(mac.selection.borrow().route.is_none());
    assert!(!mac_state.borrow().outputs[0].available);
    mac.edit(Command::Refresh, Some(Synthetic::outputs()?))?;
    until(|| playing("Studio")).await?;
    assert_eq!(mac_state.borrow().sources[0].volume, 47);
    assert_eq!(mac_state.borrow().selected.as_ref(), Some(&follow.id));
    assert_eq!(std::fs::read(file)?, saved);
    assert!(!p.incoming.is_closed() && !p.outgoing.is_closed());
    source.shutdown().await?;
    output.shutdown().await?;

    // The saved choice resolves afresh at startup. Pinning then opts out.
    let restored = Panel::new(&sink, Default::default());
    restored.edit(Command::Refresh, Some(headphones.clone()))?;
    assert!(
        matches!(&restored.selection.borrow().route, Some(Route::Output { id, .. }) if id == "headset-uid")
    );
    restored.edit(
        Command::Select {
            id: "device:usb-id".into(),
        },
        None,
    )?;
    restored.edit(Command::Refresh, Some(Synthetic::outputs()?))?;
    restored.edit(Command::Refresh, Some(headphones))?;
    assert!(
        matches!(&restored.selection.borrow().route, Some(Route::Output { id, .. }) if id == "usb-id")
    );
    p.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn saved_audio_resumes_but_offline_off_beats_a_speaker_switch() -> Result<()> {
    let _devices = DEVICES.lock().await;
    reset_devices();
    let (_dir, sink, [p]) = network().await?;
    let (status, _) = tokio::sync::mpsc::unbounded_channel();
    let pc_state = tokio::sync::watch::Sender::default();
    let mac_state = tokio::sync::watch::Sender::default();
    let mut outgoing = p.outgoing;
    let mut incoming = p.incoming;
    for run in 0..3 {
        if run > 0 {
            let mut src = sessions(&p.source, HashSet::from([sink.id()]));
            let mut dst = sessions(&sink, HashSet::from([p.source.id()]));
            (outgoing, incoming) = tokio::try_join!(connected(&mut src), connected(&mut dst))?;
        }
        let pc = Panel::new(&p.source, pc_state.clone());
        let mac = Panel::new(&sink, mac_state.clone());
        let source =
            Worker::launch::<Synthetic>(Default::default(), Some(pc.clone()), status.clone())?;
        let output =
            Worker::launch::<Synthetic>(Default::default(), Some(mac.clone()), status.clone())?;
        source.connected(&outgoing);
        output.connected(&incoming);
        if run == 0 {
            until(|| mac_state.borrow().outputs.len() == 4).await?;
            mac.edit(
                Command::Select {
                    id: "device:headset-uid".into(),
                },
                None,
            )?;
        }
        if run < 2 {
            until(|| {
                mac_state
                    .borrow()
                    .sources
                    .first()
                    .is_some_and(|s| s.level > 0)
            })
            .await?;
            assert_eq!(
                mac_state.borrow().selected.as_deref(),
                Some("device:headset-uid")
            );
        } else {
            until(|| mac_state.borrow().selected.is_none()).await?;
            assert!(pc_state.borrow().selected.is_none());
            assert_eq!(CAPTURING.load(Ordering::Acquire), 0);
        }
        source.shutdown().await?;
        output.shutdown().await?;
        p.source.stop_sessions();
        sink.stop_sessions();
        pc.stop();
        mac.stop();
        if run == 1 {
            pc.edit(Command::Off, None)?;
            mac.edit(
                Command::Select {
                    id: "device:usb-id".into(),
                },
                None,
            )?;
        }
    }
    p.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn choosing_sources_on_one_desktop_preserves_independent_links() -> Result<()> {
    let _devices = DEVICES.lock().await;
    reset_devices();
    let (_dir, sink, [p, q]) = network().await?;
    let (status, _) = tokio::sync::mpsc::unbounded_channel();
    let mac_state = tokio::sync::watch::Sender::default();
    let mac = Panel::new(&sink, mac_state.clone());
    let output =
        Worker::launch::<Synthetic>(Default::default(), Some(mac.clone()), status.clone())?;
    let mut senders = Vec::new();
    for peer in [&p, &q] {
        let pc = Panel::new(&peer.source, Default::default());
        let worker =
            Worker::launch::<Synthetic>(Default::default(), Some(pc.clone()), status.clone())?;
        worker.connected(&peer.outgoing);
        output.connected(&peer.incoming);
        senders.push((pc, worker));
    }
    until(|| mac_state.borrow().outputs.len() == 5).await?;
    mac.edit(
        Command::Select {
            id: "device:usb-id".into(),
        },
        None,
    )?;
    let sources = mac_state.borrow().sources.clone();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|s| !s.enabled));
    for (i, source) in sources.iter().enumerate() {
        mac.edit(
            Command::Enable {
                id: source.id.clone(),
                enabled: true,
            },
            None,
        )?;
        until(|| {
            mac_state
                .borrow()
                .sources
                .iter()
                .filter(|s| s.active)
                .count()
                == i + 1
        })
        .await?;
        assert_eq!(CAPTURING.load(Ordering::Acquire), i + 1);
    }
    // PC0 cannot reverse the Mac's role and take over PC1's mix.
    senders[0].0.edit(
        Command::Select {
            id: "device:usb-id".into(),
        },
        None,
    )?;
    until(|| {
        senders[0].0.selection.borrow().route.is_none() && CAPTURING.load(Ordering::Acquire) == 1
    })
    .await?;
    let remaining = mac_state.borrow().sources.clone();
    assert!(
        remaining
            .iter()
            .any(|s| s.name == "PC1" && s.enabled && s.active)
    );
    assert!(remaining.iter().any(|s| s.name == "PC0" && !s.enabled));
    mac.edit(Command::Off, None)?;
    until(|| CAPTURING.load(Ordering::Acquire) == 0).await?;
    assert!(!p.incoming.is_closed() && !q.incoming.is_closed());
    for (_, worker) in senders {
        worker.shutdown().await?
    }
    output.shutdown().await?;
    p.source.shutdown().await;
    q.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn audio_is_saved_automatically_and_bound_to_the_exact_pairing() -> Result<()> {
    let (_dir, sink, [p]) = network().await?;
    let state = tokio::sync::watch::Sender::default();
    let panel = Panel::new(&sink, state.clone());
    let file = sink.store().dir().join("audio.json");
    panel.edit(Command::Refresh, Some(Synthetic::outputs()?))?;
    let first = state.borrow().outputs[1].id.clone();
    panel.edit(Command::Select { id: first.clone() }, None)?;
    let peer = state.borrow().sources[0].id.clone();
    let local = state.borrow().sources[1].id.clone();
    let allow = Command::Enable {
        id: peer.clone(),
        enabled: true,
    };
    panel.edit(allow.clone(), None)?;
    panel.edit(
        Command::Enable {
            id: local.clone(),
            enabled: true,
        },
        None,
    )?;
    panel.edit(
        Command::Volume {
            id: peer.clone(),
            volume: 75,
        },
        None,
    )?;
    assert!(
        panel
            .edit(
                Command::Volume {
                    id: peer.clone(),
                    volume: 101
                },
                None
            )
            .is_err()
    );

    assert!(file.is_file());
    panel.stop();
    // Simulate a saved setup from the dual-approval desktop. Preserve the
    // mix on launch without asking a peer to start capture until confirmed.
    let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
    assert_eq!(saved["settings"]["revisions"][&peer], 1);
    saved["settings"]
        .as_object_mut()
        .unwrap()
        .remove("revisions");
    saved["settings"]["remember"] = true.into();
    std::fs::write(&file, serde_json::to_vec(&saved)?)?;
    let restored = Panel::new(&sink, state.clone());
    assert_eq!(state.borrow().selected.as_ref(), Some(&first));
    assert!(
        restored.selection.borrow().route.is_none(),
        "missing speaker cannot fall back"
    );
    restored.edit(Command::Refresh, Some(Synthetic::outputs()?))?;
    let Some(Route::Output {
        id,
        sources,
        local_gain,
    }) = restored.selection.borrow().route.clone()
    else {
        panic!("missing saved route")
    };
    assert_eq!(id, "headset-uid");
    assert_eq!(sources.get(&p.source.id()), Some(&0.75));
    assert_eq!(local_gain, Some(1.));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&file)?)?,
        saved
    );
    restored.edit(Command::Retry, Some(Synthetic::outputs()?))?;
    let migrated: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
    assert_eq!(migrated["settings"]["revisions"][&peer], 1);
    assert!(migrated["settings"].get("remember").is_none());
    let second = state.borrow().outputs[2].id.clone();
    restored.edit(Command::Select { id: second }, None)?;
    assert_eq!(state.borrow().sources.len(), 1);
    assert!(
        restored
            .edit(
                Command::Enable {
                    id: local,
                    enabled: true
                },
                None
            )
            .is_err()
    );
    assert_eq!(state.borrow().sources[0].volume, 75);
    sink.unpair(&p.source.id())?;
    restored.pairings_changed();
    assert!(restored.selection.borrow().route.is_none());
    sink.store()
        .add_peer(p.source.id(), "PC0".into(), Os::Windows)?;
    assert!(restored.edit(allow, None).is_err(), "stale UI key accepted");
    let replaced = Panel::new(&sink, state.clone());
    replaced.edit(Command::Refresh, Some(Synthetic::outputs()?))?;
    assert_ne!(state.borrow().sources[0].id, peer);
    assert!(!state.borrow().sources[0].enabled);
    assert!(replaced.selection.borrow().route.is_none());
    replaced.edit(Command::Off, None)?;
    assert!(!file.exists());
    assert!(state.borrow().selected.is_none());
    std::fs::write(&file, b"broken")?;
    let _invalid = Panel::new(&sink, state.clone());
    assert!(state.borrow().selected.is_none());
    p.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn switching_roles_and_stopping_preserve_the_last_choice() -> Result<()> {
    let (_dir, sink, [p]) = network().await?;
    let state = tokio::sync::watch::Sender::default();
    let panel = Panel::new(&sink, state.clone());
    panel.edit(Command::Refresh, Some(Synthetic::outputs()?))?;
    let speaker = state.borrow().outputs[1].id.clone();
    let remote = state.borrow().outputs[3].id.clone();
    panel.edit(
        Command::Select {
            id: speaker.clone(),
        },
        None,
    )?;
    panel.edit(
        Command::Enable {
            id: remote.clone(),
            enabled: true,
        },
        None,
    )?;
    panel.edit(Command::Select { id: remote.clone() }, None)?;
    assert!(sink.store().dir().join("audio.json").exists());
    assert_eq!(
        panel.selection.borrow().route,
        Some(Route::MirrorTo(p.source.id()))
    );
    panel.edit(Command::Select { id: speaker }, None)?;
    assert!(state.borrow().sources[0].enabled);
    panel.edit(Command::Select { id: remote.clone() }, None)?;
    panel.stop();
    assert_eq!(state.borrow().selected.as_ref(), Some(&remote));
    let restored = Panel::new(&sink, state.clone());
    assert_eq!(
        restored.selection.borrow().route,
        Some(Route::MirrorTo(p.source.id()))
    );
    restored.edit(Command::Off, None)?;
    let off = Panel::new(&sink, state.clone());
    assert!(off.selection.borrow().route.is_none());
    assert!(state.borrow().selected.is_none());
    p.source.shutdown().await;
    sink.shutdown().await;
    Ok(())
}
