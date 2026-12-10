use crate::AsrError;

/// Cooperative cancellation token shared across the ffmpeg reader and
/// `transcribe-cpp` inference sessions.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag {
    token: transcribe_cpp::CancelToken,
}

impl CancelFlag {
    /// Creates an active, uncancelled flag.
    pub fn new() -> Self {
        Self {
            token: transcribe_cpp::CancelToken::new(),
        }
    }

    /// Requests cancellation of any running decode or inference step.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Returns true once cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Returns `Err(AsrError::Cancelled)` if cancellation has been requested.
    pub fn check(&self) -> Result<(), AsrError> {
        if self.is_cancelled() {
            Err(AsrError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Exposes the underlying `transcribe_cpp::CancelToken`.
    pub fn as_transcribe_token(&self) -> &transcribe_cpp::CancelToken {
        &self.token
    }
}

/// Installs OS signal handlers (`SIGINT` and `SIGTERM`) that trip `cancel`.
pub fn install_signal_handler(cancel: CancelFlag) -> Result<(), AsrError> {
    ctrlc::set_handler(move || {
        cancel.cancel();
    })
    .map_err(|error| {
        AsrError::BackendInit(format!(
            "could not install termination signal handler: {error}"
        ))
    })
}
