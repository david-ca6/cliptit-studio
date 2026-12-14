use crate::{
    ChatBucket, CoreError, ErrorCode, HelperConfig, Job, JobRequest, Marker, Project,
    RecoveryStatus, Settings, TimeRange, adjusted_chat_time, chat_buckets,
    model::{random_id, validate_marker_fields, validate_range},
    recovery::Recovery,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, atomic::AtomicBool},
    time::Instant,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    #[default]
    All,
    Chat,
    Transcript,
}

fn default_limit() -> usize {
    100
}

/// All editor actions share this serializable command boundary.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    GetState,
    GetStatus,
    GetCommands,
    OpenEditor {
        marker_id: String,
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    Editor {
        action: crate::EditorCommand,
        #[serde(default)]
        expected_version: Option<u64>,
    },
    DeleteEditedClip {
        id: String,
        expected_project_revision: u64,
    },
    CheckSetup,
    InstallDependencies {
        feature: crate::DependencyFeature,
    },
    NewProject {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        discard_unsaved: bool,
    },
    LoadDemo {
        #[serde(default)]
        discard_unsaved: bool,
    },
    LoadProject {
        path: String,
        #[serde(default)]
        discard_unsaved: bool,
    },
    SaveProject {
        #[serde(default)]
        path: Option<String>,
    },
    ImportProject {
        project: Box<Project>,
        #[serde(default)]
        discard_unsaved: bool,
    },
    ImportMedia {
        path: String,
        duration_ms: u64,
        #[serde(default)]
        discard_unsaved: bool,
    },
    ImportArtifact {
        path: String,
        #[serde(default)]
        discard_unsaved: bool,
    },
    Seek {
        position_ms: u64,
    },
    SyncPosition {
        position_ms: u64,
        #[serde(default)]
        seek_revision: Option<u64>,
    },
    SetTransportClock {
        external: bool,
    },
    Play,
    /// Play a source range once at normal speed, independent of the draft selection.
    PlayRange {
        start_ms: u64,
        end_ms: u64,
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    Pause,
    TogglePlay,
    SetRate {
        rate: f64,
    },
    /// Report the media frame rate that frame steps use. `null` restores the default.
    SetFrameRate {
        #[serde(default)]
        frame_rate: Option<f64>,
    },
    /// Pause and move by whole media frames. Negative values step backward.
    StepFrames {
        frames: i64,
    },
    SetZoom {
        start_ms: u64,
        end_ms: u64,
    },
    Zoom {
        factor: f64,
        #[serde(default)]
        anchor_ms: Option<u64>,
    },
    SelectRange {
        start_ms: u64,
        end_ms: u64,
    },
    SetIn,
    SetOut,
    ClearSelection,
    SaveSelection {
        #[serde(default)]
        expected_generation: Option<u64>,
        #[serde(default)]
        expected_selection: Option<TimeRange>,
    },
    /// Omit `end_ms` (or repeat `start_ms`) for a point marker.
    AddMarker {
        #[serde(default)]
        consume_in_revision: Option<u64>,
        #[serde(default)]
        expected_generation: Option<u64>,
        start_ms: u64,
        #[serde(default)]
        end_ms: Option<u64>,
        #[serde(default)]
        label: String,
        #[serde(default)]
        color: Option<String>,
    },
    /// Omitted fields keep their value. `start_ms` alone moves the marker and keeps
    /// its length. `"color": null` clears the color.
    UpdateMarker {
        #[serde(default)]
        expected_generation: Option<u64>,
        id: String,
        #[serde(default)]
        start_ms: Option<u64>,
        #[serde(default)]
        end_ms: Option<u64>,
        #[serde(default)]
        label: Option<String>,
        #[serde(
            default,
            deserialize_with = "explicit_option",
            skip_serializing_if = "Option::is_none"
        )]
        color: Option<Option<String>>,
    },
    DeleteMarker {
        #[serde(default)]
        expected_generation: Option<u64>,
        id: String,
    },
    Search {
        query: String,
        #[serde(default)]
        source: SearchSource,
        #[serde(default = "default_limit")]
        limit: usize,
        #[serde(default)]
        offset: usize,
    },
    ChatAnalytics {
        bucket_ms: u64,
    },
    SetChatDelay {
        delay_ms: i64,
    },
    SetFollow {
        enabled: bool,
    },
    SaveSubtitlePreset {
        name: String,
        style: crate::SubtitleStyle,
    },
    UpdateSettings {
        settings: Settings,
    },
    SaveSettings {
        path: String,
    },
    LoadSettings {
        path: String,
    },
    ExportTimeline {
        path: String,
        #[serde(default)]
        expected_version: Option<u64>,
    },
    StartJob {
        request: JobRequest,
    },
    CancelJob {
        id: String,
    },
    ListRecovery,
    RecoverProject {
        session_id: String,
        #[serde(default)]
        discard_unsaved: bool,
    },
    DiscardRecovery {
        session_id: String,
    },
    CheckpointRecovery,
    /// List model roots, discovered local models, the catalog, and selections.
    ListModels,
    /// Validate a local GGUF file or YAMNet SavedModel and save it as the choice.
    SelectModel {
        role: crate::ModelRole,
        path: String,
    },
    /// Add a local folder to the bounded model search roots.
    AddModelRoot {
        path: String,
    },
    /// Check dependencies and models for a source without starting work.
    PlanPreparation {
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        input_path: Option<String>,
        #[serde(default)]
        asr_model: Option<String>,
    },
    /// Prepare a source from one link: media, chat, waveform, transcript,
    /// class bands, and chat graphs. Consent flags are never implied.
    PrepareSource {
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        input_path: Option<String>,
        #[serde(default)]
        asr_model: Option<String>,
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        allow_model_download: bool,
        #[serde(default)]
        install_dependencies: bool,
        #[serde(default)]
        allow_partial: bool,
        #[serde(default = "default_true")]
        reuse_results: bool,
        #[serde(default)]
        discard_unsaved: bool,
    },
    CancelPreparation {
        id: String,
    },
    /// Run the unfinished stages again, with optional added consent.
    RetryPreparation {
        id: String,
        #[serde(default)]
        asr_model: Option<String>,
        #[serde(default)]
        allow_model_download: bool,
        #[serde(default)]
        install_dependencies: bool,
        #[serde(default)]
        allow_partial: bool,
        #[serde(default)]
        discard_unsaved: bool,
        /// Check setup for the new choices and stop with the plan. Runs no
        /// source work and grants no consent.
        #[serde(default)]
        plan_only: bool,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Transport {
    pub position_ms: u64,
    pub playing: bool,
    pub rate: f64,
    pub seek_revision: u64,
    /// A one-shot preview stops here. Ordinary playback has no stop point.
    #[serde(default)]
    pub preview_end_ms: Option<u64>,
    #[serde(default)]
    pub external_clock: bool,
    /// Frames per second reported by the media decoder. `None` until known.
    #[serde(default)]
    pub frame_rate: Option<f64>,
    /// Frames that `step_frames` still has to move. Not zero while the engine
    /// reads decoded frame timestamps for the target.
    #[serde(default)]
    pub frame_step_pending: i64,
    /// How the last completed `step_frames` found its target. `None` before the first step.
    #[serde(default)]
    pub frame_step_timing: Option<FrameStepTiming>,
}

/// The timing source of a frame step.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameStepTiming {
    /// Actual presentation timestamps of the video frames.
    Decoded,
    /// Constant spacing from `frame_rate` (30 fps when unknown). Variable
    /// frame rate media can show the same picture after a nominal step.
    Nominal,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            position_ms: 0,
            playing: false,
            rate: 1.0,
            seek_revision: 0,
            preview_end_ms: None,
            external_clock: false,
            frame_rate: None,
            frame_step_pending: 0,
            frame_step_timing: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Timeline {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    /// Process-local project instance, advanced even when reloading the same ID.
    #[serde(default)]
    pub project_generation: u64,
    #[serde(default)]
    pub editor: Option<crate::EditorStatus>,
    pub project: Project,
    #[serde(default)]
    pub sequence: Option<crate::Sequence>,
    pub transport: Transport,
    pub timeline: Timeline,
    pub selection: Option<TimeRange>,
    #[serde(default)]
    pub pending_in_ms: Option<u64>,
    #[serde(default)]
    pub in_revision: u64,
    /// Changes only when replacing source data, never on marker edits.
    #[serde(default)]
    pub source_revision: u64,
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub revision: u64,
    pub project_revision: u64,
    pub project_path: Option<String>,
    /// True when the project has changes that `save_project` has not written.
    #[serde(default)]
    pub dirty: bool,
    #[serde(default)]
    pub recovery: RecoveryStatus,
    #[serde(default)]
    pub preparations: Vec<crate::Preparation>,
}

/// Lightweight polling data. The project arrays are cloned only by `snapshot`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EngineStatus {
    #[serde(default)]
    pub project_generation: u64,
    #[serde(default)]
    pub editor: Option<crate::EditorStatus>,
    pub transport: Transport,
    pub timeline: Timeline,
    pub selection: Option<TimeRange>,
    #[serde(default)]
    pub pending_in_ms: Option<u64>,
    #[serde(default)]
    pub in_revision: u64,
    /// Changes only when replacing source data, never on marker edits.
    #[serde(default)]
    pub source_revision: u64,
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub revision: u64,
    pub project_revision: u64,
    pub project_path: Option<String>,
    /// True when the project has changes that `save_project` has not written.
    #[serde(default)]
    pub dirty: bool,
    #[serde(default)]
    pub recovery: RecoveryStatus,
    #[serde(default)]
    pub preparations: Vec<crate::Preparation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SearchHit {
    pub id: String,
    pub source: SearchSource,
    pub time_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub author: Option<String>,
    pub word_index: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SearchPage {
    pub query: String,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Mutex<State>>,
}

pub(crate) struct MediaGuard {
    pub revision: u64,
    pub approved_jobs: HashSet<String>,
    /// A preparation may replace only the revision approved at its start.
    pub strict_revision: bool,
}

pub(crate) struct State {
    pub project: Project,
    pub(crate) editor: Option<crate::editor::Session>,
    pub(crate) save_budget: crate::persistence::SaveBudget,
    pub transport: Transport,
    pub timeline: Timeline,
    pub selection: Option<TimeRange>,
    pub pending_in_ms: Option<u64>,
    pub in_revision: u64,
    pub source_revision: u64,
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub controls: HashMap<String, Arc<AtomicBool>>,
    pub jobs_shutdown: bool,
    /// True while `install_dependencies` runs. Jobs wait for it.
    pub install_active: bool,
    pub helper_config: HelperConfig,
    pub generation: u64,
    pub revision: u64,
    pub project_revision: u64,
    /// The project revision that matches the saved or loaded file. `None`
    /// means no file holds the current project, such as after recovery.
    pub saved_revision: Option<u64>,
    pub(crate) recovery: Option<Recovery>,
    /// Project revision at the start of each media job that replaces the project.
    pub media_guards: HashMap<String, MediaGuard>,
    pub save_gate: Arc<Mutex<()>>,
    /// Model store and selection file. Separate from the helper config.
    pub model_config: crate::ModelConfig,
    /// Recent one-link preparations, newest last.
    pub preparations: Vec<crate::Preparation>,
    /// Cancel flags of running preparation workers.
    pub preparation_controls: HashMap<String, Arc<AtomicBool>>,
    project_path: Option<String>,
    last_clock: Instant,
    precise_position_ms: f64,
    chat_index: Vec<String>,
    transcript_index: Vec<String>,
    pub(crate) frame_steps: crate::frame_timing::FrameSteps,
}

impl State {
    fn refresh_transport(&mut self) {
        let now = Instant::now();
        if let Some(editor) = &mut self.editor {
            editor.tick(now);
        }
        if self.transport.playing && !self.transport.external_clock {
            self.precise_position_ms = (self.precise_position_ms
                + now.duration_since(self.last_clock).as_secs_f64()
                    * 1_000.0
                    * self.transport.rate)
                .clamp(0.0, self.project.duration_ms as f64);
            self.transport.position_ms = self.precise_position_ms as u64;
            self.finish_preview();
            let reverse = self.transport.rate < 0.0;
            if (!reverse && self.transport.position_ms >= self.project.duration_ms)
                || (reverse && self.transport.position_ms == 0)
            {
                self.transport.playing = false;
            }
        }
        self.last_clock = now;
    }

    pub(crate) fn rebuild_index(&mut self) {
        self.source_revision = self.source_revision.wrapping_add(1);
        self.chat_index = self
            .project
            .chat
            .iter()
            .map(|message| message.text.to_lowercase())
            .collect();
        self.transcript_index = self
            .project
            .transcript
            .iter()
            .map(|span| span.text.to_lowercase())
            .collect();
    }

    fn snapshot(&mut self) -> Snapshot {
        self.refresh_transport();
        Snapshot {
            project_generation: self.generation,
            editor: self.editor.as_ref().map(|e| e.status.clone()),
            project: self.project.clone(),
            sequence: self.active_sequence().cloned(),
            transport: self.transport.clone(),
            timeline: self.timeline,
            selection: self.selection,
            pending_in_ms: self.pending_in_ms,
            in_revision: self.in_revision,
            source_revision: self.source_revision,
            settings: self.settings.clone(),
            jobs: self.jobs.clone(),
            revision: self.revision,
            project_revision: self.project_revision,
            project_path: self.project_path.clone(),
            dirty: self.dirty(),
            recovery: self
                .recovery
                .as_ref()
                .map(Recovery::status)
                .unwrap_or_default(),
            preparations: self.preparations.clone(),
        }
    }

    fn status(&mut self) -> EngineStatus {
        self.refresh_transport();
        EngineStatus {
            project_generation: self.generation,
            editor: self.editor.as_ref().map(|e| e.status.clone()),
            transport: self.transport.clone(),
            timeline: self.timeline,
            selection: self.selection,
            pending_in_ms: self.pending_in_ms,
            in_revision: self.in_revision,
            source_revision: self.source_revision,
            settings: self.settings.clone(),
            jobs: self.jobs.clone(),
            revision: self.revision,
            project_revision: self.project_revision,
            project_path: self.project_path.clone(),
            dirty: self.dirty(),
            recovery: self
                .recovery
                .as_ref()
                .map(Recovery::status)
                .unwrap_or_default(),
            preparations: self.preparations.clone(),
        }
    }

    pub(crate) fn dirty(&self) -> bool {
        self.saved_revision != Some(self.project_revision)
    }

    pub(crate) fn project_path(&self) -> Option<&str> {
        self.project_path.as_deref()
    }

    /// Record a meaningful project change and schedule a recovery snapshot.
    pub(crate) fn touch_project(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.project_revision = self.project_revision.wrapping_add(1);
        if let Some(recovery) = &self.recovery {
            recovery.notify();
        }
    }

    pub(crate) fn add_marker(
        &mut self,
        start_ms: u64,
        end_ms: u64,
        label: String,
        color: Option<String>,
    ) -> Result<Marker, CoreError> {
        self.add_moment(start_ms, end_ms, label, color, None)
    }

    pub(crate) fn add_moment(
        &mut self,
        start_ms: u64,
        end_ms: u64,
        label: String,
        color: Option<String>,
        sequence: Option<crate::Sequence>,
    ) -> Result<Marker, CoreError> {
        let color = normalize_color(color);
        validate_marker_fields(
            start_ms,
            end_ms,
            &label,
            color.as_deref(),
            self.project.duration_ms,
        )?;
        let marker = Marker {
            id: random_id()?,
            start_ms,
            end_ms,
            label,
            color,
        };
        self.project.markers.push(marker.clone());
        if let Some(seq) = sequence {
            self.project.sequences.insert(marker.id.clone(), seq);
        }
        if let Err(error) = self.save_budget.check(&self.project, self.source_revision) {
            self.project.markers.pop();
            self.project.sequences.remove(&marker.id);
            return Err(error);
        }
        self.touch_project();
        Ok(marker)
    }

    fn mark_saved(&mut self, revision: u64) {
        self.saved_revision = Some(revision);
        self.revision = self.revision.wrapping_add(1);
        if let Some(recovery) = &self.recovery {
            recovery.notify();
        }
    }

    /// Refuse to replace unsaved changes or running jobs unless the caller
    /// passed an explicit `discard_unsaved` policy. Hosts ask the user first.
    pub(crate) fn unsaved_work_guard(&self, discard_unsaved: bool) -> Result<(), CoreError> {
        let dirty = self.dirty();
        let active_jobs = self.controls.len();
        if discard_unsaved || (!dirty && active_jobs == 0) {
            return Ok(());
        }
        let mut error = CoreError::new(
            ErrorCode::Conflict,
            match (dirty, active_jobs) {
                (true, 0) => {
                    "The project has unsaved changes. Save it, or retry with discard_unsaved: true."
                        .to_string()
                }
                (false, count) => format!(
                    "{count} running job(s) would be cancelled. Retry with discard_unsaved: true."
                ),
                (true, count) => format!(
                    "The project has unsaved changes and {count} running job(s). Save it, or retry with discard_unsaved: true."
                ),
            },
        );
        error.details = Some(json!({
            "reason": "unsaved_work",
            "unsaved_changes": dirty,
            "active_jobs": active_jobs,
        }));
        Err(error)
    }

    pub(crate) fn replace_project(&mut self, project: Project, path: Option<String>) {
        for cancel in self.controls.values() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.project = project;
        self.editor = None;
        self.transport = Transport {
            seek_revision: self.transport.seek_revision.wrapping_add(1),
            ..Transport::default()
        };
        self.precise_position_ms = 0.0;
        self.last_clock = Instant::now();
        self.timeline = Timeline {
            start_ms: 0,
            end_ms: self.project.duration_ms,
        };
        self.selection = None;
        self.pending_in_ms = None;
        self.project_path = path;
        self.generation = self.generation.wrapping_add(1);
        crate::frame_timing::reset(self);
        self.rebuild_index();
        if let Some(recovery) = self.recovery.as_mut() {
            recovery.carried_artifacts.clear();
        }
        self.touch_project();
    }

    /// Start playback in the direction of the current rate. Forward playback at the end
    /// restarts from zero. Reverse playback at zero stays paused.
    fn start_playback(&mut self) -> Result<(), CoreError> {
        crate::frame_timing::cancel_pending(self);
        if self.transport.rate < 0.0 {
            if self.transport.position_ms == 0 {
                return Ok(());
            }
        } else if self.transport.position_ms == self.project.duration_ms {
            self.set_position(0, true)?;
        }
        self.transport.playing = true;
        Ok(())
    }

    /// Both the internal clock and a decoder sample can overshoot Out. Fence
    /// late samples and make the player seek back to the exact source time.
    fn finish_preview(&mut self) {
        if let Some(end) = self.transport.preview_end_ms
            && self.transport.position_ms >= end
        {
            self.transport.position_ms = end;
            self.precise_position_ms = end as f64;
            self.transport.preview_end_ms = None;
            self.transport.playing = false;
            self.transport.seek_revision = self.transport.seek_revision.wrapping_add(1);
        }
    }

    pub(crate) fn set_position(&mut self, position_ms: u64, seek: bool) -> Result<(), CoreError> {
        if position_ms > self.project.duration_ms {
            return Err(CoreError::validation(
                "position_ms exceeds the source duration",
            ));
        }
        self.transport.position_ms = position_ms;
        self.precise_position_ms = position_ms as f64;
        if (self.transport.rate >= 0.0 && position_ms == self.project.duration_ms)
            || (self.transport.rate < 0.0 && position_ms == 0)
        {
            self.transport.playing = false;
        }
        if seek {
            self.transport.preview_end_ms = None;
            self.transport.seek_revision = self.transport.seek_revision.wrapping_add(1);
        }
        Ok(())
    }
}

impl Engine {
    /// Construct an engine from an already validated project.
    /// Use `try_new` when the project came from an untrusted caller.
    pub fn new(project: Project) -> Self {
        Self::try_new(project).expect("Engine::new requires a valid Project")
    }

    pub fn try_new(project: Project) -> Result<Self, CoreError> {
        project.validate()?;
        let timeline = Timeline {
            start_ms: 0,
            end_ms: project.duration_ms,
        };
        let mut state = State {
            project,
            transport: Transport::default(),
            editor: None,
            save_budget: Default::default(),
            timeline,
            selection: None,
            pending_in_ms: None,
            in_revision: 0,
            source_revision: 0,
            settings: Settings::default(),
            jobs: Vec::new(),
            controls: HashMap::new(),
            jobs_shutdown: false,
            install_active: false,
            helper_config: HelperConfig::default(),
            generation: 0,
            revision: 0,
            project_revision: 0,
            saved_revision: Some(0),
            recovery: None,
            media_guards: HashMap::new(),
            save_gate: Arc::new(Mutex::new(())),
            // Hosts choose the model store. An unconfigured engine finds no
            // models and writes no selection file.
            model_config: crate::ModelConfig {
                skip_shared_roots: true,
                ..crate::ModelConfig::default()
            },
            preparations: Vec::new(),
            preparation_controls: HashMap::new(),
            project_path: None,
            last_clock: Instant::now(),
            precise_position_ms: 0.0,
            chat_index: Vec::new(),
            transcript_index: Vec::new(),
            frame_steps: Default::default(),
        };
        state.rebuild_index();
        Ok(Self {
            inner: Arc::new(Mutex::new(state)),
        })
    }

    pub fn with_settings(project: Project, settings: Settings) -> Self {
        let engine = Self::new(project);
        engine.lock().settings = settings;
        engine
    }

    /// Configure the installed helper and storage location during process setup.
    pub fn with_helper_config(self, config: HelperConfig) -> Self {
        self.lock().helper_config = config;
        self
    }

    /// Configure the model store, selection file, and extra search roots.
    pub fn with_model_config(self, config: crate::ModelConfig) -> Self {
        self.lock().model_config = config;
        self
    }

    pub fn demo() -> Self {
        Self::new(crate::demo::project())
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn snapshot(&self) -> Snapshot {
        self.lock().snapshot()
    }

    /// Refresh a previous snapshot of this engine under one lock. A marker
    /// edit only needs the marker list, even for a multi-hour transcript.
    pub fn refresh_snapshot(&self, snapshot: &mut Snapshot) {
        let mut state = self.lock();
        if snapshot.source_revision != state.source_revision
            || snapshot.project_generation != state.generation
            || snapshot.project.id != state.project.id
        {
            *snapshot = state.snapshot();
            return;
        }
        if snapshot.project_revision != state.project_revision {
            snapshot.project.markers.clone_from(&state.project.markers);
            snapshot
                .project
                .sequences
                .clone_from(&state.project.sequences);
            snapshot.project_revision = state.project_revision;
        }
        let status = state.status();
        if status.editor.as_ref().map(|e| e.version) != snapshot.editor.as_ref().map(|e| e.version)
        {
            snapshot.sequence = state.active_sequence().cloned();
        }
        snapshot.editor = status.editor;
        snapshot.transport = status.transport;
        snapshot.timeline = status.timeline;
        snapshot.selection = status.selection;
        snapshot.pending_in_ms = status.pending_in_ms;
        snapshot.in_revision = status.in_revision;
        snapshot.settings = status.settings;
        snapshot.jobs = status.jobs;
        snapshot.revision = status.revision;
        snapshot.project_generation = status.project_generation;
        snapshot.project_path = status.project_path;
        snapshot.dirty = status.dirty;
        snapshot.recovery = status.recovery;
        snapshot.preparations = status.preparations;
    }

    pub fn status(&self) -> EngineStatus {
        self.lock().status()
    }

    pub fn execute_json(&self, command: Value) -> Result<Value, CoreError> {
        self.execute(serde_json::from_value(command)?)
    }

    fn save_project_with(
        &self,
        path: Option<String>,
        write: impl FnOnce(&Project, &str) -> Result<(), CoreError>,
    ) -> Result<Value, CoreError> {
        let gate = self.lock().save_gate.clone();
        let _serial = gate.lock().unwrap_or_else(|error| error.into_inner());
        let (project, generation, revision, path) = {
            let state = self.lock();
            let path = path.or_else(|| state.project_path.clone()).ok_or_else(|| {
                CoreError::validation("SaveProject requires a path for a new project")
            })?;
            (
                state.project.clone(),
                state.generation,
                state.project_revision,
                path,
            )
        };
        // Serialize saves, but allow edits and playback during file IO.
        write(&project, &path)?;
        let mut state = self.lock();
        if state.generation == generation {
            state.project_path = Some(path.clone());
            state.mark_saved(revision);
        }
        Ok(json!({"path":path,"dirty":state.dirty()}))
    }

    pub fn execute(&self, command: Command) -> Result<Value, CoreError> {
        // File IO and helper work run without the state lock.
        match command {
            Command::GetState => Ok(serde_json::to_value(self.snapshot())?),
            Command::GetStatus => Ok(serde_json::to_value(self.status())?),
            Command::GetCommands => Ok(Self::command_discovery()),
            Command::CheckSetup => self.check_setup(),
            Command::InstallDependencies { feature } => self.install_dependencies(feature.as_str()),
            Command::LoadProject {
                path,
                discard_unsaved,
            } => {
                self.lock().unsaved_work_guard(discard_unsaved)?;
                let project = Project::load(&path)?;
                let mut state = self.lock();
                state.unsaved_work_guard(discard_unsaved)?;
                state.replace_project(project, Some(path));
                let revision = state.project_revision;
                state.mark_saved(revision);
                Ok(serde_json::to_value(state.snapshot())?)
            }
            Command::ImportProject {
                project,
                discard_unsaved,
            } => {
                project.validate()?;
                let mut state = self.lock();
                state.unsaved_work_guard(discard_unsaved)?;
                state.replace_project(*project, None);
                Ok(serde_json::to_value(state.snapshot())?)
            }
            Command::SaveProject { path } => {
                self.save_project_with(path, |project, path| project.save(path))
            }
            Command::ImportMedia {
                path,
                duration_ms,
                discard_unsaved,
            } => {
                if duration_ms == 0 {
                    return Err(CoreError::validation(
                        "A media source requires a positive duration_ms",
                    ));
                }
                let path = std::fs::canonicalize(path)?;
                if !path.is_file() {
                    return Err(CoreError::validation("The media path must refer to a file"));
                }
                let project = Project {
                    title: path
                        .file_stem()
                        .map(|name| name.to_string_lossy().into_owned())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| "Local recording".into()),
                    duration_ms,
                    media_path: Some(path.to_string_lossy().into_owned()),
                    ..Project::default()
                };
                self.execute(Command::ImportProject {
                    project: Box::new(project),
                    discard_unsaved,
                })
            }
            Command::ImportArtifact {
                path,
                discard_unsaved,
            } => self.import_artifact(PathBuf::from(path), discard_unsaved),
            Command::SaveSettings { path } => {
                let settings = self.lock().settings.clone();
                settings.save(&path)?;
                Ok(json!({"path":path}))
            }
            Command::LoadSettings { path } => {
                let settings = Settings::load(path)?;
                self.execute(Command::UpdateSettings { settings })
            }
            Command::ExportTimeline {
                path,
                expected_version,
            } => self.export_timeline(path, expected_version),
            Command::StartJob { request } => self.start_job(self.resolve_job_model(request)?),
            Command::ListModels => {
                let config = self.lock().model_config.clone();
                crate::models::report(&config)
            }
            Command::SelectModel { role, path } => {
                let config = self.lock().model_config.clone();
                let model = crate::models::select(&config, role, std::path::Path::new(&path))?;
                Ok(json!({"selected": model}))
            }
            Command::AddModelRoot { path } => {
                let config = self.lock().model_config.clone();
                let root = crate::models::add_root(&config, std::path::Path::new(&path))?;
                Ok(json!({"root": root}))
            }
            Command::PlanPreparation {
                url,
                input_path,
                asr_model,
            } => self.plan_preparation(&crate::PrepareOptions {
                url,
                input_path,
                asr_model,
                ..crate::PrepareOptions::default()
            }),
            Command::PrepareSource {
                url,
                input_path,
                asr_model,
                language,
                allow_model_download,
                install_dependencies,
                allow_partial,
                reuse_results,
                discard_unsaved,
            } => self.prepare_source(crate::PrepareOptions {
                url,
                input_path,
                asr_model,
                language,
                allow_model_download,
                install_dependencies,
                allow_partial,
                reuse_results,
                discard_unsaved,
            }),
            Command::CancelPreparation { id } => self.cancel_preparation(&id),
            Command::RetryPreparation {
                id,
                asr_model,
                allow_model_download,
                install_dependencies,
                allow_partial,
                discard_unsaved,
                plan_only,
            } => self.retry_preparation(
                &id,
                crate::PrepareOptions {
                    asr_model,
                    allow_model_download,
                    install_dependencies,
                    allow_partial,
                    discard_unsaved,
                    ..crate::PrepareOptions::default()
                },
                plan_only,
            ),
            Command::CancelJob { id } => self.cancel_job(&id),
            Command::ListRecovery => Ok(json!({
                "status": self.recovery_status(),
                "entries": self.recovery_entries()?,
            })),
            Command::RecoverProject {
                session_id,
                discard_unsaved,
            } => self.recover_project(&session_id, discard_unsaved),
            Command::DiscardRecovery { session_id } => self.discard_recovery(&session_id),
            Command::CheckpointRecovery => Ok(serde_json::to_value(self.flush_recovery()?)?),
            command => self.execute_locked(command),
        }
    }

    fn execute_locked(&self, command: Command) -> Result<Value, CoreError> {
        let mut state = self.lock();
        state.refresh_transport();
        let expected_generation = match &command {
            Command::OpenEditor {
                expected_generation,
                ..
            }
            | Command::PlayRange {
                expected_generation,
                ..
            }
            | Command::SaveSelection {
                expected_generation,
                ..
            }
            | Command::AddMarker {
                expected_generation,
                ..
            }
            | Command::UpdateMarker {
                expected_generation,
                ..
            }
            | Command::DeleteMarker {
                expected_generation,
                ..
            } => *expected_generation,
            _ => None,
        };
        if expected_generation.is_some_and(|generation| generation != state.generation) {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "The project was replaced. Open the marker editor again.",
            ));
        }
        if state.editor.is_some()
            && matches!(
                command,
                Command::Play
                    | Command::TogglePlay
                    | Command::PlayRange { .. }
                    | Command::StepFrames { .. }
                    | Command::SyncPosition { .. }
            )
        {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "Close the clip editor before source playback",
            ));
        }
        match command {
            Command::OpenEditor { marker_id, .. } => state.open_editor(marker_id)?,
            Command::Editor {
                action,
                expected_version,
            } => state.run_editor(self, action, expected_version)?,
            Command::DeleteEditedClip {
                id,
                expected_project_revision,
            } => {
                if state.project_revision != expected_project_revision
                    || !state.project.sequences.contains_key(&id)
                {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        "The clip changed. Confirm deletion again.",
                    ));
                }
                if state
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.status.marker_id == id)
                {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        "Close this clip before deleting it",
                    ));
                }
                state.project.sequences.remove(&id);
                state.project.markers.retain(|marker| marker.id != id);
                state.touch_project();
            }
            Command::NewProject {
                title,
                discard_unsaved,
            } => {
                let mut project = Project::default();
                if let Some(title) = title {
                    project.title = title;
                }
                project.validate()?;
                state.unsaved_work_guard(discard_unsaved)?;
                state.replace_project(project, None);
                let revision = state.project_revision;
                state.mark_saved(revision);
                return Ok(serde_json::to_value(state.snapshot())?);
            }
            Command::LoadDemo { discard_unsaved } => {
                state.unsaved_work_guard(discard_unsaved)?;
                state.replace_project(crate::demo::project(), None);
                let revision = state.project_revision;
                state.mark_saved(revision);
                return Ok(serde_json::to_value(state.snapshot())?);
            }
            Command::Seek { position_ms } => {
                state.set_position(position_ms, true)?;
                crate::frame_timing::cancel_pending(&mut state);
            }
            Command::SyncPosition {
                position_ms,
                seek_revision,
            } => {
                if seek_revision.is_some_and(|expected| expected != state.transport.seek_revision) {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        "Decoder position belongs to an earlier seek",
                    ));
                }
                state.set_position(position_ms, false)?;
                state.finish_preview();
                state.revision = state.revision.wrapping_add(1);
                return Ok(serde_json::to_value(state.status())?);
            }
            Command::SetTransportClock { external } => state.transport.external_clock = external,
            Command::Play => {
                if state.project.duration_ms == 0 {
                    return Err(CoreError::validation("Load a source before playback"));
                }
                state.start_playback()?;
            }
            Command::PlayRange {
                start_ms, end_ms, ..
            } => {
                validate_range(start_ms, end_ms, state.project.duration_ms, "Preview")?;
                state.set_position(start_ms, true)?;
                state.transport.rate = 1.0;
                state.transport.preview_end_ms = Some(end_ms);
                state.start_playback()?;
            }
            Command::Pause => {
                state.transport.playing = false;
                state.transport.preview_end_ms = None;
            }
            Command::TogglePlay => {
                if state.project.duration_ms == 0 {
                    return Err(CoreError::validation("Load a source before playback"));
                }
                if state.transport.playing {
                    state.transport.preview_end_ms = None;
                    state.transport.playing = false;
                } else {
                    state.start_playback()?;
                }
            }
            Command::SetRate { rate } => {
                if !rate.is_finite() || !(0.1..=8.0).contains(&rate.abs()) {
                    return Err(CoreError::validation(
                        "rate must be finite with magnitude between 0.1 and 8.0; negative rates play in reverse",
                    ));
                }
                if rate < 0.0 {
                    state.transport.preview_end_ms = None;
                }
                state.transport.rate = rate;
            }
            Command::SetFrameRate { frame_rate } => {
                if frame_rate.is_some_and(|fps| !fps.is_finite() || !(1.0..=1_000.0).contains(&fps))
                {
                    return Err(CoreError::validation(
                        "frame_rate must be finite and between 1 and 1000, or null",
                    ));
                }
                state.transport.frame_rate = frame_rate;
            }
            Command::StepFrames { frames } => {
                if state.project.duration_ms == 0 {
                    return Err(CoreError::validation(
                        "Load a source before stepping frames",
                    ));
                }
                if frames.unsigned_abs() > MAX_FRAME_STEP {
                    return Err(CoreError::validation(format!(
                        "frames must be between -{MAX_FRAME_STEP} and {MAX_FRAME_STEP}"
                    )));
                }
                state.transport.preview_end_ms = None;
                self.step_frames_locked(&mut state, frames)?;
            }
            Command::SetZoom { start_ms, end_ms } => {
                validate_range(
                    start_ms,
                    end_ms,
                    state.project.duration_ms,
                    "Timeline viewport",
                )?;
                state.timeline = Timeline { start_ms, end_ms };
            }
            Command::Zoom { factor, anchor_ms } => {
                if !factor.is_finite() || !(0.01..=100.0).contains(&factor) {
                    return Err(CoreError::validation(
                        "factor must be finite and between 0.01 and 100",
                    ));
                }
                let duration = state.project.duration_ms;
                if duration == 0 {
                    return Err(CoreError::validation("Load a source before zooming"));
                }
                let anchor = anchor_ms.unwrap_or(state.transport.position_ms);
                if anchor > duration {
                    return Err(CoreError::validation(
                        "anchor_ms exceeds the source duration",
                    ));
                }
                let width = ((state.timeline.end_ms - state.timeline.start_ms) as f64 / factor)
                    .round()
                    .clamp(1.0, duration as f64) as u64;
                let width = width.clamp(1, duration);
                let start_ms = anchor.saturating_sub(width / 2).min(duration - width);
                state.timeline = Timeline {
                    start_ms,
                    end_ms: start_ms + width,
                };
            }
            Command::SelectRange { start_ms, end_ms } => {
                validate_range(start_ms, end_ms, state.project.duration_ms, "Selection")?;
                state.pending_in_ms = None;
                state.selection = Some(TimeRange { start_ms, end_ms });
            }
            Command::SetIn => {
                if state.project.duration_ms == 0 {
                    return Err(CoreError::validation("Load a source before setting In"));
                }
                state.pending_in_ms = Some(state.transport.position_ms);
                state.in_revision = state.revision.wrapping_add(1);
                state.selection = None;
            }
            Command::SetOut => {
                let anchor = state
                    .pending_in_ms
                    .or_else(|| state.selection.map(|r| r.start_ms))
                    .ok_or_else(|| CoreError::validation("Set In before setting Out"))?;
                let now = state.transport.position_ms;
                if now == anchor {
                    return Err(CoreError::validation(
                        "Move the playhead away from In before setting Out",
                    ));
                }
                state.selection = Some(TimeRange {
                    start_ms: anchor.min(now),
                    end_ms: anchor.max(now),
                });
                state.pending_in_ms = None;
            }
            Command::ClearSelection => {
                state.pending_in_ms = None;
                state.selection = None;
            }
            Command::SaveSelection {
                expected_selection, ..
            } => {
                let range = state
                    .selection
                    .ok_or_else(|| CoreError::validation("Set In and Out before adding a clip"))?;
                if expected_selection.is_some_and(|expected| expected != range) {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        "The selection changed. Check In and Out again.",
                    ));
                }
                let marker = state.add_marker(range.start_ms, range.end_ms, String::new(), None)?;
                state.selection = None;
                return Ok(serde_json::to_value(marker)?);
            }
            Command::AddMarker {
                consume_in_revision,
                start_ms,
                end_ms,
                label,
                color,
                ..
            } => {
                let end_ms = end_ms.unwrap_or(start_ms);
                let marker = state.add_marker(start_ms, end_ms, label, color)?;
                if consume_in_revision == Some(state.in_revision)
                    && state
                        .pending_in_ms
                        .is_some_and(|at| at == start_ms || at == end_ms)
                {
                    state.pending_in_ms = None;
                }
                return Ok(serde_json::to_value(marker)?);
            }
            Command::UpdateMarker {
                id,
                start_ms,
                end_ms,
                label,
                color,
                ..
            } => {
                let duration_ms = state.project.duration_ms;
                let locked = state.project.sequences.contains_key(&id)
                    || state
                        .editor
                        .as_ref()
                        .is_some_and(|e| e.status.marker_id == id);
                let marker = state
                    .project
                    .markers
                    .iter_mut()
                    .find(|marker| marker.id == id)
                    .ok_or_else(|| {
                        CoreError::new(ErrorCode::NotFound, format!("Marker not found: {id}"))
                    })?;
                let (start_ms, end_ms) = match (start_ms, end_ms) {
                    (Some(start), Some(end)) => (start, end),
                    (Some(start), None) => (
                        start,
                        start
                            .checked_add(marker.end_ms - marker.start_ms)
                            .ok_or_else(|| CoreError::validation("Marker end overflows"))?,
                    ),
                    (None, Some(end)) => (marker.start_ms, end),
                    (None, None) => (marker.start_ms, marker.end_ms),
                };
                if locked && (start_ms, end_ms) != (marker.start_ms, marker.end_ms) {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        "The source bounds of an open or edited clip cannot change",
                    ));
                }
                let color = match color {
                    Some(color) => normalize_color(color),
                    None => marker.color.clone(),
                };
                validate_marker_fields(
                    start_ms,
                    end_ms,
                    label.as_deref().unwrap_or(""),
                    color.as_deref(),
                    duration_ms,
                )?;
                let label = label.unwrap_or_else(|| marker.label.clone());
                let old = marker.clone();
                *marker = Marker {
                    id,
                    start_ms,
                    end_ms,
                    label,
                    color,
                };
                let state = &mut *state;
                if let Err(error) = state
                    .save_budget
                    .check(&state.project, state.source_revision)
                {
                    if let Some(m) = state.project.markers.iter_mut().find(|m| m.id == old.id) {
                        *m = old;
                    }
                    return Err(error);
                }
                state.touch_project();
            }
            Command::DeleteMarker { id, .. } => {
                if state.project.sequences.contains_key(&id)
                    || state
                        .editor
                        .as_ref()
                        .is_some_and(|e| e.status.marker_id == id)
                {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        if state.project.sequences.contains_key(&id) {
                            "Close the editor and use delete_edited_clip to remove edits"
                        } else {
                            "Close the editor and retry delete_marker to remove the untouched clip"
                        },
                    ));
                }
                let index = state
                    .project
                    .markers
                    .iter()
                    .position(|marker| marker.id == id)
                    .ok_or_else(|| {
                        CoreError::new(ErrorCode::NotFound, format!("Marker not found: {id}"))
                    })?;
                state.project.markers.remove(index);
                state.touch_project();
            }
            Command::Search {
                query,
                source,
                limit,
                offset,
            } => {
                return Ok(serde_json::to_value(search(
                    &state, query, source, limit, offset,
                )?)?);
            }
            Command::ChatAnalytics { bucket_ms } => {
                return Ok(serde_json::to_value(chat_buckets(
                    &state.project,
                    bucket_ms,
                    state.settings.chat_delay_ms,
                )?)?);
            }
            Command::SetChatDelay { delay_ms } => state.settings.chat_delay_ms = delay_ms,
            Command::SetFollow { enabled } => state.settings.follow_playhead = enabled,
            Command::SaveSubtitlePreset { name, style } => {
                let mut settings = state.settings.clone();
                Arc::make_mut(&mut settings.subtitle_presets)
                    .push(crate::SubtitlePreset { name, style });
                settings.validate()?;
                state.settings = settings;
            }
            Command::UpdateSettings { settings } => {
                settings.validate()?;
                state.settings = settings;
            }
            _ => {
                return Err(CoreError::new(
                    ErrorCode::InvalidCommand,
                    "Command does not belong to the in-memory dispatcher",
                ));
            }
        }
        state.revision = state.revision.wrapping_add(1);
        Ok(serde_json::to_value(state.status())?)
    }

    pub fn search(
        &self,
        query: impl Into<String>,
        source: SearchSource,
        limit: usize,
        offset: usize,
    ) -> Result<SearchPage, CoreError> {
        search(&self.lock(), query.into(), source, limit, offset)
    }

    pub fn chat_analytics(&self, bucket_ms: u64) -> Result<Vec<ChatBucket>, CoreError> {
        let state = self.lock();
        chat_buckets(&state.project, bucket_ms, state.settings.chat_delay_ms)
    }

    /// Fill an empty model_path for transcription and audio classes with the
    /// selected or discovered local model. The requested ASR family is kept:
    /// a Parakeet request never runs Cohere weights. Without a local model and
    /// without download consent, fail before starting any helper.
    fn resolve_job_model(&self, mut request: JobRequest) -> Result<JobRequest, CoreError> {
        use crate::{HelperOperation, ModelRole};
        let role = match request.operation {
            HelperOperation::Transcribe if request.transcript_mode.is_none() => ModelRole::Asr,
            HelperOperation::Classify => ModelRole::AudioClasses,
            _ => return Ok(request),
        };
        // start_job reports a missing source first.
        if request
            .model_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
            || self.lock().project.duration_ms == 0
        {
            return Ok(request);
        }
        let config = self.lock().model_config.clone();
        let requested = match role {
            ModelRole::Asr => request.model.as_deref(),
            ModelRole::AudioClasses => None,
        };
        let resolution = crate::models::resolve(&config, role, requested)?;
        if let Some(model) = resolution.model {
            request.model_path = Some(model.path.to_string_lossy().into_owned());
            if role == ModelRole::Asr {
                request.model = Some(model.family);
            }
            return Ok(request);
        }
        if request.allow_model_download || config.app_dir.is_none() {
            // The Python adapter may fetch weights after consent. An engine
            // without a model store leaves provisioning to the helper.
            return Ok(request);
        }
        let mut error = CoreError::new(
            ErrorCode::NotFound,
            match resolution.downloads.first() {
                Some(model) => format!(
                    "model_not_provisioned: {} is not installed. Open Setup to download it ({} MB, {}), or select a local model.",
                    model.name,
                    model.bytes / 1_000_000,
                    model.license
                ),
                None => "model_not_provisioned: no local model is installed. Select a local model."
                    .into(),
            },
        );
        error.details = Some(json!({
            "reason": "model_not_provisioned",
            "role": role,
            "downloads": resolution.downloads,
        }));
        Err(error)
    }

    pub fn command_discovery() -> Value {
        let entries = [
            (
                "check_setup",
                "Check the selected local tools and Python packages without loading models",
                json!({"command":"check_setup"}),
            ),
            (
                "install_dependencies",
                "Explicitly install one dependency group: tools (FFmpeg and Python 3.12 through uv, Homebrew, or winget), python (managed Python 3.12 environment), downloads, yamnet, parakeet, or cohere (packages in that environment). Downloads packages, never model weights or recordings. Returns the refreshed check_setup report with an install summary",
                json!({"command":"install_dependencies","feature":"downloads"}),
            ),
            (
                "get_state",
                "Read the complete project and editor state",
                json!({"command":"get_state"}),
            ),
            (
                "get_status",
                "Read transport and editor metadata without project arrays",
                json!({"command":"get_status"}),
            ),
            (
                "get_commands",
                "List commands and examples",
                json!({"command":"get_commands"}),
            ),
            (
                "new_project",
                "Create an empty project. Unsaved work needs discard_unsaved",
                json!({"command":"new_project","title":"My source","discard_unsaved":false}),
            ),
            (
                "load_demo",
                "Load labeled synthetic demo data",
                json!({"command":"load_demo"}),
            ),
            (
                "load_project",
                "Load and validate a versioned project",
                json!({"command":"load_project","path":"/path/source.cliptit.json","discard_unsaved":false}),
            ),
            (
                "save_project",
                "Atomically save the current project",
                json!({"command":"save_project","path":"/path/source.cliptit.json"}),
            ),
            (
                "import_project",
                "Replace the project with validated JSON data",
                json!({"command":"import_project","project":Project::default()}),
            ),
            (
                "import_media",
                "Load a local file with an explicit source duration",
                json!({"command":"import_media","path":"/path/source.mp4","duration_ms":720000}),
            ),
            (
                "import_artifact",
                "Merge a validated helper artifact for this source",
                json!({"command":"import_artifact","path":"/path/artifact.json"}),
            ),
            (
                "seek",
                "Seek all views on the source timeline",
                json!({"command":"seek","position_ms":42000}),
            ),
            (
                "sync_position",
                "Apply decoded media position without a new seek request",
                json!({"command":"sync_position","position_ms":42000}),
            ),
            (
                "set_transport_clock",
                "Let decoded media or the internal clock advance playback",
                json!({"command":"set_transport_clock","external":true}),
            ),
            ("play", "Start source playback", json!({"command":"play"})),
            ("pause", "Pause source playback", json!({"command":"pause"})),
            (
                "toggle_play",
                "Toggle source playback",
                json!({"command":"toggle_play"}),
            ),
            (
                "set_rate",
                "Set playback rate with magnitude 0.1 to 8; negative rates play in reverse",
                json!({"command":"set_rate","rate":-0.5}),
            ),
            (
                "set_zoom",
                "Set the half-open timeline viewport",
                json!({"command":"set_zoom","start_ms":10000,"end_ms":40000}),
            ),
            (
                "zoom",
                "Scale the viewport around a source timestamp",
                json!({"command":"zoom","factor":2,"anchor_ms":20000}),
            ),
            (
                "set_in",
                "Start a selection at the playhead",
                json!({"command":"set_in"}),
            ),
            (
                "set_out",
                "Set the other end at the playhead",
                json!({"command":"set_out"}),
            ),
            (
                "save_selection",
                "Add the selected clip to the project and clear the selection",
                json!({"command":"save_selection"}),
            ),
            (
                "open_editor",
                "Open the non-destructive sequence of a range marker",
                json!({"command":"open_editor","marker_id":"clip-id"}),
            ),
            (
                "editor",
                "Edit the active sequence. Operations: seek, play, pause, attach_preview, preview_ready, set_rate, step_frame, set_in, set_out, clear_selection, save_moment, apply, subtitles, undo, redo, close",
                json!({"command":"editor","action":{"op":"apply","action":{"op":"split","id":"segment-id","at_ms":1000}}}),
            ),
            (
                "delete_edited_clip",
                "Remove a clip and its sequence at the confirmed project revision",
                json!({"command":"delete_edited_clip","id":"clip-id","expected_project_revision":2}),
            ),
            (
                "play_range",
                "Preview once at 1x and stop at Out",
                json!({"command":"play_range","start_ms":10000,"end_ms":12000}),
            ),
            (
                "select_range",
                "Select a half-open source range",
                json!({"command":"select_range","start_ms":10000,"end_ms":12000}),
            ),
            (
                "clear_selection",
                "Clear the source range selection",
                json!({"command":"clear_selection"}),
            ),
            (
                "set_frame_rate",
                "Report the media frame rate used by frame steps; null restores the 30 fps default",
                json!({"command":"set_frame_rate","frame_rate":29.97}),
            ),
            (
                "step_frames",
                "Pause and move by whole frames; negative steps go backward. Media steps use decoded frame timestamps through ffprobe; transport.frame_step_pending is not zero while they load, and transport.frame_step_timing reports decoded or nominal",
                json!({"command":"step_frames","frames":-1}),
            ),
            (
                "add_marker",
                "Add a point marker (omit end_ms) or a range marker with an optional label and #RRGGBB color",
                json!({"command":"add_marker","start_ms":10000,"end_ms":12000,"label":"Good moment","color":"#EEC780"}),
            ),
            (
                "update_marker",
                "Change a marker; omitted fields stay, start_ms alone keeps the length, and color null clears the color",
                json!({"command":"update_marker","id":"marker-id","label":"Good moment","color":"#71DED5"}),
            ),
            (
                "delete_marker",
                "Delete a marker by stable ID",
                json!({"command":"delete_marker","id":"marker-id"}),
            ),
            (
                "search",
                "Search exact source text with paged results",
                json!({"command":"search","query":"hello","source":"all","limit":100,"offset":0}),
            ),
            (
                "chat_analytics",
                "Count messages and unique authors per source bucket",
                json!({"command":"chat_analytics","bucket_ms":10000}),
            ),
            (
                "set_chat_delay",
                "Apply a signed millisecond chat offset",
                json!({"command":"set_chat_delay","delay_ms":-1500}),
            ),
            (
                "set_follow",
                "Enable or pause follow mode",
                json!({"command":"set_follow","enabled":true}),
            ),
            (
                "save_subtitle_preset",
                "Add a named subtitle style to preferences",
                json!({"command":"save_subtitle_preset","name":"My captions","style":crate::SubtitleStyle::default()}),
            ),
            (
                "update_settings",
                "Update opt-in API and editor preferences",
                json!({"command":"update_settings","settings":Settings::default()}),
            ),
            (
                "save_settings",
                "Atomically save preferences without API secrets",
                json!({"command":"save_settings","path":"/path/settings.json"}),
            ),
            (
                "load_settings",
                "Load saved preferences",
                json!({"command":"load_settings","path":"/path/settings.json"}),
            ),
            (
                "export_timeline",
                "Render the open sequence to a new MP4 file",
                json!({"command":"export_timeline","path":"/path/clip.mp4"}),
            ),
            (
                "start_job",
                "Run an explicit local helper operation",
                json!({"command":"start_job","request":{"operation":"waveform","input_path":"/path/source.mp4"}}),
            ),
            (
                "cancel_job",
                "Cancel a running helper process",
                json!({"command":"cancel_job","id":"job-id"}),
            ),
            (
                "prepare_source",
                "One link to a ready source: playable media, replay chat, waveform, word-timed transcript (native GGUF), YAMNet class bands, and chat graphs. Checks dependencies and models first; stops with status needs_setup and a setup list (sizes, licenses) unless install_dependencies or allow_model_download consent is given. Reuses completed results for the same link, media, and model. Poll get_status preparations",
                json!({"command":"prepare_source","url":"https://www.twitch.tv/videos/123456789","asr_model":"auto","allow_model_download":false,"install_dependencies":false}),
            ),
            (
                "plan_preparation",
                "Report the dependencies and models prepare_source needs, without starting work or downloading",
                json!({"command":"plan_preparation","url":"https://www.youtube.com/watch?v=VIDEO"}),
            ),
            (
                "retry_preparation",
                "Run the unfinished stages of a preparation on the same source, optionally with added consent. Consent covers the downloads the last setup list named. plan_only with asr_model checks setup for that model and stops with its list. Works only in the process that started the preparation",
                json!({"command":"retry_preparation","id":"preparation-id","allow_model_download":true}),
            ),
            (
                "cancel_preparation",
                "Cancel a running preparation and its jobs",
                json!({"command":"cancel_preparation","id":"preparation-id"}),
            ),
            (
                "list_models",
                "List local model roots, validated models, the download catalog with sizes and licenses, and the selected models",
                json!({"command":"list_models"}),
            ),
            (
                "select_model",
                "Validate and select a local GGUF ASR file or YAMNet SavedModel folder",
                json!({"command":"select_model","role":"asr","path":"/path/cohere-transcribe-2.0-nano-Q8_0.gguf"}),
            ),
            (
                "add_model_root",
                "Add a local folder to the bounded model search roots",
                json!({"command":"add_model_root","path":"/path/models"}),
            ),
            (
                "list_recovery",
                "List unsaved project snapshots left by other sessions",
                json!({"command":"list_recovery"}),
            ),
            (
                "recover_project",
                "Open a recovery snapshot as an unsaved project",
                json!({"command":"recover_project","session_id":"0123456789abcdef0123456789abcdef"}),
            ),
            (
                "discard_recovery",
                "Delete a recovery snapshot that no running session owns",
                json!({"command":"discard_recovery","session_id":"0123456789abcdef0123456789abcdef"}),
            ),
            (
                "checkpoint_recovery",
                "Write this session's recovery snapshot now",
                json!({"command":"checkpoint_recovery"}),
            ),
        ];
        json!({"api_version":crate::API_VERSION,"commands":entries.into_iter().map(|(command,description,example)| json!({"command":command,"description":description,"example":example})).collect::<Vec<_>>()})
    }
}

