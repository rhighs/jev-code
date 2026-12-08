use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Semaphore;

use crate::error::{Error, Evidence, ResourceKind, Result};
use crate::signal::Signal;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    pub decisions: u64,
    pub nodes: u64,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            decisions: UNBOUNDED,
            nodes: UNBOUNDED,
        }
    }
}

impl RunLimits {
    fn get(&self, kind: ResourceKind) -> u64 {
        match kind {
            ResourceKind::Decisions => self.decisions,
            ResourceKind::Nodes => self.nodes,
        }
    }

    fn get_mut(&mut self, kind: ResourceKind) -> &mut u64 {
        match kind {
            ResourceKind::Decisions => &mut self.decisions,
            ResourceKind::Nodes => &mut self.nodes,
        }
    }
}

pub const UNBOUNDED: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Default)]
pub struct RunResourceOptions {
    pub limits: Option<RunLimits>,
    pub concurrency: Option<usize>,
    pub signal: Option<Signal>,
    pub timeout_ms: Option<u64>,
    pub initial: Option<RunLimits>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunResourceSnapshot {
    pub used: RunLimits,
    pub limits: RunLimits,
    pub usage: TokenUsage,
    pub inflight: usize,
}

struct Counters {
    used: RunLimits,
    usage: TokenUsage,
}

struct Shared {
    limits: RunLimits,
    concurrency: usize,
    counters: Mutex<Counters>,
    provider_gate: Semaphore,
}

struct Scope {
    limits: (Option<u64>, Option<u64>),
    used: Mutex<RunLimits>,
}

impl Scope {
    fn limit(&self, kind: ResourceKind) -> Option<u64> {
        match kind {
            ResourceKind::Decisions => self.limits.0,
            ResourceKind::Nodes => self.limits.1,
        }
    }
}

#[derive(Clone)]
pub struct RunResources {
    shared: Arc<Shared>,
    signal: Signal,
    timeout_ms: Option<u64>,
    scopes: Vec<Arc<Scope>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl fmt::Debug for RunResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunResources")
            .field("limits", &self.effective_limits())
            .field("concurrency", &self.shared.concurrency)
            .field("timeout_ms", &self.timeout_ms)
            .field("signal", &self.signal)
            .field("scopes", &self.scopes.len())
            .finish()
    }
}

impl Default for RunResources {
    fn default() -> Self {
        Self::new(RunResourceOptions::default())
    }
}

impl RunResources {
    #[must_use]
    pub fn new(options: RunResourceOptions) -> Self {
        let concurrency = options.concurrency.unwrap_or(4).max(1);
        let deadline = options.timeout_ms.filter(|ms| *ms > 0).map(Signal::timeout);
        let mut signals: Vec<&Signal> = Vec::new();
        if let Some(signal) = &options.signal {
            signals.push(signal);
        }
        if let Some(deadline) = &deadline {
            signals.push(deadline);
        }
        Self {
            shared: Arc::new(Shared {
                limits: options.limits.unwrap_or_default(),
                concurrency,
                counters: Mutex::new(Counters {
                    used: options.initial.unwrap_or(RunLimits {
                        decisions: 0,
                        nodes: 0,
                    }),
                    usage: TokenUsage::default(),
                }),
                provider_gate: Semaphore::new(concurrency),
            }),
            signal: Signal::any(&signals),
            timeout_ms: options.timeout_ms.filter(|ms| *ms > 0),
            scopes: Vec::new(),
        }
    }

    #[must_use]
    pub fn signal(&self) -> &Signal {
        &self.signal
    }

    #[must_use]
    pub fn concurrency(&self) -> usize {
        self.shared.concurrency
    }

    #[must_use]
    pub fn fork(&self, signal: Option<&Signal>) -> Self {
        let mut child = self.clone();
        if let Some(signal) = signal {
            child.signal = Signal::any(&[&self.signal, signal]);
        }
        child
    }

