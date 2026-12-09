use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::EventHook;
use crate::error::{Error, Result};
use crate::timing;
use crate::types::{EventBody, HarnessEvent, uuid_v4};

struct Request {
    event: HarnessEvent,
    done: oneshot::Sender<Result<()>>,
}

enum Message {
    Event(Box<Request>),
    Open(PathBuf, oneshot::Sender<Result<()>>),
}

#[derive(Clone)]
pub(super) struct Events {
    sender: mpsc::UnboundedSender<Message>,
    turn: Arc<AtomicU64>,
    pub id: String,
    pub started: Instant,
}

impl Events {
    pub fn new(hook: Option<EventHook>) -> Result<Self> {
        let id = uuid_v4()?;
        let (sender, mut receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut journal = None;
            while let Some(message) = receiver.recv().await {
                match message {
                    Message::Open(path, done) => {
                        let result = open_journal(path).await;
                        let result = result.map(|file| journal = Some(file));
                        let _ = done.send(result);
                    }
                    Message::Event(request) => {
                        let result = deliver(&mut journal, hook.as_ref(), request.event).await;
                        let _ = request.done.send(result);
                    }
                }
            }
        });
        Ok(Self {
            sender,
            turn: Arc::new(AtomicU64::new(0)),
            id,
            started: Instant::now(),
        })
    }

    pub fn set_turn(&self, turn: u64) {
        self.turn.store(turn, Ordering::SeqCst);
    }

    pub fn elapsed_ms(&self) -> u64 {
        millis(self.started)
    }

    pub async fn open(&self, path: PathBuf) -> Result<()> {
        let (done, pending) = oneshot::channel();
        self.sender
            .send(Message::Open(path, done))
            .map_err(|_| Error::failed("Event writer stopped."))?;
        pending
            .await
            .map_err(|_| Error::failed("Event writer stopped."))?
    }

    pub async fn emit(&self, body: EventBody) -> Result<()> {
        let event = HarnessEvent {
            body,
            run_id: self.id.clone(),
            timestamp: timing::utc_now_rfc3339(),
            elapsed_ms: self.elapsed_ms(),
            turn: self.turn.load(Ordering::SeqCst),
        };
        let (done, pending) = oneshot::channel();
        self.sender
            .send(Message::Event(Box::new(Request { event, done })))
            .map_err(|_| Error::failed("Event writer stopped."))?;
        pending
            .await
            .map_err(|_| Error::failed("Event writer stopped."))?
    }
}

async fn open_journal(path: PathBuf) -> Result<tokio::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    Ok(tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .await?)
}

async fn deliver(
    journal: &mut Option<tokio::fs::File>,
    hook: Option<&EventHook>,
    event: HarnessEvent,
) -> Result<()> {
    if let Some(journal) = journal {
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        journal.write_all(&line).await?;
        journal.flush().await?;
    }
    if let Some(hook) = hook {
        hook(event).await?;
    }
    Ok(())
}

pub(super) fn millis(started: Instant) -> u64 {
    u64::try_from((started.elapsed().as_micros() + 500) / 1000).unwrap_or(u64::MAX)
}