/// Frame rate for frame steps when the decoder has not reported one.
pub const DEFAULT_FRAME_RATE: f64 = 30.0;
pub(crate) const MAX_FRAME_STEP: u64 = 1_000_000;

/// Accept `#rrggbb` in either case and store it uppercase.
fn normalize_color(color: Option<String>) -> Option<String> {
    color.map(|color| {
        if crate::is_hex_color(&color) {
            color.to_ascii_uppercase()
        } else {
            color
        }
    })
}

/// Distinguish an absent field (`None`) from an explicit `null` (`Some(None)`).
fn explicit_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Index of the frame on screen at `position_ms`.
fn frame_index(position_ms: u64, fps: f64) -> i64 {
    // The epsilon keeps exact frame starts (40 ms at 25 fps) in their own frame.
    (position_ms as f64 * fps / 1_000.0 + 1e-6).floor() as i64
}

/// The first integer millisecond that shows `frame`.
fn frame_start_ms(frame: i64, fps: f64) -> u64 {
    (frame as f64 * 1_000.0 / fps - 1e-6).ceil().max(0.0) as u64
}

/// The integer source time that shows the frame `frames` away from the one at
/// `position_ms`, clamped to the source.
pub fn step_frame_position(position_ms: u64, frames: i64, fps: f64, duration_ms: u64) -> u64 {
    if frames == 0 {
        return position_ms.min(duration_ms);
    }
    let target = frame_index(position_ms, fps).saturating_add(frames);
    let mut ms = if target <= 0 {
        0
    } else {
        frame_start_ms(target, fps)
    };
    // Integer rounding must never leave the playhead in place.
    if frames > 0 && ms <= position_ms {
        ms = position_ms.saturating_add(1);
    } else if frames < 0 && ms >= position_ms {
        ms = position_ms.saturating_sub(1);
    }
    ms.min(duration_ms)
}

