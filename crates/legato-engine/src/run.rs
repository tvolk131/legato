//! The sharing loop, the same on every machine: capture this machine's input (when the
//! control mode allows) to drive peers, and inject input from whichever peer drives this
//! one. Also shares the clipboard, mirrors arrangements, and agrees on the control mode.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use legato_core::controller::{
    Action, CaptureCommand, Controller, ControllerConfig, Event, Portal,
};
use legato_core::{ActivityFilter, Inject, KeyRemap, Layout, MachineId, Origin};
use legato_net::{EndpointId, Session, SessionEvent};
use legato_proto::features::{CLIPBOARD, DISPLAY};
use legato_proto::{
    Control, ControlMode, Datagram, ExtendRequest, FilePurpose, Os, Point, Screens, blob,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::arrange::{self, ConnectedPeer};
use crate::clipboard::{ClipboardSync, Outgoing};
use crate::config::Config;
use crate::extend::Viewing;
use crate::files;
use crate::platform::{self, Capture, Injector};
use crate::{Ctx, Status};

mod caps;
#[cfg(target_os = "macos")]
mod display;
mod input;
mod storage;
use caps::{Desk, NativeCaps};
use input::InputReceiver;
use storage::{Storage, Work};

struct Peer {
    session: Arc<Session>,
    screens: Screens,
    may_drive: bool,
    last_viewer_request: u64,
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
    Caps {
        on: bool,
        apply: bool,
    },
    Control(MachineId, Arc<Session>, Control),
    Datagram(MachineId, Datagram),
    /// Input that didn't come from a peer was seen here: what it was and where the OS
    /// says it came from, for the log.
    LocalActivity(MachineId, &'static str, Origin),
    Disconnected(MachineId),
    InvertWheel(bool),
    Stop,
}

enum InputNotice {
    Yielded(MachineId),
    ControlledBy(MachineId, bool),
    Controlling(MachineId, bool),
}

/// Requests from the engine's API while sharing runs.
pub(crate) enum RunCommand {
    #[cfg(target_os = "macos")]
    Display(display::Update),
    FilesReceived(Arc<Session>, files::Received),
    SendFiles {
        to: EndpointId,
        session: Option<Arc<Session>>,
        paths: Vec<PathBuf>,
        purpose: FilePurpose,
    },
    Extend {
        to: EndpointId,
        session: Option<Arc<Session>>,
        generation: u64,
        request: ExtendRequest,
    },
    StopExtend {
        generation: u64,
    },
    ExtendResize {
        generation: u64,
        request: ExtendRequest,
    },
    ViewerWindow(u64, Option<u64>),
    ViewerArea(u64, Option<legato_proto::Rect>),
}

fn send_files_in_background(
    tasks: &mut JoinSet<()>,
    ctx: &Ctx,
    session: Arc<Session>,
    paths: Vec<PathBuf>,
    purpose: FilePurpose,
) {
    if !session.is_active() {
        return;
    }
    if !session.features.allows_file(purpose) {
        if purpose != FilePurpose::Clipboard {
            ctx.status(Status::FileTransferFailed {
                peer: session.peer,
                sending: true,
                reason: "That device doesn't support file sharing.".into(),
            });
        }
        return;
    }
    let status = ctx.engine.status.clone();
    let batch = Session::next_transfer_id();
    tasks.spawn(async move {
        if !session.is_active() {
            return;
        }
        let _ = status.send(Status::FilesSending {
            to: session.peer,
            count: paths.len(),
        });
        let result = files::send_batch(&session, &paths, purpose, batch).await;
        if !session.is_active() && (result.is_ok() || purpose == FilePurpose::Clipboard) {
            return;
        }
        match result {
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
    audio: Option<&crate::audio::Worker>,
) -> Result<()> {
    platform::check_permissions()?;
    let mut screen_updates = ctx.engine.screen_updates();
    let own_id = ctx.engine.net().id().to_string();
    let mut config = ctx.config.borrow_and_update().clone();

    // Being driven: inject on a thread of its own.
    let controlled = Arc::new(AtomicU32::new(MachineId::LOCAL.0));
    let (inject_tx, inject_rx) = std_mpsc::channel();
    let desk = Arc::new(RwLock::new(Desk::new(inject_tx.clone())?));
    let (notice_tx, mut notices) = mpsc::unbounded_channel();
    let injector = {
        let notice_tx = notice_tx.clone();
        let controlled = controlled.clone();
        let invert = config.scrolling.invert_wheel;
        std::thread::Builder::new()
            .name("legato-inject".into())
            .spawn(move || inject_loop(inject_rx, controlled, invert, notice_tx))?
    };

    // Driving: capture this machine's input. It always runs, so the user's own input is
    // noticed even when this machine may not drive others.
    // Files dragged across an edge and released on another machine.
    let (dropped_tx, mut dropped_rx) = mpsc::unbounded_channel::<(Arc<Session>, Vec<PathBuf>)>();
    let capture = {
        let desk = desk.clone();
        let inject_tx = inject_tx.clone();
        let mut active = None;
        let mut filter = ActivityFilter::default();
        Capture::start(
            Controller::new(controller_config(&config), Layout::new(local.clone())),
            move |action| {
                match action {
                    Action::CapsPress { native } => desk.write().unwrap().press(native),
                    Action::CheckCapsLock => desk.read().unwrap().request(false),
                    Action::Send { to, msg } => {
                        if matches!(msg, Control::Enter { .. }) {
                            active = Some(to);
                            let _ = notice_tx.send(InputNotice::Controlling(to, true));
                        }
                        if let Some(s) = desk.read().unwrap().sessions.get(&to) {
                            s.send(msg);
                        }
                    }
                    Action::Datagram { to, msg } => {
                        if let Some(s) = desk.read().unwrap().sessions.get(&to) {
                            s.send_datagram(&msg);
                        }
                    }
                    Action::Release { .. } | Action::Unpark => {
                        if let Some(machine) = active.take() {
                            let _ = notice_tx.send(InputNotice::Controlling(machine, false));
                        }
                    }
                    // Still on the same peer, just shown in the portal window again.
                    Action::Capture | Action::EnterPortal { .. } | Action::ShowOnPortal { .. } => {}
                    Action::Drop { to, files } => {
                        if let Some(s) = desk.read().unwrap().sessions.get(&to) {
                            let _ = dropped_tx.send((s.clone(), files));
                        }
                    }
                }
            },
            move |input, origin| {
                // Avoid waking the injection thread on every local key/click/move while no
                // peer is driving this machine.
                let owner = MachineId(controlled.load(Ordering::Acquire));
                if owner == MachineId::LOCAL {
                    return;
                }
                if filter.feed(Instant::now(), input) {
                    let what = match input {
                        legato_core::LocalInput::Motion { .. } => "the pointer moved",
                        legato_core::LocalInput::Other => "a key, button or scroll",
                    };
                    let _ = inject_tx.send(Input::LocalActivity(owner, what, origin));
                }
            },
        )?
    };

    // Clipboard and files.
    let mut sends = JoinSet::new();
    let mut clipboard_sends = JoinSet::new();
    let storage = Storage::start(ctx.engine.clone());
    let peer_screens = |ctx: &Ctx, peer, screens: &Screens| {
        if ctx.engine.remember_screens(peer, screens) {
            storage.submit(Work::SaveScreens);
        }
        ctx.status(Status::PeerScreens {
            id: peer,
            screens: screens.clone(),
        });
    };
    let start_clipboard = |enabled: bool| {
        let (tx, rx) = mpsc::unbounded_channel();
        let desk = desk.clone();
        let engine = ctx.engine.clone();
        let status = ctx.engine.status.clone();
        let watcher = enabled
            .then(|| {
                ClipboardSync::start(
                    move || {
                        engine.net().invalidate_clipboard();
                        desk.read()
                            .unwrap()
                            .sessions
                            .values()
                            .filter(|s| s.features.supports(CLIPBOARD) && s.is_active())
                            .cloned()
                            .collect()
                    },
                    move |peers, copy| {
                        let _ = tx.send((peers, copy));
                    },
                    move |received| {
                        let _ = status.send(Status::FilesReceived(received));
                    },
                )
            })
            .flatten();
        (watcher, rx)
    };
    let (mut clipboard, mut copied_rx) = start_clipboard(config.clipboard.enabled);

    // Machine IDs identify connections, not paired devices. A queued capture
    // action, yield or local-activity report cannot target a reconnect.
    let mut next_machine = 1u32;
    let mut ids: HashMap<EndpointId, MachineId> = HashMap::new();
    let mut peers: HashMap<MachineId, Peer> = HashMap::new();

    let session_for = |ids: &HashMap<EndpointId, MachineId>, peer: &EndpointId| {
        let machine = ids.get(peer)?;
        desk.read()
            .unwrap()
            .sessions
            .get(machine)
            .filter(|s| s.is_active())
            .cloned()
    };

    // Virtual monitor mode: this Mac's extra display shown elsewhere, or a Mac's shown here.
    #[cfg(target_os = "macos")]
    let mut host = display::Display::new(ctx.engine.clone());
    #[cfg(target_os = "macos")]
    let clear_shown = || capture.send(CaptureCommand::SetShown(None));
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
            && let Some(s) = session_for(ids, &v.peer)
        {
            s.send(Control::ExtendArrange {
                generation: v.generation,
                origin,
                picture,
            });
        }
    };

    loop {
        tokio::select! {
            _ = &mut stop => break,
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
                    for (&machine, p) in &mut peers {
                        p.session.send(Control::ControlMode(control_mode(&new)));
                        let allowed = new.control.allows(&p.session.peer.to_string());
                        if p.may_drive && !allowed {
                            let _ = inject_tx.send(Input::Disconnected(machine));
                        }
                        p.may_drive = allowed;
                    }
                }
                if new.clipboard.enabled != config.clipboard.enabled {
                    // Discard the old watcher's queued sends as well as late receives.
                    clipboard_sends.abort_all();
                    ctx.engine.net().invalidate_clipboard();
                    if let Some(old) = clipboard.take() {
                        old.stop();
                    }
                    (clipboard, copied_rx) = start_clipboard(new.clipboard.enabled);
                }
                config = new;
                layout_now = relayout(&local, &peers, &config, &ctx);
                arrange(&mut viewing, viewer_window, &layout_now, &ids);
            }
            Some(result) = sends.join_next(), if !sends.is_empty() => {
                if let Err(e) = result { tracing::warn!("file send task ended: {e}"); }
            }
            Some(result) = clipboard_sends.join_next(), if !clipboard_sends.is_empty() => {
                if let Err(e) = result && !e.is_cancelled() { tracing::warn!("clipboard send task ended: {e}"); }
            }
            Some((destinations, copied)) = copied_rx.recv() => {
                clipboard_sends.abort_all();
                for session in destinations.into_iter().filter(|s| s.is_active()) {
                    match &copied {
                        Outgoing::Content(bytes) => session.send_blob(blob::CLIPBOARD, bytes.clone()),
                        Outgoing::Files(paths) => send_files_in_background(&mut clipboard_sends, &ctx, session, paths.clone(), FilePurpose::Clipboard),
                    }
                }
            }
            Some((session, paths)) = dropped_rx.recv() => {
                send_files_in_background(&mut sends, &ctx, session, paths, FilePurpose::Drop);
            }
            Some(notice) = notices.recv() => {
                // Even a queued "no longer controlling" needs an owner. Otherwise
                // an old disconnect could clear the new session's indication.
                let machine = match notice {
                    InputNotice::Yielded(m) | InputNotice::ControlledBy(m, _) | InputNotice::Controlling(m, _) => m,
                };
                let Some(p) = peers.get(&machine).filter(|p| p.session.is_active()) else { continue };
                match notice {
                    InputNotice::Yielded(_) => capture.send(CaptureCommand::Event(Event::YieldedTo(machine))),
                    InputNotice::ControlledBy(_, on) => ctx.status(Status::ControlledBy(on.then_some(p.session.peer))),
                    InputNotice::Controlling(_, on) => ctx.status(Status::Controlling(on.then_some(p.session.peer))),
                }
            }
            Some(command) = commands.recv() => match command {
                #[cfg(target_os = "macos")]
                RunCommand::Display(update) => host.apply(update, &capture, &ctx),
                RunCommand::FilesReceived(session, received) => {
                    if !session.is_active() { continue; }
                    if received.purpose == FilePurpose::Clipboard {
                        let Some(clipboard) = &clipboard else { continue; };
                        if !session.current_copy(received.batch) { continue; }
                        clipboard.set_files(session, received);
                    } else {
                        ctx.status(Status::FilesReceived(received));
                    }
                }
                RunCommand::SendFiles { to, session, paths, purpose } => {
                    match session.filter(|s| s.is_active()) {
                        Some(session) => send_files_in_background(&mut sends, &ctx, session, paths, purpose),
                        None => ctx.status(Status::FileTransferFailed {
                            peer: to,
                            sending: true,
                            reason: "That device isn't connected.".into(),
                        }),
                    }
                }
                RunCommand::Extend { to, session, generation, request } => {
                    match session.filter(|s| s.is_active()) {
                        Some(session) if !session.features.supports(DISPLAY) => {
                            ctx.status(Status::ExtendEnded {
                                id: to, generation,
                                reason: "that device doesn't support display sharing".into(),
                            });
                        }
                        Some(session) => {
                            if let Some(old) = viewing.take()
                                && old.peer != to
                                && let Some(s) = session_for(&ids, &old.peer)
                            {
                                s.send(Control::ExtendStop { generation: old.generation, reason: String::new() });
                            }
                            viewer_window = None;
                            let view = Viewing::new(
                                to, generation, frames.clone(), ctx.engine.viewer_stats.clone(), ctx.engine.viewer_cursor.clone(),
                            );
                            session.send(Control::ExtendRequest { request, generation: view.generation });
                            viewing = Some(view);
                        }
                        None => ctx.status(Status::ExtendEnded {
                            id: to, generation,
                            reason: "that device isn't connected".into(),
                        }),
                    }
                    set_portal(&viewing, viewer_window, &ids);
                }
                RunCommand::StopExtend { generation } => {
                    if let Some(view) = viewing.take_if(|v| v.generation == generation) {
                        let to = view.peer;
                        drop(view);
                        if let Some(s) = session_for(&ids, &to) {
                            s.send(Control::ExtendStop { generation, reason: String::new() });
                        }
                        set_portal(&viewing, viewer_window, &ids);
                    }
                }
                RunCommand::ViewerWindow(generation, window) => {
                    if viewing.as_ref().is_none_or(|v| v.generation != generation) { continue; }
                    viewer_window = window;
                    set_portal(&viewing, viewer_window, &ids);
                }
                RunCommand::ExtendResize { generation, request } => {
                    if let Some(v) = viewing.as_ref().filter(|v| v.generation == generation)
                        && let Some(s) = session_for(&ids, &v.peer)
                    {
                        s.send(Control::ExtendResize { generation, request });
                    }
                }
                RunCommand::ViewerArea(generation, area) => {
                    if let Some(v) = viewing.as_mut().filter(|v| v.generation == generation) {
                        v.area = area;
                        arrange(&mut viewing, viewer_window, &layout_now, &ids);
                    }
                }
            },
            event = events.recv() => {
                let Some(event) = event else { break };
                match event {
                    SessionEvent::Connected(session) => {
                        if !session.is_active() { continue; }
                        let machine = MachineId(next_machine);
                        next_machine = next_machine.checked_add(1).expect("exhausted session IDs");
                        ids.insert(session.peer, machine);
                        capture.send(CaptureCommand::SetRemap(machine, remap(&config, session.remote.os)));
                        ctx.status(Status::PeerConnected {
                            id: session.peer,
                            name: session.remote.name.clone(),
                            os: session.remote.os,
                            path: session.path(),
                        });
                        peer_screens(&ctx, session.peer, &session.remote.screens);
                        session.send(Control::ControlMode(control_mode(&config)));
                        if let Some(worker) = audio {
                            worker.connected(&session);
                        }
                        desk.write().unwrap().connected(machine, session.clone());
                        peers.insert(machine, Peer {
                            screens: session.remote.screens.clone(),
                            may_drive: config.control.allows(&session.peer.to_string()),
                            last_viewer_request: 0,
                            session,
                            placed_us_at: None,
                        });
                        layout_now = relayout(&local, &peers, &config, &ctx);
                        arrange(&mut viewing, viewer_window, &layout_now, &ids);
                    }
                    SessionEvent::PathChanged { peer, path } => {
                        if session_for(&ids, &peer).is_some() {
                            ctx.status(Status::PeerPathChanged { id: peer, path });
                            #[cfg(target_os = "macos")]
                            host.set_relayed(peer, matches!(path, Some((legato_net::PathKind::Relay, _))));
                        }
                    }
                    SessionEvent::PeerIssue { peer, issue } => {
                        ctx.status(Status::PeerIssue { id: peer, issue });
                    }
                    SessionEvent::Control { peer, msg } => {
                        let Some(&machine) = ids.get(&peer) else { continue };
                        let Some(p) = peers.get_mut(&machine) else { continue };
                        if !p.session.is_active() { continue; }
                        match msg {
                            Control::FileCancel { batch } => storage.submit(Work::Cancel(peer, batch)),
                            Control::Yield => {
                                tracing::info!(
                                    "\"{}\" was used directly, so it took back control",
                                    p.session.remote.name
                                );
                                capture.send(CaptureCommand::Event(Event::PeerYield(machine)));
                                // Parked, not driving it: this machine's next input does.
                                ctx.status(Status::Controlling(None));
                            }
                            Control::Screens(screens) => {
                                peer_screens(&ctx, peer, &screens);
                                p.screens = screens;
                                layout_now = relayout(&local, &peers, &config, &ctx);
                                arrange(&mut viewing, viewer_window, &layout_now, &ids);
                            }
                            Control::Placement { offset } => {
                                if p.placed_us_at == offset { continue; }
                                p.placed_us_at = offset;
                                ctx.status(Status::PeerPlacedUs { id: peer, offset });
                                layout_now = relayout(&local, &peers, &config, &ctx);
                                arrange(&mut viewing, viewer_window, &layout_now, &ids);
                            }
                            Control::CapsSnapshot { .. } | Control::CapsProgress { .. } => {
                                desk.write().unwrap().receive(machine, msg);
                            }
                            // Lock transitions always use the shared counters, including remaps.
                            Control::Key { usage: legato_core::keymap::usage::CAPS_LOCK, .. } => {}
                            Control::ControlMode(mode) => storage.submit(Work::ApplyMode(p.session.clone(), mode)),
                            Control::ExtendRequest { request, generation } => {
                                if generation <= p.last_viewer_request { continue; }
                                p.last_viewer_request = generation;
                                let session = p.session.clone();
                                #[cfg(target_os = "macos")]
                                host.start(session, machine, generation, request, clear_shown);
                                #[cfg(not(target_os = "macos"))]
                                {
                                    let _ = request;
                                    session.send(Control::ExtendStop {
                                        generation,
                                        reason: "only a Mac can show an extra display".into(),
                                    });
                                }
                            }
                            Control::Extended { generation, bounds } => {
                                if let Some(v) = viewing.as_mut().filter(|v| v.matches(peer, generation)) {
                                    v.bounds = Some(bounds);
                                    ctx.status(Status::Extended { id: peer, generation, bounds });
                                    set_portal(&viewing, viewer_window, &ids);
                                    arrange(&mut viewing, viewer_window, &layout_now, &ids);
                                }
                            }
                            Control::CursorShape { generation, shape } => {
                                if let Some(v) = &viewing {
                                    v.cursor(peer, generation, shape);
                                }
                            }
                            Control::ExtendResize { generation, request } => {
                                #[cfg(target_os = "macos")]
                                host.resize(peer, generation, request);
                                #[cfg(not(target_os = "macos"))]
                                let _ = (generation, request);
                            }
                            Control::ExtendArrange { generation, origin, picture } => {
                                #[cfg(target_os = "macos")]
                                host.arrange(peer, generation, origin, picture);
                                #[cfg(not(target_os = "macos"))]
                                let _ = (generation, origin, picture);
                            }
                            Control::ExtendStop { generation, reason } => {
                                #[cfg(target_os = "macos")]
                                host.stop(peer, Some(generation), clear_shown);
                                if viewing.as_ref().is_some_and(|v| v.matches(peer, generation)) {
                                    viewing = None;
                                    set_portal(&viewing, viewer_window, &ids);
                                    ctx.status(Status::ExtendEnded { id: peer, generation, reason });
                                }
                            }
                            Control::Keyframe { generation, track } => {
                                #[cfg(target_os = "macos")]
                                host.keyframe(peer, generation, track);
                                #[cfg(not(target_os = "macos"))]
                                let _ = (generation, track);
                            }
                            input => {
                                if !p.may_drive {
                                    if matches!(input, Control::Enter { .. }) {
                                        p.session.send(Control::Yield);
                                    }
                                    continue;
                                }
                                if let Control::Enter { seq, .. } = input {
                                    // Repair native drift after sleep or a missed hook
                                    // before the first key of this visit. No wire traffic.
                                    desk.read().unwrap().request(true);
                                    // Its pointer came across onto this machine's screens.
                                    capture.send(CaptureCommand::Event(Event::PeerEntered {
                                        peer: machine,
                                        seq,
                                    }));
                                }
                                let _ = inject_tx.send(Input::Control(machine, p.session.clone(), input));
                            }
                        }
                    }
                    SessionEvent::Datagram { peer, msg } => {
                        let Some(&machine) = ids.get(&peer) else { continue };
                        if !peers[&machine].session.is_active() { continue; }
                        if let Datagram::Pointer { seq, pos } = msg {
                            // Where the peer's own mouse has its pointer: shown here if
                            // it's on a display shown here, or carried on from.
                            capture.send(CaptureCommand::Event(Event::PeerPointer {
                                peer: machine,
                                seq,
                                pos,
                            }));
                        } else if peers[&machine].may_drive {
                            let _ = inject_tx.send(Input::Datagram(machine, msg));
                        }
                    }
                    SessionEvent::Blob { peer, tag, generation, data } => {
                        if tag == blob::CLIPBOARD
                            && let Some(clipboard) = &clipboard
                            && let Some(session) = session_for(&ids, &peer)
                            && session.current_copy(generation)
                        {
                            clipboard.set(session, generation, data);
                        }
                    }
                    SessionEvent::File { peer, file } => {
                        if file.header.purpose == FilePurpose::Clipboard && clipboard.is_none() {
                            continue;
                        }
                        if session_for(&ids, &peer).is_some() {
                            storage.submit(Work::Reserve(peer, Box::new(file)));
                        }
                    },
                    SessionEvent::Video { peer, video } => {
                        #[cfg(windows)]
                        if let Some(v) = viewing.as_ref().filter(|v| v.matches(peer, video.generation))
                            && let Some(session) = session_for(&ids, &peer)
                        {
                            crate::extend::decode(video, session, v.showing.clone());
                            continue;
                        }
                        let _ = (peer, video);
                    }
                    SessionEvent::Disconnected { peer, reason } => {
                        if let Some(worker) = audio { worker.disconnected(); }
                        storage.submit(Work::Disconnected(peer));
                        let Some(machine) = ids.remove(&peer) else { continue };
                        if let Some(p) = peers.remove(&machine) {
                            ctx.status(Status::PeerDisconnected {
                                id: peer,
                                name: p.session.remote.name.clone(),
                                reason,
                            });
                        }
                        desk.write().unwrap().disconnected(machine);
                        #[cfg(target_os = "macos")]
                        host.stop(peer, None, clear_shown);
                        if let Some(view) = viewing.take_if(|v| v.peer == peer) {
                            let generation = view.generation;
                            drop(view);
                            set_portal(&viewing, viewer_window, &ids);
                            ctx.status(Status::ExtendEnded { id: peer, generation, reason: "disconnected".into() });
                        }
                        capture.send(CaptureCommand::Event(Event::PeerLost(machine)));
                        let _ = inject_tx.send(Input::Disconnected(machine));
                        layout_now = relayout(&local, &peers, &config, &ctx);
                        arrange(&mut viewing, viewer_window, &layout_now, &ids);
                    }
                }
            }
        }
    }
    // Revoke capture before potentially slow device and storage teardown.
    if let Some(worker) = audio {
        worker.request_stop();
    }
    if let Some(v) = viewing {
        let peer = v.peer;
        let generation = v.generation;
        drop(v);
        ctx.status(Status::ExtendEnded {
            generation,
            id: peer,
            reason: String::new(),
        });
    }
    drop(capture);
    drop(clipboard_sends);
    drop(sends);
    ctx.engine.net().stop_sessions();
    let _ = inject_tx.send(Input::Stop);
    let _ = injector.join();
    drop(clipboard);
    #[cfg(target_os = "macos")]
    {
        let (display, files) = tokio::join!(host.shutdown(), storage.shutdown());
        display?;
        files
    }
    #[cfg(not(target_os = "macos"))]
    storage.shutdown().await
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
    controlled_flag: Arc<AtomicU32>,
    invert_wheel: bool,
    notices: mpsc::UnboundedSender<InputNotice>,
) {
    let mut input = InputReceiver::new(platform::receiver_config());
    let mut caps = NativeCaps::default();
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
    let mut controlled = None;
    let mut driver_session: Option<Arc<Session>> = None;
    loop {
        let deadline = input
            .receiver
            .next_deadline()
            .into_iter()
            .chain(caps.deadline())
            .min();
        let received = match deadline {
            Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let now = Instant::now();
        let stop = match received {
            Ok(Input::Caps { on, apply }) => {
                caps.request(now, on, apply, platform::set_caps_lock);
                false
            }
            Ok(Input::Control(peer, session, msg)) => {
                if !session.is_active() {
                    continue;
                }
                if matches!(msg, Control::Enter { .. }) {
                    driver_session = Some(session.clone());
                    (typing_noted, ignored_noted) = (false, false);
                    entered_at = Some(now);
                    (moves_came, moves_used) = (0, 0);
                }
                let key_down = matches!(msg, Control::Key { down: true, .. });
                let clicked = match msg {
                    Control::Button {
                        down: true, pos, ..
                    } => Some(pos),
                    _ => None,
                };
                input.control(peer, now, msg, &mut out);
                if key_down || clicked.is_some() {
                    let name = || session.remote.name.clone();
                    if input.driver == Some(peer) && input.receiver.is_controlled() {
                        if let Some(pos) = clicked {
                            // Every click: when some seem to go missing, this tells the
                            // ones that never came from the ones another window took.
                            let name = name();
                            platform::describe_click(pos, move |landing| {
                                tracing::info!("A click from \"{name}\" is on {landing}.");
                            });
                        } else if !std::mem::replace(&mut typing_noted, true) {
                            tracing::info!(
                                "Typing from \"{}\" goes to {}.",
                                name(),
                                platform::frontmost_app()
                                    .unwrap_or_else(|| "an unknown app".into())
                            );
                        }
                    } else if !std::mem::replace(&mut ignored_noted, true) {
                        tracing::info!(
                            "{} from \"{}\" was ignored: it isn't driving this machine now.",
                            if key_down { "Typing" } else { "A click" },
                            name()
                        );
                    }
                }
                false
            }
            Ok(Input::Datagram(peer, msg)) => {
                if driver_session.as_ref().is_none_or(|s| !s.is_active()) {
                    continue;
                }
                let before = out.len();
                if input.datagram(peer, msg, &mut out) {
                    moves_came = moves_came.saturating_add(1);
                }
                if out.len() > before {
                    moves_used = moves_used.saturating_add(1);
                }
                false
            }
            Ok(Input::LocalActivity(owner, what, origin)) => {
                input.local_activity(owner, &mut out);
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
                if input.driver == Some(peer) {
                    driver_session = None;
                }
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
            let name = driver_session
                .as_ref()
                .map_or("another machine", |s| s.remote.name.as_str());
            // Movements are datagrams, which can be lost; clicks carry their own position.
            let cursor = platform::cursor_state()
                .map_or_else(String::new, |state| format!("; the cursor here is {state}"));
            tracing::info!(
                "\"{name}\" is driving this machine: {moves_came} of its movements came since it \
                 took over, {moves_used} moved the cursor{cursor}."
            );
        }
        if driver_session.as_ref().is_some_and(|s| !s.is_active()) {
            // A repeat deadline can fire before the disconnect reaches this queue.
            if let Some(machine) = input.driver {
                input.disconnected(machine, &mut out);
            }
            driver_session = None;
        } else {
            input.receiver.tick(now, &mut out);
        }
        if !stop {
            caps.tick(now, platform::caps_lock, platform::set_caps_lock);
        }
        for action in out.drain(..) {
            if action == Inject::SendYield {
                if let (Some(machine), Some(session)) = (input.driver, &driver_session)
                    && session.is_active()
                    && session.send(Control::Yield)
                {
                    let _ = notices.send(InputNotice::Yielded(machine));
                }
            } else {
                injector.apply(&action, caps.target());
            }
        }
        let owner = input.driver.filter(|_| input.receiver.is_controlled());
        if owner != controlled {
            let machine = owner.or(controlled).expect("owner changed");
            controlled = owner;
            controlled_flag.store(owner.unwrap_or(MachineId::LOCAL).0, Ordering::Release);
            let _ = notices.send(InputNotice::ControlledBy(machine, owner.is_some()));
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
