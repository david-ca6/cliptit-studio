//! The shared, display-independent CliptIt command engine.

mod api;
mod demo;
mod edit;
mod editor;
mod engine;
mod error;
mod export;
mod frame_timing;
mod install;
mod jobs;
mod model;
mod models;
mod persistence;
mod recovery;
mod setup;
mod subtitle_style;
mod subtitles;
mod workflow;

pub use api::{API_VERSION, ApiDiscovery, ApiServer, MAX_REQUEST_BYTES};
pub use edit::*;
pub use editor::{EditorCommand, EditorStatus};
pub use engine::{
    Command, DEFAULT_FRAME_RATE, Engine, EngineStatus, FrameStepTiming, SearchHit, SearchPage,
    SearchSource, Snapshot, Timeline, Transport, matching_word, step_frame_position,
};
pub use error::{CoreError, ErrorCode};
pub use install::DependencyFeature;
pub use jobs::{
    ChatResult, HelperConfig, HelperOperation, Job, JobPhase, JobProgress, JobRequest, JobStatus,
};
pub use model::*;
pub use models::{
    CATALOG, CatalogModel, LocalModel, ModelConfig, ModelFormat, ModelRole, catalog_model,
};
pub use persistence::{Settings, default_settings_path};
pub use recovery::{RECOVERY_FORMAT_VERSION, RecoveredArtifact, RecoveryEntry, RecoveryStatus};
pub use setup::{BoundedCommandOutcome, run_bounded_command};
pub use subtitle_style::*;
pub use subtitles::*;
pub use workflow::{
    DownloadState, Preparation, PreparationStageState, PreparationStatus, PrepareOptions,
    PrepareStage, StageStatus,
};

/// Format a source timestamp without changing its integer millisecond value.
pub fn format_time(ms: u64) -> String {
    let seconds = ms / 1_000;
    let hours = seconds / 3_600;
    if hours > 0 {
        format!(
            "{hours:02}:{:02}:{:02}.{:03}",
            seconds / 60 % 60,
            seconds % 60,
            ms % 1_000
        )
    } else {
        format!("{:02}:{:02}.{:03}", seconds / 60, seconds % 60, ms % 1_000)
    }
}
