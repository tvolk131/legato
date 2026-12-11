//! The sharing loop, the same on every machine: capture this machine's input (when the
//! control mode allows) to drive peers, and inject input from whichever peer drives this
//! one. Also shares the clipboard, mirrors arrangements, and agrees on the control mode.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use legato_core::controller::{
    Action, CaptureCommand, Controller, ControllerConfig, Event, Portal,
};
use legato_core::{ActivityFilter, Inject, KeyRemap, Layout, MachineId, Origin};
use legato_net::{EndpointId, Session, SessionEvent};
use legato_proto::{
    ClipboardContent, Control, ControlMode, Datagram, ExtendRequest, FilePurpose, Os, Point,
    Screens, blob,
};
use tokio::sync::{mpsc, oneshot};

use crate::arrange::{self, ConnectedPeer};
use crate::clipboard::{ClipboardSync, Copied};
use crate::config::Config;
use crate::extend::{self, Viewing};
use crate::files::{self, Inbox};
use crate::platform::{self, Capture, Injector};
use crate::{Ctx, Status};

mod input;
use input::InputReceiver;

type BySessions = Arc<RwLock<HashMap<MachineId, Arc<Session>>>>;

struct Peer {
    session: Arc<Session>,
    screens: Screens,
    /// Where the peer placed us, if it did.
    placed_us_at: Option<Point>,
}

fn controller_config(config: &Config) -> ControllerConfig {
    ControllerConfig {
        push_distance: config.switching.push_distance,
        ..Default::default()
    }
}

fn remap(config: &Config, peer: Os) -> KeyRemap {
    config.keys.remap_for(crate::this_os(), peer)
}

fn control_mode(config: &Config) -> ControlMode {
    ControlMode {
        controller: config.control.controller.clone(),
        updated_at: config.control.updated_at,
    }
}