    pub fn fork_scoped(
        &self,
        signal: Option<&Signal>,
        decisions: Option<u64>,
        nodes: Option<u64>,
    ) -> Result<Self> {
        for (kind, value) in [
            (ResourceKind::Decisions, decisions),
            (ResourceKind::Nodes, nodes),
        ] {
            if let Some(value) = value {
                let parent = self.effective_limit(kind);
                if value > parent {
                    return Err(Error::failed(format!(
                        "{} child limit ({value}) cannot exceed parent limit ({parent}).",
                        kind.as_str()
                    )));
                }
            }
        }
        let mut child = self.fork(signal);
        child.scopes.push(Arc::new(Scope {
            limits: (decisions, nodes),
            used: Mutex::new(RunLimits {
                decisions: 0,
                nodes: 0,
            }),
        }));
        Ok(child)
    }

    #[must_use]
    pub fn snapshot(&self) -> RunResourceSnapshot {
        let counters = lock(&self.shared.counters);
        let inflight = self
            .shared
            .concurrency
            .saturating_sub(self.shared.provider_gate.available_permits());
        RunResourceSnapshot {
            used: counters.used,
            limits: self.effective_limits(),
            usage: counters.usage,
            inflight,
        }
    }

    #[must_use]
    pub fn effective_limits(&self) -> RunLimits {
        RunLimits {
            decisions: self.effective_limit(ResourceKind::Decisions),
            nodes: self.effective_limit(ResourceKind::Nodes),
        }
    }

    fn effective_limit(&self, kind: ResourceKind) -> u64 {
        self.scopes
            .iter()
            .fold(self.shared.limits.get(kind), |limit, scope| {
                scope.limit(kind).map_or(limit, |value| limit.min(value))
            })
    }

    pub fn add_usage(&self, usage: TokenUsage) {
        let mut counters = lock(&self.shared.counters);
        counters.usage.input_tokens += usage.input_tokens;
        counters.usage.output_tokens += usage.output_tokens;
    }

    pub fn assert_available(&self, kind: ResourceKind, count: u64) -> Result<()> {
        let used = lock(&self.shared.counters).used.get(kind);
        let limit = self.shared.limits.get(kind);
        if used.saturating_add(count) > limit {
            return Err(Error::Exhausted {
                message: format!("{} budget exhausted ({limit}).", kind.as_str()),
                evidence: Evidence::Exhausted {
                    resource: kind,
                    limit,
                    used,
                },
            });
        }
        for scope in &self.scopes {
            if let Some(limit) = scope.limit(kind) {
                let used = lock(&scope.used).get(kind);
                if used.saturating_add(count) > limit {
                    return Err(Error::Exhausted {
                        message: format!("{} scoped budget exhausted ({limit}).", kind.as_str()),
                        evidence: Evidence::Exhausted {
                            resource: kind,
                            limit,
                            used,
                        },
                    });
                }
            }
        }
        Ok(())
    }

    pub fn reserve(&self, kind: ResourceKind, count: u64) -> Result<()> {
        self.throw_if_aborted()?;
        let mut counters = lock(&self.shared.counters);
        let used = counters.used.get(kind);
        let limit = self.shared.limits.get(kind);
        if used.saturating_add(count) > limit {
            return Err(Error::Exhausted {
                message: format!("{} budget exhausted ({limit}).", kind.as_str()),
                evidence: Evidence::Exhausted {
                    resource: kind,
                    limit,
                    used,
                },
            });
        }
        let mut scope_guards = Vec::with_capacity(self.scopes.len());
        for scope in &self.scopes {
            let guard = lock(&scope.used);
            if let Some(limit) = scope.limit(kind) {
                let used = guard.get(kind);
                if used.saturating_add(count) > limit {
                    return Err(Error::Exhausted {
                        message: format!("{} scoped budget exhausted ({limit}).", kind.as_str()),
                        evidence: Evidence::Exhausted {
                            resource: kind,
                            limit,
                            used,
                        },
                    });
                }
            }
            scope_guards.push(guard);
        }
        let shared_used = counters.used.get_mut(kind);
        *shared_used = shared_used.saturating_add(count);
        for mut guard in scope_guards {
            let scope_used = guard.get_mut(kind);
            *scope_used = scope_used.saturating_add(count);
        }
        Ok(())
    }