struct SearchCandidate<'a> {
    id: &'a str,
    source: SearchSource,
    time_ms: u64,
    end_ms: u64,
    text: &'a str,
    author: Option<&'a str>,
    word_index: Option<usize>,
}

/// Resolve a match in the lowercased passage to a model word. A token
/// omitted or normalized by the recognizer need not invalidate later words.
pub fn matching_word(
    span: &crate::TranscriptSpan,
    indexed: &str,
    match_offset: usize,
) -> Option<usize> {
    let mut cursor = 0;
    let mut resync = false;
    for (index, word) in span.words.iter().enumerate() {
        let text = word.text.to_lowercase();
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        // A missing ASR token must not rescan the whole remaining passage.
        // Bound work by the token bytes plus a fixed amount of nearby context.
        let rest = &indexed[cursor..];
        let limit = rest.floor_char_boundary(text.len().saturating_add(256).min(rest.len()));
        let Some(relative) = rest[..limit].find(text) else {
            resync = true;
            continue;
        };
        let start = cursor + relative;
        if start > match_offset {
            return None;
        }
        let end = start + text.len();
        if resync {
            let joined_left = text.starts_with(char::is_alphanumeric)
                && indexed[..start].ends_with(char::is_alphanumeric);
            let joined_right = text.ends_with(char::is_alphanumeric)
                && indexed[end..].starts_with(char::is_alphanumeric);
            if joined_left || joined_right {
                continue;
            }
            resync = false;
        }
        if match_offset < end {
            return Some(index);
        }
        cursor = end;
    }
    None
}

