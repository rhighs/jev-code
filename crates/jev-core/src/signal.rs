use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, FutureExt, select_all};
use tokio::sync::watch;

struct Node {
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
    reason: OnceLock<String>,
    deadline: Option<(Instant, u64)>,
}

impl Node {
    fn new(deadline: Option<(Instant, u64)>) -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx,
            rx,
            reason: OnceLock::new(),
            deadline,
        }
    }

    fn cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    fn fired(&self) -> bool {
        self.cancelled() || self.deadline.is_some_and(|(at, _)| Instant::now() >= at)
    }
}

#[derive(Clone, Default)]
pub struct Signal {
    nodes: Arc<[Arc<Node>]>,
}

pub struct AbortController {
    node: Arc<Node>,
}

impl fmt::Debug for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signal")
            .field("aborted", &self.aborted())
            .field("nodes", &self.nodes.len())
            .finish()
    }
}

impl fmt::Debug for AbortController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AbortController")
            .field("aborted", &self.aborted())
            .finish()
    }
}

impl Default for AbortController {
    fn default() -> Self {
        Self::new()
    }
}

impl AbortController {
    #[must_use]
    pub fn new() -> Self {
        Self {
            node: Arc::new(Node::new(None)),
        }
    }

    #[must_use]
    pub fn signal(&self) -> Signal {
        Signal {
            nodes: Arc::from([Arc::clone(&self.node)]),
        }
    }

    pub fn abort(&self, reason: impl Into<String>) {
        let _ = self.node.reason.set(reason.into());
        let _ = self.node.tx.send(true);
    }

    #[must_use]
    pub fn aborted(&self) -> bool {
        self.node.fired()
    }
}

impl Signal {
    #[must_use]
    pub fn never() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn timeout(ms: u64) -> Self {
        Self {
            nodes: Arc::from([Arc::new(Node::new(Some((
                Instant::now() + Duration::from_millis(ms),
                ms,
            ))))]),
        }
    }

    #[must_use]
    pub fn any(signals: &[&Signal]) -> Self {
        let mut nodes: Vec<Arc<Node>> = Vec::new();
        for signal in signals {
            for node in signal.nodes.iter() {
                if !nodes.iter().any(|existing| Arc::ptr_eq(existing, node)) {
                    nodes.push(Arc::clone(node));
                }
            }
        }
        Self {
            nodes: Arc::from(nodes),
        }
    }

    #[must_use]
    pub fn aborted(&self) -> bool {
        self.nodes.iter().any(|node| node.fired())
    }

    #[must_use]
    pub fn deadline_exceeded(&self) -> Option<u64> {
        self.nodes.iter().find_map(|node| {
            node.deadline
                .filter(|(at, _)| Instant::now() >= *at && !node.cancelled())
                .map(|(_, ms)| ms)
        })
    }

    #[must_use]
    pub fn reason(&self) -> Option<String> {
        self.nodes.iter().find(|node| node.fired()).map(|node| {
            node.reason
                .get()
                .cloned()
                .unwrap_or_else(|| "Run cancelled.".to_owned())
        })
    }

    pub async fn cancelled(&self) {
        if self.aborted() {
            return;
        }
        let mut waits: Vec<BoxFuture<'_, ()>> = Vec::new();
        for node in self.nodes.iter() {
            let mut rx = node.rx.clone();
            waits.push(
                async move {
                    let _ = rx.wait_for(|aborted| *aborted).await;
                }
                .boxed(),
            );
            if let Some((at, _)) = node.deadline {
                waits.push(tokio::time::sleep_until(at.into()).boxed());
            }
        }
        if waits.is_empty() {
            std::future::pending::<()>().await;
        }
        select_all(waits).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{AbortController, Signal};

    #[tokio::test]
    async fn any_fires_when_one_parent_aborts_and_keeps_its_reason() {
        let first = AbortController::new();
        let second = AbortController::new();
        let joined = Signal::any(&[&first.signal(), &second.signal()]);
        assert!(!joined.aborted());
        second.abort("stop");
        joined.cancelled().await;
        assert!(joined.aborted());
        assert_eq!(joined.reason().as_deref(), Some("stop"));
        assert!(!first.aborted());
    }

    #[tokio::test]
    async fn timeouts_report_deadline_exceeded() {
        let signal = Signal::timeout(5);
        signal.cancelled().await;
        assert_eq!(signal.deadline_exceeded(), Some(5));
    }
}