    pub fn throw_if_aborted(&self) -> Result<()> {
        if !self.signal.aborted() {
            return Ok(());
        }
        if let Some(timeout_ms) = self.signal.deadline_exceeded() {
            let timeout_ms = self.timeout_ms.unwrap_or(timeout_ms);
            return Err(Error::Exhausted {
                message: format!("Run deadline exceeded after {timeout_ms}ms."),
                evidence: Evidence::DeadlineExceeded { timeout_ms },
            });
        }
        Err(Error::Cancelled {
            message: self
                .signal
                .reason()
                .unwrap_or_else(|| "Run cancelled.".to_owned()),
        })
    }

    pub async fn race<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        self.throw_if_aborted()?;
        tokio::select! {
            biased;
            () = self.signal.cancelled() => {
                self.throw_if_aborted()?;
                Err(Error::Cancelled { message: "Run cancelled.".to_owned() })
            }
            value = operation => value,
        }
    }

    pub async fn execute<T, F, Fut>(&self, kind: ResourceKind, operation: F) -> Result<T>
    where
        F: FnOnce(Signal) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.with_gate(&self.shared.provider_gate, |signal| async move {
            self.reserve(kind, 1)?;
            operation(signal).await
        })
        .await
    }

    pub async fn with_permit<T, F, Fut>(&self, operation: F) -> Result<T>
    where
        F: FnOnce(Signal) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.with_gate(&self.shared.provider_gate, operation).await
    }

    async fn with_gate<T, F, Fut>(&self, gate: &Semaphore, operation: F) -> Result<T>
    where
        F: FnOnce(Signal) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.throw_if_aborted()?;
        let permit = self
            .race(async {
                gate.acquire()
                    .await
                    .map_err(|error| Error::failed(error.to_string()))
            })
            .await?;
        self.throw_if_aborted()?;
        let result = self.race(operation(self.signal.clone())).await;
        drop(permit);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::AbortController;

    #[test]
    fn forks_share_budgets_and_scopes_cap_children() {
        let root = RunResources::new(RunResourceOptions {
            limits: Some(RunLimits {
                decisions: 4,
                nodes: 10,
            }),
            ..RunResourceOptions::default()
        });
        let child = root.fork(None);
        child.reserve(ResourceKind::Decisions, 2).unwrap();
        assert_eq!(root.snapshot().used.decisions, 2);
        let scoped = root.fork_scoped(None, Some(1), None).unwrap();
        scoped.reserve(ResourceKind::Decisions, 1).unwrap();
        let error = scoped.reserve(ResourceKind::Decisions, 1).unwrap_err();
        assert_eq!(error.message(), "decisions scoped budget exhausted (1).");
        assert!(root.fork_scoped(None, Some(5), None).is_err());
        root.reserve(ResourceKind::Decisions, 1).unwrap();
        let error = root.reserve(ResourceKind::Decisions, 1).unwrap_err();
        assert_eq!(error.message(), "decisions budget exhausted (4).");
    }

    #[tokio::test]
    async fn cancellation_and_deadlines_have_distinct_errors() {
        let controller = AbortController::new();
        let resources = RunResources::new(RunResourceOptions {
            signal: Some(controller.signal()),
            ..RunResourceOptions::default()
        });
        controller.abort("user stop");
        let error = resources
            .execute(ResourceKind::Decisions, |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(
            error,
            Error::Cancelled {
                message: "user stop".to_owned()
            }
        );
        let timed = RunResources::new(RunResourceOptions {
            timeout_ms: Some(5),
            ..RunResourceOptions::default()
        });
        let error = timed
            .with_permit(|_| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.evidence(),
            Some(&Evidence::DeadlineExceeded { timeout_ms: 5 })
        );
        assert_eq!(timed.snapshot().inflight, 0);
    }
}
