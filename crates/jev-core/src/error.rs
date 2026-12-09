use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Decision { message: String, bisectable: bool },
    Cancelled { message: String },
    Exhausted { message: String },
    Limit { message: String },
    Failed { message: String },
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
        Self::Decision {
            message: message.into(),
            bisectable: true,
        }
    }

    #[must_use]
    pub fn limit(message: impl Into<String>) -> Self {
        Self::Limit {
            message: message.into(),
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Decision { message, .. }
            | Self::Cancelled { message }
            | Self::Exhausted { message }
            | Self::Limit { message }
            | Self::Failed { message } => message,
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
    pub fn is_max_tokens(&self) -> bool {
        matches!(self, Self::Decision { .. }) && self.message().contains("max_tokens_exceeded")
    }

    #[must_use]
    pub fn with_message(self, message: impl Into<String>) -> Self {
        let message = message.into();
        match self {
            Self::Decision { bisectable, .. } => Self::Decision {
                message,
                bisectable,
            },
            Self::Cancelled { .. } => Self::Cancelled { message },
            Self::Exhausted { .. } => Self::Exhausted { message },
            Self::Limit { .. } => Self::Limit { message },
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
