use std::sync::Arc;

use anyhow::Result;
use legato_net::{EndpointId, IncomingFile};
use legato_proto::ControlMode;
use tokio::sync::mpsc;

use crate::files::{Completion, Inbox};
use crate::{Engine, Status};

use super::RunCommand;

pub(super) enum Work {
    Reserve(EndpointId, Box<IncomingFile>),
    Cancel(EndpointId, u64),
    Disconnected(EndpointId),
    SaveScreens,
    ApplyMode(ControlMode),
}

pub(super) struct Storage {
    jobs: mpsc::UnboundedSender<Work>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Storage {
    pub fn start(engine: Arc<Engine>) -> Self {
        Self::start_with(engine, Inbox::new)
    }

    fn start_with(
        engine: Arc<Engine>,
        init: impl FnOnce() -> (Inbox, mpsc::UnboundedReceiver<Completion>) + Send + 'static,
    ) -> Self {
        let (jobs, receiver) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let (inbox, done) = tokio::task::spawn_blocking(init).await?;
            run(engine, receiver, inbox, done).await
        });
        Self { jobs, task }
    }

    pub fn submit(&self, work: Work) {
        if self.jobs.send(work).is_err() {
            tracing::error!("storage worker stopped");
        }
    }

    pub async fn shutdown(self) -> Result<()> {
        drop(self.jobs);
        self.task.await?
    }
}

async fn run(
    engine: Arc<Engine>,
    mut jobs: mpsc::UnboundedReceiver<Work>,
    mut inbox: Inbox,
    mut done: mpsc::UnboundedReceiver<Completion>,
) -> Result<()> {
    loop {
        let job = tokio::select! {
            job = jobs.recv() => match job {
                Some(job) => job,
                None => return Ok(()),
            },
            Some(completion) = done.recv() => {
                complete(&engine, &mut inbox, completion);
                continue;
            }
        };
        match job {
            Work::Cancel(peer, batch) => inbox.cancel(peer, batch),
            Work::Disconnected(peer) => inbox.disconnected(peer),
            Work::Reserve(peer, file) => {
                if !jobs.is_closed() {
                    inbox = reserve(inbox, move |inbox| inbox.receive(peer, *file)).await?;
                }
            }
            Work::SaveScreens => {
                let engine = engine.clone();
                tokio::task::spawn_blocking(move || engine.save_known_screens()).await?;
            }
            Work::ApplyMode(mode) => {
                let current = engine.clone();
                if let Err(error) =
                    tokio::task::spawn_blocking(move || current.apply_control_mode(mode)).await?
                {
                    let _ = engine.status.send(Status::Problem(format!(
                        "Couldn't save controller settings: {error:#}"
                    )));
                }
            }
        }
    }
}

async fn reserve(mut inbox: Inbox, job: impl FnOnce(&mut Inbox) + Send + 'static) -> Result<Inbox> {
    Ok(tokio::task::spawn_blocking(move || {
        job(&mut inbox);
        inbox
    })
    .await?)
}

fn complete(engine: &Engine, inbox: &mut Inbox, (info, result): Completion) {
    match result {
        Ok(_) => {
            if let Some(received) = inbox.finished(&info) {
                let _ = engine.run_command(RunCommand::FilesReceived(received));
            }
        }
        Err(error) => {
            inbox.failed(&info);
            let _ = engine.status.send(Status::FileTransferFailed {
                peer: info.from,
                sending: false,
                reason: format!("{error:#}"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn cancellations_precede_reservation_and_only_saved_batches_are_published() {
        let root = tempfile::tempdir().unwrap();
        let (nodes, sender, mut events) = crate::files::receive_tests::connected(root.path()).await;
        let engine = Engine::start(Some(root.path().join("engine")), "test")
            .await
            .unwrap();
        let (commands, mut results) = mpsc::unbounded_channel();
        *engine.run_commands.lock().unwrap() = Some(commands);
        let save_dir = root.path().join("received");
        let storage = Storage::start_with(engine.clone(), move || {
            Inbox::with_roots(save_dir.clone(), save_dir)
        });
        storage.submit(Work::Cancel(nodes[0].id(), 1));
        for batch in [1, 2] {
            let session = sender.clone();
            let sending = tokio::spawn(async move {
                let header = legato_proto::FileHeader {
                    batch,
                    name: "note.txt".into(),
                    size: Some(5),
                    count: 1,
                    index: 0,
                    purpose: legato_proto::FilePurpose::Send,
                };
                session.send_file(header, &mut &b"hello"[..]).await
            });
            let (peer, file) = timeout(Duration::from_secs(10), async {
                loop {
                    if let legato_net::SessionEvent::File { peer, file } =
                        events.recv().await.unwrap()
                    {
                        break (peer, file);
                    }
                }
            })
            .await
            .unwrap();
            storage.submit(Work::Reserve(peer, Box::new(file)));
            let result = timeout(Duration::from_secs(10), sending)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_ok(), batch == 2, "{result:?}");
        }
        let Some(RunCommand::FilesReceived(received)) =
            timeout(Duration::from_secs(5), results.recv())
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(received.batch, 2);
        let path = root.path().join("received/note.txt");
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert_eq!(received.paths, [path]);
        storage.submit(Work::ApplyMode(ControlMode {
            controller: Some(nodes[0].id().to_string()),
            updated_at: 123,
        }));
        storage.shutdown().await.unwrap();
        assert_eq!(engine.config().control.updated_at, 123);
        assert!(results.try_recv().is_err());
        drop(sender);
        for node in nodes {
            node.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_reservation_leaves_runtime_free_for_input() {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let root = tempfile::tempdir().unwrap();
        let (inbox, _done) =
            Inbox::with_roots(root.path().join("downloads"), root.path().join("clipboard"));
        let pending = tokio::spawn(reserve(inbox, move |_| {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        ready.await.unwrap();
        assert!(!pending.is_finished());
        release.send(()).unwrap();
        pending.await.unwrap().unwrap();
    }
}
