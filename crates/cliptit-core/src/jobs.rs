use crate::{
    ChatMessage, ClassificationBand, CoreError, Engine, ErrorCode, MAX_PROJECT_BYTES, Project,
    Provenance, TranscriptSpan, WaveformLevel, WaveformPeak,
    engine::{MediaGuard, State},
    model::random_id,
    persistence::{atomic_json, read_json},
    recovery::RecoveredArtifact,
    workflow::SourceAuthorization,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelperConfig {
    pub python_program: PathBuf,
    pub script_path: PathBuf,
    pub native_asr_program: PathBuf,
    pub work_dir: PathBuf,
    /// Root of the managed Python environment that `install_dependencies`
    /// creates. The installer only replaces a directory that it created.
    pub managed_env_dir: PathBuf,
    /// Directories searched for Python, FFmpeg, and package managers.
    pub search_dirs: Vec<PathBuf>,
}

impl Default for HelperConfig {
    fn default() -> Self {
        Self {
            python_program: PathBuf::from("python3"),
            script_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../helpers/cliptit_helper.py"),
            native_asr_program: std::env::current_exe()
                .ok()
                .and_then(|path| {
                    path.parent().map(|parent| {
                        parent.join(if cfg!(windows) {
                            "cliptit-asr.exe"
                        } else {
                            "cliptit-asr"
                        })
                    })
                })
                .unwrap_or_else(|| PathBuf::from("cliptit-asr")),
            work_dir: crate::default_settings_path()
                .parent()
                .expect("Default settings has a parent directory")
                .join("jobs"),
            managed_env_dir: crate::default_settings_path()
                .parent()
                .expect("Default settings has a parent directory")
                .join("python"),
            search_dirs: crate::install::default_search_dirs(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperOperation {
    ExportTimeline,
    ProbeMedia,
    DownloadVod,
    DownloadChat,
    Waveform,
    Transcribe,
    Classify,
}

impl HelperOperation {
    fn cli_name(self) -> &'static str {
        match self {
            Self::ExportTimeline => "export-timeline",
            Self::ProbeMedia => "probe-media",
            Self::DownloadVod => "download-vod",
            Self::DownloadChat => "download-chat",
            Self::Waveform => "waveform",
            Self::Transcribe => "transcribe",
            Self::Classify => "classify",
        }
    }

    fn artifact_kind(self) -> &'static str {
        match self {
            Self::ExportTimeline => "mp4",
            Self::ProbeMedia | Self::DownloadVod => "media",
            Self::DownloadChat => "chat",
            Self::Waveform => "waveform",
            Self::Transcribe => "transcript",
            Self::Classify => "classifications",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobRequest {
    pub operation: HelperOperation,
    #[serde(default)]
    pub input_path: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub bucket_ms: Option<u64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_path: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub chunk_ms: Option<u64>,
    #[serde(default)]
    pub allow_model_download: bool,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub threshold: Option<f64>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default)]
    pub transcript_mode: Option<String>,
    /// Let a media job replace unsaved work. The helper never receives it.
    #[serde(default, skip_serializing)]
    pub discard_unsaved: bool,
}

impl JobRequest {
    pub fn new(operation: HelperOperation) -> Self {
        Self {
            operation,
            input_path: None,
            url: None,
            bucket_ms: None,
            model: None,
            model_path: None,
            language: None,
            chunk_ms: None,
            allow_model_download: false,
            limit: None,
            threshold: None,
            revision: None,
            device: None,
            transcript_mode: None,
            discard_unsaved: false,
        }
    }

    /// GGUF weights run in the native helper. A resolved model path can be
    /// an extensionless content-addressed blob, so the file header counts
    /// as well as the extension.
    fn uses_native_asr(&self) -> bool {
        self.operation == HelperOperation::Transcribe
            && self
                .model_path
                .as_deref()
                .is_some_and(|path| is_gguf(Path::new(path)))
    }

    pub(crate) fn validate(&self) -> Result<(), CoreError> {
        if self.operation == HelperOperation::ExportTimeline {
            return Err(CoreError::validation(
                "Use export_timeline to render a sequence",
            ));
        }
        if matches!(
            self.operation,
            HelperOperation::DownloadVod | HelperOperation::DownloadChat
        ) {
            let url = self
                .url
                .as_deref()
                .ok_or_else(|| CoreError::validation("This job requires a source URL"))?;
            // No URL is passed to a shell. Restrict acquisition to supported source hosts.
            let authority = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
                .and_then(|tail| tail.split('/').next())
                .unwrap_or("");
            if !matches!(
                authority.to_ascii_lowercase().as_str(),
                "youtube.com"
                    | "www.youtube.com"
                    | "m.youtube.com"
                    | "music.youtube.com"
                    | "youtu.be"
                    | "twitch.tv"
                    | "www.twitch.tv"
                    | "m.twitch.tv"
            ) {
                return Err(CoreError::validation(
                    "Only YouTube and Twitch source URLs are supported",
                ));
            }
        } else if self.input_path.as_ref().is_none_or(|path| path.is_empty()) {
            return Err(CoreError::validation(
                "This job requires an input_path or an active media file",
            ));
        }
        if self.bucket_ms == Some(0) || self.chunk_ms == Some(0) {
            return Err(CoreError::validation(
                "bucket_ms and chunk_ms must be positive",
            ));
        }
        if self.allow_model_download
            && !matches!(
                self.operation,
                HelperOperation::Transcribe | HelperOperation::Classify
            )
        {
            return Err(CoreError::validation(
                "Model provisioning applies only to inference jobs",
            ));
        }
        if self
            .threshold
            .is_some_and(|threshold| !threshold.is_finite() || !(0.0..=1.0).contains(&threshold))
        {
            return Err(CoreError::validation(
                "threshold must be finite and between 0 and 1",
            ));
        }
        if self
            .transcript_mode
            .as_deref()
            .is_some_and(|mode| !matches!(mode, "verbatim" | "clean"))
        {
            return Err(CoreError::validation(
                "transcript_mode must be verbatim or clean",
            ));
        }
        if self.uses_native_asr() && self.transcript_mode.is_some() {
            return Err(CoreError::new(
                ErrorCode::Unsupported,
                "The native GGUF adapter does not expose transcript_mode",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Stale,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Starting,
    Download,
    LoadModel,
    Decode,
    Transcribe,
    Classify,
    Chat,
    PlaybackProxy,
    Finalize,
}

/// Measured work only. An absent processed_ms means the phase is indeterminate.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JobProgress {
    pub phase: JobPhase,
    pub processed_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub messages: Option<u64>,
    pub chunks_processed: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ChatResult {
    pub availability: Option<String>,
    pub message_count: u64,
    pub skipped_without_source_time: u64,
    pub duplicate_messages: u64,
    pub skipped_outside_source: u64,
    pub limited: bool,
    pub existing_chat_preserved: bool,
    pub provider: Option<String>,
    pub provider_messages: u64,
    pub ignored_provider_actions: u64,
    pub stop_reason: Option<String>,
    pub limit_reached: bool,
    pub adapter: Option<Value>,
}

impl ChatResult {
    pub fn summary(&self) -> String {
        let mut message = if self.message_count > 0 {
            format!("Imported {} replay chat messages.", self.message_count)
        } else if self.skipped_outside_source > 0 {
            "No replay chat messages fall inside the source duration.".into()
        } else if self.skipped_without_source_time > 0 {
            "No replay chat messages have usable source timestamps.".into()
        } else {
            "Replay chat is empty or unavailable.".into()
        };
        if self.skipped_outside_source > 0 {
            message.push_str(&format!(
                " Skipped {} outside the source.",
                self.skipped_outside_source
            ));
        }
        if self.skipped_without_source_time > 0 {
            message.push_str(&format!(
                " Skipped {} without source timestamps.",
                self.skipped_without_source_time
            ));
        }
        if self.duplicate_messages > 0 {
            message.push_str(&format!(" Removed {} duplicates.", self.duplicate_messages));
        }
        if self.limited {
            message.push_str(" Retrieval used a message limit.");
        }
        if self.existing_chat_preserved {
            message.push_str(" Existing chat was kept.");
        }
        message
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Job {
    pub id: String,
    pub source_id: String,
    pub operation: HelperOperation,
    pub status: JobStatus,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub diagnostics: String,
    #[serde(default)]
    pub progress: Option<JobProgress>,
    #[serde(default)]
    pub chat_result: Option<ChatResult>,
    pub error: Option<CoreError>,
    pub artifact_path: Option<String>,
    /// The source and generation a successful media job created.
    #[serde(skip)]
    pub(crate) result_source: Option<(String, u64)>,
}

/// Source proof a workflow job must still hold when it registers, and a
/// reused result when it applies. Checked under the commit lock.
#[derive(Clone, Debug)]
pub(crate) enum JobFence {
    /// The job targets exactly this source and generation.
    Source { source_id: String, generation: u64 },
    /// The job replaces the source the user agreed to replace.
    Replace(SourceAuthorization),
}

impl JobFence {
    fn check(&self, state: &State) -> Result<(), CoreError> {
        match self {
            Self::Source {
                source_id,
                generation,
            } => {
                if state.project.id == *source_id && state.generation == *generation {
                    Ok(())
                } else {
                    Err(source_changed(
                        "The active source changed during preparation",
                    ))
                }
            }
            Self::Replace(authorization) => authorization.check(state),
        }
    }
}

/// What a committed artifact produced: the chat summary and the source and
/// generation that hold the result.
#[derive(Debug)]
pub(crate) struct Applied {
    pub chat: Option<ChatResult>,
    pub source_id: String,
    pub generation: u64,
}

fn is_gguf(path: &Path) -> bool {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
    {
        return true;
    }
    let mut magic = [0_u8; 4];
    path.is_file()
        && fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok()
        && &magic == b"GGUF"
}

/// A conflict because the active source or its generation changed. Only
/// this kind of conflict makes a preparation stale.
pub(crate) fn source_changed(message: &str) -> CoreError {
    let mut error = CoreError::new(ErrorCode::Conflict, message);
    error.details = Some(json!({"reason": "source_changed"}));
    error
}

/// A chat result that stopped early on purpose is not a complete replay.
fn chat_truncated(data: &Value) -> bool {
    data["limited"] == true
        || data["limit_reached"] == true
        || data["stop_reason"]
            .as_str()
            .is_some_and(|reason| !matches!(reason, "complete" | "source_end"))
}

struct JobExecution {
    id: String,
    request: JobRequest,
    source_id: String,
    config: HelperConfig,
    request_path: PathBuf,
    artifact_path: PathBuf,
    generation: u64,
    duration_ms: u64,
    cancel: Arc<AtomicBool>,
    fence: Option<JobFence>,
}

struct JobCompletion<'a> {
    id: &'a str,
    diagnostics: &'a str,
    artifact_path: &'a Path,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[derive(Deserialize)]
struct Artifact {
    format_version: u32,
    kind: String,
    source_id: String,
    #[serde(default)]
    data: Value,
    #[serde(default)]
    error: Option<Value>,
}

fn helper_error(error: Value) -> CoreError {
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("helper_error");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Helper operation failed");
    let mut mapped = CoreError::new(ErrorCode::JobFailed, format!("{code}: {message}"));
    mapped.details = Some(error);
    mapped
}

#[derive(Deserialize)]
struct ChatData {
    chat: Vec<ChatMessage>,
    #[serde(flatten)]
    result: ChatResult,
}
#[derive(Deserialize)]
struct TranscriptData {
    spans: Vec<TranscriptSpan>,
    #[serde(default)]
    provenance: Option<Provenance>,
}
#[derive(Deserialize)]
struct WaveformData {
    #[serde(default)]
    sample_rate: Option<u32>,
    peaks: Vec<WaveformPeak>,
    #[serde(default)]
    levels: Vec<WaveformLevel>,
}
#[derive(Deserialize)]
struct ClassificationsData {
    bands: Vec<ClassificationBand>,
    #[serde(default)]
    provenance: Option<Provenance>,
}
#[derive(Deserialize)]
struct MediaData {
    media_path: String,
    duration_ms: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    synthetic: bool,
}

/// A helper result parsed outside the state lock.
enum Payload {
    Media(MediaData, PathBuf),
    Chat(ChatData),
    Transcript(TranscriptData),
    Waveform(WaveformData),
    Classifications(ClassificationsData),
}

#[derive(Default)]
struct ArtifactContext<'a> {
    generation: Option<u64>,
    /// A reused media result replaces only the authorized source.
    authorization: Option<&'a SourceAuthorization>,
    cancel: Option<&'a AtomicBool>,
    completion: Option<JobCompletion<'a>>,
    discard_unsaved: bool,
}

impl Engine {
    pub(crate) fn import_artifact(
        &self,
        path: PathBuf,
        discard_unsaved: bool,
    ) -> Result<Value, CoreError> {
        let artifact: Artifact = serde_json::from_value(read_json(&path, MAX_PROJECT_BYTES)?)?;
        let chat_result = self
            .apply_artifact(
                artifact,
                ArtifactContext {
                    discard_unsaved,
                    ..ArtifactContext::default()
                },
            )?
            .chat;
        Ok(json!({"path":path,"revision":self.status().revision,"chat_result":chat_result}))
    }

    /// Apply a completed earlier artifact. The caller matched the artifact
    /// to this media and model. `fence` names the exact source and
    /// generation it targets, or the authorized source a media result
    /// replaces. The fence is checked under the commit lock.
    pub(crate) fn apply_reused_artifact(
        &self,
        path: &Path,
        kind: &str,
        fence: &JobFence,
        discard_unsaved: bool,
        cancel: &AtomicBool,
    ) -> Result<Applied, CoreError> {
        let mut artifact: Artifact = serde_json::from_value(read_json(path, MAX_PROJECT_BYTES)?)?;
        if artifact.kind != kind || artifact.error.is_some() {
            return Err(CoreError::validation(format!(
                "{} is not a completed {kind} artifact",
                path.display()
            )));
        }
        if kind == "chat" && chat_truncated(&artifact.data) {
            return Err(CoreError::validation(
                "The earlier replay chat stopped at a message limit",
            ));
        }
        let (source_id, generation, authorization) = match fence {
            JobFence::Source {
                source_id,
                generation,
            } => (source_id.clone(), *generation, None),
            JobFence::Replace(authorization) => (
                authorization.source_id.clone(),
                authorization.generation,
                Some(authorization),
            ),
        };
        artifact.source_id = source_id;
        self.apply_artifact(
            artifact,
            ArtifactContext {
                generation: Some(generation),
                authorization,
                cancel: Some(cancel),
                discard_unsaved,
                ..ArtifactContext::default()
            },
        )
    }

    fn apply_artifact(
        &self,
        artifact: Artifact,
        context: ArtifactContext<'_>,
    ) -> Result<Applied, CoreError> {
        let ArtifactContext {
            generation,
            authorization,
            cancel,
            completion,
            discard_unsaved,
        } = context;
        if artifact.format_version != 1 {
            return Err(CoreError::new(
                ErrorCode::UnsupportedVersion,
                "Unsupported helper artifact version",
            ));
        }
        if let Some(error) = artifact.error {
            return Err(helper_error(error));
        }
        // Parse and check files before the state lock. Large chat or
        // transcript payloads must not stall the editor.
        let payload = match artifact.kind.as_str() {
            "media" => {
                let data: MediaData = serde_json::from_value(artifact.data)?;
                if data.duration_ms == 0 {
                    return Err(CoreError::validation(
                        "A media artifact requires a positive duration_ms",
                    ));
                }
                let path = fs::canonicalize(&data.media_path)?;
                if !path.is_file() {
                    return Err(CoreError::validation(
                        "The helper media path must refer to a file",
                    ));
                }
                Payload::Media(data, path)
            }
            "chat" => Payload::Chat(serde_json::from_value(artifact.data)?),
            "transcript" => Payload::Transcript(serde_json::from_value(artifact.data)?),
            "waveform" => Payload::Waveform(serde_json::from_value(artifact.data)?),
            "classifications" => Payload::Classifications(serde_json::from_value(artifact.data)?),
            _ => {
                return Err(CoreError::new(
                    ErrorCode::Unsupported,
                    format!("Unsupported helper artifact kind: {}", artifact.kind),
                ));
            }
        };
        let mut state = self.lock();
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
            || (completion.is_none() && cancel.is_some() && state.jobs_shutdown)
        {
            return Err(CoreError::new(ErrorCode::JobFailed, "Job cancelled"));
        }
        if artifact.source_id != state.project.id
            || generation.is_some_and(|generation| generation != state.generation)
        {
            return Err(source_changed(
                "The helper result belongs to a source that is no longer active",
            ));
        }
        if let Some(authorization) = authorization {
            authorization.check(&state)?;
        }
        let media = matches!(payload, Payload::Media(..));
        let mut chat_result = None;
        if media && completion.is_none() {
            state.unsaved_work_guard(discard_unsaved)?;
        }
        // A media result replaces the project. Unsaved edits made after the
        // job started were not covered by the start-time confirmation.
        if media
            && let Some(completion) = &completion
            && let Some(guard) = state.media_guards.get(completion.id)
            && ((guard.revision != state.project_revision
                && (guard.strict_revision || state.dirty()))
                || state
                    .controls
                    .keys()
                    .any(|id| id != completion.id && !guard.approved_jobs.contains(id)))
        {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "The project changed or another job started while the media job ran. Save or discard it, then import again.",
            ));
        }
        let mut project = state.project.clone();
        match payload {
            Payload::Media(data, path) => {
                project = Project {
                    title: data
                        .title
                        .filter(|title| !title.trim().is_empty())
                        .unwrap_or_else(|| "Imported recording".into()),
                    duration_ms: data.duration_ms,
                    media_path: Some(path.to_string_lossy().into_owned()),
                    is_demo: data.synthetic,
                    ..Project::default()
                };
            }
            Payload::Chat(mut data) => {
                data.result.message_count = data.chat.len() as u64;
                data.result.existing_chat_preserved =
                    data.chat.is_empty() && !project.chat.is_empty();
                if !data.chat.is_empty() {
                    project.chat = data.chat;
                }
                chat_result = Some(data.result);
            }
            Payload::Transcript(data) => {
                project.transcript = data.spans;
                project.transcript_provenance = data.provenance;
            }
            Payload::Waveform(data) => {
                project.waveform = data.peaks;
                project.waveform_levels = data.levels;
                project.audio_sample_rate = data.sample_rate;
            }
            Payload::Classifications(data) => {
                project.classifications = data.bands;
                project.classifications_provenance = data.provenance;
            }
        }
        project.validate()?;
        // A media job replaces the source itself. Exclude its control only
        // while replace_project cancels peers, then retain it until durable
        // completion so cancellation and shutdown still see the worker.
        let own_control = if media {
            completion
                .as_ref()
                .and_then(|completion| state.controls.remove(completion.id))
        } else {
            None
        };
        if media {
            state.replace_project(project, None);
        } else if chat_result
            .as_ref()
            .is_none_or(|result| result.message_count > 0)
        {
            state.project = project;
            state.rebuild_index();
            state.touch_project();
        }
        if let (Some(completion), Some(control)) = (&completion, own_control) {
            state.controls.insert(completion.id.to_string(), control);
        }
        if let Some(completion) = &completion {
            let job = state.jobs.iter().find(|job| job.id == completion.id);
            let record = job.map(|job| RecoveredArtifact {
                job_id: job.id.clone(),
                operation: job.operation,
                source_id: job.source_id.clone(),
                artifact_path: completion.artifact_path.to_string_lossy().into_owned(),
                finished_at_ms: Some(now_ms()),
            });
            if let (Some(recovery), Some(record)) = (&mut state.recovery, record)
                && !recovery
                    .carried_artifacts
                    .iter()
                    .any(|artifact| artifact.job_id == record.job_id)
            {
                recovery.carried_artifacts.push(record);
            }
        }
        let committed_generation = state.generation;
        drop(state);
        // Never expose Succeeded before the source identity and result exist
        // in recovery (or in a current user save). Ordinary edits stay debounced.
        self.flush_recovery().map_err(|error|CoreError::new(error.code,format!(
            "The result is in the editor, but its recovery checkpoint failed: {error}. Save the project to keep this result."
        )))?;
        let mut state = self.lock();
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "The job was cancelled before durable completion",
            ));
        }
        if state.generation != committed_generation {
            return Err(source_changed(
                "The source changed before durable completion",
            ));
        }
        if let Some(completion) = &completion {
            state.controls.remove(completion.id);
            state.media_guards.remove(completion.id);
        }
        let committed = (state.project.id.clone(), state.generation);
        if let Some(completion) = completion
            && let Some(job) = state.jobs.iter_mut().find(|job| job.id == completion.id)
        {
            job.status = JobStatus::Succeeded;
            job.finished_at_ms = Some(now_ms());
            job.diagnostics = completion.diagnostics.into();
            job.chat_result = chat_result.clone();
            job.error = None;
            job.artifact_path = Some(completion.artifact_path.to_string_lossy().into_owned());
            job.result_source = Some(committed.clone());
        }
        state.revision = state.revision.wrapping_add(1);
        Ok(Applied {
            chat: chat_result,
            source_id: committed.0,
            generation: committed.1,
        })
    }

    pub(crate) fn start_job(&self, request: JobRequest) -> Result<Value, CoreError> {
        self.start_job_fenced(request, None)
    }

    /// Start a job that must still hold `fence` when it registers.
    pub(crate) fn start_job_fenced(
        &self,
        mut request: JobRequest,
        fence: Option<JobFence>,
    ) -> Result<Value, CoreError> {
        let replaces_project = matches!(
            request.operation,
            HelperOperation::ProbeMedia | HelperOperation::DownloadVod
        );
        let (source_id, generation, duration_ms, config) = {
            let state = self.lock();
            if state.jobs_shutdown {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The application is shutting down",
                ));
            }
            if state.install_active {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "Wait for the dependency installation to finish before starting a job.",
                ));
            }
            if let Some(fence) = &fence {
                fence.check(&state)?;
            }
            if replaces_project {
                state.unsaved_work_guard(request.discard_unsaved)?;
            }
            // Downloads take a link, not local media. A media path from the
            // active source would only mislabel the request and its cache.
            if request.input_path.is_none()
                && !matches!(
                    request.operation,
                    HelperOperation::DownloadVod | HelperOperation::DownloadChat
                )
            {
                request.input_path = state.project.media_path.clone();
            }
            if !matches!(
                request.operation,
                HelperOperation::ProbeMedia | HelperOperation::DownloadVod
            ) && state.project.duration_ms == 0
            {
                return Err(CoreError::validation(
                    "Import or probe media first. Chat and analysis jobs require an active source with a positive duration_ms.",
                ));
            }
            (
                state.project.id.clone(),
                state.generation,
                state.project.duration_ms,
                state.helper_config.clone(),
            )
        };
        if !matches!(
            request.operation,
            HelperOperation::DownloadVod | HelperOperation::DownloadChat
        ) && let Some(path) = &request.input_path
        {
            request.input_path = Some(absolute_local_path(path)?);
        }
        if let Some(path) = &request.model_path {
            request.model_path = Some(absolute_local_path(path)?);
        }
        request.validate()?;
        if request.uses_native_asr() {
            // A bare program name uses PATH, just like the setup checker and
            // Command::spawn. Explicit paths can fail before queuing a job.
            if (config.native_asr_program.is_absolute()
                || config.native_asr_program.components().count() > 1)
                && !config.native_asr_program.is_file()
            {
                return Err(CoreError::new(
                    ErrorCode::NotFound,
                    format!(
                        "Native ASR program not found: {}. Build or install cliptit-asr.",
                        config.native_asr_program.display()
                    ),
                ));
            }
        } else if !config.script_path.is_file() {
            return Err(CoreError::new(
                ErrorCode::NotFound,
                format!("Helper script not found: {}", config.script_path.display()),
            ));
        }
        let id = random_id()?;
        let output_dir = config.work_dir.join(&id);
        fs::create_dir_all(&output_dir)?;
        let output_dir = fs::canonicalize(output_dir)?;
        let request_path = output_dir.join("request.json");
        let artifact_path = output_dir.join("artifact.json");
        let mut payload = serde_json::to_value(&request)?;
        let object = payload
            .as_object_mut()
            .expect("JobRequest serializes as an object");
        object.remove("operation");
        object.retain(|_, value| !value.is_null());
        object.insert("format_version".into(), json!(1));
        object.insert("source_id".into(), json!(source_id));
        object.insert("output_dir".into(), json!(output_dir));
        object.insert("duration_ms".into(), json!(duration_ms));
        atomic_json(&request_path, &payload)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let execution = JobExecution {
            id: id.clone(),
            request,
            source_id,
            config,
            request_path,
            artifact_path,
            generation,
            duration_ms,
            cancel,
            fence,
        };
        if let Err(error) = self.register_job(&execution) {
            let _ = fs::remove_dir_all(&output_dir);
            return Err(error);
        }
        let engine = self.clone();
        let thread_result = thread::Builder::new()
            .name(format!("cliptit-job-{id}"))
            .spawn(move || {
                let outcome = engine.run_helper(&execution);
                match outcome {
                    Ok(()) => (),
                    Err((error, diagnostics)) => {
                        let status = if execution.cancel.load(Ordering::Acquire) {
                            JobStatus::Cancelled
                        } else if error.code == ErrorCode::Conflict {
                            JobStatus::Stale
                        } else {
                            JobStatus::Failed
                        };
                        engine.finish_job(&execution.id, status, diagnostics, Some(error), None);
                    }
                }
            });
        if let Err(error) = thread_result {
            self.finish_job(
                &id,
                JobStatus::Failed,
                String::new(),
                Some(error.into()),
                None,
            );
        }
        Ok(json!({"job_id":id}))
    }

    fn register_job(&self, execution: &JobExecution) -> Result<(), CoreError> {
        let JobExecution {
            id,
            request,
            source_id,
            generation,
            cancel,
            fence,
            ..
        } = execution;
        let replaces_project = matches!(
            request.operation,
            HelperOperation::ProbeMedia | HelperOperation::DownloadVod
        );
        {
            let mut state = self.lock();
            if state.jobs_shutdown {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The application is shutting down",
                ));
            }
            if state.generation != *generation || state.project.id != *source_id {
                return Err(source_changed(
                    "The active source changed before the job could start",
                ));
            }
            // Installation can start while this job writes its request file.
            // Check again under the same lock that registers the job.
            if state.install_active {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "Wait for the dependency installation to finish before starting a job.",
                ));
            }
            if state.helper_config != execution.config {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The helper environment changed while this job was prepared. Retry the job.",
                ));
            }
            if let Some(fence) = fence {
                fence.check(&state)?;
            }
            if replaces_project {
                state.unsaved_work_guard(request.discard_unsaved)?;
                // A preparation's consent covers the project revision and the
                // jobs at its start, not edits or jobs that came later.
                let guard = match fence {
                    Some(JobFence::Replace(authorization)) => MediaGuard {
                        revision: authorization.project_revision,
                        approved_jobs: authorization.approved_jobs.clone(),
                        strict_revision: true,
                    },
                    _ => MediaGuard {
                        revision: state.project_revision,
                        approved_jobs: state.controls.keys().cloned().collect(),
                        strict_revision: false,
                    },
                };
                state.media_guards.insert(id.clone(), guard);
            }
            state.controls.insert(id.clone(), cancel.clone());
            state.jobs.push(Job {
                id: id.clone(),
                source_id: source_id.clone(),
                operation: request.operation,
                status: JobStatus::Queued,
                started_at_ms: now_ms(),
                finished_at_ms: None,
                diagnostics: String::new(),
                progress: None,
                chat_result: None,
                error: None,
                artifact_path: None,
                result_source: None,
            });
            state.revision = state.revision.wrapping_add(1);
        }
        Ok(())
    }

    fn run_helper(&self, execution: &JobExecution) -> Result<(), (CoreError, String)> {
        let JobExecution {
            id,
            request,
            source_id,
            config,
            request_path,
            artifact_path,
            generation,
            duration_ms,
            cancel,
            ..
        } = execution;
        if cancel.load(Ordering::Acquire) {
            return Err((
                CoreError::new(ErrorCode::JobFailed, "Job cancelled"),
                String::new(),
            ));
        }
        let mut process = if request.uses_native_asr() {
            let mut process = ProcessCommand::new(&config.native_asr_program);
            let family = match request.model.as_deref().unwrap_or("parakeet-v3") {
                "parakeet-v3" => "parakeet",
                family => family,
            };
            process
                .arg("--source-duration-ms")
                .arg(duration_ms.to_string())
                .arg("--input")
                .arg(
                    request
                        .input_path
                        .as_ref()
                        .expect("Validated local job input"),
                )
                .arg("--model")
                .arg(request.model_path.as_ref().expect("GGUF model path"))
                .arg("--family")
                .arg(family)
                .arg("--output")
                .arg(artifact_path)
                .arg("--source-id")
                .arg(source_id);
            if let Some(language) = &request.language {
                process.arg("--language").arg(language);
            }
            if let Some(chunk_ms) = request.chunk_ms {
                process.arg("--chunk-ms").arg(chunk_ms.to_string());
            }
            if let Some(revision) = &request.revision {
                process.arg("--model-revision").arg(revision);
            }
            if let Some(device) = &request.device {
                process.arg("--device").arg(device);
            }
            process
        } else {
            let mut process = ProcessCommand::new(&config.python_program);
            process
                .arg(&config.script_path)
                .arg(request.operation.cli_name())
                .arg("--request")
                .arg(request_path)
                .arg("--output")
                .arg(artifact_path);
            process
        };
        config
            .configure_search_path(&mut process)
            .map_err(|error| (error, String::new()))?;
        process
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            process.process_group(0);
        }
        let mut child = process
            .spawn()
            .map_err(|error| (error.into(), String::new()))?;
        {
            let mut state = self.lock();
            if !cancel.load(Ordering::Acquire)
                && state.generation == *generation
                && let Some(job) = state.jobs.iter_mut().find(|job| job.id == *id)
            {
                job.status = JobStatus::Running;
                job.progress = Some(JobProgress {
                    phase: JobPhase::Starting,
                    processed_ms: None,
                    duration_ms: None,
                    messages: None,
                    chunks_processed: None,
                });
                state.revision = state.revision.wrapping_add(1);
            }
        }
        // Readers never acquire the engine lock or wait for a consumer/channel.
        // Coalesce updates in one bounded buffer, then publish at most four times a second.
        let output = Arc::new(Mutex::new(LiveOutput::default()));
        let stdout = child.stdout.take().map(|mut reader| {
            thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()))
        });
        let stderr = child.stderr.take().map(|reader| {
            let output = output.clone();
            let operation = request.operation;
            let duration_ms = *duration_ms;
            thread::spawn(move || read_diagnostics(reader, &output, operation, duration_ms))
        });
        let mut last_update = Instant::now() - LIVE_UPDATE_INTERVAL;
        let status = loop {
            if cancel.load(Ordering::Acquire) {
                terminate_helper(&mut child);
                break child.wait();
            }
            if last_update.elapsed() >= LIVE_UPDATE_INTERVAL {
                self.publish_job_output(execution, &output);
                last_update = Instant::now();
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => thread::sleep(Duration::from_millis(25)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(error);
                }
            }
        };
        // A provider can leave a descendant holding our pipes after Python
        // exits. The group belongs to this job, so close all remaining members
        // before waiting for the diagnostic readers.
        #[cfg(unix)]
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = stderr.map(|reader| reader.join());
        let _ = stdout.and_then(|reader| reader.join().ok());
        self.publish_job_output(execution, &output);
        let diagnostics = output
            .lock()
            .expect("Job output lock poisoned")
            .diagnostics();
        let status = status.map_err(|error| (error.into(), diagnostics.clone()))?;
        if cancel.load(Ordering::Acquire) {
            return Err((
                CoreError::new(ErrorCode::JobFailed, "Job cancelled"),
                diagnostics,
            ));
        }
        let artifact_value = read_json(artifact_path, MAX_PROJECT_BYTES);
        if !status.success() {
            let error = artifact_value
                .as_ref()
                .ok()
                .and_then(|value| value.get("error"))
                .cloned()
                .map(helper_error)
                .unwrap_or_else(|| {
                    CoreError::new(ErrorCode::JobFailed, format!("Helper exited with {status}"))
                });
            return Err((error, diagnostics));
        }
        let artifact_value = artifact_value.map_err(|error| (error, diagnostics.clone()))?;
        let artifact: Artifact = serde_json::from_value(artifact_value)
            .map_err(|error| (error.into(), diagnostics.clone()))?;
        if artifact.kind != request.operation.artifact_kind() {
            return Err((
                CoreError::validation(format!(
                    "Expected a {} artifact from this helper operation, got {}",
                    request.operation.artifact_kind(),
                    artifact.kind
                )),
                diagnostics,
            ));
        }
        self.apply_artifact(
            artifact,
            ArtifactContext {
                generation: Some(*generation),
                cancel: Some(cancel),
                completion: Some(JobCompletion {
                    id,
                    diagnostics: &diagnostics,
                    artifact_path,
                }),
                discard_unsaved: request.discard_unsaved,
                ..ArtifactContext::default()
            },
        )
        .map_err(|error| (error, diagnostics.clone()))?;
        Ok(())
    }

    fn publish_job_output(&self, execution: &JobExecution, output: &Mutex<LiveOutput>) {
        let update = {
            let Ok(mut output) = output.try_lock() else {
                return;
            };
            if !output.dirty {
                return;
            }
            output.dirty = false;
            (output.diagnostics(), output.progress.clone())
        };
        let mut state = self.lock();
        if execution.cancel.load(Ordering::Acquire)
            || state.generation != execution.generation
            || state.project.id != execution.source_id
        {
            return;
        }
        if let Some(job) = state.jobs.iter_mut().find(|job| job.id == execution.id)
            && job.status == JobStatus::Running
            && (job.diagnostics != update.0 || (update.1.is_some() && job.progress != update.1))
        {
            job.diagnostics = update.0;
            if update.1.is_some() {
                job.progress = update.1;
            }
            state.revision = state.revision.wrapping_add(1);
        }
    }

    pub(crate) fn cancel_job(&self, id: &str) -> Result<Value, CoreError> {
        let state = self.lock();
        let cancel = state.controls.get(id).ok_or_else(|| {
            CoreError::new(ErrorCode::NotFound, format!("No active job found: {id}"))
        })?;
        cancel.store(true, Ordering::Release);
        Ok(json!({"job_id":id,"cancellation_requested":true}))
    }

    /// Cancel all helpers on application exit. Return false if a worker did not
    /// stop within the bounded grace period. API stop alone does not call this.
    pub fn shutdown_jobs(&self) -> bool {
        {
            let mut state = self.lock();
            state.jobs_shutdown = true;
            for cancel in state
                .controls
                .values()
                .chain(state.preparation_controls.values())
            {
                cancel.store(true, Ordering::Release);
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let state = self.lock();
            if state.controls.is_empty()
                && state.preparation_controls.is_empty()
                && !state.install_active
            {
                return true;
            }
            drop(state);
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub(crate) fn finish_job(
        &self,
        id: &str,
        status: JobStatus,
        diagnostics: String,
        error: Option<CoreError>,
        artifact_path: Option<String>,
    ) {
        let mut state = self.lock();
        state.controls.remove(id);
        state.media_guards.remove(id);
        if let Some(job) = state.jobs.iter_mut().find(|job| job.id == id) {
            job.status = status;
            job.finished_at_ms = Some(now_ms());
            job.diagnostics = diagnostics;
            job.error = error;
            job.artifact_path = artifact_path;
        }
        state.revision = state.revision.wrapping_add(1);
    }
}

fn absolute_local_path(path: &str) -> Result<String, CoreError> {
    let absolute = std::path::absolute(path)?;
    let resolved = match fs::canonicalize(&absolute) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => absolute,
        Err(error) => return Err(error.into()),
    };
    Ok(resolved.to_string_lossy().into_owned())
}

pub(crate) fn terminate_helper(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // Let Python stop and reap its decoder/provider children first.
        // SAFETY: this PID belongs to the Child handle. The worker creates a
        // dedicated process group before starting any descendants.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                // SAFETY: the negative PID addresses that worker's isolated
                // group, including descendants that still hold its pipes.
                unsafe {
                    libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
                }
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // SAFETY: the worker's isolated group is also the forced-stop target.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

const MAX_DIAGNOSTIC_BYTES: usize = 32 * 1_024;
const MAX_PROGRESS_LINE_BYTES: usize = 8 * 1_024;
const LIVE_UPDATE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
struct LiveOutput {
    tail: Vec<u8>,
    line: Vec<u8>,
    oversized_line: bool,
    progress: Option<JobProgress>,
    dirty: bool,
}

impl LiveOutput {
    fn push(&mut self, bytes: &[u8], operation: HelperOperation, duration_ms: u64) {
        let excess = self
            .tail
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(MAX_DIAGNOSTIC_BYTES);
        self.tail.drain(..excess.min(self.tail.len()));
        self.tail
            .extend_from_slice(&bytes[bytes.len().saturating_sub(MAX_DIAGNOSTIC_BYTES)..]);
        self.dirty = true;
        for &byte in bytes {
            if byte == b'\n' {
                if !self.oversized_line
                    && let Some(progress) = parse_progress(&self.line, operation, duration_ms)
                {
                    self.progress = Some(progress);
                }
                self.line.clear();
                self.oversized_line = false;
            } else if !self.oversized_line {
                if self.line.len() < MAX_PROGRESS_LINE_BYTES {
                    self.line.push(byte);
                } else {
                    self.line.clear();
                    self.oversized_line = true;
                }
            }
        }
    }

    fn diagnostics(&self) -> String {
        // Lossy decoding can expand invalid bytes. Bound the resulting UTF-8 too.
        let mut text = String::from_utf8_lossy(&self.tail).into_owned();
        if text.len() > MAX_DIAGNOSTIC_BYTES {
            let mut start = text.len() - MAX_DIAGNOSTIC_BYTES;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text.drain(..start);
        }
        text
    }
}

fn parse_progress(
    line: &[u8],
    operation: HelperOperation,
    duration_ms: u64,
) -> Option<JobProgress> {
    let record: Value = serde_json::from_slice(line).ok()?;
    if record["format_version"].as_u64() != Some(1)
        || !matches!(
            record["helper"].as_str(),
            Some("ClipTit helper" | "cliptit-asr")
        )
        || record["event"] != "progress"
    {
        return None;
    }
    let phase = match record["phase"].as_str() {
        Some("download") => JobPhase::Download,
        Some("load_model") => JobPhase::LoadModel,
        Some("decode") => JobPhase::Decode,
        Some("transcribe") => JobPhase::Transcribe,
        Some("classify") => JobPhase::Classify,
        Some("chat") => JobPhase::Chat,
        Some("playback_proxy") => JobPhase::PlaybackProxy,
        Some("finalize") => JobPhase::Finalize,
        Some(_) => return None,
        None => match operation {
            HelperOperation::ExportTimeline
            | HelperOperation::ProbeMedia
            | HelperOperation::Waveform => JobPhase::Decode,
            HelperOperation::DownloadVod => JobPhase::Download,
            HelperOperation::DownloadChat => JobPhase::Chat,
            HelperOperation::Transcribe => JobPhase::Transcribe,
            HelperOperation::Classify => JobPhase::Classify,
        },
    };
    let indeterminate = matches!(phase, JobPhase::LoadModel | JobPhase::Download);
    let processed_ms = (!indeterminate)
        .then(|| {
            record["processed_ms"]
                .as_u64()
                .or_else(|| record["decoded_ms"].as_u64())
        })
        .flatten();
    let total = (!indeterminate)
        .then(|| {
            record["duration_ms"]
                .as_u64()
                .filter(|&ms| ms > 0)
                .or((duration_ms > 0).then_some(duration_ms))
        })
        .flatten();
    Some(JobProgress {
        phase,
        processed_ms,
        duration_ms: total,
        messages: record["messages"].as_u64(),
        chunks_processed: record["chunks_processed"].as_u64(),
    })
}

fn read_diagnostics(
    mut reader: impl Read,
    output: &Mutex<LiveOutput>,
    operation: HelperOperation,
    duration_ms: u64,
) {
    let mut bytes = [0; 4_096];
    loop {
        match reader.read(&mut bytes) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => break,
            Ok(count) => {
                output.lock().expect("Job output lock poisoned").push(
                    &bytes[..count],
                    operation,
                    duration_ms,
                );
            }
        }
    }
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;

    #[test]
    fn fragmented_jsonl_recovers_after_native_logs_and_oversized_lines() {
        let mut output = LiveOutput::default();
        let native = b"ggml: loading weights\nnot json\n\xff\xfe\n";
        output.push(native, HelperOperation::Transcribe, 9_000);
        let record = br#"{"format_version":1,"helper":"cliptit-asr","event":"progress","phase":"load_model","processed_ms":100}"#;
        for byte in record {
            output.push(&[*byte], HelperOperation::Transcribe, 9_000);
        }
        output.push(b"\n", HelperOperation::Transcribe, 9_000);
        let loading = output.progress.clone().unwrap();
        assert_eq!(loading.phase, JobPhase::LoadModel);
        assert_eq!((loading.processed_ms, loading.duration_ms), (None, None));
        output.push(&vec![b'x'; 100_000], HelperOperation::Transcribe, 9_000);
        assert!(output.line.is_empty());
        output.push(b"\n{\"format_version\":1,\"helper\":\"ClipTit helper\",\"event\":\"progress\",\"decoded_ms\":1234}\n", HelperOperation::Transcribe, 9_000);
        let measured = output.progress.clone().unwrap();
        assert_eq!(measured.phase, JobPhase::Transcribe);
        assert_eq!(
            (measured.processed_ms, measured.duration_ms),
            (Some(1234), Some(9_000))
        );
        assert!(output.tail.len() <= MAX_DIAGNOSTIC_BYTES);
        output.push(&vec![0xff; 40_000], HelperOperation::Transcribe, 0);
        assert!(output.diagnostics().len() <= MAX_DIAGNOSTIC_BYTES);
    }

    #[test]
    fn unrelated_or_malformed_records_cannot_set_progress() {
        for record in [
            json!({"event":"progress","processed_ms":5}),
            json!({"format_version":2,"helper":"cliptit-asr","event":"progress"}),
            json!({"format_version":1,"helper":"another tool","event":"progress"}),
            json!({"format_version":1,"helper":"cliptit-asr","event":"diagnostic","processed_ms":5}),
            json!({"format_version":1,"helper":"cliptit-asr","event":"progress","phase":"unknown"}),
            json!([1, 2]),
        ] {
            assert!(
                parse_progress(
                    &serde_json::to_vec(&record).unwrap(),
                    HelperOperation::Waveform,
                    0
                )
                .is_none()
            );
        }
        let record = json!({"format_version":1,"helper":"cliptit-asr","event":"progress","processed_ms":-1,"duration_ms":"NaN","messages":1.5});
        let progress = parse_progress(
            &serde_json::to_vec(&record).unwrap(),
            HelperOperation::Waveform,
            0,
        )
        .unwrap();
        assert_eq!(
            (
                progress.processed_ms,
                progress.duration_ms,
                progress.messages
            ),
            (None, None, None)
        );
    }

    #[test]
    fn long_jobs_keep_the_terminal_error_in_bounded_diagnostics() {
        let mut output = vec![b'.'; 100_000];
        output.extend_from_slice(b"\nmodel failed near source end\n");
        let buffer = std::sync::Mutex::new(super::LiveOutput::default());
        super::read_diagnostics(
            std::io::Cursor::new(output),
            &buffer,
            super::HelperOperation::Transcribe,
            0,
        );
        let retained = buffer.lock().unwrap().diagnostics();
        assert_eq!(retained.len(), 32 * 1_024);
        assert!(retained.ends_with("model failed near source end\n"));
    }
}

#[cfg(test)]
mod replacement_commit_tests {
    use super::*;

    fn engine() -> Engine {
        Engine::new(Project {
            duration_ms: 1_000,
            ..Project::default()
        })
    }

    fn execution(
        engine: &Engine,
        id: &str,
        operation: HelperOperation,
        discard_unsaved: bool,
    ) -> JobExecution {
        let state = engine.lock();
        let mut request = JobRequest::new(operation);
        request.discard_unsaved = discard_unsaved;
        JobExecution {
            id: id.into(),
            request,
            source_id: state.project.id.clone(),
            config: HelperConfig::default(),
            request_path: PathBuf::new(),
            artifact_path: PathBuf::from("unused-artifact.json"),
            generation: state.generation,
            duration_ms: state.project.duration_ms,
            cancel: Arc::new(AtomicBool::new(false)),
            fence: None,
        }
    }

    fn media(engine: &Engine, path: &Path) -> Artifact {
        Artifact {
            format_version: 1,
            kind: "media".into(),
            source_id: engine.snapshot().project.id,
            data: json!({"media_path":path,"duration_ms":1000,"title":"replacement"}),
            error: None,
        }
    }

    fn media_file() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("cliptit-replacement-{}.mp4", random_id().unwrap()));
        fs::write(&path, b"local media fixture").unwrap();
        path
    }

    #[test]
    fn manual_media_commit_rechecks_unsaved_work_after_preflight() {
        let engine = engine();
        engine.lock().unsaved_work_guard(false).unwrap();
        let file = media_file();
        engine
            .execute_json(json!({"command":"add_marker","start_ms":10,"end_ms":20,"label":"keep"}))
            .unwrap();
        let before = engine.snapshot().project;
        let error = engine
            .apply_artifact(media(&engine, &file), ArtifactContext::default())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(error.details.unwrap()["reason"], "unsaved_work");
        assert_eq!(engine.snapshot().project, before);
        engine
            .apply_artifact(
                media(&engine, &file),
                ArtifactContext {
                    discard_unsaved: true,
                    ..ArtifactContext::default()
                },
            )
            .unwrap();
        assert_eq!(engine.snapshot().project.title, "replacement");
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn registration_refuses_an_install_started_during_job_preparation() {
        let engine = engine();
        let job = execution(&engine, "pending", HelperOperation::Waveform, false);
        engine.lock().install_active = true;
        let error = engine.register_job(&job).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert!(engine.lock().controls.is_empty());
        assert!(engine.snapshot().jobs.is_empty());
        engine.lock().install_active = false;
    }

    #[test]
    fn registration_refuses_a_helper_changed_after_preparation() {
        let engine = engine();
        let job = execution(&engine, "old-helper", HelperOperation::Waveform, false);
        engine.lock().helper_config.python_program = "new-python".into();
        let error = engine.register_job(&job).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert!(error.message.contains("helper environment changed"));
        assert!(engine.snapshot().jobs.is_empty());
    }

    #[test]
    fn media_registration_rechecks_jobs_that_started_during_preparation() {
        let engine = engine();
        let media = execution(&engine, "media", HelperOperation::ProbeMedia, false);
        engine.lock().unsaved_work_guard(false).unwrap();
        let peer = execution(&engine, "peer", HelperOperation::Waveform, false);
        engine.register_job(&peer).unwrap();
        let error = engine.register_job(&media).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(error.details.unwrap()["active_jobs"], 1);
        assert!(!engine.lock().controls.contains_key("media"));
        assert!(!peer.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn media_completion_preserves_jobs_started_after_registration() {
        let engine = engine();
        let peer = execution(&engine, "approved", HelperOperation::Waveform, false);
        engine.register_job(&peer).unwrap();
        let media_job = execution(&engine, "media", HelperOperation::ProbeMedia, true);
        engine.register_job(&media_job).unwrap();
        let later = execution(&engine, "later", HelperOperation::Waveform, false);
        engine.register_job(&later).unwrap();
        let before = engine.snapshot().project;
        let file = media_file();
        let context = || ArtifactContext {
            generation: Some(media_job.generation),
            cancel: Some(&media_job.cancel),
            completion: Some(JobCompletion {
                id: "media",
                diagnostics: "",
                artifact_path: &media_job.artifact_path,
            }),
            discard_unsaved: true,
            ..ArtifactContext::default()
        };
        let error = engine
            .apply_artifact(media(&engine, &file), context())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(engine.snapshot().project, before);
        assert!(!peer.cancel.load(Ordering::Acquire));
        assert!(!later.cancel.load(Ordering::Acquire));
        // Once that peer finishes, only the jobs approved at registration remain.
        engine.finish_job("later", JobStatus::Succeeded, String::new(), None, None);
        engine
            .apply_artifact(media(&engine, &file), context())
            .unwrap();
        assert_eq!(engine.snapshot().project.title, "replacement");
        assert!(peer.cancel.load(Ordering::Acquire));
        assert_eq!(
            engine
                .status()
                .jobs
                .iter()
                .find(|job| job.id == "media")
                .unwrap()
                .status,
            JobStatus::Succeeded
        );
        fs::remove_file(file).unwrap();
    }
}
