use std::sync::Arc;

use legato_core::MachineId;
use legato_core::controller::{CaptureCommand, Shown};
use legato_net::{EndpointId, Session};
use legato_proto::{Control, ExtendRequest, Point, Rect};
use tokio::sync::watch;

use super::RunCommand;
use crate::extend::Host;
use crate::platform::Capture;
use crate::{Ctx, Engine, Status};

#[derive(Clone, Copy, Default, PartialEq)]
struct Changes {
    resize: Option<ExtendRequest>,
    placement: Option<(Point, Rect)>,
    relayed: Option<bool>,
    keyframes: [u64; 2],
}

#[derive(Clone)]
struct Start {
    session: Arc<Session>,
    machine: MachineId,
    generation: u64,
    request: ExtendRequest,
    changes: watch::Receiver<Changes>,
}

pub(crate) struct Update {
    owner: watch::Receiver<Changes>,
    result: Result<CaptureCommand, String>,
}

impl Update {
    fn current(self) -> Option<Result<CaptureCommand, String>> {
        self.owner.has_changed().ok().map(|_| self.result)
    }
}

pub(super) struct Display {
    active: Option<(Arc<Session>, watch::Sender<Changes>)>,
    starts: watch::Sender<Option<Start>>,
    worker: tokio::task::JoinHandle<()>,
}

impl Display {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self::spawn(move |start| {
            let engine = engine.clone();
            async move { start.run(&engine).await }
        })
    }

    fn spawn<Running: Future<Output = ()> + Send + 'static>(
        run: impl Fn(Start) -> Running + Send + 'static,
    ) -> Self {
        let (starts, mut requests) = watch::channel::<Option<Start>>(None);
        let worker = tokio::spawn(async move {
            while requests.changed().await.is_ok() {
                let next = requests.borrow_and_update().clone();
                if let Some(start) = next
                    && start.changes.has_changed().is_ok()
                {
                    run(start).await;
                }
            }
        });
        Self {
            active: None,
            starts,
            worker,
        }
    }

    pub fn start(
        &mut self,
        session: Arc<Session>,
        machine: MachineId,
        generation: u64,
        request: ExtendRequest,
        clear: impl FnOnce(),
    ) {
        let (sender, changes) = watch::channel(Changes::default());
        if self.active.replace((session.clone(), sender)).is_some() {
            clear();
        }
        self.starts.send_replace(Some(Start {
            session,
            machine,
            generation,
            request,
            changes,
        }));
    }

    pub fn stop(&mut self, peer: EndpointId, clear: impl FnOnce()) {
        if self
            .active
            .take_if(|(session, _)| session.peer == peer)
            .is_some()
        {
            self.starts.send_replace(None);
            clear();
        }
    }

    pub fn apply(&mut self, update: Update, capture: &Capture, ctx: &Ctx) {
        let Some(result) = update.current() else {
            return;
        };
        match result {
            Ok(command) => capture.send(command),
            Err(reason) => {
                if let Some((session, _)) = self.active.take() {
                    self.starts.send_replace(None);
                    ctx.status(Status::Problem(format!(
                        "Couldn't show an extra display on \"{}\": {reason}",
                        session.remote.name
                    )));
                    session.send(Control::ExtendStop { reason });
                }
            }
        }
    }

    fn change(&self, peer: EndpointId, edit: impl FnOnce(&mut Changes)) {
        if let Some((session, changes)) = &self.active
            && session.peer == peer
        {
            changes.send_modify(edit);
        }
    }

    pub fn resize(&self, peer: EndpointId, request: ExtendRequest) {
        self.change(peer, |changes| changes.resize = Some(request));
    }

    pub fn arrange(&self, peer: EndpointId, origin: Point, picture: Rect) {
        self.change(peer, |changes| changes.placement = Some((origin, picture)));
    }

    pub fn set_relayed(&self, peer: EndpointId, relayed: bool) {
        self.change(peer, |changes| changes.relayed = Some(relayed));
    }

    pub fn keyframe(&self, peer: EndpointId, track: u8) {
        self.change(peer, |changes| {
            if let Some(count) = changes.keyframes.get_mut(track as usize) {
                *count = count.wrapping_add(1);
            }
        });
    }

    pub async fn shutdown(self) -> Result<(), tokio::task::JoinError> {
        drop(self.active);
        drop(self.starts);
        self.worker.await
    }
}

