use thiserror::Error;

use crate::tools::ToolStatus;

pub use crate::tools::wire::FailureKind;

/// Why a tool call produced no result.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolError {
    /// The model's arguments are missing, malformed or unusable: it can fix
    /// the call and try again.
    #[error("{0}")]
    InvalidArguments(String),
    #[error("{0}")]
    Denied(String),
    /// The call was well formed but the tool could not carry it out.
    #[error("{message}")]
    Failed { kind: FailureKind, message: String },
    /// A command ran past its time budget and was killed; `output` is what it
    /// had written by then.
    #[error("timed out after {seconds}s; the process was killed\n{output}")]
    Timeout { seconds: u64, output: String },
    /// The caller's [`CancelToken`](crate::tools::CancelToken) was raised.
    #[error("cancelled")]
    Cancelled,
}

impl ToolError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidArguments(message.into())
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::failed_with(FailureKind::Other, message)
    }

    pub fn failed_with(kind: FailureKind, message: impl Into<String>) -> Self {
        Self::Failed {
            kind,
            message: message.into(),
        }
    }

    /// Why a call failed, when it failed for a reason a caller can act on.
    pub fn kind(&self) -> Option<FailureKind> {
        match self {
            Self::Failed { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    pub fn status(&self) -> ToolStatus {
        match self {
            Self::InvalidArguments(_) => ToolStatus::InvalidArguments,
            Self::Denied(_) => ToolStatus::Denied(crate::DeniedBy::Policy),
            Self::Failed { .. } => ToolStatus::Failed,
            Self::Timeout { .. } => ToolStatus::TimedOut,
            Self::Cancelled => ToolStatus::Cancelled,
        }
    }
}

/// A failure as a result records it, so the wire type can be built without
/// knowing how a tool words its errors.
impl crate::tools::wire::IntoFailure for ToolError {
    fn into_failure(self) -> (ToolStatus, String, Option<FailureKind>) {
        let (status, failure) = (self.status(), self.kind());
        (status, self.to_string(), failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_says_what_kind_it_was() {
        let error = ToolError::failed_with(FailureKind::NotFound, "a.txt: no such file");
        assert_eq!(error.kind(), Some(FailureKind::NotFound));
        assert_eq!(error.to_string(), "a.txt: no such file");
        assert_eq!(error.status(), ToolStatus::Failed);

        assert_eq!(ToolError::failed("x").kind(), Some(FailureKind::Other));
        assert_eq!(ToolError::invalid("x").kind(), None);
        assert_eq!(ToolError::Cancelled.kind(), None);
    }
}
