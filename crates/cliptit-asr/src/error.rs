use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by the native ASR library and CLI.
#[derive(Debug, Error)]
pub enum AsrError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("input media file not found: {0}")]
    InputNotFound(PathBuf),

    #[error(
        "local GGUF model file not found: {0} (weights are never auto-downloaded; download a local GGUF file explicitly)"
    )]
    ModelNotFound(PathBuf),

    #[error("model metadata mismatch: {0}")]
    ModelMismatch(String),

    #[error("model does not support native word timestamps: {0}")]
    UnsupportedWordTimestamps(String),

    #[error("backend returned text without native word timestamps: {0}")]
    MissingWordTimestamps(String),

    #[error("ffmpeg failed to start ({program}): {source}")]
    FfmpegSpawn {
        program: String,
        #[source]
        source: std::io::Error,
    },

    #[error("ffmpeg decode failed (exit {status}): {stderr}")]
    FfmpegFailed { status: String, stderr: String },

    #[error("ffmpeg produced truncated f32le PCM stream ({trailing_bytes} trailing bytes)")]
    TruncatedPcmStream { trailing_bytes: usize },

    #[error("transcription backend initialization failed: {0}")]
    BackendInit(String),

    #[error("model load failed: {0}")]
    ModelLoad(String),

    #[error("transcription inference failed: {0}")]
    Inference(String),

    #[error("transcription cancelled")]
    Cancelled,

    #[error("artifact validation failed: {0}")]
    ArtifactValidation(String),

    #[error("I/O error ({context}): {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}
