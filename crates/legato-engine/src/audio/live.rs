//! Reconcile shared audio arrangements while leaving the input
//! session alone. Native handles never leave this thread.
use super::*;
use panel::{Report, Selection};

struct Peer {
    session: Arc<Session>,
    coordination: Option<tokio::task::JoinHandle<()>>,
    output: Option<String>,
    advertised: bool,
    offered: bool,
}

impl Peer {
    fn advertise(&mut self, label: Option<&str>) {
        self.advertised = label.is_some();
        self.session
            .send(Control::Audio(Signal::Output(label.map(str::to_owned))));
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(task) = &self.coordination {
            task.abort();
        }
        if self.advertised && !self.session.is_closed() {
            self.advertise(None);
        }
    }
}

pub(super) fn run<B: AudioBackend + 'static>(
    mut current: Selection,
    panel: Option<Arc<Panel>>,
    status: tokio::sync::mpsc::UnboundedSender<Status>,
    rx: mpsc::Receiver<Arc<Session>>,
    stop: &AtomicBool,
) {
    let mut peers = HashMap::<EndpointId, Peer>::new();
    if let Some(panel) = &panel {
        let devices = B::outputs();
        if stop.load(Ordering::Acquire) {
            return;
        }
        panel.start(thread::current(), devices);
        current = panel.selection.borrow().clone();
    }
    let mut router = current.router::<B>(&status);
    let mut next_check = Instant::now();
    let mut next_meter = next_check;
    let mut dirty = true;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let check = now >= next_check;
        if check {
            next_check = now + HEALTH_INTERVAL;
        }
        if current.cancelled.load(Ordering::Acquire)
            && let Some(panel) = &panel
        {
            let next = panel.selection.borrow().clone();
            if !update(&mut router, &current, &next) {
                router = next.router(&status);
                for peer in peers.values_mut() {
                    peer.offered = false;
                    if peer.advertised {
                        peer.advertise(None);
                    }
                }
            }
            current = next;
            dirty = true;
        }
        for session in rx.try_iter().take(32) {
            if session.is_closed() {
                continue;
            }
            let Some(inbox) = session.audio() else {
                if current
                    .route
                    .as_ref()
                    .is_some_and(|route| route.allows(session.peer))
                {
                    let _ = status.send(Status::Problem(format!(
                        "Audio unavailable with {}. Check the other computer’s version and sharing mode.",
                        session.remote.name
                    )));
                }
                continue;
            };
            inbox.wake_on_signal();
            peers.insert(
                session.peer,
                Peer {
                    coordination: panel
                        .as_ref()
                        .and_then(|p| p.coordinate::<B>(session.clone(), status.clone())),
                    session,
                    output: None,
                    advertised: false,
                    offered: false,
                },
            );
            dirty = true;
        }
        peers.retain(|_, peer| {
            let closed = peer.session.is_closed();
            dirty |= closed;
            !closed
        });
        for (&id, peer) in &mut peers {
            let inbox = peer.session.audio().unwrap();
            if let Some(label) = inbox.take_output() {
                peer.output = label;
                peer.offered = false;
                dirty = true;
                if let Some(r) = &mut router
                    && matches!(r.route, Route::MirrorTo(_))
                {
                    r.links.remove(&id);
                }
            }
            let active = router.as_mut().filter(|r| !r.failed && r.route.allows(id));
            let receive = active
                .as_ref()
                .is_some_and(|r| matches!(r.route, Route::Output { .. }));
            if receive != peer.advertised {
                peer.advertise(receive.then_some(&current.label));
            }
            if let Some(r) = active {
                if r.links
                    .get(&id)
                    .is_some_and(|link| !Arc::ptr_eq(&link.session, &peer.session))
                {
                    r.remove(id);
                }
                if !r.links.contains_key(&id) {
                    if receive && peer.session.audio().unwrap().has_signal() {
                        r.connect(peer.session.clone());
                    } else if !receive && !peer.offered && peer.output.is_some() {
                        r.connect(peer.session.clone());
                        peer.offered = true;
                        if let Some(link) = r.links.get_mut(&id) {
                            link.gain = current.send_gain;
                        }
                    }
                }
                // An offer can arrive between has_signal and the end of
                // this iteration. Never drain a selected receiver's inbox.
                if receive || r.links.contains_key(&id) {
                    continue;
                }
            }
            // Signals from before selection cannot activate a future route.
            for _ in 0..8 {
                if !matches!(peer.session.audio().unwrap().next_signal(), Ok(Some(_))) {
                    break;
                }
            }
        }
        let mut busy = false;
        if let Some(r) = &mut router {
            let before = r.links.len();
            r.tick(check, stop);
            dirty |= before != r.links.len();
            busy = !r.links.is_empty();
            if r.failed {
                for peer in peers.values_mut().filter(|p| p.advertised) {
                    peer.advertise(None);
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if let Some(panel) = &panel
            && (dirty || (busy && now >= next_meter))
        {
            let mut report = Report::default();
            for (&id, peer) in &peers {
                if let Some(label) = &peer.output {
                    report.outputs.insert(id, label.clone());
                }
            }
            if let Some(r) = &mut router {
                r.measure(&mut report);
            }
            dirty = !panel.report(&current, report);
            next_meter = now + Duration::from_millis(100);
        }
        // Callbacks, reliable controls, connection changes and user edits
        // unpark us. Bound the wait if a native call consumed a wake token.
        if !stop.load(Ordering::Acquire) && !current.cancelled.load(Ordering::Acquire) {
            thread::park_timeout(if busy {
                Duration::from_millis(20)
            } else {
                Duration::from_secs(1)
            });
        }
    }
}

impl Selection {
    fn router<B: AudioBackend>(
        &self,
        status: &tokio::sync::mpsc::UnboundedSender<Status>,
    ) -> Option<Router<B>> {
        let mut router = Router::new(self.route.clone()?, status.clone());
        router.cancelled = self.cancelled.clone();
        Some(router)
    }
}

/// Gain and membership edits keep the other decoders and the device clock.
/// Changing the output, role or capture authorization starts a fresh stream.
fn update<B: AudioBackend>(
    router: &mut Option<Router<B>>,
    old: &Selection,
    new: &Selection,
) -> bool {
    let Some(r) = router else {
        return false;
    };
    if old.retry != new.retry || old.label != new.label {
        return false;
    }
    match (&r.route, &new.route) {
        (Route::MirrorTo(a), Some(Route::MirrorTo(b))) if a == b => {
            if let Some(link) = r.links.get_mut(a) {
                link.gain = new.send_gain;
            }
        }
        (
            Route::Output {
                id: a,
                local_gain: old_local,
                ..
            },
            Some(Route::Output {
                id: b,
                sources,
                local_gain,
            }),
        ) if a == b && old_local.is_some() == local_gain.is_some() => {
            let mut flush = false;
            r.links.retain(|id, link| {
                let Some(&gain) = sources.get(id) else {
                    flush |= link.contributed();
                    return false;
                };
                flush |= gain == 0. && link.gain > 0.;
                link.gain = gain;
                true
            });
            if let Some(local) = r.output.as_mut().and_then(|d| d.local.as_mut())
                && let Some(gain) = local_gain
            {
                flush |= *gain == 0. && local.gain > 0.;
                local.gain = *gain;
            }
            r.update_mix(flush);
        }
        _ => return false,
    }
    r.route = new.route.clone().unwrap();
    r.cancelled = new.cancelled.clone();
    true
}

fn level(peak: f32) -> u8 {
    (peak.clamp(0., 1.) * 100.).round() as u8
}

fn meter(player: &mut Playout) -> (u8, Stats) {
    let stats = player.stats();
    (
        level(player.take_peak()),
        Stats {
            buffered_ms: stats.buffered_packets as u32 * 10,
            target_ms: stats.target_packets as u32 * 10,
            correction_ppm: stats.correction_ppm,
            decoded: stats.decoded,
            concealed: stats.concealed,
            late: stats.late,
            dropped: 0,
        },
    )
}

impl<B: AudioBackend> Router<B> {
    fn remove(&mut self, id: EndpointId) {
        if let Some(link) = self.links.remove(&id) {
            self.update_mix(link.contributed());
        }
    }

    fn measure(&mut self, report: &mut Report) {
        report.error.clone_from(&self.error);
        if let Some(local) = self.output.as_mut().and_then(|d| d.local.as_mut()) {
            report.levels.insert(None, meter(&mut local.player));
        }
        for (&id, link) in &mut self.links {
            match &mut link.phase {
                Phase::Playing(player) => {
                    let (peak, mut stats) = meter(player);
                    stats.dropped = link.dropped;
                    report.levels.insert(Some(id), (peak, stats));
                }
                Phase::Sending(capture) => {
                    report.levels.insert(
                        None,
                        (
                            level(std::mem::take(&mut capture.peak)),
                            Stats {
                                dropped: link.dropped,
                                ..Stats::default()
                            },
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}
