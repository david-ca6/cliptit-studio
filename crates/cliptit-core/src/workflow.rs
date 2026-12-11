//! One-link source preparation.
//!
//! `prepare_source` turns a YouTube or Twitch VOD link (or a local file) into
//! playable media, replay chat, a waveform, a word-timed transcript, YAMNet
//! class bands, and chat activity data. Every stage runs through the shared
//! `start_job` lifecycle, so the API, CLI, and native UI see the same jobs,
//! progress, cancellation, and recovery behavior. This module only orders
//! the stages, checks dependencies and models before expensive work, and
//! guards every stage with the source identity and generation.

use crate::{
    ChatAnalyticsIndex, CoreError, Engine, ErrorCode, HelperOperation, JobRequest, JobStatus,
    engine::State,
    jobs::{JobFence, source_changed},
    models::{self, CatalogModel, ModelRole},
    persistence::{atomic_json, read_json},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_KEPT_PREPARATIONS: usize = 20;
const MAX_REUSE_SCAN_DIRS: usize = 1_000;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_CHECKPOINT: Duration = Duration::from_secs(5);
const ALL_STAGES: [PrepareStage; 8] = [
    PrepareStage::Preflight,
    PrepareStage::Setup,
    PrepareStage::Media,
    PrepareStage::Chat,
    PrepareStage::Waveform,
    PrepareStage::Transcript,
    PrepareStage::AudioClasses,
    PrepareStage::Graphs,
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepareStage {
    Preflight,
    Setup,
    Media,
    Chat,
    Waveform,
    Transcript,
    AudioClasses,
    Graphs,
}

impl PrepareStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preflight => "Check setup",
            Self::Setup => "Install and download",
            Self::Media => "Playable media",
            Self::Chat => "Replay chat",
            Self::Waveform => "Waveform",
            Self::Transcript => "Word-timed transcript",
            Self::AudioClasses => "YAMNet class bands",
            Self::Graphs => "Activity and unique-author graphs",
        }
    }

    fn operation(self) -> Option<HelperOperation> {
        match self {
            Self::Chat => Some(HelperOperation::DownloadChat),
            Self::Waveform => Some(HelperOperation::Waveform),
            Self::Transcript => Some(HelperOperation::Transcribe),
            Self::AudioClasses => Some(HelperOperation::Classify),
            _ => None,
        }
    }

    fn artifact_kind(self) -> &'static str {
        match self {
            Self::Media => "media",
            Self::Chat => "chat",
            Self::Waveform => "waveform",
            Self::Transcript => "transcript",
            Self::AudioClasses => "classifications",
            _ => "",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    Pending,
    Running,
    Succeeded,
    /// A completed earlier result for the same source, media, and model.
    Reused,
    /// Completed, but the result is empty or limited. The message says why.
    Warning,
    /// Not run, because a dependency or model was missing and the caller
    /// chose `allow_partial`.
    Skipped,
    /// The stage does not apply to this source, such as chat for a local file.
    NotApplicable,
    Failed,
    Cancelled,
}