fn search(
    state: &State,
    query: String,
    source: SearchSource,
    limit: usize,
    offset: usize,
) -> Result<SearchPage, CoreError> {
    if !(1..=1_000).contains(&limit) {
        return Err(CoreError::validation(
            "Search limit must be between 1 and 1000",
        ));
    }
    if query.trim().len() > 4_096 {
        return Err(CoreError::validation("Search query exceeds 4096 bytes"));
    }
    let needle = query.trim().to_lowercase();
    let mut hits = Vec::new();
    if !needle.is_empty() && matches!(source, SearchSource::All | SearchSource::Chat) {
        for (message, indexed) in state.project.chat.iter().zip(&state.chat_index) {
            if indexed.contains(&needle) {
                let time_ms = adjusted_chat_time(
                    message.time_ms,
                    state.settings.chat_delay_ms,
                    state.project.duration_ms,
                );
                hits.push(SearchCandidate {
                    id: &message.id,
                    source: SearchSource::Chat,
                    time_ms,
                    end_ms: time_ms.saturating_add(1).min(state.project.duration_ms),
                    text: &message.text,
                    author: Some(message.author_name.as_deref().unwrap_or(&message.author)),
                    word_index: None,
                });
            }
        }
    }
    if !needle.is_empty() && matches!(source, SearchSource::All | SearchSource::Transcript) {
        for (span, indexed) in state.project.transcript.iter().zip(&state.transcript_index) {
            if let Some(match_offset) = indexed.find(&needle) {
                let word_index = matching_word(span, indexed, match_offset);
                let time_ms = word_index.map_or(span.start_ms, |index| span.words[index].start_ms);
                hits.push(SearchCandidate {
                    id: &span.id,
                    source: SearchSource::Transcript,
                    time_ms,
                    end_ms: span.end_ms,
                    text: &span.text,
                    author: None,
                    word_index,
                });
            }
        }
    }
    hits.sort_by(|left, right| {
        left.time_ms
            .cmp(&right.time_ms)
            .then_with(|| left.id.cmp(right.id))
    });
    let total = hits.len();
    // Clone source text only for the requested page, even for a broad query.
    let hits = hits
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|hit| SearchHit {
            id: hit.id.into(),
            source: hit.source,
            time_ms: hit.time_ms,
            end_ms: hit.end_ms,
            text: hit.text.into(),
            author: hit.author.map(str::to_owned),
            word_index: hit.word_index,
        })
        .collect();
    Ok(SearchPage {
        query,
        total,
        offset,
        limit,
        hits,
    })
}

