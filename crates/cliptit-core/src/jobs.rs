use crate::{
    ChatMessage, ClassificationBand, CoreError, Engine, ErrorCode, MAX_PROJECT_BYTES, Project,
    Provenance, TranscriptSpan, WaveformLevel, WaveformPeak,
    model::random_id,
    persistence::{atomic_json, read_json},
    recovery::RecoveredArtifact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug)]
pub struct HelperConfig {
    pub python_program: PathBuf,
    pub script_path: PathBuf,
    pub native_asr_program: PathBuf,
    pub work_dir: PathBuf,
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
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperOperation {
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

    fn uses_native_asr(&self) -> bool {
        self.operation == HelperOperation::Transcribe
            && self
                .model_path
                .as_deref()
                .and_then(|path| Path::new(path).extension())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
    }

    fn validate(&self) -> Result<(), CoreError> {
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Job {
    pub id: String,
    pub source_id: String,
    pub operation: HelperOperation,
    pub status: JobStatus,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub diagnostics: String,
    pub error: Option<CoreError>,
    pub artifact_path: Option<String>,
}

struct JobExecution {
    id: String,
    request: JobRequest,
    source_id: String,
    config: HelperConfig,
    request_path: PathBuf,
    artifact_path: PathBuf,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

struct JobCompletion<'a> {
    id: &'a str,
    diagnostics: &'a str,
    artifact_path: &'a Path,
}

fn now_ms() -> u64 {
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

impl Engine {
    pub(crate) fn import_artifact(
        &self,
        path: PathBuf,
        discard_unsaved: bool,
    ) -> Result<Value, CoreError> {
        let artifact: Artifact = serde_json::from_value(read_json(&path, MAX_PROJECT_BYTES)?)?;
        if artifact.kind == "media" {
            self.lock().unsaved_work_guard(discard_unsaved)?;
        }
        self.apply_artifact(artifact, None, None, None)?;
        Ok(json!({"path":path,"revision":self.snapshot().revision}))
    }

    fn apply_artifact(
        &self,
        artifact: Artifact,
        generation: Option<u64>,
        cancel: Option<&AtomicBool>,
        completion: Option<JobCompletion<'_>>,
    ) -> Result<(), CoreError> {
        if artifact.format_version != 1 {
            return Err(CoreError::new(
                ErrorCode::UnsupportedVersion,
                "Unsupported helper artifact version",
            ));
        }
        if let Some(error) = artifact.error {
            return Err(helper_error(error));
        }
        let mut state = self.lock();
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Err(CoreError::new(ErrorCode::JobFailed, "Job cancelled"));
        }
        if artifact.source_id != state.project.id
            || generation.is_some_and(|generation| generation != state.generation)
        {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "The helper result belongs to a source that is no longer active",
            ));
        }
        let media = artifact.kind == "media";
        // A media result replaces the project. Unsaved edits made after the
        // job started were not covered by the start-time confirmation.
        if media
            && let Some(completion) = &completion
            && let Some(revision) = state.media_guards.get(completion.id)
            && *revision != state.project_revision
            && state.dirty()
        {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "The project changed while the media job ran. Save or discard it, then import again.",
            ));
        }
        let mut project = state.project.clone();
        match artifact.kind.as_str() {
            "media" => {
                let data: MediaData = serde_json::from_value(artifact.data)?;
                if data.duration_ms == 0 {
                    return Err(CoreError::validation(
                        "A media artifact requires a positive duration_ms",
                    ));
                }
                let path = fs::canonicalize(data.media_path)?;
                if !path.is_file() {
                    return Err(CoreError::validation(
                        "The helper media path must refer to a file",
                    ));
                }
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
            "chat" => {
                project.chat = serde_json::from_value::<ChatData>(artifact.data)?.chat;
            }
            "transcript" => {
                let data: TranscriptData = serde_json::from_value(artifact.data)?;
                project.transcript = data.spans;
                project.transcript_provenance = data.provenance;
            }
            "waveform" => {
                let data: WaveformData = serde_json::from_value(artifact.data)?;
                project.waveform = data.peaks;
                project.waveform_levels = data.levels;
                project.audio_sample_rate = data.sample_rate;
            }
            "classifications" => {
                let data: ClassificationsData = serde_json::from_value(artifact.data)?;
                project.classifications = data.bands;
                project.classifications_provenance = data.provenance;
            }
            _ => {
                return Err(CoreError::new(
                    ErrorCode::Unsupported,
                    format!("Unsupported helper artifact kind: {}", artifact.kind),
                ));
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
        } else {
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
        if state.generation != committed_generation
            || cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
        {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "The source changed or the job was cancelled before durable completion",
            ));
        }
        if let Some(completion) = &completion {
            state.controls.remove(completion.id);
            state.media_guards.remove(completion.id);
        }
        if let Some(completion) = completion
            && let Some(job) = state.jobs.iter_mut().find(|job| job.id == completion.id)
        {
            job.status = JobStatus::Succeeded;
            job.finished_at_ms = Some(now_ms());
            job.diagnostics = completion.diagnostics.into();
            job.error = None;
            job.artifact_path = Some(completion.artifact_path.to_string_lossy().into_owned());
        }
        state.revision = state.revision.wrapping_add(1);
        Ok(())
    }