/// Messages for the injection thread.
enum Input {
    Control(EndpointId, Control),
    Datagram(EndpointId, Datagram),
    /// Input that didn't come from a peer was seen here: what it was and where the OS
    /// says it came from, for the log.
    LocalActivity(&'static str, Origin),
    Disconnected(EndpointId),
    InvertWheel(bool),
    Stop,
}

/// Requests from the engine's API while sharing runs.
pub(crate) enum RunCommand {
    SendFiles {
        to: EndpointId,
        paths: Vec<PathBuf>,
        purpose: FilePurpose,
    },
    Extend {
        to: EndpointId,
        request: ExtendRequest,
    },
    StopExtend {
        to: EndpointId,
    },
    ExtendResize {
        to: EndpointId,
        request: ExtendRequest,
    },
    ViewerWindow(Option<u64>),
    ViewerArea(Option<legato_proto::Rect>),
}

fn send_files_in_background(
    ctx: &Ctx,
    session: Arc<Session>,
    paths: Vec<PathBuf>,
    purpose: FilePurpose,
) {
    let status = ctx.engine.status.clone();
    tokio::spawn(async move {
        let _ = status.send(Status::FilesSending {
            to: session.peer,
            count: paths.len(),
        });
        match files::send(&session, &paths, purpose).await {
            Ok(bytes) => {
                let _ = status.send(Status::FilesSent {
                    to: session.peer,
                    bytes,
                });
            }
            Err(e) => {
                let _ = status.send(Status::FileTransferFailed {
                    peer: session.peer,
                    sending: true,
                    reason: format!("{e:#}"),
                });
            }
        }
    });
}

pub(crate) async fn run(
    mut ctx: Ctx,
    mut local: Screens,
    mut events: mpsc::UnboundedReceiver<SessionEvent>,
    mut commands: mpsc::UnboundedReceiver<RunCommand>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    platform::check_permissions()?;
    let mut screen_updates = ctx.engine.screen_updates();
    let me = ctx.engine.net().id();
    let own_id = me.to_string();
    // Connected machines share one Caps Lock: watch this machine's, and set it to match
    // a peer's newer change.
    let mut caps = legato_core::locks::CapsLock::new(platform::caps_lock());
    let mut caps_check = tokio::time::interval(std::time::Duration::from_millis(100));
    caps_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut config = ctx.config.borrow_and_update().clone();

    // Being driven: inject on a thread of its own.
    let by_peer: Arc<RwLock<HashMap<EndpointId, Arc<Session>>>> = Arc::default();
    let controlled = Arc::new(AtomicBool::new(false));
    let (inject_tx, inject_rx) = std_mpsc::channel();
    // Peers this machine's own input took over from (they were sent `Yield`).
    let (yielded_tx, mut yielded_rx) = mpsc::unbounded_channel::<EndpointId>();
    let injector = {
        let by_peer = by_peer.clone();
        let controlled = controlled.clone();
        let invert = config.scrolling.invert_wheel;
        let status = ctx.engine.status.clone();
        std::thread::Builder::new()
            .name("legato-inject".into())
            .spawn(move || {
                inject_loop(inject_rx, by_peer, controlled, invert, status, yielded_tx)
            })?
    };

    // Driving: capture this machine's input. It always runs, so the user's own input is
    // noticed even when this machine may not drive others.
    let sessions: BySessions = Arc::default();
    let (active_tx, mut active_rx) = mpsc::unbounded_channel::<Option<MachineId>>();
    // Files dragged across an edge and released on another machine.
    let (dropped_tx, mut dropped_rx) = mpsc::unbounded_channel::<(Arc<Session>, Vec<PathBuf>)>();
    let capture = {
        let sessions = sessions.clone();
        let inject_tx = inject_tx.clone();
        let mut filter = ActivityFilter::default();
        Capture::start(
            Controller::new(controller_config(&config), Layout::new(local.clone())),
            move |action| {
                let sessions = sessions.read().unwrap();
                match action {
                    Action::Send { to, msg } => {
                        if matches!(msg, Control::Enter { .. }) {
                            let _ = active_tx.send(Some(to));
                        }
                        if let Some(s) = sessions.get(&to) {
                            s.send(msg);
                        }
                    }
                    Action::Datagram { to, msg } => {
                        if let Some(s) = sessions.get(&to) {
                            s.send_datagram(&msg);
                        }
                    }
                    Action::Release { .. } | Action::Unpark => {
                        let _ = active_tx.send(None);
                    }
                    // Still on the same peer, just shown in the portal window again.
                    Action::Capture | Action::EnterPortal { .. } | Action::ShowOnPortal { .. } => {}
                    Action::Drop { to, files } => {
                        if let Some(s) = sessions.get(&to) {
                            let _ = dropped_tx.send((s.clone(), files));
                        }
                    }
                }
            },
            move |input, origin| {
                // Avoid waking the injection thread on every local key/click/move while no
                // peer is driving this machine.
                if !controlled.load(Ordering::Acquire) {
                    return;
                }
                if filter.feed(Instant::now(), input) {
                    let what = match input {
                        legato_core::LocalInput::Motion { .. } => "the pointer moved",
                        legato_core::LocalInput::Other => "a key, button or scroll",
                    };
                    let _ = inject_tx.send(Input::LocalActivity(what, origin));
                }
            },
        )?
    };

    // Clipboard and files.
    let (copied_tx, mut copied_rx) = mpsc::unbounded_channel::<Copied>();
    let (mut inbox, mut inbox_done) = Inbox::new();
    let start_clipboard = |enabled: bool| {
        let tx = copied_tx.clone();
        enabled
            .then(|| {
                ClipboardSync::start(move |c| {
                    let _ = tx.send(c);
                })
            })
            .flatten()
    };
    let mut clipboard = start_clipboard(config.clipboard.enabled);

    let mut ids: HashMap<EndpointId, MachineId> = HashMap::new();
    let mut peers: HashMap<MachineId, Peer> = HashMap::new();

    // Virtual monitor mode: this Mac's extra display shown elsewhere, or a Mac's shown here.
    #[cfg(target_os = "macos")]
    let mut host: Option<extend::Host> = None;
    let mut viewing: Option<Viewing> = None;
    let mut viewer_window: Option<u64> = None;
    let frames = ctx.engine.viewer_frames.clone();
    let set_portal =
        |viewing: &Option<Viewing>, window: Option<u64>, ids: &HashMap<EndpointId, MachineId>| {
            let portal = viewing.as_ref().and_then(|v| {
                Some(Portal {
                    peer: *ids.get(&v.peer)?,
                    remote: v.bounds?,
                    window: window?,
                })
            });
            capture.send(CaptureCommand::SetPortal(portal));
        };

    // Rebuilds the layout and tells each peer where we've put it.
    let relayout =
        |local: &Screens, peers: &HashMap<MachineId, Peer>, config: &Config, ctx: &Ctx| {
            let may_drive = config.control.allows(&own_id);
            let connected: Vec<ConnectedPeer<'_>> = peers
                .iter()
                .map(|(&machine, p)| ConnectedPeer {
                    machine,
                    id: p.session.peer.to_string(),
                    name: &p.session.remote.name,
                    screens: &p.screens,
                    placed_us_at: p.placed_us_at,
                })
                .collect();
            let (layout, problems) = arrange::build(local, &connected, config);
            if may_drive {
                for problem in problems {
                    ctx.status(Status::Problem(problem));
                }
            }
            for (&machine, p) in peers {
                let id = p.session.peer.to_string();
                let ours = config.neighbors.iter().any(|n| n.is_for(&id));
                let offset = ours
                    .then(|| layout.machine(machine).map(|m| m.offset))
                    .flatten();
                p.session.send(Control::Placement { offset });
            }
            capture.send(CaptureCommand::SetLayout(if may_drive {
                layout.clone()
            } else {
                Layout::new(local.clone())
            }));
            layout
        };

    // The shared desk as arranged, even when this machine may not drive the others.
    let mut layout_now = Layout::new(local.clone());
    // Asks the Mac to arrange its extra display to match where it's shown here.
    let arrange = |viewing: &mut Option<Viewing>,
                   window: Option<u64>,
                   layout: &Layout,
                   ids: &HashMap<EndpointId, MachineId>| {
        let Some(v) = viewing.as_mut() else { return };
        let Some(&machine) = ids.get(&v.peer) else {
            return;
        };
        let client = window.and_then(platform::window_area);
        if let Some((origin, picture)) = v.arrangement(layout, machine, client)
            && let Some(s) = by_peer.read().unwrap().get(&v.peer)
        {
            s.send(Control::ExtendArrange { origin, picture });
        }
    };

    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = caps_check.tick() => {
                if let Some(msg) = caps.local(platform::caps_lock()) {
                    for p in peers.values() {
                        p.session.send(msg.clone());
                    }
                }
            }
            changed = screen_updates.changed() => {
                if changed.is_err() { break; }
                local = screen_updates.borrow_and_update().clone();
                ctx.engine.net().update_screens(local.clone());
                layout_now = relayout(&local, &peers, &config, &ctx);
                arrange(&mut viewing, viewer_window, &layout_now, &ids);
            }
            changed = ctx.config.changed() => {
                if changed.is_err() {
                    break;
                }
                let new = ctx.config.borrow_and_update().clone();
                capture.send(CaptureCommand::SetConfig(controller_config(&new)));
                for (&machine, p) in &peers {
                    capture.send(CaptureCommand::SetRemap(machine, remap(&new, p.session.remote.os)));
                }
                let _ = inject_tx.send(Input::InvertWheel(new.scrolling.invert_wheel));
                if new.control != config.control {
                    for p in peers.values() {
                        p.session.send(Control::ControlMode(control_mode(&new)));
                    }
                }
                if new.clipboard.enabled != config.clipboard.enabled {
                    // Stop the old watcher before starting another.
                    drop(clipboard.take());
                    clipboard = start_clipboard(new.clipboard.enabled);
                }
                config = new;
                layout_now = relayout(&local, &peers, &config, &ctx);
                arrange(&mut viewing, viewer_window, &layout_now, &ids);
            }
            Some(active) = active_rx.recv() => {
                let id = active.and_then(|m| peers.get(&m)).map(|p| p.session.peer);
                ctx.status(Status::Controlling(id));
            }
            Some(copied) = copied_rx.recv() => match copied {
                Copied::Content(content) => {
                    let Ok(bytes) = postcard::to_stdvec(&content) else { continue };
                    for p in peers.values() {
                        p.session.send_blob(blob::CLIPBOARD, bytes.clone());
                    }
                }
                Copied::Files(paths) => {
                    for p in peers.values() {
                        send_files_in_background(&ctx, p.session.clone(), paths.clone(), FilePurpose::Clipboard);
                    }
                }
            },
            Some((session, paths)) = dropped_rx.recv() => {
                send_files_in_background(&ctx, session, paths, FilePurpose::Drop);
            }
            Some(peer) = yielded_rx.recv() => {
                // This machine's own input took over from the peer driving it: while its
                // own pointer moves here, that peer hears where, to carry on from there.
                if let Some(&machine) = ids.get(&peer) {
                    capture.send(CaptureCommand::Event(Event::YieldedTo(machine)));
                }
            }
            Some(command) = commands.recv() => match command {
                RunCommand::SendFiles { to, paths, purpose } => {
                    match by_peer.read().unwrap().get(&to).cloned() {
                        Some(session) => send_files_in_background(&ctx, session, paths, purpose),
                        None => ctx.status(Status::FileTransferFailed {
                            peer: to,
                            sending: true,
                            reason: "That device isn't connected.".into(),
                        }),
                    }
                }
                RunCommand::Extend { to, request } => {
                    match by_peer.read().unwrap().get(&to).cloned() {
                        Some(session) => {
                            if let Some(old) = viewing.take()
                                && old.peer != to
                                && let Some(s) = by_peer.read().unwrap().get(&old.peer)
                            {
                                s.send(Control::ExtendStop { reason: String::new() });
                            }
                            let view = Viewing::new(
                                to, frames.clone(), ctx.engine.viewer_stats.clone(), ctx.engine.viewer_cursor.clone(),
                            );
                            session.send(Control::ExtendRequest { request, generation: view.generation });
                            viewing = Some(view);
                        }
                        None => ctx.status(Status::ExtendEnded {
                            id: to,
                            reason: "that device isn't connected".into(),
                        }),
                    }
                    set_portal(&viewing, viewer_window, &ids);
                }
                RunCommand::StopExtend { to } => {
                    if viewing.as_ref().is_some_and(|v| v.peer == to) {
                        viewing = None;
                        if let Some(s) = by_peer.read().unwrap().get(&to) {
                            s.send(Control::ExtendStop { reason: String::new() });
                        }
                        set_portal(&viewing, viewer_window, &ids);
                    }
                }
                RunCommand::ViewerWindow(window) => {
                    viewer_window = window;
                    set_portal(&viewing, viewer_window, &ids);
                }
                RunCommand::ExtendResize { to, request } => {
                    if viewing.as_ref().is_some_and(|v| v.peer == to)
                        && let Some(s) = by_peer.read().unwrap().get(&to)
                    {
                        s.send(Control::ExtendResize(request));
                    }
                }
                RunCommand::ViewerArea(area) => {
                    if let Some(v) = viewing.as_mut() {
                        v.area = area;
                    }
                    arrange(&mut viewing, viewer_window, &layout_now, &ids);
                }
            },
            Some((info, result)) = inbox_done.recv() => match result {
                Ok(_path) => {
                    if let Some(received) = inbox.finished(&info) {
                        if received.purpose == FilePurpose::Clipboard
                            && let Some(clipboard) = &clipboard
                        {
                            clipboard.set_files(received.paths.clone());
                        }
                        ctx.status(Status::FilesReceived(received));
                    }
                }
                Err(e) => {
                    inbox.failed(&info);
                    ctx.status(Status::FileTransferFailed {
                        peer: info.from,
                        sending: false,
                        reason: format!("{e:#}"),
                    });
                }
            },
            event = events.recv() => {
                let Some(event) = event else { break };
                match event {
                    SessionEvent::Connected(session) => {
                        let next = MachineId(ids.len() as u32 + 1);
                        let machine = *ids.entry(session.peer).or_insert(next);
                        capture.send(CaptureCommand::SetRemap(machine, remap(&config, session.remote.os)));
                        ctx.status(Status::PeerConnected {
                            id: session.peer,
                            name: session.remote.name.clone(),
                            os: session.remote.os,
                            path: session.path(),
                        });
                        ctx.status(Status::PeerScreens {
                            id: session.peer,
                            screens: session.remote.screens.clone(),
                        });
                        session.send(Control::ControlMode(control_mode(&config)));
                        session.send(caps.announce());
                        sessions.write().unwrap().insert(machine, session.clone());
                        by_peer.write().unwrap().insert(session.peer, session.clone());
                        peers.insert(machine, Peer {
                            screens: session.remote.screens.clone(),
                            session,
                            placed_us_at: None,
                        });
                        layout_now = relayout(&local, &peers, &config, &ctx);
                        arrange(&mut viewing, viewer_window, &layout_now, &ids);
                    }
                    SessionEvent::PathChanged { peer, path } => {
                        if by_peer.read().unwrap().contains_key(&peer) {
                            ctx.status(Status::PeerPathChanged { id: peer, path });
                            #[cfg(target_os = "macos")]
                            if let Some(h) = host.as_mut().filter(|h| h.peer == peer) {
                                h.set_relayed(matches!(path, Some((legato_net::PathKind::Relay, _))))
                                    .await;
                            }
                        }
                    }
                    SessionEvent::PeerIssue { peer, issue } => {
                        ctx.status(Status::PeerIssue { id: peer, issue });
                    }
                    SessionEvent::Control { peer, msg } => {
                        let Some(&machine) = ids.get(&peer) else { continue };
                        match msg {
                            Control::FileCancel { batch } => inbox.cancel(peer, batch),
                            Control::Yield => {
                                tracing::info!(
                                    "\"{}\" was used directly, so it took back control",
                                    peers.get(&machine).map_or("the other machine", |p| p.session.remote.name.as_str())
                                );
                                capture.send(CaptureCommand::Event(Event::PeerYield(machine)));
                                // Parked, not driving it: this machine's next input does.
                                ctx.status(Status::Controlling(None));
                            }
                            Control::Screens(screens) => {
                                ctx.status(Status::PeerScreens { id: peer, screens: screens.clone() });
                                if let Some(p) = peers.get_mut(&machine) {
                                    p.screens = screens;
                                }
                                layout_now = relayout(&local, &peers, &config, &ctx);
                                arrange(&mut viewing, viewer_window, &layout_now, &ids);
                            }
                            Control::Placement { offset } => {
                                if let Some(p) = peers.get_mut(&machine) {
                                    if p.placed_us_at == offset {
                                        continue;
                                    }
                                    p.placed_us_at = offset;
                                }
                                ctx.status(Status::PeerPlacedUs { id: peer, offset });
                                layout_now = relayout(&local, &peers, &config, &ctx);
                                arrange(&mut viewing, viewer_window, &layout_now, &ids);
                            }
                            Control::CapsLock { on, clock } => {
                                // Ties go to the machine with the lower id.
                                let peer_first = peer.as_bytes() < me.as_bytes();
                                if let Some(on) = caps.remote(on, clock, peer_first) {
                                    platform::set_caps_lock(on);
                                }
                            }
                            Control::ControlMode(mode) => {
                                if let Err(e) = ctx.engine.apply_control_mode(mode) {
                                    ctx.status(Status::Problem(format!("Couldn't save controller settings: {e:#}")));
                                }
                            }
                            Control::ExtendRequest { request, generation } => {
                                let Some(session) = peers.get(&machine).map(|p| p.session.clone()) else {
                                    continue;
                                };
                                #[cfg(target_os = "macos")]
                                {
                                    if let Some(old) = host.take() {
                                        capture.send(CaptureCommand::SetShown(None));
                                        old.stop().await;
                                    }
                                    match extend::Host::start(session.clone(), request, generation, "Legato".into()).await {
                                        Ok(h) => {
                                            // While this Mac's own pointer is on it, the viewer
                                            // shows its cursor there.
                                            capture.send(CaptureCommand::SetShown(Some(legato_core::controller::Shown {
                                                peer: machine,
                                                display: h.bounds(),
                                                id: h.display_id(),
                                                picture: None,
                                            })));
                                            host = Some(h);
                                        }
                                        Err(e) => {
                                            ctx.status(Status::Problem(format!(
                                                "Couldn't show an extra display on \"{}\": {e:#}",
                                                session.remote.name
                                            )));
                                            session.send(Control::ExtendStop { reason: format!("{e:#}") });
                                        }
                                    }
                                }
                                #[cfg(not(target_os = "macos"))]
                                {
                                    let _ = (request, generation);
                                    session.send(Control::ExtendStop {
                                        reason: "only a Mac can show an extra display".into(),
                                    });
                                }
                            }
                            Control::Extended { generation, bounds } => {
                                if let Some(v) = viewing.as_mut().filter(|v| v.matches(peer, generation)) {
                                    v.bounds = Some(bounds);
                                    ctx.status(Status::Extended { id: peer, bounds });
                                    set_portal(&viewing, viewer_window, &ids);
                                    arrange(&mut viewing, viewer_window, &layout_now, &ids);
                                }
                            }
                            Control::CursorShape { generation, shape } => {
                                if let Some(v) = &viewing {
                                    v.cursor(peer, generation, shape);
                                }
                            }
                            Control::ExtendResize(request) => {
                                #[cfg(target_os = "macos")]
                                if let Some(h) = host.as_mut().filter(|h| h.peer == peer) {
                                    h.reconfigure(request).await;
                                }
                                #[cfg(not(target_os = "macos"))]
                                let _ = request;
                            }
                            Control::ExtendArrange { origin, picture } => {
                                #[cfg(target_os = "macos")]
                                if let Some(h) = host.as_ref().filter(|h| h.peer == peer) {
                                    h.arrange(origin).await;
                                    // Its edges lead onto the viewer's screens beside the picture.
                                    capture.send(CaptureCommand::SetShownPicture(Some(picture)));
                                }
                                #[cfg(not(target_os = "macos"))]
                                let _ = (origin, picture);
                            }
                            Control::ExtendStop { reason } => {
                                #[cfg(target_os = "macos")]
                                if let Some(h) = host.take_if(|h| h.peer == peer) {
                                    capture.send(CaptureCommand::SetShown(None));
                                    h.stop().await;
                                }
                                if viewing.as_ref().is_some_and(|v| v.peer == peer) {
                                    viewing = None;
                                    set_portal(&viewing, viewer_window, &ids);
                                    ctx.status(Status::ExtendEnded { id: peer, reason });
                                }
                            }
                            Control::Keyframe { track } => {
                                #[cfg(target_os = "macos")]
                                if let Some(h) = host.as_ref().filter(|h| h.peer == peer) {
                                    h.request_keyframe(track);
                                }
                                #[cfg(not(target_os = "macos"))]
                                let _ = track;
                            }
                            Control::Hello(_) => {}
                            input => {
                                if let Control::Enter { seq, .. } = input {
                                    // Its pointer came across onto this machine's screens.
                                    capture.send(CaptureCommand::Event(Event::PeerEntered {
                                        peer: machine,
                                        seq,
                                    }));
                                }
                                let _ = inject_tx.send(Input::Control(peer, input));
                            }
                        }
                    }
                    SessionEvent::Datagram { peer, msg } => {
                        if let Datagram::Pointer { seq, pos } = msg {
                            // Where the peer's own mouse has its pointer: shown here if
                            // it's on a display shown here, or carried on from.
                            if let Some(&machine) = ids.get(&peer) {
                                capture.send(CaptureCommand::Event(Event::PeerPointer {
                                    peer: machine,
                                    seq,
                                    pos,
                                }));
                            }
                            continue;
                        }
                        let _ = inject_tx.send(Input::Datagram(peer, msg));
                    }
                    SessionEvent::Blob { tag, data, .. } => {
                        if tag == blob::CLIPBOARD
                            && let Some(clipboard) = &clipboard
                        {
                            match postcard::from_bytes::<ClipboardContent>(&data) {
                                Ok(content) => clipboard.set(content),
                                Err(e) => tracing::debug!("ignoring malformed clipboard blob: {e}"),
                            }
                        }
                    }
                    SessionEvent::File { peer, file } => {
                        if by_peer.read().unwrap().contains_key(&peer) { inbox.receive(peer, file); }
                    },
                    SessionEvent::Video { peer, video } => {
                        #[cfg(windows)]
                        if let Some(v) = viewing.as_ref().filter(|v| v.peer == peer)
                            && let Some(session) = by_peer.read().unwrap().get(&peer).cloned()
                        {
                            extend::decode(video, session, v.showing.clone());
                            continue;
                        }
                        let _ = (peer, video);
                    }
                    SessionEvent::Disconnected { peer, reason } => {
                        inbox.disconnected(peer);
                        let Some(&machine) = ids.get(&peer) else { continue };
                        if let Some(p) = peers.remove(&machine) {
                            ctx.status(Status::PeerDisconnected {
                                id: peer,
                                name: p.session.remote.name.clone(),
                                reason,
                            });
                        }
                        sessions.write().unwrap().remove(&machine);
                        by_peer.write().unwrap().remove(&peer);
                        #[cfg(target_os = "macos")]
                        if let Some(h) = host.take_if(|h| h.peer == peer) {
                            capture.send(CaptureCommand::SetShown(None));
                            h.stop().await;
                        }
                        if viewing.as_ref().is_some_and(|v| v.peer == peer) {
                            viewing = None;
                            set_portal(&viewing, viewer_window, &ids);
                            ctx.status(Status::ExtendEnded { id: peer, reason: "disconnected".into() });
                        }
                        capture.send(CaptureCommand::Event(Event::PeerLost(machine)));
                        let _ = inject_tx.send(Input::Disconnected(peer));
                        layout_now = relayout(&local, &peers, &config, &ctx);
                        arrange(&mut viewing, viewer_window, &layout_now, &ids);
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(h) = host.take() {
        h.stop().await;
    }
    if let Some(v) = viewing {
        let peer = v.peer;
        drop(v);
        ctx.status(Status::ExtendEnded {
            id: peer,
            reason: String::new(),
        });
    }
    drop(clipboard);
    drop(capture);
    let _ = inject_tx.send(Input::Stop);
    let _ = injector.join();
    Ok(())
}

/// Owns the receiver and injector: turns a peer's input into local events.
/// Where local input came from, for the takeover log line: empty when the backend can't
/// say.
fn describe_origin(origin: Origin) -> String {
    origin_text(origin, platform::app_name)
}

fn origin_text(origin: Origin, app_name: impl Fn(i64) -> Option<String>) -> String {
    let mut parts = Vec::new();
    if let Some(event) = origin.event {
        parts.push(event.to_string());
    }
    if let Some(pid) = origin.pid {
        parts.push(match app_name(pid) {
            Some(name) => format!("source pid {pid} ({name})"),
            None => format!("source pid {pid}"),
        });
    }
    if let Some(state) = origin.source_state {
        parts.push(format!("source state {state}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(", "))
    }
}

fn inject_loop(
    rx: std_mpsc::Receiver<Input>,
    sessions: Arc<RwLock<HashMap<EndpointId, Arc<Session>>>>,
    controlled_flag: Arc<AtomicBool>,
    invert_wheel: bool,
    status: tokio::sync::broadcast::Sender<Status>,
    yielded: mpsc::UnboundedSender<EndpointId>,
) {
    let mut input = InputReceiver::new(platform::receiver_config());
    let Some(mut injector) = Injector::new() else {
        tracing::error!("could not set up input injection");
        return;
    };
    injector.set_invert_wheel(invert_wheel);
    let mut out = Vec::new();
    // For the log: where the first typing after each entry went, and whether typing that
    // arrived while not being driven was noted.
    let (mut typing_noted, mut ignored_noted) = (false, false);
    // For the log: when the latest entry was, until the cursor has been noted.
    let mut entered_at: Option<Instant> = None;
    // For the log: how many of the driver's movements came, and moved the cursor, since.
    let (mut moves_came, mut moves_used) = (0u32, 0u32);
    let mut controlled = false;
    loop {
        let received = match input.receiver.next_deadline() {
            Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let now = Instant::now();
        let stop = match received {
            Ok(Input::Control(peer, msg)) => {
                if matches!(msg, Control::Enter { .. }) {
                    (typing_noted, ignored_noted) = (false, false);
                    entered_at = Some(now);
                    (moves_came, moves_used) = (0, 0);
                }
                let key_down = matches!(msg, Control::Key { down: true, .. });
                input.control(peer, now, msg, &mut out);
                if key_down {
                    let name = || {
                        sessions
                            .read()
                            .unwrap()
                            .get(&peer)
                            .map_or_else(|| peer.fmt_short().to_string(), |s| s.remote.name.clone())
                    };
                    if input.driver == Some(peer) && input.receiver.is_controlled() {
                        if !std::mem::replace(&mut typing_noted, true) {
                            tracing::info!(
                                "Typing from \"{}\" goes to {}.",
                                name(),
                                platform::frontmost_app()
                                    .unwrap_or_else(|| "an unknown app".into())
                            );
                        }
                    } else if !std::mem::replace(&mut ignored_noted, true) {
                        tracing::info!(
                            "Typing from \"{}\" was ignored: it isn't driving this machine now.",
                            name()
                        );
                    }
                }
                false
            }
            Ok(Input::Datagram(peer, msg)) => {
                let before = out.len();
                if input.datagram(peer, msg, &mut out) {
                    moves_came = moves_came.saturating_add(1);
                }
                if out.len() > before {
                    moves_used = moves_used.saturating_add(1);
                }
                false
            }
            Ok(Input::LocalActivity(what, origin)) => {
                input.receiver.local_activity(&mut out);
                if out.iter().any(|i| matches!(i, Inject::SendYield)) {
                    // Worth knowing when input from the other machine seems to stop, and
                    // whether a program posting input, not the user, caused it.
                    let origin = describe_origin(origin);
                    tracing::info!(
                        "input that didn't come from a peer was seen on this machine \
                         ({what}{origin}): taking back control"
                    );
                }
                false
            }
            Ok(Input::Disconnected(peer)) => {
                input.disconnected(peer, &mut out);
                false
            }
            Ok(Input::InvertWheel(invert)) => {
                injector.set_invert_wheel(invert);
                false
            }
            Ok(Input::Stop) | Err(RecvTimeoutError::Disconnected) => {
                input.receiver.disconnected(&mut out);
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
        };
        // A moment after another machine takes over this one, note what the cursor here
        // looks like: when it seems to have vanished, this says whether it's somewhere
        // else, hidden, or suppressed.
        if entered_at
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(400))
            && input.receiver.is_controlled()
        {
            entered_at = None;
            let name = input
                .driver
                .and_then(|d| {
                    sessions
                        .read()
                        .unwrap()
                        .get(&d)
                        .map(|s| s.remote.name.clone())
                })
                .unwrap_or_else(|| "another machine".into());
            // Movements are datagrams, which can be lost; clicks carry their own position.
            let cursor = platform::cursor_state()
                .map_or_else(String::new, |state| format!("; the cursor here is {state}"));
            tracing::info!(
                "\"{name}\" is driving this machine: {moves_came} of its movements came since it \
                 took over, {moves_used} moved the cursor{cursor}."
            );
        }
        input.receiver.tick(now, &mut out);
        for action in out.drain(..) {
            if action == Inject::SendYield {
                if let Some(session) = input
                    .driver
                    .and_then(|d| sessions.read().unwrap().get(&d).cloned())
                {
                    session.send(Control::Yield);
                    let _ = yielded.send(session.peer);
                }
            } else {
                injector.apply(&action);
            }
        }
        if input.receiver.is_controlled() != controlled {
            controlled = input.receiver.is_controlled();
            controlled_flag.store(controlled, Ordering::Release);
            let _ = status.send(Status::ControlledBy(input.driver.filter(|_| controlled)));
        }
        if stop {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_text_names_the_posting_app_when_known() {
        let origin = Origin {
            event: Some("key down"),
            pid: Some(2741),
            source_state: Some(0),
        };
        let name = |pid| (pid == 2741).then(|| "Dictation".to_string());
        assert_eq!(
            origin_text(origin, name),
            ": key down, source pid 2741 (Dictation), source state 0"
        );
        let unnamed = Origin {
            pid: Some(0),
            ..origin
        };
        assert_eq!(
            origin_text(unnamed, name),
            ": key down, source pid 0, source state 0"
        );
    }

    #[test]
    fn origin_text_is_empty_when_the_backend_cannot_say() {
        assert_eq!(origin_text(Origin::default(), |_| None), "");
    }
}