impl Start {
    fn publish(&self, engine: &Engine, result: Result<CaptureCommand, String>) {
        let _ = engine.run_command(RunCommand::Display(Update {
            owner: self.changes.clone(),
            result,
        }));
    }

    async fn run(mut self, engine: &Engine) {
        let owner = self.changes.clone();
        let mut host = match Host::start(
            self.session.clone(),
            self.request,
            self.generation,
            move || owner.has_changed().is_ok(),
        )
        .await
        {
            Ok(host) => host,
            Err(error) => {
                self.publish(engine, Err(format!("{error:#}")));
                return;
            }
        };
        self.publish(
            engine,
            Ok(CaptureCommand::SetShown(Some(Shown {
                peer: self.machine,
                display: host.bounds(),
                id: host.display_id(),
                picture: None,
            }))),
        );
        let mut previous = Changes::default();
        while self.changes.changed().await.is_ok() && self.changes.has_changed().is_ok() {
            let next = *self.changes.borrow_and_update();
            if let Some(relayed) = next.relayed
                && next.relayed != previous.relayed
            {
                host.set_relayed(relayed).await;
            }
            if self.changes.has_changed().is_err() {
                break;
            }
            if let Some(request) = next.resize
                && next.resize != previous.resize
            {
                host.reconfigure(request).await;
            }
            if self.changes.has_changed().is_err() {
                break;
            }
            if let Some((origin, picture)) = next.placement
                && next.placement != previous.placement
            {
                host.arrange(origin).await;
                self.publish(engine, Ok(CaptureCommand::SetShownPicture(Some(picture))));
            }
            for (track, count) in next.keyframes.iter().enumerate() {
                if *count != previous.keyframes[track] {
                    host.request_keyframe(track as u8).await;
                }
            }
            previous = next;
        }
        host.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Extend;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    #[tokio::test]
    async fn slow_start_coalesces_replacements_and_cannot_publish_after_stop() {
        let root = tempfile::tempdir().unwrap();
        let (nodes, session, _events) = crate::files::receive_tests::connected(root.path()).await;
        let peer = session.peer;
        let (started, mut starts) = mpsc::unbounded_channel();
        let mut display = Display::spawn(move |start| {
            let (resume, wait) = oneshot::channel();
            started.send((start, resume)).unwrap();
            async move {
                let _ = wait.await;
            }
        });
        let request = Extend::default().request_for(1920, 1080);
        let machine = MachineId(1);
        display.start(session.clone(), machine, 1, request, || panic!());
        let (old, resume) = timeout(Duration::from_secs(5), starts.recv())
            .await
            .unwrap()
            .unwrap();
        let stale = Update {
            owner: old.changes,
            result: Err("old startup failed".into()),
        };
        let mut cleared = 0;
        display.stop(peer, || cleared += 1);
        display.start(session.clone(), machine, 2, request, || panic!());
        display.start(session.clone(), machine, 3, request, || cleared += 1);
        assert_eq!(cleared, 2);
        assert!(stale.current().is_none());
        let resized = Extend::default().request_for(3840, 2160);
        display.resize(peer, request);
        display.resize(peer, resized);
        display.keyframe(peer, 1);
        display.keyframe(peer, 255);
        display.set_relayed(peer, true);
        display.stop(nodes[0].id(), || panic!());
        assert!(starts.try_recv().is_err());
        resume.send(()).unwrap();
        let (latest, done) = timeout(Duration::from_secs(5), starts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.generation, 3);
        let changes = *latest.changes.borrow();
        assert_eq!(changes.resize, Some(resized));
        assert_eq!(changes.keyframes, [0, 1]);
        assert_eq!(changes.relayed, Some(true));
        let update = Update {
            owner: latest.changes.clone(),
            result: Ok(CaptureCommand::SetShown(None)),
        };
        assert!(update.current().unwrap().is_ok());
        done.send(()).unwrap();
        display.shutdown().await.unwrap();
        assert!(latest.changes.has_changed().is_err());
        drop((latest, session));
        for node in nodes {
            node.shutdown().await;
        }
    }
}