#[cfg(test)]
mod save_order_tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn concurrent_saves_publish_files_and_saved_revisions_in_the_same_order() {
        let engine = Engine::new(Project {
            duration_ms: 1_000,
            ..Project::default()
        });
        engine
            .execute_json(json!({"command":"add_marker","start_ms":10,"end_ms":20,"label":"first"}))
            .unwrap();
        let path =
            std::env::temp_dir().join(format!("cliptit-save-order-{}.json", random_id().unwrap()));
        let (captured_tx, captured_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_engine = engine.clone();
        let first_path = path.to_string_lossy().into_owned();
        let first = thread::spawn(move || {
            first_engine
                .save_project_with(Some(first_path), |project, path| {
                    assert_eq!(project.markers.len(), 1);
                    captured_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    project.save(path)
                })
                .unwrap()
        });
        captured_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        // The file write is blocked, but edits must still acquire state.
        engine
            .execute_json(
                json!({"command":"add_marker","start_ms":30,"end_ms":40,"label":"second"}),
            )
            .unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (second_capture_tx, second_capture_rx) = mpsc::channel();
        let second_engine = engine.clone();
        let second_path = path.to_string_lossy().into_owned();
        let second = thread::spawn(move || {
            started_tx.send(()).unwrap();
            second_engine
                .save_project_with(Some(second_path), |project, path| {
                    second_capture_tx.send(project.markers.len()).unwrap();
                    project.save(path)
                })
                .unwrap()
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let premature = second_capture_rx
            .recv_timeout(Duration::from_millis(300))
            .ok();
        release_tx.send(()).unwrap();
        let first_result = first.join().unwrap();
        let second_result = second.join().unwrap();
        assert_eq!(
            premature, None,
            "the second save must wait before capturing the project"
        );
        assert_eq!(second_capture_rx.recv().unwrap(), 2);
        assert_eq!(first_result["dirty"], true);
        assert_eq!(second_result["dirty"], false);
        assert!(!engine.status().dirty);
        assert_eq!(Project::load(&path).unwrap(), engine.snapshot().project);
        std::fs::remove_file(path).unwrap();
    }
}
