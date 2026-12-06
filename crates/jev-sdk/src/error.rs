use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    Decisions,
    Nodes,
}

impl ResourceKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decisions => "decisions",
            Self::Nodes => "nodes",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Evidence {
    InvalidResponse {
        detail: String,
    },
    ProviderFailure {
        detail: String,
        status: Option<u16>,
    },
    Cancelled {
        detail: String,
    },
    DeadlineExceeded {
        timeout_ms: u64,
    },
    Exhausted {
        resource: ResourceKind,
        limit: u64,
        used: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    Decision {
        message: String,
        evidence: Evidence,
    },
    Cancelled {
        message: String,
    },
    Exhausted {
        message: String,
        evidence: Evidence,
    },
    Limit {
        message: String,
        evidence: Option<Evidence>,
    },
    Failed {
        message: String,
    },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
        }
    }

    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        let message = message.into();
        Self::Decision {
            evidence: Evidence::InvalidResponse {
                detail: message.clone(),
            },
            message,
        }
    }

    #[must_use]
    pub fn decision(message: impl Into<String>) -> Self {
        Self::invalid(message)
    }

    #[must_use]
    pub fn limit(message: impl Into<String>) -> Self {
        Self::Limit {
            message: message.into(),
            evidence: None,
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Decision { message, .. }
            | Self::Cancelled { message }
            | Self::Exhausted { message, .. }
            | Self::Limit { message, .. }
            | Self::Failed { message } => message,
        }
    }

    #[must_use]
    pub fn evidence(&self) -> Option<&Evidence> {
        match self {
            Self::Decision { evidence, .. } | Self::Exhausted { evidence, .. } => Some(evidence),
            Self::Limit { evidence, .. } => evidence.as_ref(),
            Self::Cancelled { .. } | Self::Failed { .. } => None,
        }
    }

    #[must_use]
    pub fn is_decision(&self) -> bool {
        matches!(self, Self::Decision { .. } | Self::Cancelled { .. })
    }

    #[must_use]
    pub fn is_limit(&self) -> bool {
        matches!(self, Self::Limit { .. } | Self::Exhausted { .. })
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }

    #[must_use]
    pub fn is_max_tokens(&self) -> bool {
        matches!(self, Self::Decision { .. }) && self.message().contains("max_tokens_exceeded")
    }

    #[must_use]
    pub fn with_message(self, message: impl Into<String>) -> Self {
        let message = message.into();
        match self {
            Self::Decision { evidence, .. } => Self::Decision { message, evidence },
            Self::Cancelled { .. } => Self::Cancelled { message },
            Self::Exhausted { evidence, .. } => Self::Exhausted { message, evidence },
            Self::Limit { evidence, .. } => Self::Limit { message, evidence },
            Self::Failed { .. } => Self::Failed { message },
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::failed(error.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::failed(error.to_string())
    }
}