    pub(crate) fn start_job(&self, mut request: JobRequest) -> Result<Value, CoreError> {
        let replaces_project = matches!(
            request.operation,
            HelperOperation::ProbeMedia | HelperOperation::DownloadVod
        );
        let (source_id, generation, duration_ms, config, project_revision) = {
            let state = self.lock();
            if state.jobs_shutdown {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The application is shutting down",
                ));
            }
            if replaces_project {
                state.unsaved_work_guard(request.discard_unsaved)?;
            }
            if request.input_path.is_none() {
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
                state.project_revision,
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
            if !config.native_asr_program.is_file() {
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
        let job_source_id = source_id.clone();
        {
            let mut state = self.lock();
            if state.jobs_shutdown {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The application is shutting down",
                ));
            }
            if state.generation != generation || state.project.id != source_id {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The active source changed before the job could start",
                ));
            }
            state.controls.insert(id.clone(), cancel.clone());
            if replaces_project {
                state.media_guards.insert(id.clone(), project_revision);
            }
            state.jobs.push(Job {
                id: id.clone(),
                source_id,
                operation: request.operation,
                status: JobStatus::Queued,
                started_at_ms: now_ms(),
                finished_at_ms: None,
                diagnostics: String::new(),
                error: None,
                artifact_path: None,
            });
            state.revision = state.revision.wrapping_add(1);
        }
        let engine = self.clone();
        let execution = JobExecution {
            id: id.clone(),
            request,
            source_id: job_source_id,
            config,
            request_path,
            artifact_path,
            generation,
            cancel,
        };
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

    fn run_helper(&self, execution: &JobExecution) -> Result<(), (CoreError, String)> {
        let JobExecution {
            id,
            request,
            source_id,
            config,
            request_path,
            artifact_path,
            generation,
            cancel,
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
            if let Some(job) = state.jobs.iter_mut().find(|job| job.id == *id) {
                job.status = JobStatus::Running;
                state.revision = state.revision.wrapping_add(1);
            }
        }
        // Drain both streams to prevent pipe backpressure. Retain bounded diagnostics only.
        let stdout = child
            .stdout
            .take()
            .map(|reader| thread::spawn(move || bounded_output(reader)));
        let stderr = child
            .stderr
            .take()
            .map(|reader| thread::spawn(move || bounded_output(reader)));
        let status = loop {
            if cancel.load(Ordering::Acquire) {
                terminate_helper(&mut child);
                break child.wait();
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
        let diagnostics = stderr
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
        let _ = stdout.and_then(|reader| reader.join().ok());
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
            Some(*generation),
            Some(cancel),
            Some(JobCompletion {
                id,
                diagnostics: &diagnostics,
                artifact_path,
            }),
        )
        .map_err(|error| (error, diagnostics.clone()))?;
        Ok(())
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
            for cancel in state.controls.values() {
                cancel.store(true, Ordering::Release);
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if self.lock().controls.is_empty() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish_job(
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

fn terminate_helper(child: &mut std::process::Child) {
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

fn bounded_output(mut reader: impl Read) -> String {
    let mut bytes = [0; 4_096];
    let mut retained = Vec::new();
    loop {
        match reader.read(&mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                // Keep recent progress and terminal failures after long jobs.
                let excess = retained
                    .len()
                    .saturating_add(count)
                    .saturating_sub(32 * 1_024);
                retained.drain(..excess);
                retained.extend_from_slice(&bytes[..count]);
            }
        }
    }
    String::from_utf8_lossy(&retained).into_owned()
}

#[cfg(test)]
mod diagnostics_tests {
    #[test]
    fn long_jobs_keep_the_terminal_error_in_bounded_diagnostics() {
        let mut output = vec![b'.'; 100_000];
        output.extend_from_slice(b"\nmodel failed near source end\n");
        let retained = super::bounded_output(std::io::Cursor::new(output));
        assert_eq!(retained.len(), 32 * 1_024);
        assert!(retained.ends_with("model failed near source end\n"));
    }
}
