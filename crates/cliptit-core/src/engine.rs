use crate::{
    ChatBucket, CoreError, ErrorCode, HelperConfig, Job, JobRequest, Marker, Project, Settings,
    TimeRange, adjusted_chat_time, chat_buckets,
    model::{random_id, validate_range},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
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
    CheckSetup,
    NewProject {
        #[serde(default)]
        title: Option<String>,
    },
    LoadDemo,
    LoadProject {
        path: String,
    },
    SaveProject {
        #[serde(default)]
        path: Option<String>,
    },
    ImportProject {
        project: Box<Project>,
    },
    ImportMedia {
        path: String,
        duration_ms: u64,
    },
    ImportArtifact {
        path: String,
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
    Pause,
    TogglePlay,
    SetRate {
        rate: f64,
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
    ClearSelection,
    AddMarker {
        start_ms: u64,
        end_ms: u64,
        label: String,
    },
    UpdateMarker {
        id: String,
        start_ms: u64,
        end_ms: u64,
        label: String,
    },
    DeleteMarker {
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
    UpdateSettings {
        settings: Settings,
    },
    SaveSettings {
        path: String,
    },
    LoadSettings {
        path: String,
    },
    StartJob {
        request: JobRequest,
    },
    CancelJob {
        id: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Transport {
    pub position_ms: u64,
    pub playing: bool,
    pub rate: f64,
    pub seek_revision: u64,
    #[serde(default)]
    pub external_clock: bool,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            position_ms: 0,
            playing: false,
            rate: 1.0,
            seek_revision: 0,
            external_clock: false,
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
    pub project: Project,
    pub transport: Transport,
    pub timeline: Timeline,
    pub selection: Option<TimeRange>,
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub revision: u64,
    pub project_revision: u64,
    pub project_path: Option<String>,
}

/// Lightweight polling data. The project arrays are cloned only by `snapshot`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EngineStatus {
    pub transport: Transport,
    pub timeline: Timeline,
    pub selection: Option<TimeRange>,
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub revision: u64,
    pub project_revision: u64,
    pub project_path: Option<String>,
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

pub(crate) struct State {
    pub project: Project,
    pub transport: Transport,
    pub timeline: Timeline,
    pub selection: Option<TimeRange>,
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub controls: HashMap<String, Arc<AtomicBool>>,
    pub jobs_shutdown: bool,
    pub helper_config: HelperConfig,
    pub generation: u64,
    pub revision: u64,
    pub project_revision: u64,
    project_path: Option<String>,
    last_clock: Instant,
    precise_position_ms: f64,
    chat_index: Vec<String>,
    transcript_index: Vec<String>,
}

impl State {
    fn refresh_transport(&mut self) {
        let now = Instant::now();
        if self.transport.playing && !self.transport.external_clock {
            self.precise_position_ms = (self.precise_position_ms
                + now.duration_since(self.last_clock).as_secs_f64()
                    * 1_000.0
                    * self.transport.rate)
                .min(self.project.duration_ms as f64);
            self.transport.position_ms = self.precise_position_ms as u64;
            if self.transport.position_ms >= self.project.duration_ms {
                self.transport.playing = false;
            }
        }
        self.last_clock = now;
    }

    pub(crate) fn rebuild_index(&mut self) {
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
            project: self.project.clone(),
            transport: self.transport.clone(),
            timeline: self.timeline,
            selection: self.selection,
            settings: self.settings.clone(),
            jobs: self.jobs.clone(),
            revision: self.revision,
            project_revision: self.project_revision,
            project_path: self.project_path.clone(),
        }
    }

    fn status(&mut self) -> EngineStatus {
        self.refresh_transport();
        EngineStatus {
            transport: self.transport.clone(),
            timeline: self.timeline,
            selection: self.selection,
            settings: self.settings.clone(),
            jobs: self.jobs.clone(),
            revision: self.revision,
            project_revision: self.project_revision,
            project_path: self.project_path.clone(),
        }
    }

    pub(crate) fn replace_project(&mut self, project: Project, path: Option<String>) {
        for cancel in self.controls.values() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.project = project;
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
        self.project_path = path;
        self.generation = self.generation.wrapping_add(1);
        self.rebuild_index();
        self.revision = self.revision.wrapping_add(1);
        self.project_revision = self.project_revision.wrapping_add(1);
    }

    fn set_position(&mut self, position_ms: u64, seek: bool) -> Result<(), CoreError> {
        if position_ms > self.project.duration_ms {
            return Err(CoreError::validation(
                "position_ms exceeds the source duration",
            ));
        }
        self.transport.position_ms = position_ms;
        self.precise_position_ms = position_ms as f64;
        if position_ms == self.project.duration_ms {
            self.transport.playing = false;
        }
        if seek {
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
            timeline,
            selection: None,
            settings: Settings::default(),
            jobs: Vec::new(),
            controls: HashMap::new(),
            jobs_shutdown: false,
            helper_config: HelperConfig::default(),
            generation: 0,
            revision: 0,
            project_revision: 0,
            project_path: None,
            last_clock: Instant::now(),
            precise_position_ms: 0.0,
            chat_index: Vec::new(),
            transcript_index: Vec::new(),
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

    pub fn status(&self) -> EngineStatus {
        self.lock().status()
    }

    pub fn execute_json(&self, command: Value) -> Result<Value, CoreError> {
        self.execute(serde_json::from_value(command)?)
    }

    pub fn execute(&self, command: Command) -> Result<Value, CoreError> {
        // File IO and helper work run without the state lock.
        match command {
            Command::GetState => Ok(serde_json::to_value(self.snapshot())?),
            Command::GetStatus => Ok(serde_json::to_value(self.status())?),
            Command::GetCommands => Ok(Self::command_discovery()),
            Command::CheckSetup => self.check_setup(),
            Command::LoadProject { path } => {
                let project = Project::load(&path)?;
                let mut state = self.lock();
                state.replace_project(project, Some(path));
                Ok(serde_json::to_value(state.snapshot())?)
            }
            Command::ImportProject { project } => {
                project.validate()?;
                let mut state = self.lock();
                state.replace_project(*project, None);
                Ok(serde_json::to_value(state.snapshot())?)
            }
            Command::SaveProject { path } => {
                let (project, generation, path) = {
                    let state = self.lock();
                    let path = path.or_else(|| state.project_path.clone()).ok_or_else(|| {
                        CoreError::validation("SaveProject requires a path for a new project")
                    })?;
                    (state.project.clone(), state.generation, path)
                };
                project.save(&path)?;
                let mut state = self.lock();
                if state.generation == generation && state.project_path.as_ref() != Some(&path) {
                    state.project_path = Some(path.clone());
                    state.revision = state.revision.wrapping_add(1);
                }
                Ok(json!({"path":path}))
            }
            Command::ImportMedia { path, duration_ms } => {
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
                })
            }
            Command::ImportArtifact { path } => self.import_artifact(PathBuf::from(path)),
            Command::SaveSettings { path } => {
                let settings = self.lock().settings.clone();
                settings.save(&path)?;
                Ok(json!({"path":path}))
            }
            Command::LoadSettings { path } => {
                let settings = Settings::load(path)?;
                self.execute(Command::UpdateSettings { settings })
            }
            Command::StartJob { request } => self.start_job(request),
            Command::CancelJob { id } => self.cancel_job(&id),
            command => self.execute_locked(command),
        }
    }

    fn execute_locked(&self, command: Command) -> Result<Value, CoreError> {
        let mut state = self.lock();
        state.refresh_transport();
        match command {
            Command::NewProject { title } => {
                let mut project = Project::default();
                if let Some(title) = title {
                    project.title = title;
                }
                project.validate()?;
                state.replace_project(project, None);
                return Ok(serde_json::to_value(state.snapshot())?);
            }
            Command::LoadDemo => {
                state.replace_project(crate::demo::project(), None);
                return Ok(serde_json::to_value(state.snapshot())?);
            }
            Command::Seek { position_ms } => state.set_position(position_ms, true)?,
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
                state.revision = state.revision.wrapping_add(1);
                return Ok(serde_json::to_value(state.status())?);
            }
            Command::SetTransportClock { external } => state.transport.external_clock = external,
            Command::Play => {
                if state.project.duration_ms == 0 {
                    return Err(CoreError::validation("Load a source before playback"));
                }
                if state.transport.position_ms == state.project.duration_ms {
                    state.set_position(0, true)?;
                }
                state.transport.playing = true;
            }
            Command::Pause => state.transport.playing = false,
            Command::TogglePlay => {
                if state.project.duration_ms == 0 {
                    return Err(CoreError::validation("Load a source before playback"));
                }
                if !state.transport.playing
                    && state.transport.position_ms == state.project.duration_ms
                {
                    state.set_position(0, true)?;
                }
                state.transport.playing = !state.transport.playing;
            }
            Command::SetRate { rate } => {
                if !rate.is_finite() || !(0.1..=8.0).contains(&rate) {
                    return Err(CoreError::validation(
                        "rate must be finite and between 0.1 and 8.0",
                    ));
                }
                state.transport.rate = rate;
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
                state.selection = Some(TimeRange { start_ms, end_ms });
            }
            Command::ClearSelection => state.selection = None,
            Command::AddMarker {
                start_ms,
                end_ms,
                label,
            } => {
                validate_marker(start_ms, end_ms, &label, state.project.duration_ms)?;
                let marker = Marker {
                    id: random_id()?,
                    start_ms,
                    end_ms,
                    label,
                };
                state.project.markers.push(marker.clone());
                state.revision = state.revision.wrapping_add(1);
                state.project_revision = state.project_revision.wrapping_add(1);
                return Ok(serde_json::to_value(marker)?);
            }
            Command::UpdateMarker {
                id,
                start_ms,
                end_ms,
                label,
            } => {
                validate_marker(start_ms, end_ms, &label, state.project.duration_ms)?;
                let marker = state
                    .project
                    .markers
                    .iter_mut()
                    .find(|marker| marker.id == id)
                    .ok_or_else(|| {
                        CoreError::new(ErrorCode::NotFound, format!("Marker not found: {id}"))
                    })?;
                *marker = Marker {
                    id,
                    start_ms,
                    end_ms,
                    label,
                };
                state.project_revision = state.project_revision.wrapping_add(1);
            }
            Command::DeleteMarker { id } => {
                let index = state
                    .project
                    .markers
                    .iter()
                    .position(|marker| marker.id == id)
                    .ok_or_else(|| {
                        CoreError::new(ErrorCode::NotFound, format!("Marker not found: {id}"))
                    })?;
                state.project.markers.remove(index);
                state.project_revision = state.project_revision.wrapping_add(1);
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
            Command::UpdateSettings { settings } => state.settings = settings,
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

    pub fn command_discovery() -> Value {
        let entries = [
            (
                "check_setup",
                "Check the selected local tools and Python packages without loading models",
                json!({"command":"check_setup"}),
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
                "Create an empty project",
                json!({"command":"new_project","title":"My source"}),
            ),
            (
                "load_demo",
                "Load labeled synthetic demo data",
                json!({"command":"load_demo"}),
            ),
            (
                "load_project",
                "Load and validate a versioned project",
                json!({"command":"load_project","path":"/path/source.cliptit.json"}),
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
                "Set playback rate from 0.1 to 8",
                json!({"command":"set_rate","rate":1.5}),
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
                "add_marker",
                "Mark a source range",
                json!({"command":"add_marker","start_ms":10000,"end_ms":12000,"label":"Good moment"}),
            ),
            (
                "update_marker",
                "Update a marked range",
                json!({"command":"update_marker","id":"marker-id","start_ms":10000,"end_ms":13000,"label":"Good moment"}),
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
                "start_job",
                "Run an explicit local helper operation",
                json!({"command":"start_job","request":{"operation":"waveform","input_path":"/path/source.mp4"}}),
            ),
            (
                "cancel_job",
                "Cancel a running helper process",
                json!({"command":"cancel_job","id":"job-id"}),
            ),
        ];
        json!({"api_version":crate::API_VERSION,"commands":entries.into_iter().map(|(command,description,example)| json!({"command":command,"description":description,"example":example})).collect::<Vec<_>>()})
    }
}

fn validate_marker(
    start_ms: u64,
    end_ms: u64,
    label: &str,
    duration_ms: u64,
) -> Result<(), CoreError> {
    validate_range(start_ms, end_ms, duration_ms, "Marker")?;
    if label.trim().is_empty() {
        return Err(CoreError::validation("Marker label must not be empty"));
    }
    Ok(())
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

fn matching_word(
    span: &crate::TranscriptSpan,
    indexed: &str,
    match_offset: usize,
) -> Option<usize> {
    let mut cursor = 0;
    for (index, word) in span.words.iter().enumerate() {
        let text = word.text.to_lowercase();
        if text.is_empty() {
            continue;
        }
        let start = cursor + indexed[cursor..].find(&text)?;
        let end = start + text.len();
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
    if query.len() > 4_096 {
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
