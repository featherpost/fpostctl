//! The error type and the process exit codes.

/// Why a command did not finish.
#[derive(Debug, thiserror::Error)]
pub enum CtlError {
    /// The command line or a precondition the operator controls is wrong (exit 2).
    #[error("{0}")]
    Usage(String),
    /// The command ran and failed (exit 1).
    #[error("{0}")]
    Failed(String),
    /// The command failed and its text already says that the app is stopped (exit 1).
    #[error("{0}")]
    AppStopped(String),
    /// A file or process could not be used (exit 1).
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, CtlError>;

/// The exit code for an error: `2` for usage, `1` for everything else.
pub fn exit_code(err: &CtlError) -> u8 {
    match err {
        CtlError::Usage(_) => 2,
        CtlError::Failed(_) | CtlError::AppStopped(_) | CtlError::Io(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(&CtlError::Usage("x".into())), 2);
        assert_eq!(exit_code(&CtlError::Failed("x".into())), 1);
        assert_eq!(exit_code(&CtlError::AppStopped("x".into())), 1);
        assert_eq!(exit_code(&std::io::Error::other("x").into()), 1);
    }
}
