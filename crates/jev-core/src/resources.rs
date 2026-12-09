use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Semaphore;

use crate::error::{Error, Result};
use crate::signal::Signal;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    pub decisions: u64,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            decisions: u64::MAX,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RunResourceOptions {
    pub limits: Option<RunLimits>,
    pub concurrency: Option<usize>,
    pub signal: Option<Signal>,
    pub initial: Option<RunLimits>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunResourceSnapshot {
    pub decisions: u64,
    pub usage: TokenUsage,
}

struct Counters {
    decisions: u64,
    usage: TokenUsage,
}

struct Shared {
    limit: u64,
    counters: Mutex<Counters>,
    provider_gate: Semaphore,
}

#[derive(Clone)]
pub struct RunResources {
    shared: Arc<Shared>,
    signal: Signal,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl fmt::Debug for RunResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunResources")
            .field("limit", &self.shared.limit)
            .field("signal", &self.signal)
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
        let signal = options.signal.unwrap_or_else(Signal::never);
        Self {
            shared: Arc::new(Shared {
                limit: options.limits.unwrap_or_default().decisions,
                counters: Mutex::new(Counters {
                    decisions: options.initial.map_or(0, |initial| initial.decisions),
                    usage: TokenUsage::default(),
                }),
                provider_gate: Semaphore::new(concurrency),
            }),
            signal,
        }
    }

    #[must_use]
    pub fn signal(&self) -> &Signal {
        &self.signal
    }

    #[must_use]
    pub fn fork(&self, signal: Option<&Signal>) -> Self {
        let mut child = self.clone();
        if let Some(signal) = signal {
            child.signal = Signal::any(&[&self.signal, signal]);
        }
        child
    }

    #[must_use]
    pub fn snapshot(&self) -> RunResourceSnapshot {
        let counters = lock(&self.shared.counters);
        RunResourceSnapshot {
            decisions: counters.decisions,
            usage: counters.usage,
        }
    }

    pub fn add_usage(&self, usage: TokenUsage) {
        let mut counters = lock(&self.shared.counters);
        counters.usage.input_tokens += usage.input_tokens;
        counters.usage.output_tokens += usage.output_tokens;
    }

    pub fn assert_available(&self, count: u64) -> Result<()> {
        let used = lock(&self.shared.counters).decisions;
        let limit = self.shared.limit;
        if used.saturating_add(count) > limit {
            return Err(Error::Exhausted {
                message: format!("decisions budget exhausted ({limit})."),
            });
        }
        Ok(())
    }

    fn reserve(&self, count: u64) -> Result<()> {
        self.throw_if_aborted()?;
        let mut counters = lock(&self.shared.counters);
        let limit = self.shared.limit;
        if counters.decisions.saturating_add(count) > limit {
            return Err(Error::Exhausted {
                message: format!("decisions budget exhausted ({limit})."),
            });
        }
        counters.decisions = counters.decisions.saturating_add(count);
        Ok(())
    }

    pub fn throw_if_aborted(&self) -> Result<()> {
        if !self.signal.aborted() {
            return Ok(());
        }
        if let Some(timeout_ms) = self.signal.deadline_exceeded() {
            return Err(Error::Exhausted {
                message: format!("Run deadline exceeded after {timeout_ms}ms."),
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

    pub async fn execute<T, F, Fut>(&self, operation: F) -> Result<T>
    where
        F: FnOnce(Signal) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.throw_if_aborted()?;
        let permit = self
            .race(async {
                self.shared
                    .provider_gate
                    .acquire()
                    .await
                    .map_err(|error| Error::failed(error.to_string()))
            })
            .await?;
        self.throw_if_aborted()?;
        let result = self
            .race(async move {
                self.reserve(1)?;
                operation(self.signal.clone()).await
            })
            .await;
        drop(permit);
        result
    }
}