impl StageStatus {
    fn done(self) -> bool {
        matches!(self, Self::Succeeded | Self::Reused | Self::NotApplicable)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreparationStatus {
    Running,
    /// Stopped before expensive work. `setup` lists what is missing.
    NeedsSetup,
    Succeeded,
    /// Media is ready, but at least one later stage failed or was skipped.
    Partial,
    Failed,
    Cancelled,
    /// The active source changed while the preparation ran.
    Stale,
}

impl PreparationStatus {
    pub fn finished(self) -> bool {
        self != Self::Running
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreparationStageState {
    pub stage: PrepareStage,
    pub status: StageStatus,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub reused_artifact: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub error: Option<CoreError>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct DownloadState {
    pub model_id: String,
    pub bytes: u64,
    pub total_bytes: u64,
}

fn yes() -> bool {
    true
}

/// Caller choices. Consent flags are never implied.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareOptions {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub input_path: Option<String>,
    /// "auto" or a catalog ASR model. Family aware: Parakeet never maps to Cohere.
    #[serde(default)]
    pub asr_model: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    /// Consent to download missing catalog model weights.
    #[serde(default)]
    pub allow_model_download: bool,
    /// Consent to install missing dependency groups.
    #[serde(default)]
    pub install_dependencies: bool,
    /// Run the stages that are ready and skip the others.
    #[serde(default)]
    pub allow_partial: bool,
    /// Reuse completed results for the same source, media, and model.
    #[serde(default = "yes")]
    pub reuse_results: bool,
    #[serde(default, skip_serializing)]
    pub discard_unsaved: bool,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        Self {
            url: None,
            input_path: None,
            asr_model: None,
            language: None,
            allow_model_download: false,
            install_dependencies: false,
            allow_partial: false,
            reuse_results: true,
            discard_unsaved: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Preparation {
    pub id: String,
    pub options: PrepareOptions,
    pub status: PreparationStatus,
    pub stages: Vec<PreparationStageState>,
    /// What the preflight found missing: dependency groups, models with
    /// sizes and licenses, and blockers that cannot be installed here.
    #[serde(default)]
    pub setup: Option<Value>,
    /// Local models the transcript and class stages use.
    #[serde(default)]
    pub models: Value,
    #[serde(default)]
    pub download: Option<DownloadState>,
    /// Model downloads the user agreed to from a listed setup plan. None
    /// means the caller's consent was not tied to a list.
    #[serde(default)]
    pub approved_downloads: Option<Vec<String>>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub generation: Option<u64>,
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub summary: Option<Value>,
}

impl Preparation {
    pub fn stage(&self, stage: PrepareStage) -> Option<&PreparationStageState> {
        self.stages.iter().find(|state| state.stage == stage)
    }
    fn stage_mut(&mut self, stage: PrepareStage) -> &mut PreparationStageState {
        self.stages
            .iter_mut()
            .find(|state| state.stage == stage)
            .expect("Every preparation has all stages")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn cancelled() -> CoreError {
    CoreError::new(ErrorCode::JobFailed, "Preparation cancelled")
}

/// A source the stages must still target.
#[derive(Clone, Debug)]
struct SourceGuard {
    source_id: String,
    generation: u64,
    media_path: String,
    duration_ms: u64,
}

impl SourceGuard {
    fn fence(&self) -> JobFence {
        JobFence::Source {
            source_id: self.source_id.clone(),
            generation: self.generation,
        }
    }
}

/// The project a preparation may replace, captured when the user started or
/// retried it. Consent to discard covers this source, generation, and
/// project revision, and the jobs running then. A later edit, a source
/// replacement (even with the same id), or a new job is not covered.
#[derive(Clone, Debug)]
pub(crate) struct SourceAuthorization {
    pub source_id: String,
    pub generation: u64,
    pub project_revision: u64,
    pub approved_jobs: HashSet<String>,
}

impl SourceAuthorization {
    fn capture(state: &State) -> Self {
        Self {
            source_id: state.project.id.clone(),
            generation: state.generation,
            project_revision: state.project_revision,
            approved_jobs: state.controls.keys().cloned().collect(),
        }
    }

    /// Call with the state lock held, in the same critical section that
    /// registers the job or replaces the project.
    pub(crate) fn check(&self, state: &State) -> Result<(), CoreError> {
        if state.project.id != self.source_id || state.generation != self.generation {
            return Err(source_changed(
                "The active source changed after this preparation started. Start a new preparation.",
            ));
        }
        let reason = if state.project_revision != self.project_revision {
            "The project was edited after this preparation started. Save or discard the edits, then retry."
        } else if state
            .controls
            .keys()
            .any(|id| !self.approved_jobs.contains(id))
        {
            "Another job started after this preparation started. Let it finish or cancel it, then retry."
        } else {
            return Ok(());
        };
        Err(CoreError::new(ErrorCode::Conflict, reason))
    }
}

/// How a preparation worker begins.
enum Start {
    /// Replace the authorized project with the new media.
    Replace(SourceAuthorization),
    /// Continue on the exact source and generation the media stage made.
    Resume(SourceGuard),
    /// Check setup for the current choices and stop with the plan.
    Plan,
}

/// Own analysis workers until they have all reached a terminal state.
/// Early cancellation or a source error must also cancel and drain them.
struct AnalysisJobs<'a> {
    engine: &'a Engine,
    ids: Vec<String>,
}

impl Drop for AnalysisJobs<'_> {
    fn drop(&mut self) {
        if self.ids.is_empty() {
            return;
        }
        for id in &self.ids {
            let _ = self.engine.cancel_job(id);
        }
        self.engine.wait_for_jobs(&self.ids, &AtomicBool::new(true));
    }
}

/// Dependency feature, installable group, and the stage that needs it.
#[derive(Clone, Debug, Default)]
struct Needs {
    /// feature -> missing items, for stages that will run.
    features: BTreeMap<String, Vec<String>>,
    groups: Vec<&'static str>,
    blockers: Vec<String>,
    downloads: Vec<CatalogModel>,
    /// Stages that cannot run without the missing items.
    blocked_stages: BTreeMap<PrepareStage, String>,
}

impl Needs {
    fn is_empty(&self) -> bool {
        self.features.is_empty() && self.blockers.is_empty() && self.downloads.is_empty()
    }
    fn report(&self) -> Value {
        let download_bytes: u64 = self.downloads.iter().map(|model| model.bytes).sum();
        json!({
            "ready": self.is_empty(),
            "dependency_groups": self.groups,
            "missing_features": self.features,
            "blockers": self.blockers,
            "model_downloads": self.downloads,
            "download_bytes": download_bytes,
            "blocked_stages": self.blocked_stages.iter().map(|(stage, reason)| json!({
                "stage": stage, "label": stage.label(), "reason": reason,
            })).collect::<Vec<_>>(),
            "consent": {
                "install_dependencies": !self.groups.is_empty(),
                "allow_model_download": !self.downloads.is_empty(),
            },
        })
    }
}

/// Map a missing doctor item to the dependency group that installs it.
fn install_group(item: &str) -> Option<&'static str> {
    match item {
        "ffmpeg" | "ffprobe" => Some("tools"),
        "yt_dlp" | "chat_downloader" => Some("downloads"),
        "tensorflow" | "tensorflow_hub" | "numpy" | "pkg_resources" => Some("yamnet"),
        _ => None,
    }
}

impl Engine {
    /// Start a preparation. Returns its id at once; the work runs on a worker.
    pub(crate) fn prepare_source(&self, mut options: PrepareOptions) -> Result<Value, CoreError> {
        options.url = options.url.map(|url| url.trim().to_string());
        validate_input(&options)?;
        if let Some(model) = &options.asr_model {
            models::asr_candidates(Some(model))?;
        }
        let id = crate::model::random_id()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let authorization = {
            let mut state = self.lock();
            if state.jobs_shutdown {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The application is shutting down",
                ));
            }
            if state
                .preparations
                .iter()
                .any(|preparation| !preparation.status.finished())
            {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "A source preparation is already running. Cancel it or wait for it to finish.",
                ));
            }
            // The new media replaces the project. Ask before any work starts,
            // and bind that answer to the project as it is now.
            state.unsaved_work_guard(options.discard_unsaved)?;
            let authorization = SourceAuthorization::capture(&state);
            let stages = ALL_STAGES
                .into_iter()
                .map(|stage| PreparationStageState {
                    stage,
                    status: StageStatus::Pending,
                    job_id: None,
                    reused_artifact: None,
                    message: String::new(),
                    error: None,
                })
                .collect();
            state.preparations.push(Preparation {
                id: id.clone(),
                options,
                status: PreparationStatus::Running,
                stages,
                setup: None,
                models: Value::Null,
                download: None,
                approved_downloads: None,
                source_id: None,
                generation: None,
                started_at_ms: now_ms(),
                finished_at_ms: None,
                message: "Checking dependencies and models".into(),
                summary: None,
            });
            let excess = state
                .preparations
                .len()
                .saturating_sub(MAX_KEPT_PREPARATIONS);
            state.preparations.drain(..excess);
            state
                .preparation_controls
                .insert(id.clone(), cancel.clone());
            state.revision = state.revision.wrapping_add(1);
            authorization
        };
        self.spawn_preparation(id.clone(), cancel, Start::Replace(authorization));
        Ok(json!({"preparation_id": id}))
    }

    /// Run the remaining stages of a finished preparation. A preparation whose
    /// media is ready resumes on the same source only; otherwise it restarts.
    /// `plan_only` checks setup for the new choices and stops with the plan.
    pub(crate) fn retry_preparation(
        &self,
        id: &str,
        consent: PrepareOptions,
        plan_only: bool,
    ) -> Result<Value, CoreError> {
        if let Some(model) = &consent.asr_model {
            models::asr_candidates(Some(model))?;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let start = {
            let mut state = self.lock();
            if state.jobs_shutdown {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The application is shutting down",
                ));
            }
            if state
                .preparations
                .iter()
                .any(|preparation| !preparation.status.finished())
            {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "A source preparation is already running",
                ));
            }
            let dirty_guard = state.unsaved_work_guard(consent.discard_unsaved);
            // Bound to the project as it is now, under the same lock.
            let authorization = SourceAuthorization::capture(&state);
            let current = (
                state.project.id.clone(),
                state.generation,
                state.project.media_path.clone(),
                state.project.duration_ms,
            );
            let preparation = state
                .preparations
                .iter_mut()
                .find(|preparation| preparation.id == id)
                .ok_or_else(|| {
                    CoreError::new(
                        ErrorCode::NotFound,
                        format!(
                            "No preparation found: {id}. Preparations live only in the process that started them; run prepare_source again with the same link to reuse completed results."
                        ),
                    )
                })?;
            let media_ready = preparation
                .stage(PrepareStage::Media)
                .is_some_and(|stage| stage.status.done());
            let resume = match (media_ready, &current) {
                (true, (source_id, generation, Some(media_path), duration_ms))
                    if preparation.source_id.as_deref() == Some(source_id.as_str())
                        && preparation.generation == Some(*generation)
                        && *duration_ms > 0 =>
                {
                    Some(SourceGuard {
                        source_id: source_id.clone(),
                        generation: *generation,
                        media_path: media_path.clone(),
                        duration_ms: *duration_ms,
                    })
                }
                _ => None,
            };
            if media_ready && resume.is_none() {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The active source changed since this preparation. Start a new preparation for that link.",
                ));
            }
            if resume.is_none() && !plan_only {
                dirty_guard?;
            }
            let listed: Option<Vec<String>> = preparation.setup.as_ref().map(|setup| {
                setup["model_downloads"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|model| model["id"].as_str().map(String::from))
                    .collect()
            });
            let options = &mut preparation.options;
            // A new model choice withdraws download consent given for the old plan.
            let model_changed =
                consent.asr_model.is_some() && consent.asr_model != options.asr_model;
            if model_changed {
                options.asr_model = consent.asr_model.clone();
                options.allow_model_download = false;
                preparation.approved_downloads = None;
            }
            // Each retry grants only its own permissions. A partial retry
            // must never repeat installs/downloads approved by an earlier run.
            options.allow_model_download = !plan_only && consent.allow_model_download;
            options.install_dependencies = !plan_only && consent.install_dependencies;
            options.allow_partial = !plan_only && consent.allow_partial;
            preparation.approved_downloads =
                options.allow_model_download.then_some(listed).flatten();
            options.discard_unsaved = consent.discard_unsaved;
            for stage in &mut preparation.stages {
                if !((stage.status.done()
                    && !(model_changed && stage.stage == PrepareStage::Transcript))
                    || (resume.is_some() && stage.stage == PrepareStage::Media))
                {
                    stage.status = StageStatus::Pending;
                    stage.error = None;
                    stage.message.clear();
                    stage.job_id = None;
                    stage.reused_artifact = None;
                }
            }
            preparation.status = PreparationStatus::Running;
            preparation.setup = None;
            preparation.finished_at_ms = None;
            preparation.summary = None;
            preparation.message = if plan_only {
                "Checking setup for the new choices".into()
            } else {
                "Retrying the remaining stages".into()
            };
            state.preparation_controls.insert(id.into(), cancel.clone());
            state.revision = state.revision.wrapping_add(1);
            match (plan_only, resume) {
                (true, _) => Start::Plan,
                (false, Some(guard)) => Start::Resume(guard),
                (false, None) => Start::Replace(authorization),
            }
        };
        let resumed = matches!(start, Start::Resume(_));
        self.spawn_preparation(id.into(), cancel, start);
        Ok(json!({"preparation_id": id, "resumed": resumed, "plan_only": plan_only}))
    }

    pub(crate) fn cancel_preparation(&self, id: &str) -> Result<Value, CoreError> {
        let state = self.lock();
        let cancel = state.preparation_controls.get(id).ok_or_else(|| {
            CoreError::new(ErrorCode::NotFound, format!("No running preparation: {id}"))
        })?;
        cancel.store(true, Ordering::Release);
        Ok(json!({"preparation_id": id, "cancellation_requested": true}))
    }

    /// Check dependencies and models without starting work or downloading.
    pub(crate) fn plan_preparation(&self, options: &PrepareOptions) -> Result<Value, CoreError> {
        validate_input(options)?;
        let cancel = AtomicBool::new(false);
        let (needs, resolved) = self.preflight(options, &ALL_STAGES, &cancel)?;
        Ok(json!({
            "ready": needs.is_empty(),
            "setup": needs.report(),
            "models": resolved,
        }))
    }

    fn spawn_preparation(&self, id: String, cancel: Arc<AtomicBool>, start: Start) {
        let engine = self.clone();
        let worker_id = id.clone();
        let worker_cancel = cancel.clone();
        let spawned = thread::Builder::new()
            .name(format!("cliptit-prepare-{id}"))
            .spawn(move || {
                let outcome = engine.run_preparation(&worker_id, &worker_cancel, start);
                engine.finish_preparation(&worker_id, &worker_cancel, outcome);
            });
        if let Err(error) = spawned {
            self.finish_preparation(&id, &cancel, Err(error.into()));
        }
    }

    /// Change a preparation and write its record durably.
    fn update_preparation(&self, id: &str, change: impl FnOnce(&mut Preparation)) {
        self.change_preparation(id, change, true);
    }

    /// Change a preparation in memory, and on disk only when `persist`.
    fn change_preparation(&self, id: &str, change: impl FnOnce(&mut Preparation), persist: bool) {
        let record = {
            let mut state = self.lock();
            let Some(preparation) = state
                .preparations
                .iter_mut()
                .find(|preparation| preparation.id == id)
            else {
                return;
            };
            change(preparation);
            state.revision = state.revision.wrapping_add(1);
            if !persist {
                return;
            }
            let record = state
                .preparations
                .iter()
                .find(|preparation| preparation.id == id)
                .cloned();
            (record, state.helper_config.work_dir.clone())
        };
        if let (Some(record), work_dir) = record {
            persist_record(&work_dir, &record);
        }
    }

    fn set_stage(
        &self,
        id: &str,
        stage: PrepareStage,
        status: StageStatus,
        message: impl Into<String>,
    ) {
        let message = message.into();
        self.update_preparation(id, |preparation| {
            let state = preparation.stage_mut(stage);
            state.status = status;
            state.message = message;
        });
    }

    fn fail_stage(&self, id: &str, stage: PrepareStage, status: StageStatus, error: CoreError) {
        self.update_preparation(id, |preparation| {
            let state = preparation.stage_mut(stage);
            state.status = status;
            state.message = error.message.clone();
            state.error = Some(error);
        });
    }

    fn stopped(&self, cancel: &AtomicBool) -> bool {
        cancel.load(Ordering::Acquire) || self.lock().jobs_shutdown
    }

    /// Return the dependency and model needs for the stages still to run.
    fn preflight(
        &self,
        options: &PrepareOptions,
        pending: &[PrepareStage],
        cancel: &AtomicBool,
    ) -> Result<(Needs, Value), CoreError> {
        let (model_config, work_dir) = {
            let state = self.lock();
            (
                state.model_config.clone(),
                state.helper_config.work_dir.clone(),
            )
        };
        let mut needs = Needs::default();
        let mut wanted: Vec<(PrepareStage, &'static str)> = Vec::new();
        if pending.contains(&PrepareStage::Media) {
            let media_reusable = options.reuse_results
                && options.url.as_deref().is_some_and(|url| {
                    !find_reusable(&work_dir, PrepareStage::Media, &Want::url(url)).is_empty()
                });
            if !media_reusable {
                wanted.push((
                    PrepareStage::Media,
                    if options.url.is_some() {
                        "vod_download"
                    } else {
                        "local_media"
                    },
                ));
            }
        }
        if options.url.is_some() {
            wanted.push((PrepareStage::Chat, "replay_chat"));
        }
        wanted.push((PrepareStage::Waveform, "waveform"));
        wanted.push((PrepareStage::Transcript, "native_transcription"));
        wanted.push((PrepareStage::AudioClasses, "yamnet"));
        wanted.retain(|(stage, _)| pending.contains(stage));
        let report = match self.check_setup_cancellable(cancel) {
            Ok(report) => Some(report),
            Err(error) if self.stopped(cancel) => return Err(error),
            Err(error) => {
                needs.groups.push("python");
                needs
                    .features
                    .insert("python".into(), vec![error.message.clone()]);
                for (stage, _) in &wanted {
                    if *stage != PrepareStage::Transcript {
                        needs.blocked_stages.insert(*stage, error.message.clone());
                    }
                }
                None
            }
        };
        if let Some(report) = &report {
            for (stage, feature) in &wanted {
                let entry = &report["features"][*feature];
                if entry["ready"].as_bool() == Some(true) {
                    continue;
                }
                let missing: Vec<String> = entry["missing"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_else(|| vec![format!("{feature} is not reported")]);
                for item in &missing {
                    match install_group(item) {
                        Some(group) if !needs.groups.contains(&group) => needs.groups.push(group),
                        Some(_) => {}
                        None if item == "native_asr" => needs.blockers.push(
                            "The native cliptit-asr helper is not installed next to CliptIt Studio. Build it with cargo build -p cliptit-asr or set CLIPTIT_ASR.".into(),
                        ),
                        None => needs
                            .blockers
                            .push(format!("{item} is missing and cannot be installed here")),
                    }
                }
                needs
                    .blocked_stages
                    .insert(*stage, format!("Missing {}", missing.join(", ")));
                needs.features.insert((*feature).into(), missing);
            }
        }
        needs.blockers.dedup();
        let asr = models::resolve(&model_config, ModelRole::Asr, options.asr_model.as_deref())?;
        let yamnet = models::resolve(&model_config, ModelRole::AudioClasses, None)?;
        for (stage, resolution) in [
            (PrepareStage::Transcript, &asr),
            (PrepareStage::AudioClasses, &yamnet),
        ] {
            if resolution.model.is_none() && pending.contains(&stage) {
                if resolution.downloads.is_empty() {
                    needs.blockers.push(format!(
                        "No local {} model is available. Select a local model file.",
                        resolution.role.as_str()
                    ));
                }
                needs.downloads.extend(resolution.downloads.iter().copied());
                needs
                    .blocked_stages
                    .entry(stage)
                    .or_insert_with(|| "The model is not installed".into());
            }
        }
        Ok((
            needs,
            json!({"asr": asr.model, "audio_classes": yamnet.model}),
        ))
    }

    fn run_preparation(
        &self,
        id: &str,
        cancel: &AtomicBool,
        start: Start,
    ) -> Result<PreparationStatus, CoreError> {
        let (options, approved_downloads) = self
            .lock()
            .preparations
            .iter()
            .find(|preparation| preparation.id == id)
            .map(|preparation| {
                (
                    preparation.options.clone(),
                    preparation.approved_downloads.clone(),
                )
            })
            .ok_or_else(|| CoreError::new(ErrorCode::NotFound, "Preparation disappeared"))?;
        let (mut guard, authorization, plan_only) = match start {
            Start::Replace(authorization) => (None, Some(authorization), false),
            Start::Resume(guard) => (Some(guard), None, false),
            Start::Plan => (None, None, true),
        };
        // Download consent covers only the models the user saw listed.
        let approved = |model: &CatalogModel| {
            options.allow_model_download
                && approved_downloads
                    .as_ref()
                    .is_none_or(|ids| ids.iter().any(|id| id == model.id))
        };
        let pending: Vec<PrepareStage> = self
            .lock()
            .preparations
            .iter()
            .find(|preparation| preparation.id == id)
            .map(|preparation| {
                preparation
                    .stages
                    .iter()
                    .filter(|stage| !stage.status.done())
                    .map(|stage| stage.stage)
                    .collect()
            })
            .unwrap_or_default();
        // Preflight: dependency and model checks only. No source work yet.
        self.set_stage(
            id,
            PrepareStage::Preflight,
            StageStatus::Running,
            "Checking dependencies and models",
        );
        let (mut needs, mut resolved) = self.preflight(&options, &pending, cancel)?;
        let consented = (needs.groups.is_empty() || options.install_dependencies)
            && needs.downloads.iter().all(approved);
        if plan_only
            || (!needs.is_empty()
                && !(consented && needs.blockers.is_empty())
                && !options.allow_partial)
        {
            let report = needs.report();
            let ready = needs.is_empty();
            self.update_preparation(id, |preparation| {
                preparation.setup = Some(report);
                preparation.models = resolved;
                let state = preparation.stage_mut(PrepareStage::Preflight);
                if ready {
                    state.status = StageStatus::Succeeded;
                    state.message = "Dependencies and models are ready".into();
                } else {
                    state.status = StageStatus::Warning;
                    state.message = "Setup is required before preparation can start".into();
                }
            });
            return Ok(PreparationStatus::NeedsSetup);
        }
        self.check_authorization(authorization.as_ref())?;
        self.update_preparation(id, |preparation| {
            preparation.models = resolved.clone();
            preparation.setup = (!needs.is_empty()).then(|| needs.report());
            let state = preparation.stage_mut(PrepareStage::Preflight);
            state.status = StageStatus::Succeeded;
            state.message = if needs.is_empty() {
                "Dependencies and models are ready".into()
            } else {
                "Some items are missing".into()
            };
        });
        // Setup: only consented installs and listed, approved downloads.
        let install = options.install_dependencies && !needs.groups.is_empty();
        let downloads: Vec<CatalogModel> = needs
            .downloads
            .iter()
            .filter(|model| approved(model))
            .copied()
            .collect();
        let download = !downloads.is_empty();
        if install || download {
            self.set_stage(
                id,
                PrepareStage::Setup,
                StageStatus::Running,
                "Installing and downloading",
            );
            let mut problems = Vec::new();
            if install {
                for group in needs.groups.clone() {
                    if self.stopped(cancel) {
                        return Err(cancelled());
                    }
                    self.set_stage(
                        id,
                        PrepareStage::Setup,
                        StageStatus::Running,
                        format!("Installing the {group} dependency group"),
                    );
                    let outcome = self.install_dependencies_cancellable(group, cancel);
                    if self.stopped(cancel) {
                        return Err(cancelled());
                    }
                    match outcome {
                        // An Ok report can still list manual steps or a failed
                        // check. Keep them; the fresh preflight below decides.
                        Ok(report) => problems.extend(install_problems(group, &report)),
                        Err(error) => problems.push(format!("{group}: {}", error.message)),
                    }
                }
            }
            if download {
                for model in downloads {
                    if self.stopped(cancel) {
                        return Err(cancelled());
                    }
                    self.set_stage(
                        id,
                        PrepareStage::Setup,
                        StageStatus::Running,
                        format!(
                            "Downloading {} ({} MB)",
                            model.name,
                            model.bytes / 1_000_000
                        ),
                    );
                    if let Err(error) = self.download_model(id, &model, cancel) {
                        if self.stopped(cancel) {
                            return Err(cancelled());
                        }
                        problems.push(format!("{}: {}", model.id, error.message));
                    }
                }
            }
            // Read actual feature readiness again. An install summary is not proof.
            let (after, after_models) = self.preflight(&options, &pending, cancel)?;
            needs = after;
            resolved = after_models;
            let ready = needs.is_empty();
            self.update_preparation(id, |preparation| {
                preparation.download = None;
                preparation.models = resolved.clone();
                preparation.setup = (!ready).then(|| needs.report());
                let state = preparation.stage_mut(PrepareStage::Setup);
                state.status = if ready {
                    StageStatus::Succeeded
                } else {
                    StageStatus::Failed
                };
                state.message = if ready {
                    "Setup is complete".into()
                } else if problems.is_empty() {
                    "Some items are still missing after setup".into()
                } else {
                    problems.join("; ")
                };
            });
            if !ready && !options.allow_partial {
                return Ok(PreparationStatus::NeedsSetup);
            }
        } else {
            self.set_stage(
                id,
                PrepareStage::Setup,
                if needs.is_empty() {
                    StageStatus::Succeeded
                } else {
                    StageStatus::Skipped
                },
                if needs.is_empty() {
                    "Nothing to install"
                } else {
                    "Setup was not authorized; unavailable stages are skipped"
                },
            );
        }
        self.check_authorization(authorization.as_ref())?;
        // Media replaces the project; everything later targets that source.
        if let Some(authorization) = &authorization {
            if let Some(reason) = needs.blocked_stages.get(&PrepareStage::Media) {
                self.fail_stage(
                    id,
                    PrepareStage::Media,
                    StageStatus::Failed,
                    CoreError::new(ErrorCode::NotFound, reason.clone()),
                );
                return Ok(PreparationStatus::Failed);
            }
            guard = Some(self.prepare_media(id, &options, authorization, cancel)?);
        }
        let guard = guard.ok_or_else(|| {
            CoreError::new(ErrorCode::Conflict, "No prepared source to continue on")
        })?;
        self.update_preparation(id, |preparation| {
            preparation.source_id = Some(guard.source_id.clone());
            preparation.generation = Some(guard.generation);
            preparation.message = "Preparing chat and analysis".into();
        });
        self.prepare_analysis(id, &options, &guard, &needs, &resolved, cancel)?;
        self.prepare_graphs(id, &guard)?;
        let preparation = self
            .lock()
            .preparations
            .iter()
            .find(|preparation| preparation.id == id)
            .cloned()
            .ok_or_else(|| CoreError::new(ErrorCode::NotFound, "Preparation disappeared"))?;
        let complete = preparation.stages.iter().all(|stage| {
            stage.status.done()
                || (stage.stage == PrepareStage::Setup && stage.status != StageStatus::Failed)
        });
        Ok(if complete {
            PreparationStatus::Succeeded
        } else {
            PreparationStatus::Partial
        })
    }

    fn download_model(
        &self,
        id: &str,
        model: &CatalogModel,
        cancel: &AtomicBool,
    ) -> Result<(), CoreError> {
        let (model_config, helpers) = {
            let state = self.lock();
            (state.model_config.clone(), state.helper_config.clone())
        };
        let mut last = 0_u64;
        let mut checkpoint: Option<Instant> = None;
        let mut progress = |bytes: u64| {
            if bytes == last {
                return;
            }
            last = bytes;
            // Progress is live in memory. The record on disk is a bounded
            // checkpoint; the final setup transition is written durably.
            let persist = checkpoint.is_none_or(|at| at.elapsed() >= PROGRESS_CHECKPOINT);
            if persist {
                checkpoint = Some(Instant::now());
            }
            self.change_preparation(
                id,
                |preparation| {
                    preparation.download = Some(DownloadState {
                        model_id: model.id.into(),
                        bytes,
                        total_bytes: model.bytes,
                    });
                },
                persist,
            );
        };
        let stopped = || self.stopped(cancel);
        models::provision(&model_config, &helpers, model, &stopped, &mut progress).map(|_| ())
    }

    /// The active source, only when it is exactly this source and
    /// generation and it has media.
    fn guard_for(&self, source_id: &str, generation: u64) -> Option<SourceGuard> {
        let state = self.lock();
        if state.project.id != source_id || state.generation != generation {
            return None;
        }
        let media_path = state.project.media_path.clone()?;
        (state.project.duration_ms > 0).then(|| SourceGuard {
            source_id: state.project.id.clone(),
            generation: state.generation,
            media_path,
            duration_ms: state.project.duration_ms,
        })
    }

    /// Stop before more work when the authorized project changed.
    fn check_authorization(
        &self,
        authorization: Option<&SourceAuthorization>,
    ) -> Result<(), CoreError> {
        match authorization {
            Some(authorization) => authorization.check(&self.lock()),
            None => Ok(()),
        }
    }

    fn guard_holds(&self, guard: &SourceGuard) -> bool {
        let state = self.lock();
        state.project.id == guard.source_id && state.generation == guard.generation
    }

    fn prepare_media(
        &self,
        id: &str,
        options: &PrepareOptions,
        authorization: &SourceAuthorization,
        cancel: &AtomicBool,
    ) -> Result<SourceGuard, CoreError> {
        let fence = JobFence::Replace(authorization.clone());
        let stale = || source_changed("Another source became active before preparation continued");
        let work_dir = self.lock().helper_config.work_dir.clone();
        let want = match (&options.url, &options.input_path) {
            (Some(url), _) => Want::url(url),
            (None, Some(path)) => Want::input(path),
            (None, None) => unreachable!("validate_input requires a source"),
        };
        if options.reuse_results {
            for artifact in find_reusable(&work_dir, PrepareStage::Media, &want) {
                if self.stopped(cancel) {
                    return Err(cancelled());
                }
                match self.apply_reused_artifact(
                    &artifact,
                    "media",
                    &fence,
                    options.discard_unsaved,
                    cancel,
                ) {
                    Ok(applied) => {
                        let guard = self
                            .guard_for(&applied.source_id, applied.generation)
                            .ok_or_else(stale)?;
                        self.update_preparation(id, |preparation| {
                            let state = preparation.stage_mut(PrepareStage::Media);
                            state.status = StageStatus::Reused;
                            state.reused_artifact = Some(artifact.to_string_lossy().into_owned());
                            state.message =
                                "Reused the media downloaded earlier for this link".into();
                        });
                        return Ok(guard);
                    }
                    Err(_) if self.stopped(cancel) => return Err(cancelled()),
                    // The project changed after consent: never fall through to a download.
                    Err(error) if error.code == ErrorCode::Conflict => {
                        self.fail_stage(
                            id,
                            PrepareStage::Media,
                            StageStatus::Failed,
                            error.clone(),
                        );
                        return Err(error);
                    }
                    Err(_) => {}
                }
            }
        }
        let mut request = JobRequest::new(if options.url.is_some() {
            HelperOperation::DownloadVod
        } else {
            HelperOperation::ProbeMedia
        });
        request.url = options.url.clone();
        request.input_path = options.input_path.clone();
        request.discard_unsaved = options.discard_unsaved;
        self.set_stage(id, PrepareStage::Media, StageStatus::Running, "Starting");
        let job_id = match self.start_job_fenced(request, Some(fence)) {
            Ok(value) => value["job_id"].as_str().unwrap_or_default().to_string(),
            Err(error) => {
                self.fail_stage(id, PrepareStage::Media, StageStatus::Failed, error.clone());
                return Err(error);
            }
        };
        self.update_preparation(id, |preparation| {
            preparation.stage_mut(PrepareStage::Media).job_id = Some(job_id.clone());
        });
        let statuses = self.wait_for_jobs(std::slice::from_ref(&job_id), cancel);
        let job = self
            .lock()
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .cloned();
        match (statuses.first().copied(), job) {
            (Some(JobStatus::Succeeded), Some(job)) => {
                // The source this job created must still be the active project.
                let guard = job
                    .result_source
                    .as_ref()
                    .and_then(|(source_id, generation)| self.guard_for(source_id, *generation));
                match guard {
                    Some(guard) => {
                        self.set_stage(id, PrepareStage::Media, StageStatus::Succeeded, "Ready");
                        Ok(guard)
                    }
                    None => {
                        let error = stale();
                        self.fail_stage(
                            id,
                            PrepareStage::Media,
                            StageStatus::Failed,
                            error.clone(),
                        );
                        Err(error)
                    }
                }
            }
            (status, job) => {
                let error = job.and_then(|job| job.error).unwrap_or_else(|| {
                    CoreError::new(
                        ErrorCode::JobFailed,
                        format!("Media job ended as {status:?}"),
                    )
                });
                let stage_status = if status == Some(JobStatus::Cancelled) {
                    StageStatus::Cancelled
                } else {
                    StageStatus::Failed
                };
                self.fail_stage(id, PrepareStage::Media, stage_status, error.clone());
                Err(error)
            }
        }
    }

    fn prepare_analysis(
        &self,
        id: &str,
        options: &PrepareOptions,
        guard: &SourceGuard,
        needs: &Needs,
        resolved: &Value,
        cancel: &AtomicBool,
    ) -> Result<(), CoreError> {
        let work_dir = self.lock().helper_config.work_dir.clone();
        let pending: Vec<PrepareStage> = {
            let state = self.lock();
            state
                .preparations
                .iter()
                .find(|preparation| preparation.id == id)
                .map(|preparation| {
                    preparation
                        .stages
                        .iter()
                        .filter(|stage| stage.stage.operation().is_some() && !stage.status.done())
                        .map(|stage| stage.stage)
                        .collect()
                })
                .unwrap_or_default()
        };
        let asr_path = resolved["asr"]["path"].as_str().map(String::from);
        let asr_family = resolved["asr"]["family"].as_str().map(String::from);
        let yamnet_path = resolved["audio_classes"]["path"].as_str().map(String::from);
        let mut running: Vec<(PrepareStage, String)> = Vec::new();
        let mut owned_jobs = AnalysisJobs {
            engine: self,
            ids: Vec::new(),
        };
        for stage in pending {
            if self.stopped(cancel) {
                break;
            }
            if !self.guard_holds(guard) {
                return Err(source_changed(
                    "The active source changed during preparation",
                ));
            }
            if stage == PrepareStage::Chat && options.url.is_none() {
                self.set_stage(
                    id,
                    stage,
                    StageStatus::NotApplicable,
                    "Local files have no replay chat",
                );
                continue;
            }
            if let Some(reason) = needs.blocked_stages.get(&stage) {
                self.set_stage(id, stage, StageStatus::Skipped, reason.clone());
                continue;
            }
            let mut not_reused: Option<String> = None;
            let mut request = JobRequest::new(stage.operation().expect("Analysis stage"));
            request.input_path = Some(guard.media_path.clone());
            match stage {
                PrepareStage::Chat => request.url = options.url.clone(),
                PrepareStage::Transcript => {
                    request.model_path = asr_path.clone();
                    request.model = asr_family.clone();
                    request.language = options.language.clone();
                }
                PrepareStage::AudioClasses => request.model_path = yamnet_path.clone(),
                _ => {}
            }
            if options.reuse_results {
                let want = Want::analysis(guard, &request);
                let mut reused = false;
                for artifact in find_reusable(&work_dir, stage, &want) {
                    // Never fall through to a new job after a cancel or a
                    // source change.
                    if self.stopped(cancel) {
                        return Err(cancelled());
                    }
                    if !self.guard_holds(guard) {
                        return Err(source_changed(
                            "The active source changed during preparation",
                        ));
                    }
                    match self
                        .apply_reused_artifact(
                            &artifact,
                            stage.artifact_kind(),
                            &guard.fence(),
                            false,
                            cancel,
                        )
                        .map(|applied| applied.chat)
                    {
                        Ok(chat) if chat.as_ref().is_none_or(|chat| chat.message_count > 0) => {
                            self.update_preparation(id, |preparation| {
                                let state = preparation.stage_mut(stage);
                                state.status = StageStatus::Reused;
                                state.reused_artifact =
                                    Some(artifact.to_string_lossy().into_owned());
                                state.message = chat.map_or_else(
                                    || "Reused an earlier result for this media".into(),
                                    |chat| format!("Reused: {}", chat.summary()),
                                );
                            });
                            reused = true;
                            break;
                        }
                        Ok(_) => {
                            not_reused = Some("the earlier replay chat was empty".into());
                        }
                        Err(error) => not_reused = Some(error.message),
                    }
                }
                if reused {
                    continue;
                }
                if self.stopped(cancel) {
                    return Err(cancelled());
                }
                if !self.guard_holds(guard) {
                    return Err(source_changed(
                        "The active source changed during preparation",
                    ));
                }
            }
            // Registration checks the source and generation under its lock.
            match self.start_job_fenced(request, Some(guard.fence())) {
                Ok(value) => {
                    let job_id = value["job_id"].as_str().unwrap_or_default().to_string();
                    owned_jobs.ids.push(job_id.clone());
                    self.update_preparation(id, |preparation| {
                        let state = preparation.stage_mut(stage);
                        state.status = StageStatus::Running;
                        state.job_id = Some(job_id.clone());
                        state.message = match &not_reused {
                            Some(reason) => {
                                format!("Running; an earlier result was not reused: {reason}")
                            }
                            None => "Running".into(),
                        };
                    });
                    running.push((stage, job_id));
                }
                Err(error) if error.code == ErrorCode::Conflict && !self.guard_holds(guard) => {
                    self.fail_stage(id, stage, StageStatus::Failed, error.clone());
                    return Err(error);
                }
                Err(error) => self.fail_stage(id, stage, StageStatus::Failed, error),
            }
        }
        let ids: Vec<String> = running.iter().map(|(_, id)| id.clone()).collect();
        let statuses = self.wait_for_jobs(&ids, cancel);
        owned_jobs.ids.clear();
        for ((stage, job_id), status) in running.into_iter().zip(statuses) {
            let job = self
                .lock()
                .jobs
                .iter()
                .find(|job| job.id == job_id)
                .cloned();
            match (status, job) {
                (JobStatus::Succeeded, Some(job)) => {
                    if let Some(chat) = job
                        .chat_result
                        .clone()
                        .filter(|chat| chat.message_count == 0)
                    {
                        // Do not present an empty replay as ready chat.
                        self.set_stage(id, stage, StageStatus::Warning, chat.summary());
                    } else {
                        let message = job
                            .chat_result
                            .map_or_else(|| "Ready".into(), |chat| chat.summary());
                        self.set_stage(id, stage, StageStatus::Succeeded, message);
                    }
                }
                (status, job) => {
                    let error = job.and_then(|job| job.error).unwrap_or_else(|| {
                        CoreError::new(ErrorCode::JobFailed, format!("Job ended as {status:?}"))
                    });
                    let stage_status = if status == JobStatus::Cancelled {
                        StageStatus::Cancelled
                    } else {
                        StageStatus::Failed
                    };
                    self.fail_stage(id, stage, stage_status, error);
                }
            }
        }
        if self.stopped(cancel) {
            return Err(cancelled());
        }
        if !self.guard_holds(guard) {
            return Err(source_changed(
                "The active source changed during preparation",
            ));
        }
        Ok(())
    }

    fn prepare_graphs(&self, id: &str, guard: &SourceGuard) -> Result<(), CoreError> {
        let summary = {
            let state = self.lock();
            if state.project.id != guard.source_id || state.generation != guard.generation {
                return Err(source_changed(
                    "The active source changed during preparation",
                ));
            }
            let project = &state.project;
            let index = ChatAnalyticsIndex::new(project);
            json!({
                "title": project.title,
                "duration_ms": project.duration_ms,
                "media_path": project.media_path,
                "chat_messages": index.message_count(),
                "unique_authors": index.unique_author_count(),
                "waveform_peaks": project.waveform.len(),
                "waveform_levels": project.waveform_levels.len(),
                "transcript_spans": project.transcript.len(),
                "transcript_words": project.transcript.iter().map(|span| span.words.len()).sum::<usize>(),
                "transcript_model": project.transcript_provenance.as_ref().map(|meta| meta.model_id.clone()),
                "class_bands": project.classifications.len(),
                "classes_model": project.classifications_provenance.as_ref().map(|meta| meta.model_id.clone()),
                "synthetic": project.is_demo,
            })
        };
        let chat_messages = summary["chat_messages"].as_u64().unwrap_or(0);
        self.update_preparation(id, |preparation| {
            let local = preparation.options.url.is_none();
            let state = preparation.stage_mut(PrepareStage::Graphs);
            if local {
                state.status = StageStatus::NotApplicable;
                state.message = "Local files have no replay chat".into();
            } else if chat_messages > 0 {
                state.status = StageStatus::Succeeded;
                state.message = format!(
                    "{} messages from {} unique authors",
                    chat_messages,
                    summary["unique_authors"].as_u64().unwrap_or(0)
                );
            } else {
                state.status = StageStatus::Warning;
                state.message = "No replay chat; activity graphs are empty".into();
            }
            preparation.summary = Some(summary);
        });
        Ok(())
    }

    /// Poll the shared job list until every job finishes. Cancel the jobs when
    /// the preparation is cancelled or the engine shuts down.
    fn wait_for_jobs(&self, ids: &[String], cancel: &AtomicBool) -> Vec<JobStatus> {
        let mut cancel_sent = false;
        loop {
            let statuses: Vec<JobStatus> = {
                let state = self.lock();
                ids.iter()
                    .map(|id| {
                        state
                            .jobs
                            .iter()
                            .find(|job| &job.id == id)
                            .map_or(JobStatus::Failed, |job| job.status)
                    })
                    .collect()
            };
            if statuses
                .iter()
                .all(|status| !matches!(status, JobStatus::Queued | JobStatus::Running))
            {
                return statuses;
            }
            if !cancel_sent && self.stopped(cancel) {
                for id in ids {
                    let _ = self.cancel_job(id);
                }
                cancel_sent = true;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Publish the terminal status and release this run's cancel control in
    /// one critical section. A retry can start only after the status is
    /// terminal, and the identity check never removes a newer run's control.
    fn finish_preparation(
        &self,
        id: &str,
        cancel: &Arc<AtomicBool>,
        outcome: Result<PreparationStatus, CoreError>,
    ) {
        let stopped = cancel.load(Ordering::Acquire);
        let finish = |preparation: &mut Preparation| {
            let (status, error) = match outcome {
                Ok(status) => (status, None),
                Err(_) if stopped => (PreparationStatus::Cancelled, None),
                // Only a changed source or generation makes it stale. Other
                // conflicts (an install, a helper change, unsaved edits) keep
                // their actionable message as a failure.
                Err(error)
                    if error
                        .details
                        .as_ref()
                        .is_some_and(|details| details["reason"] == "source_changed") =>
                {
                    (PreparationStatus::Stale, Some(error))
                }
                Err(error) => (PreparationStatus::Failed, Some(error)),
            };
            for stage in &mut preparation.stages {
                if matches!(stage.status, StageStatus::Pending | StageStatus::Running) {
                    stage.status = if status == PreparationStatus::NeedsSetup {
                        StageStatus::Pending
                    } else if status == PreparationStatus::Cancelled {
                        StageStatus::Cancelled
                    } else {
                        StageStatus::Skipped
                    };
                }
            }
            preparation.download = None;
            preparation.status = status;
            preparation.finished_at_ms = Some(now_ms());
            let plan_ready = preparation
                .setup
                .as_ref()
                .is_some_and(|setup| setup["ready"] == true);
            preparation.message = match (status, &error) {
                (_, Some(error)) => error.message.clone(),
                (PreparationStatus::NeedsSetup, _) if plan_ready => {
                    "Nothing to install for these choices. Continue to prepare the source.".into()
                }
                (PreparationStatus::NeedsSetup, _) => {
                    "Setup is required. Review the missing items and allow the downloads to continue."
                        .into()
                }
                (PreparationStatus::Succeeded, _) => "The source is ready".into(),
                (PreparationStatus::Partial, _) => {
                    "Media is ready. Some stages need attention; retry runs only those stages."
                        .into()
                }
                (PreparationStatus::Cancelled, _) => "Preparation cancelled".into(),
                _ => "Preparation stopped".into(),
            };
        };
        let record = {
            let mut state = self.lock();
            let record = state
                .preparations
                .iter_mut()
                .find(|preparation| preparation.id == id)
                .map(|preparation| {
                    finish(preparation);
                    preparation.clone()
                });
            if state
                .preparation_controls
                .get(id)
                .is_some_and(|control| Arc::ptr_eq(control, cancel))
            {
                state.preparation_controls.remove(id);
            }
            state.revision = state.revision.wrapping_add(1);
            record.map(|record| (record, state.helper_config.work_dir.clone()))
        };
        if let Some((record, work_dir)) = record {
            persist_record(&work_dir, &record);
        }
    }
}

/// Manual steps and setup check failures an installer report carries.
fn install_problems(group: &str, report: &Value) -> Vec<String> {
    let mut problems: Vec<String> = report["install"]["manual_steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|step| format!("{group}: {step}"))
        .collect();
    if report["install"]["status"] == "incomplete" && problems.is_empty() {
        problems.push(format!("{group}: the installation is incomplete"));
    }
    let check = &report["setup_check"];
    if !check.is_null() && check["status"] != "succeeded" {
        problems.push(format!(
            "{group}: the setup check after installing {}: {}",
            check["status"].as_str().unwrap_or("failed"),
            check["error"]["message"].as_str().unwrap_or("no details")
        ));
    }
    problems
}

fn validate_input(options: &PrepareOptions) -> Result<(), CoreError> {
    match (&options.url, &options.input_path) {
        (Some(_), Some(_)) => Err(CoreError::validation(
            "Give either url or input_path, not both",
        )),
        (None, None) => Err(CoreError::validation(
            "prepare_source requires a YouTube or Twitch VOD url, or a local input_path",
        )),
        (Some(url), None) => {
            let mut request = JobRequest::new(HelperOperation::DownloadVod);
            request.url = Some(url.trim().to_string());
            request.validate()
        }
        (None, Some(path)) => {
            if Path::new(path).is_file() {
                Ok(())
            } else {
                Err(CoreError::new(
                    ErrorCode::NotFound,
                    format!("Local media not found: {path}"),
                ))
            }
        }
    }
}

fn persist_record(work_dir: &Path, preparation: &Preparation) {
    let dir = work_dir.join("preparations");
    if fs::create_dir_all(&dir).is_ok() {
        let _ = atomic_json(&dir.join(format!("{}.json", preparation.id)), preparation);
    }
}

/// Lowercase host, no trailing slash, no fragment. Query strings matter for
/// YouTube, so they stay.
fn normalize_url(url: &str) -> String {
    let url = url.trim().split('#').next().unwrap_or("");
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let host = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("m."))
        .unwrap_or(&host)
        .to_string();
    // http and https name the same provider resource.
    let _ = scheme;
    format!("https://{host}/{}", path.trim_end_matches('/'))
}

/// What a reusable result must match.
#[derive(Default)]
struct Want {
    url: Option<String>,
    input_path: Option<String>,
    duration_ms: Option<u64>,
    model_path: Option<String>,
    language: Option<String>,
    revision: Option<String>,
    transcript_mode: Option<String>,
}

impl Want {
    fn url(url: &str) -> Self {
        Self {
            url: Some(normalize_url(url)),
            ..Self::default()
        }
    }
    fn input(path: &str) -> Self {
        Self {
            input_path: fs::canonicalize(path)
                .ok()
                .map(|path| path.to_string_lossy().into_owned()),
            ..Self::default()
        }
    }
    fn analysis(guard: &SourceGuard, request: &JobRequest) -> Self {
        Self {
            url: request.url.as_deref().map(normalize_url),
            input_path: Some(guard.media_path.clone()),
            duration_ms: Some(guard.duration_ms),
            model_path: request.model_path.clone(),
            language: request.language.clone(),
            revision: request.revision.clone(),
            transcript_mode: request.transcript_mode.clone(),
        }
    }
}

/// The media a small media artifact names still exists and was not
/// replaced after the artifact was written.
fn media_unchanged_since(artifact: &Path, written: SystemTime) -> bool {
    let Ok(value) = read_json(artifact, 1_024 * 1_024) else {
        return false;
    };
    value["error"].is_null()
        && value["kind"] == "media"
        && value["data"]["media_path"]
            .as_str()
            .and_then(|path| modified(Path::new(path)))
            .is_some_and(|time| time <= written)
}

/// The kind of a completed artifact, read from a small prefix. Helpers
/// write `kind` before `data` or `error`. None for failed or unreadable files.
fn artifact_head(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut prefix = Vec::with_capacity(1_024);
    fs::File::open(path)
        .ok()?
        .take(1_024)
        .read_to_end(&mut prefix)
        .ok()?;
    let text = String::from_utf8_lossy(&prefix);
    let data = text.find("\"data\"")?;
    if text.find("\"error\"").is_some_and(|error| error < data) {
        return None;
    }
    let after = &text[text.find("\"kind\"")? + 6..];
    let value = after
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    Some(value[..value.find('"')?].to_string())
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// The newest change in a model file or model directory. A SavedModel
/// directory keeps its own time when `saved_model.pb` or a variables file is
/// rewritten in place, so every file inside counts. None when the walk is
/// unreadable or too large to prove.
fn model_modified(path: &Path) -> Option<SystemTime> {
    const MAX_MODEL_ENTRIES: usize = 10_000;
    let mut newest = modified(path)?;
    if !path.is_dir() {
        return Some(newest);
    }
    let mut pending = vec![path.to_path_buf()];
    let mut seen = 0_usize;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            seen += 1;
            if seen > MAX_MODEL_ENTRIES {
                return None;
            }
            let kind = entry.file_type().ok()?;
            // Follow no links: a link could point anywhere.
            if kind.is_symlink() {
                return None;
            }
            newest = newest.max(entry.metadata().ok()?.modified().ok()?);
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Some(newest)
}

/// Completed artifacts in the job directory that match `want`, newest first.
/// Matching uses the saved request: source link, media path and clock
/// (duration), and model file. Analysis inputs must be unchanged since the
/// request was written, including while the helper was still running.
fn find_reusable(work_dir: &Path, stage: PrepareStage, want: &Want) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(work_dir) else {
        return Vec::new();
    };
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten().take(MAX_REUSE_SCAN_DIRS) {
        let dir = entry.path();
        let artifact = dir.join("artifact.json");
        let Some(written) = modified(&artifact) else {
            continue;
        };
        let request_path = dir.join("request.json");
        let Some(started) = modified(&request_path) else {
            continue;
        };
        if started > written {
            continue;
        }
        let Ok(request) = read_json(&request_path, 1_024 * 1_024) else {
            continue;
        };
        let text = |key: &str| request[key].as_str().map(String::from);
        let matches = match stage {
            PrepareStage::Media => {
                if let Some(url) = &want.url {
                    // The media artifact names the downloaded file; that file
                    // is the source proof. Older download requests may carry
                    // an unrelated input_path from the source active then.
                    text("url").is_some_and(|value| &normalize_url(&value) == url)
                        && media_unchanged_since(&artifact, written)
                } else {
                    // A local probe: same file, unchanged since the probe.
                    // The probe may name a playable proxy: it must exist and
                    // be unchanged too.
                    want.input_path.is_some()
                        && text("input_path") == want.input_path
                        && text("url").is_none()
                        && want
                            .input_path
                            .as_deref()
                            .and_then(|path| modified(Path::new(path)))
                            .is_some_and(|time| time <= started)
                        && media_unchanged_since(&artifact, written)
                }
            }
            PrepareStage::Chat => {
                // A chat download with a message limit is intentionally partial.
                want.url.is_some()
                    && text("url").map(|value| normalize_url(&value)) == want.url
                    && request["duration_ms"].as_u64() == want.duration_ms
                    && request["limit"].is_null()
            }
            PrepareStage::Waveform | PrepareStage::Transcript | PrepareStage::AudioClasses => {
                let media_unchanged = want
                    .input_path
                    .as_deref()
                    .and_then(|path| modified(Path::new(path)))
                    .is_some_and(|time| time <= started);
                let model_matches = match stage {
                    PrepareStage::Waveform => true,
                    _ => {
                        want.model_path.is_some()
                            && text("model_path") == want.model_path
                            && want
                                .model_path
                                .as_deref()
                                .and_then(|path| model_modified(Path::new(path)))
                                .is_some_and(|time| time <= started)
                    }
                };
                let options_match = match stage {
                    PrepareStage::Transcript => {
                        text("language") == want.language
                            && text("revision") == want.revision
                            && text("transcript_mode") == want.transcript_mode
                            && request.get("chunk_ms").is_none()
                    }
                    PrepareStage::AudioClasses => request.get("threshold").is_none(),
                    _ => request.get("bucket_ms").is_none(),
                };
                text("input_path") == want.input_path
                    && request["duration_ms"].as_u64() == want.duration_ms
                    && media_unchanged
                    && model_matches
                    && options_match
            }
            _ => false,
        };
        // request.json has no operation. The artifact kind tells the stages
        // apart when chat, waveform, and inference share the same media.
        if matches && artifact_head(&artifact).as_deref() == Some(stage.artifact_kind()) {
            found.push((written, artifact));
        }
    }
    found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    found.into_iter().take(3).map(|(_, path)| path).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_normalization_keeps_identity_and_ignores_host_aliases() {
        assert_eq!(
            normalize_url("https://www.twitch.tv/videos/2955073909/"),
            normalize_url("https://twitch.tv/videos/2955073909")
        );
        assert_ne!(
            normalize_url("https://www.youtube.com/watch?v=a"),
            normalize_url("https://www.youtube.com/watch?v=b")
        );
        assert_eq!(
            normalize_url("http://M.Twitch.tv/videos/1#t=5"),
            "https://twitch.tv/videos/1"
        );
    }

    #[test]
    fn reuse_requires_matching_link_media_clock_and_model() {
        let root = std::env::temp_dir().join(format!(
            "cliptit-reuse-{}",
            crate::model::random_id().unwrap()
        ));
        let media = root.join("media.mp4");
        let model = root.join("model.gguf");
        fs::create_dir_all(&root).unwrap();
        fs::write(&media, b"m").unwrap();
        fs::write(&model, b"g").unwrap();
        let media_path = fs::canonicalize(&media)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let model_path = fs::canonicalize(&model)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let job = |name: &str, request: Value| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("request.json"), request.to_string()).unwrap();
            let kind = if name.starts_with("vod") {
                "media"
            } else {
                "transcript"
            };
            fs::write(
                dir.join("artifact.json"),
                json!({"format_version":1,"kind":kind,"source_id":"old","data":{}}).to_string(),
            )
            .unwrap();
            dir.join("artifact.json")
        };
        let vod = job(
            "vod",
            json!({"url":"https://www.twitch.tv/videos/1","duration_ms":0}),
        );
        // A media artifact names its media file, written before the artifact.
        fs::write(
            &vod,
            json!({"format_version":1,"kind":"media","source_id":"old","data":{"media_path":media_path,"duration_ms":5000}})
                .to_string(),
        )
        .unwrap();
        let transcript = job(
            "asr",
            json!({"input_path":media_path,"duration_ms":5000,"model_path":model_path,"model":"cohere-transcribe-2-nano"}),
        );
        job(
            "other-model",
            json!({"input_path":media_path,"duration_ms":5000,"model_path":"/elsewhere.gguf"}),
        );
        // Chat, waveform, and failed jobs share the media but not the kind.
        let chat = job(
            "chat",
            json!({"input_path":media_path,"duration_ms":5000,"model_path":model_path,"url":"https://twitch.tv/videos/1"}),
        );
        fs::write(
            &chat,
            br#"{"format_version":1,"kind":"chat","data":{"chat":[]}}"#,
        )
        .unwrap();
        let failed = job(
            "failed",
            json!({"input_path":media_path,"duration_ms":5000,"model_path":model_path}),
        );
        fs::write(
            &failed,
            br#"{"format_version":1,"kind":"transcript","source_id":"old","error":{"code":"x"},"data":{}}"#,
        )
        .unwrap();
        job(
            "other-clock",
            json!({"input_path":media_path,"duration_ms":4000,"model_path":model_path}),
        );
        assert_eq!(
            find_reusable(
                &root,
                PrepareStage::Media,
                &Want::url("https://twitch.tv/videos/1")
            ),
            vec![vod]
        );
        assert!(
            find_reusable(
                &root,
                PrepareStage::Media,
                &Want::url("https://twitch.tv/videos/2")
            )
            .is_empty()
        );
        let guard = SourceGuard {
            source_id: "s".into(),
            generation: 1,
            media_path: media_path.clone(),
            duration_ms: 5000,
        };
        let mut request = JobRequest::new(HelperOperation::Transcribe);
        request.model_path = Some(model_path.clone());
        assert_eq!(
            find_reusable(
                &root,
                PrepareStage::Transcript,
                &Want::analysis(&guard, &request)
            ),
            vec![transcript]
        );
        // A different language is a different result.
        request.language = Some("ja".into());
        assert!(
            find_reusable(
                &root,
                PrepareStage::Transcript,
                &Want::analysis(&guard, &request)
            )
            .is_empty()
        );
        // Media changed after the result was written.
        thread::sleep(Duration::from_millis(20));
        fs::write(&media, b"changed").unwrap();
        request.language = None;
        assert!(
            find_reusable(
                &root,
                PrepareStage::Transcript,
                &Want::analysis(&guard, &request)
            )
            .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn savedmodel_files_rewritten_in_place_invalidate_class_reuse() {
        let root = std::env::temp_dir().join(format!(
            "cliptit-yamnet-reuse-{}",
            crate::model::random_id().unwrap()
        ));
        let model = root.join("yamnet");
        fs::create_dir_all(model.join("variables")).unwrap();
        fs::write(model.join("saved_model.pb"), b"graph").unwrap();
        fs::write(model.join("variables/variables.index"), b"index").unwrap();
        let media = root.join("media.mp4");
        fs::write(&media, b"m").unwrap();
        let canonical = |path: &Path| {
            fs::canonicalize(path)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let (media_path, model_path) = (canonical(&media), canonical(&model));
        let dir = root.join("classes");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("request.json"),
            json!({"input_path":media_path,"duration_ms":5000,"model_path":model_path}).to_string(),
        )
        .unwrap();
        let artifact = dir.join("artifact.json");
        fs::write(
            &artifact,
            json!({"format_version":1,"kind":"classifications","source_id":"old","data":{}})
                .to_string(),
        )
        .unwrap();
        let started = SystemTime::now() + Duration::from_secs(30);
        let written = started + Duration::from_secs(30);
        set_mtime(&dir.join("request.json"), started);
        set_mtime(&artifact, written);
        let guard = SourceGuard {
            source_id: "s".into(),
            generation: 1,
            media_path,
            duration_ms: 5000,
        };
        let mut request = JobRequest::new(HelperOperation::Classify);
        request.model_path = Some(model_path);
        let want = Want::analysis(&guard, &request);
        assert_eq!(
            find_reusable(&root, PrepareStage::AudioClasses, &want),
            vec![artifact.clone()]
        );
        // Rewriting a file in place leaves the directory time alone.
        fs::write(model.join("saved_model.pb"), b"other graph").unwrap();
        set_mtime(
            &model.join("saved_model.pb"),
            started + Duration::from_secs(10),
        );
        assert!(modified(&model).unwrap() <= written);
        assert!(find_reusable(&root, PrepareStage::AudioClasses, &want).is_empty());
        // The same holds for a variables file.
        set_mtime(&model.join("saved_model.pb"), started);
        assert_eq!(
            find_reusable(&root, PrepareStage::AudioClasses, &want),
            vec![artifact.clone()]
        );
        set_mtime(
            &model.join("variables/variables.index"),
            started + Duration::from_secs(10),
        );
        assert!(find_reusable(&root, PrepareStage::AudioClasses, &want).is_empty());
        set_mtime(&model.join("variables/variables.index"), started);
        // A media change during inference also precedes artifact completion.
        set_mtime(&media, started + Duration::from_secs(10));
        assert!(find_reusable(&root, PrepareStage::AudioClasses, &want).is_empty());
        set_mtime(&media, started);
        #[cfg(unix)]
        {
            let external = root.join("linked-graph.pb");
            fs::write(&external, b"linked graph").unwrap();
            fs::remove_file(model.join("saved_model.pb")).unwrap();
            std::os::unix::fs::symlink(&external, model.join("saved_model.pb")).unwrap();
            assert!(model_modified(&model).is_none());
            assert!(find_reusable(&root, PrepareStage::AudioClasses, &want).is_empty());
        }
        let _ = fs::remove_dir_all(root);
    }

    /// An old worker that finishes late never removes the cancel control of
    /// a newer run of the same preparation.
    #[test]
    fn finishing_an_old_run_keeps_the_newer_run_control() {
        let engine = Engine::new(crate::Project::default());
        let old = Arc::new(AtomicBool::new(false));
        let newer = Arc::new(AtomicBool::new(false));
        {
            let mut state = engine.lock();
            state.preparations.push(Preparation {
                id: "p".into(),
                options: PrepareOptions::default(),
                status: PreparationStatus::Running,
                stages: Vec::new(),
                setup: None,
                models: Value::Null,
                download: None,
                approved_downloads: None,
                source_id: None,
                generation: None,
                started_at_ms: 0,
                finished_at_ms: None,
                message: String::new(),
                summary: None,
            });
            state.preparation_controls.insert("p".into(), newer.clone());
        }
        engine.finish_preparation("p", &old, Ok(PreparationStatus::Failed));
        assert!(
            engine
                .lock()
                .preparation_controls
                .get("p")
                .is_some_and(|control| Arc::ptr_eq(control, &newer))
        );
        engine.finish_preparation("p", &newer, Ok(PreparationStatus::Succeeded));
        let state = engine.lock();
        assert!(state.preparation_controls.is_empty());
        assert_eq!(state.preparations[0].status, PreparationStatus::Succeeded);
    }
}
